//! Tests of the driver with a mock bus. The replies are the ones that the module sends.

use crate::EsWifi;
use crate::bus::Bus;
use crate::error::{JoinError, SocketError};
use crate::transport::DriverState;
use embassy_futures::block_on;
use embassy_futures::select::{Either, select};
use embassy_time::{Duration, Timer};
use embedded_nal_async::{AddrType, Dns, TcpConnect};
use std::collections::VecDeque;

const OK: &[u8] = b"\r\nOK\r\n> ";
const ERROR: &[u8] = b"\r\n-1\r\nERROR\r\n> ";

/// A module that records what the driver writes and answers with the given replies.
#[derive(Default)]
struct Mock {
    /// One entry for each `write` call, with its parts.
    writes: Vec<Vec<Vec<u8>>>,
    replies: VecDeque<Vec<u8>>,
    resets: usize,
}

impl Bus for Mock {
    type Error = ();

    async fn reset(&mut self) {
        self.resets += 1;
    }

    async fn read_prompt(&mut self, prompt: &mut [u8]) -> Result<usize, ()> {
        prompt[..4].copy_from_slice(b"\r\n> ");
        Ok(4)
    }

    async fn write(&mut self, parts: &[&[u8]]) -> Result<(), ()> {
        self.writes
            .push(parts.iter().map(|part| part.to_vec()).collect());
        Ok(())
    }

    async fn read(&mut self, response: &mut [u8]) -> Result<usize, ()> {
        let reply = self.replies.pop_front().ok_or(())?;
        response[..reply.len()].copy_from_slice(&reply);
        Ok(reply.len())
    }
}

fn driver(replies: &[&[u8]]) -> DriverState<Mock> {
    DriverState::new(Mock {
        replies: replies.iter().map(|reply| reply.to_vec()).collect(),
        ..Mock::default()
    })
}

/// The commands that the driver sent, one string for each `write` call.
fn sent(driver: &DriverState<Mock>) -> Vec<String> {
    driver
        .bus
        .writes
        .iter()
        .map(|parts| String::from_utf8_lossy(&parts.concat()).into_owned())
        .collect()
}

#[test]
fn start_resets_the_module_and_turns_off_verbose_mode() {
    let mut driver = driver(&[OK]);
    driver.joined = true;

    block_on(driver.start()).unwrap();

    assert_eq!(driver.bus.resets, 1);
    assert!(!driver.joined);
    assert_eq!(driver.generation, 1);
    // An odd command is padded with a newline.
    assert_eq!(sent(&driver), ["MT=1\r\n"]);
}

#[test]
fn at_ok_checks_the_reply() {
    let mut driver = driver(&[OK, ERROR]);

    assert!(block_on(driver.at_ok(command!(8, "P0={}", 1), SocketError::OpenError)).is_ok());
    let result = block_on(driver.at_ok(command!(8, "P0={}", 1), SocketError::OpenError));

    assert!(matches!(result, Err(SocketError::OpenError)));
    assert_eq!(sent(&driver), ["P0=1\r\n", "P0=1\r\n"]);
}

#[test]
fn at_maps_a_bus_error() {
    let mut driver = driver(&[]);
    let mut response = [0u8; 16];

    let result = block_on(driver.at(command!(8, "P0=1"), &mut response, SocketError::ReadError));

    assert!(matches!(result, Err(SocketError::ReadError)));
}

#[test]
fn join_sends_the_credentials_and_returns_the_address() {
    let join = b"\r\n[JOIN   ] mynet,192.168.100.27,0,0\r\nOK\r\n> ";
    let mut driver = driver(&[OK, OK, OK, OK, join]);

    let ip = block_on(driver.join_wep("mynet", "secret")).unwrap();

    assert_eq!(ip.to_string(), "192.168.100.27");
    assert_eq!(
        sent(&driver),
        [
            "CB=2\r\n",
            "C1=mynet\r\n",
            "C2=secret\r",
            "C3=4\r\n",
            "C0\r\n"
        ]
    );
}

#[test]
fn join_fails_when_the_module_cannot_associate() {
    let failed = b"\r\n[JOIN   ] Failed\r\nERROR\r\n> ";
    let mut driver = driver(&[OK, OK, OK, OK, failed]);

    let result = block_on(driver.join_wep("mynet", "secret"));

    assert!(matches!(result, Err(JoinError::UnableToAssociate)));
}

#[test]
fn connect_sends_the_socket_settings() {
    let connected = b"\r\n[TCP  RC] Connecting to 192.168.100.102:8088\r\nOK\r\n> ";
    let mut driver = driver(&[OK, OK, OK, OK, connected]);
    let handle = block_on(driver.socket()).unwrap();

    block_on(driver.connect(handle, "192.168.100.102:8088".parse().unwrap())).unwrap();

    assert_eq!(
        sent(&driver),
        [
            "P0=0\r\n",
            "P1=0\r\n",
            "P3=192.168.100.102\r\n",
            "P4=8088\r",
            "P6=1\r\n"
        ]
    );
    assert!(driver.is_connected(handle).unwrap());
}

#[test]
fn connect_fails_on_an_error_reply() {
    let mut driver = driver(&[OK, OK, OK, OK, ERROR]);
    let handle = block_on(driver.socket()).unwrap();

    let result = block_on(driver.connect(handle, "192.168.100.102:8088".parse().unwrap()));

    assert!(matches!(result, Err(SocketError::ConnectError)));
    assert!(!driver.is_connected(handle).unwrap());
}

#[test]
fn write_sends_the_prefix_and_the_data_in_one_transfer() {
    let mut driver = driver(&[OK, b"\r\n5\r\nOK\r\n> "]);

    let len = block_on(driver.write(0, b"hello")).unwrap();

    assert_eq!(len, 5);
    assert_eq!(sent(&driver)[0], "P0=0\r\n");
    // The prefix "S3=5\r" has an odd length, so it takes the first data byte.
    let parts = &driver.bus.writes[1];
    assert_eq!(parts[0], b"S3=5\rh");
    assert_eq!(parts[1], b"ello");
}

#[test]
fn write_fails_on_an_error_reply() {
    let mut driver = driver(&[OK, b"\r\n-1\r\nOK\r\n> "]);

    let result = block_on(driver.write(0, b"hello"));

    assert!(matches!(result, Err(SocketError::WriteError)));
}

#[test]
fn read_returns_the_data() {
    let mut driver = driver(&[OK, OK, OK, b"\r\nhello\r\nOK\r\n> "]);
    let mut buf = [0u8; 16];

    let len = block_on(driver.read(0, &mut buf)).unwrap();

    assert_eq!(&buf[..len], b"hello");
    assert_eq!(sent(&driver), ["P0=0\r\n", "R1=16\r", "R3=1\r\n", "R0\r\n"]);
}

#[test]
fn read_fails_on_an_error_reply() {
    let mut driver = driver(&[OK, OK, OK, ERROR]);
    let mut buf = [0u8; 16];

    let result = block_on(driver.read(0, &mut buf));

    assert!(matches!(result, Err(SocketError::ReadError)));
}

#[test]
fn close_stops_the_client() {
    let mut driver = driver(&[OK, b"\r\n\r\nOK\r\n> "]);

    block_on(driver.close(0)).unwrap();

    assert_eq!(sent(&driver), ["P0=0\r\n", "P6=0\r\n"]);
}

#[test]
fn listen_sends_the_server_settings() {
    let mut driver = driver(&[OK, OK, OK, OK, OK, OK]);

    block_on(driver.listen(1, 8080)).unwrap();

    assert_eq!(
        sent(&driver),
        [
            "P0=1\r\n",
            "PK=1,3000\r",
            "P1=0\r\n",
            "P8=1\r\n",
            "P2=8080\r",
            "P5=11\r"
        ]
    );
}

#[test]
fn listen_stops_at_the_first_error() {
    let mut driver = driver(&[OK, OK, ERROR]);

    let result = block_on(driver.listen(1, 8080));

    assert!(matches!(result, Err(SocketError::ListenError)));
    assert_eq!(sent(&driver).len(), 3);
}

#[test]
fn poll_accept_returns_the_client() {
    let idle = b"\r\n0,0.0.0.0,8080,0.0.0.0,0,1,0,1,1,0,1,3000\r\nOK\r\n> ";
    let busy = b"\r\n0,192.168.100.101,8080,0.0.0.0,54885,1,0,1,1,0,1,3000\r\nOK\r\n> ";
    let mut driver = driver(&[OK, OK, idle, OK, OK, busy]);

    assert_eq!(block_on(driver.poll_accept(0)).unwrap(), None);
    let peer = block_on(driver.poll_accept(0)).unwrap().unwrap();

    assert_eq!(peer.to_string(), "192.168.100.101:54885");
    assert_eq!(sent(&driver)[..3], ["MR\r\n", "P0=0\r\n", "P?\r\n"]);
}

#[test]
fn link_up_reads_the_connection_status() {
    let mut driver = driver(&[b"\r\n1\r\nOK\r\n> ", b"\r\n0\r\nOK\r\n> "]);

    assert!(block_on(driver.link_up()).unwrap());
    assert!(!block_on(driver.link_up()).unwrap());
    assert_eq!(sent(&driver), ["CS\r\n", "CS\r\n"]);
}

#[test]
fn link_up_fails_on_an_error_reply() {
    let mut driver = driver(&[ERROR]);

    let result = block_on(driver.link_up());

    assert!(matches!(result, Err(SocketError::ReadError)));
}

#[test]
fn rssi_returns_none_when_not_associated() {
    let mut driver = driver(&[b"\r\n-57\r\nOK\r\n> ", b"\r\n0\r\nOK\r\n> "]);

    assert_eq!(block_on(driver.rssi()).unwrap(), Some(-57));
    assert_eq!(block_on(driver.rssi()).unwrap(), None);
    assert_eq!(sent(&driver), ["CR\r\n", "CR\r\n"]);
}

#[test]
fn app_info_reads_the_module_information() {
    // Captured from a B-L475E-IOT01A board (firmware C3.5.2.5).
    let reply = b"\x0D\x0AISM43362-M3G-L44-SPI,C3.5.2.5.STM,v3.5.2,v1.4.0.rc1,v8.2.1,120000000,Inventek eS-WiFi\x0D\x0AOK\x0D\x0A> ";
    let mut driver = driver(&[reply]);

    let info = block_on(driver.app_info()).unwrap();

    assert_eq!(info.firmware, "C3.5.2.5.STM");
    assert_eq!(info.cpu_clock_hz, 120_000_000);
    assert_eq!(info.product_name, "Inventek eS-WiFi");
    assert_eq!(sent(&driver), ["I?\x0D\x0A"]);
}

#[test]
fn app_info_fails_on_an_error_reply() {
    let mut driver = driver(&[ERROR]);

    let result = block_on(driver.app_info());

    assert!(matches!(result, Err(SocketError::ReadError)));
}

#[test]
fn app_info_fails_on_a_bus_error() {
    let wifi = EsWifi::new(Mock::default());
    block_on(wifi.adapter.lock()).joined = true;

    let result = block_on(wifi.app_info());

    assert!(matches!(result, Err(SocketError::ReadError)));
}

#[test]
fn app_info_waits_for_the_join_and_sends_nothing_before() {
    let wifi = EsWifi::new(Mock::default());

    let result = block_on(select(
        wifi.app_info(),
        Timer::after(Duration::from_millis(300)),
    ));

    assert!(matches!(result, Either::Second(())));
    assert!(block_on(wifi.adapter.lock()).bus.writes.is_empty());
}

#[test]
fn system_settings_reads_the_settings() {
    // Captured from a B-L475E-IOT01A board (firmware C3.5.2.7), not joined.
    let reply = b"\x0D\x0A1,00000000,0000,0000,C4:7F:51:8D:17:83,192.168.10.1,0,0,0,0,Inventek eS-WiFi\x0D\x0AOK\x0D\x0A> ";
    let mut driver = driver(&[reply]);

    let settings = block_on(driver.system_settings()).unwrap();

    assert_eq!(settings.mac, [0xC4, 0x7F, 0x51, 0x8D, 0x17, 0x83]);
    assert_eq!(settings.ap_ip, core::net::Ipv4Addr::new(192, 168, 10, 1));
    assert_eq!(settings.product_name, "Inventek eS-WiFi");
    assert_eq!(sent(&driver), ["Z?\x0D\x0A"]);
}

#[test]
fn system_settings_fails_on_an_error_reply() {
    let mut driver = driver(&[ERROR]);

    let result = block_on(driver.system_settings());

    assert!(matches!(result, Err(SocketError::ReadError)));
}

#[test]
fn system_settings_fails_on_a_bus_error() {
    let wifi = EsWifi::new(Mock::default());
    block_on(wifi.adapter.lock()).joined = true;

    let result = block_on(wifi.system_settings());

    assert!(matches!(result, Err(SocketError::ReadError)));
}

#[test]
fn system_settings_waits_for_the_join_and_sends_nothing_before() {
    let wifi = EsWifi::new(Mock::default());

    let result = block_on(select(
        wifi.system_settings(),
        Timer::after(Duration::from_millis(300)),
    ));

    assert!(matches!(result, Either::Second(())));
    assert!(block_on(wifi.adapter.lock()).bus.writes.is_empty());
}

#[test]
fn disconnect_leaves_the_network_and_ends_the_listeners() {
    let mut driver = driver(&[b"\r\n\r\nOK\r\n> "]);
    driver.joined = true;

    block_on(driver.disconnect()).unwrap();

    assert!(!driver.joined);
    assert_eq!(driver.generation, 1);
    assert_eq!(sent(&driver), ["CD\r\n"]);
}

#[test]
fn disconnect_fails_on_an_error_reply() {
    let mut driver = driver(&[ERROR]);
    driver.joined = true;

    let result = block_on(driver.disconnect());

    assert!(matches!(result, Err(SocketError::CloseError)));
    assert!(!driver.joined);
}

#[test]
fn rejoin_asks_run_to_join_again() {
    let wifi = crate::EsWifi::new(Mock::default());

    block_on(wifi.rejoin());

    assert!(matches!(
        wifi.control.try_receive(),
        Ok(crate::Control::Rejoin)
    ));
}

#[test]
fn rearm_and_stop_server_send_the_server_commands() {
    let mut driver = driver(&[OK, OK, OK, OK]);

    block_on(driver.rearm(0)).unwrap();
    block_on(driver.stop_server(0));

    assert_eq!(
        sent(&driver),
        ["P0=0\r\n", "P5=10\r", "P0=0\r\n", "P5=0\r\n"]
    );
}

#[test]
fn connect_waits_for_the_join_and_sends_nothing_before() {
    let connected = b"\r\n[TCP  RC] Connecting to 192.168.100.102\r\nOK\r\n> ";
    let replies: [&[u8]; 5] = [OK, OK, OK, OK, connected];
    let wifi = EsWifi::new(Mock {
        replies: replies.iter().map(|reply| reply.to_vec()).collect(),
        ..Mock::default()
    });
    let remote = "192.168.100.102:8088".parse().unwrap();

    // Not joined: connect does not finish, and it has not touched the module.
    let result = block_on(select(
        wifi.connect(remote),
        Timer::after(Duration::from_millis(300)),
    ));
    assert!(matches!(result, Either::Second(())));
    assert!(block_on(wifi.adapter.lock()).bus.writes.is_empty());

    // Joined: connect sends the commands.
    block_on(wifi.adapter.lock()).joined = true;
    let result = block_on(select(
        wifi.connect(remote),
        Timer::after(Duration::from_secs(5)),
    ));
    assert!(matches!(result, Either::First(Ok(_))));
    assert_eq!(block_on(wifi.adapter.lock()).bus.writes.len(), 5);
}

// The D0 replies were captured from a B-L475E-IOT01A board (firmware C3.5.2.7), joined.
const D0_NAME: &[u8] = b"\x0D\x0A8.6.112.0\x0D\x0AOK\x0D\x0A> ";
const D0_NOT_FOUND: &[u8] =
    b"\x0D\x0A[DNS  LU] Host not found nonexistent.invalid\x0D\x0AERROR\x0D\x0A> ";

/// An adapter that has joined, with the given replies.
fn joined_wifi(replies: &[&[u8]]) -> EsWifi<Mock> {
    let wifi = EsWifi::new(Mock {
        replies: replies.iter().map(|reply| reply.to_vec()).collect(),
        ..Mock::default()
    });
    block_on(wifi.adapter.lock()).joined = true;
    wifi
}

#[test]
fn dns_lookup_sends_the_host_and_returns_the_address() {
    let mut driver = driver(&[D0_NAME]);

    let ip = block_on(driver.dns_lookup("example.com")).unwrap();

    assert_eq!(ip, core::net::Ipv4Addr::new(8, 6, 112, 0));
    // The command has an odd length, so the driver adds an LF.
    assert_eq!(sent(&driver), ["D0=example.com\x0D\x0A"]);
}

#[test]
fn dns_lookup_fails_when_the_host_is_not_found() {
    let mut driver = driver(&[D0_NOT_FOUND]);

    let result = block_on(driver.dns_lookup("nonexistent.invalid"));

    assert!(matches!(result, Err(SocketError::DnsError)));
}

#[test]
fn get_host_by_name_fails_on_a_bus_error() {
    let wifi = joined_wifi(&[]);

    let result = block_on(wifi.get_host_by_name("example.com", AddrType::IPv4));

    assert!(matches!(result, Err(SocketError::ReadError)));
}

#[test]
fn get_host_by_name_waits_for_the_join_and_sends_nothing_before() {
    let wifi = EsWifi::new(Mock::default());

    let result = block_on(select(
        wifi.get_host_by_name("example.com", AddrType::IPv4),
        Timer::after(Duration::from_millis(300)),
    ));

    assert!(matches!(result, Either::Second(())));
    assert!(block_on(wifi.adapter.lock()).bus.writes.is_empty());
}

#[test]
fn get_host_by_name_rejects_a_bad_host_without_sending() {
    // Not joined: when the check is missing, the call waits and the timer wins.
    let wifi = EsWifi::new(Mock::default());
    let too_long = "a".repeat(65);

    for host in [
        "",
        too_long.as_str(),
        "a\x0Db",
        "a\x0Ab",
        "a b",
        "\u{e9}.com",
    ] {
        let result = block_on(select(
            wifi.get_host_by_name(host, AddrType::IPv4),
            Timer::after(Duration::from_millis(300)),
        ));
        assert!(
            matches!(result, Either::First(Err(SocketError::DnsError))),
            "{host:?}"
        );
    }
    assert!(block_on(wifi.adapter.lock()).bus.writes.is_empty());
}

#[test]
fn dns_lookup_fits_the_longest_host() {
    let wifi = joined_wifi(&[ERROR, ERROR]);

    for len in [64, 63] {
        let host = "a".repeat(len);
        let result = block_on(wifi.get_host_by_name(&host, AddrType::IPv4));
        assert!(matches!(result, Err(SocketError::DnsError)));
    }

    // 64 characters: "D0=" + host + CR = 68. 63 characters: 67, and the driver adds an LF.
    let writes = block_on(wifi.adapter.lock()).bus.writes.clone();
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[0].concat().len(), 68);
    assert!(writes[0].concat().ends_with(b"\x0D"));
    assert_eq!(writes[1].concat().len(), 68);
    assert!(writes[1].concat().ends_with(b"\x0D\x0A"));
}

#[test]
fn get_host_by_name_rejects_ipv6_and_reverse_lookup() {
    // Not joined: when the check is missing, the call waits and the timer wins.
    let wifi = EsWifi::new(Mock::default());
    let timer = || Timer::after(Duration::from_millis(300));

    let result = block_on(select(
        wifi.get_host_by_name("example.com", AddrType::IPv6),
        timer(),
    ));
    assert!(matches!(result, Either::First(Err(SocketError::DnsError))));

    let ip = core::net::IpAddr::from([1, 2, 3, 4]);
    let result = block_on(select(wifi.get_host_by_address(ip, &mut [0; 64]), timer()));
    assert!(matches!(result, Either::First(Err(SocketError::DnsError))));
    assert!(block_on(wifi.adapter.lock()).bus.writes.is_empty());
}

#[test]
fn get_host_by_name_accepts_either() {
    let wifi = joined_wifi(&[D0_NAME]);

    let ip = block_on(wifi.get_host_by_name("example.com", AddrType::Either)).unwrap();

    assert_eq!(ip, core::net::IpAddr::from([8, 6, 112, 0]));
    let writes = block_on(wifi.adapter.lock()).bus.writes.clone();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].concat(), b"D0=example.com\x0D\x0A");
}

#[test]
fn write_sends_each_chunk_from_its_own_part_of_the_buffer() {
    let buf: Vec<u8> = (0..1201u32).map(|i| (i % 251) as u8).collect();
    let mut driver = driver(&[OK, b"\x0D\x0A1200\x0D\x0AOK\x0D\x0A> ", b"\x0D\x0A1\x0D\x0AOK\x0D\x0A> "]);

    let len = block_on(driver.write(0, &buf)).unwrap();

    assert_eq!(len, 1201);
    let writes = &driver.bus.writes;
    assert_eq!(writes.len(), 3);
    // "S3=1200\r" has an even length.
    assert_eq!(writes[1][0], b"S3=1200\x0D");
    assert_eq!(writes[1][1], &buf[..1200]);
    // "S3=1\r" has an odd length, so it takes the data byte 1200.
    assert_eq!(writes[2][0], [b"S3=1\x0D".as_slice(), &[buf[1200]]].concat());
    assert!(writes[2][1].is_empty());
}

#[test]
fn try_open_takes_the_free_slots_then_returns_none() {
    let pool = crate::socket_pool::SocketPool::new();

    for slot in 0..4 {
        assert_eq!(pool.try_open(), Some(slot));
    }
    assert_eq!(pool.try_open(), None);

    // A closed slot is free again.
    pool.close(2);
    pool.close(2);
    assert_eq!(pool.try_open(), Some(2));
}
