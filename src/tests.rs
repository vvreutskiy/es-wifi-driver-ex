//! Tests of the driver with a mock bus. The replies are the ones that the module sends.

use crate::bus::Bus;
use crate::error::{JoinError, SocketError};
use crate::transport::{DriverState, PY_DEFAULT_MS};
use crate::{
    AccessPoint, ApConfig, Control, EsWifi, EsWifiMqtt, EsWifiSocket, EsWifiUdpBound, EsWifiUdpSocket, IpConfig,
    MqttConfig, Security, StaticIp,
};
use core::future::Future;
use core::net::{SocketAddr, SocketAddrV4};
use embassy_futures::block_on;
use embassy_futures::select::{select, Either};
use embassy_time::{Duration, Timer};
use embedded_nal_async::{AddrType, ConnectedUdp, Dns, TcpConnect, UdpStack, UnconnectedUdp};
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
    /// The reset yields once, like the real one that waits for the pins.
    yield_in_reset: bool,
    /// When the replies run out, `read` fails with a timeout (the error is `true`), not `false`.
    timeout: bool,
    /// How long `read` blocks (a real sleep, no yield): a stalled write takes time, a dead peer does not.
    delay: std::time::Duration,
    /// When the replies run out, `read` never returns, as a module that does not answer.
    hang: bool,
}

impl Bus for Mock {
    /// `true` is a timeout.
    type Error = bool;

    fn is_timeout(error: &bool) -> bool {
        *error
    }

    async fn reset(&mut self) -> Result<(), bool> {
        self.resets += 1;
        if self.yield_in_reset {
            embassy_futures::yield_now().await;
        }
        Ok(())
    }

    async fn read_prompt(&mut self, prompt: &mut [u8]) -> Result<usize, bool> {
        prompt[..4].copy_from_slice(b"\r\n> ");
        Ok(4)
    }

    async fn write(&mut self, parts: &[&[u8]]) -> Result<(), bool> {
        self.writes
            .push(parts.iter().map(|part| part.to_vec()).collect());
        Ok(())
    }

    async fn read(&mut self, response: &mut [u8]) -> Result<usize, bool> {
        if !self.delay.is_zero() {
            std::thread::sleep(self.delay);
        }
        if self.hang && self.replies.is_empty() {
            core::future::pending::<()>().await;
        }
        let reply = self.replies.pop_front().ok_or(self.timeout)?;
        // Like the real bus: the bytes that do not fit are dropped.
        let len = reply.len().min(response.len());
        response[..len].copy_from_slice(&reply[..len]);
        Ok(len)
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
    let mut driver = driver(&[OK, OK]);
    driver.joined = true;
    driver.ap = true;
    driver.udp_ports[1] = 8089;

    block_on(driver.start()).unwrap();
    assert_eq!(driver.udp_ports, [0; 4]);

    assert_eq!(driver.bus.resets, 1);
    assert!(!driver.joined);
    assert!(!driver.ap);
    assert!(driver.started);
    assert_eq!(driver.generation, 1);
    // An odd command is padded with a newline.
    assert_eq!(sent(&driver), ["MT=1\r\n", "ZP=4,0\r\n"]);
}

#[test]
fn start_failure_leaves_the_module_not_started() {
    let mut driver = driver(&[]);
    driver.started = true;

    let result = block_on(driver.start());

    assert!(result.is_err());
    assert!(!driver.started);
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
fn join_sends_dhcp_before_the_join() {
    let join = b"\r\n[JOIN   ] mynet,192.168.100.27,0,0\r\nOK\r\n> ";
    let mut driver = driver(&[OK, OK, OK, OK, OK, join]);

    let ip = block_on(driver.join("mynet", "secret", Security::WpaWpa2, IpConfig::Dhcp)).unwrap();

    assert_eq!(ip.to_string(), "192.168.100.27");
    assert_eq!(
        sent(&driver),
        [
            "CB=2\r\n",
            "C1=mynet\r\n",
            "C2=secret\r",
            "C3=4\r\n",
            "C4=1\r\n",
            "C0\r\n"
        ]
    );
}

#[test]
fn join_takes_an_ssid_with_a_comma() {
    let join = b"\r\n[JOIN   ] es,ht,10.43.0.118,0,0\r\nOK\r\n> ";
    let mut driver = driver(&[OK, OK, OK, OK, OK, join]);

    let ip = block_on(driver.join("es,ht", "secret", Security::WpaWpa2, IpConfig::Dhcp)).unwrap();

    assert_eq!(ip.to_string(), "10.43.0.118");
}

#[test]
fn join_fails_when_the_module_cannot_associate() {
    let failed = b"\r\n[JOIN   ] Failed\r\nERROR\r\n> ";
    let mut driver = driver(&[OK, OK, OK, OK, OK, failed]);

    let result = block_on(driver.join("mynet", "secret", Security::WpaWpa2, IpConfig::Dhcp));

    assert!(matches!(result, Err(JoinError::UnableToAssociate)));
}

const JOINED: &[u8] = b"\r\n[JOIN   ] mynet,192.168.100.27,0,0\r\nOK\r\n> ";

#[test]
fn join_sends_the_security_type() {
    let types = [
        (Security::Wep, "C3=1\r\n"),
        (Security::Wpa, "C3=2\r\n"),
        (Security::Wpa2, "C3=3\r\n"),
        (Security::WpaWpa2, "C3=4\r\n"),
        (Security::Wpa2Tkip, "C3=5\r\n"),
    ];
    for (security, command) in types {
        let mut driver = driver(&[OK, OK, OK, OK, OK, JOINED]);

        block_on(driver.join("mynet", "secret", security, IpConfig::Dhcp)).unwrap();

        assert_eq!(sent(&driver)[3], command);
    }
}

#[test]
fn join_open_does_not_send_the_password() {
    let mut driver = driver(&[OK, OK, OK, OK, JOINED]);

    block_on(driver.join("mynet", "secret", Security::Open, IpConfig::Dhcp)).unwrap();

    assert_eq!(
        sent(&driver),
        ["CB=2\r\n", "C1=mynet\r\n", "C3=0\r\n", "C4=1\r\n", "C0\r\n"]
    );
}

#[test]
fn join_fails_when_the_module_rejects_the_security_type() {
    let mut driver = driver(&[OK, OK, OK, ERROR]);

    let result = block_on(driver.join("mynet", "secret", Security::Wpa2, IpConfig::Dhcp));

    assert!(matches!(result, Err(JoinError::Unknown)));
    // The join command is not sent: the module would use its old security type.
    assert_eq!(sent(&driver).len(), 4);
}

#[test]
fn reset_joins_with_the_security_type() {
    let wifi = EsWifi::new(Mock {
        replies: [OK, OK, OK, OK, OK, OK, OK, JOINED]
            .iter()
            .map(|reply| reply.to_vec())
            .collect(),
        ..Mock::default()
    });

    block_on(wifi.reset("mynet", "secret", Security::Wpa2, IpConfig::Dhcp)).unwrap();

    let adapter = block_on(wifi.adapter.lock());
    assert!(adapter.joined);
    assert!(adapter.started);
    assert!(sent(&adapter).contains(&"C3=3\r\n".to_string()));
}

#[test]
fn connect_sends_the_socket_settings() {
    let connected = b"\r\n[TCP  RC] Connecting to 192.168.100.102:8088\r\nOK\r\n> ";
    let mut driver = driver(&[OK, OK, OK, OK, connected]);
    let handle = driver.socket().unwrap();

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
    let handle = driver.socket().unwrap();

    let result = block_on(driver.connect(handle, "192.168.100.102:8088".parse().unwrap()));

    assert!(matches!(result, Err(SocketError::ConnectError)));
    assert!(!driver.is_connected(handle).unwrap());
}

#[test]
fn write_sends_the_prefix_and_the_data_in_one_transfer() {
    let mut driver = driver(&[OK, b"\r\n5\r\nOK\r\n> "]);

    let len = block_on(driver.write(0, b"hello", PY_DEFAULT_MS)).unwrap();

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

    let result = block_on(driver.write(0, b"hello", PY_DEFAULT_MS));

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

    assert!(matches!(result, Err(SocketError::SocketClosed)));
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
            "P8=6\r\n",
            "P2=8080\r",
            "P5=11\r"
        ]
    );
}

#[test]
fn listen_sets_the_default_r2_on_a_slot_with_the_short_r2() {
    let mut driver = driver(&[OK, OK, OK, OK, OK, OK, OK]);
    driver.short_r2 = 0b10;

    block_on(driver.listen(1, 8080)).unwrap();

    assert_eq!(&sent(&driver)[..3], ["P0=1\r\n", "R2=5000\r", "PK=1,3000\r"]);
    assert_eq!(driver.short_r2, 0);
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

    assert!(wifi.rejoin_pending.get());
    assert!(matches!(wifi.control.try_receive(), Ok(crate::Control::Sweep)));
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

#[test]
fn connect_waits_when_a_reset_comes_after_the_slot_is_taken() {
    let connected = b"\r\n[TCP  RC] Connecting to 192.168.100.102\r\nOK\r\n> ";
    let wifi = joined_wifi(&[]);
    let handle = block_on(wifi.new_socket()).unwrap();
    // `rejoin` and `run` reset the module before `connect` takes the lock.
    block_on(wifi.adapter.lock()).joined = false;
    let mut socket = EsWifiSocket {
        handle,
        adapter: &wifi,
        control: wifi.control.sender().into(),
        connect_timeout: Duration::from_secs(60),
        write_timeout_ms: wifi.write_timeout_ms.get(),
        server: false,
    };
    let remote = "192.168.100.102:8088".parse().unwrap();

    let result = block_on(select(
        socket.connect(remote),
        async {
            Timer::after(Duration::from_millis(300)).await;
            let mut adapter = wifi.adapter.lock().await;
            // Not joined: nothing went to the module.
            assert!(adapter.bus.writes.is_empty());
            adapter.bus.replies.extend([OK, OK, OK, OK, &connected[..]].iter().map(|r| r.to_vec()));
            adapter.joined = true;
            drop(adapter);
            Timer::after(Duration::from_secs(5)).await;
        },
    ));

    assert!(matches!(result, Either::First(Ok(()))));
    assert_eq!(wifi_sent(&wifi).len(), 5);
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
    let mut driver = driver(&[
        OK,
        b"\x0D\x0A1200\x0D\x0AOK\x0D\x0A> ",
        b"\x0D\x0A1\x0D\x0AOK\x0D\x0A> ",
    ]);

    let len = block_on(driver.write(0, &buf, PY_DEFAULT_MS)).unwrap();

    assert_eq!(len, 1201);
    let writes = &driver.bus.writes;
    assert_eq!(writes.len(), 3);
    // "S3=1200\r" has an even length.
    assert_eq!(writes[1][0], b"S3=1200\x0D");
    assert_eq!(writes[1][1], &buf[..1200]);
    // "S3=1\r" has an odd length, so it takes the data byte 1200.
    assert_eq!(
        writes[2][0],
        [b"S3=1\x0D".as_slice(), &[buf[1200]]].concat()
    );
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

// The UDP replies were captured from a B-L475E-IOT01A board (firmware C3.5.2.7), joined.
const UDP_OPENED: &[u8] = b"\x0D\x0A[UDP  RC] Socket opened on port 8089\x0D\x0AOK\x0D\x0A> ";
const UDP_SERVER: &[u8] =
    b"\x0D\x0A[UDP TSK] Setup\x0D\x0A[UDP SVR] Waiting on connection ...\x0D\x0AOK\x0D\x0A> ";
const UDP_KILLED: &[u8] = b"\x0D\x0A[UDP TSK] Killed\x0D\x0AOK\x0D\x0A> ";
const UDP_NO_DATA: &[u8] = b"OK\x0D\x0A> ";
const CLOSED: &[u8] = b"\x0D\x0A\x0D\x0AOK\x0D\x0A> ";
const HELLO: &[u8] = b"\x0D\x0Ahello\x0D\x0AOK\x0D\x0A> ";
const SENT_5: &[u8] = b"\x0D\x0A5\x0D\x0AOK\x0D\x0A> ";
const P_UDP_IDLE: &[u8] =
    b"\x0D\x0A1,0.0.0.0,8091,0.0.0.0,0,0,1,1,0,0,0,7200000\x0D\x0AOK\x0D\x0A> ";
const P_UDP_READ: &[u8] =
    b"\x0D\x0A1,192.168.100.102,8091,192.168.100.101,50001,0,1,1,0,0,0,7200000\x0D\x0AOK\x0D\x0A> ";
const ECHO: &str = "192.168.100.102:8089";

/// The result of `f`, or `None` when it does not finish in `ms`.
fn within<F: Future>(ms: u64, f: F) -> Option<F::Output> {
    match block_on(select(f, Timer::after(Duration::from_millis(ms)))) {
        Either::First(result) => Some(result),
        Either::Second(()) => None,
    }
}

fn wifi_sent(wifi: &EsWifi<Mock>) -> Vec<String> {
    sent(&block_on(wifi.adapter.lock()))
}

fn feed(wifi: &EsWifi<Mock>, replies: &[&[u8]]) {
    let mut adapter = block_on(wifi.adapter.lock());
    adapter
        .bus
        .replies
        .extend(replies.iter().map(|reply| reply.to_vec()));
}

/// A connected UDP socket to `ECHO`. It has sent 6 commands.
fn udp_client(wifi: &EsWifi<Mock>) -> EsWifiUdpSocket<'_, Mock> {
    feed(wifi, &[OK, OK, OK, OK, UDP_OPENED, OK]);
    let stack = wifi;
    block_on(UdpStack::connect(&stack, ECHO.parse().unwrap()))
        .unwrap()
        .1
}

/// A UDP server on port 8091. It has sent 5 commands.
fn udp_server(wifi: &EsWifi<Mock>) -> EsWifiUdpBound<'_, Mock> {
    feed(wifi, &[OK, OK, OK, UDP_SERVER, OK]);
    let stack = wifi;
    block_on(UdpStack::bind_single(
        &stack,
        "0.0.0.0:8091".parse().unwrap(),
    ))
    .unwrap()
    .1
}

fn datagram(data: &[u8]) -> Vec<u8> {
    [b"\x0D\x0A".as_slice(), data, b"\x0D\x0AOK\x0D\x0A> "].concat()
}

#[test]
fn udp_connect_sends_the_client_settings() {
    let wifi = joined_wifi(&[OK, OK, OK, OK, UDP_OPENED, OK]);
    let stack = &wifi;

    let (local, _socket) = block_on(UdpStack::connect(&stack, ECHO.parse().unwrap())).unwrap();

    // The local port is the remote port.
    assert_eq!(local.to_string(), "0.0.0.0:8089");
    assert_eq!(
        wifi_sent(&wifi),
        [
            "P0=0\x0D\x0A",
            "P1=1\x0D\x0A",
            "P3=192.168.100.102\x0D\x0A",
            "P4=8089\x0D",
            "P6=1\x0D\x0A",
            "R2=100\x0D\x0A"
        ]
    );
    assert_eq!(block_on(wifi.adapter.lock()).short_r2, 1);
}

#[test]
fn udp_connect_fails_on_an_error_and_frees_the_slot() {
    let wifi = joined_wifi(&[OK, OK, OK, OK, ERROR, OK, CLOSED]);
    let stack = &wifi;

    let result = block_on(UdpStack::connect(&stack, ECHO.parse().unwrap()));

    assert!(matches!(result, Err(SocketError::ConnectError)));
    // The driver tries to close the socket in the module.
    assert_eq!(wifi_sent(&wifi)[5..], ["P0=0\x0D\x0A", "P6=0\x0D\x0A"]);
    let adapter = block_on(wifi.adapter.lock());
    assert_eq!(adapter.udp_ports, [0; 4]);
    assert_eq!(adapter.socket_pool.try_open(), Some(0));
}

#[test]
fn udp_connect_rejects_a_wrong_open_port() {
    let other = b"\x0D\x0A[UDP  RC] Socket opened on port 9999\x0D\x0AOK\x0D\x0A> ";
    let wifi = joined_wifi(&[OK, OK, OK, OK, other, OK, CLOSED]);
    let stack = &wifi;

    let result = block_on(UdpStack::connect(&stack, ECHO.parse().unwrap()));

    assert!(matches!(result, Err(SocketError::ConnectError)));
    assert_eq!(wifi_sent(&wifi).last().unwrap(), "P6=0\x0D\x0A");
    assert_eq!(
        block_on(wifi.adapter.lock()).socket_pool.try_open(),
        Some(0)
    );
}

#[test]
fn udp_connect_rejects_bad_addresses_without_sending() {
    // Not joined: when the check is missing, the call waits and the timer wins.
    let wifi = EsWifi::new(Mock::default());
    let stack = &wifi;
    let cases = [
        ("0.0.0.0:0", "[::1]:8089"),
        ("0.0.0.0:0", "0.0.0.0:8089"),
        ("0.0.0.0:0", "1.2.3.4:0"),
        ("0.0.0.0:1234", ECHO),
        ("10.0.0.1:0", ECHO),
        ("[::]:0", ECHO),
    ];

    for (local, remote) in cases {
        let result = within(
            300,
            UdpStack::connect_from(&stack, local.parse().unwrap(), remote.parse().unwrap()),
        );
        assert!(
            matches!(result, Some(Err(SocketError::ConnectError))),
            "{local} {remote}"
        );
    }
    assert!(wifi_sent(&wifi).is_empty());
}

#[test]
fn udp_connect_waits_for_the_join_and_sends_nothing_before() {
    let wifi = EsWifi::new(Mock::default());
    let stack = &wifi;

    let result = within(300, UdpStack::connect(&stack, ECHO.parse().unwrap()));

    assert!(result.is_none());
    assert!(wifi_sent(&wifi).is_empty());
}

#[test]
fn udp_connect_returns_open_error_when_no_slot_is_free() {
    let wifi = joined_wifi(&[]);
    for _ in 0..4 {
        block_on(wifi.adapter.lock())
            .socket_pool
            .try_open()
            .unwrap();
    }
    let stack = &wifi;

    let result = within(1000, UdpStack::connect(&stack, ECHO.parse().unwrap()));

    assert!(matches!(result, Some(Err(SocketError::OpenError))));
    assert!(wifi_sent(&wifi).is_empty());
}

#[test]
fn udp_connect_refuses_a_second_socket_with_the_same_remote_port() {
    let wifi = joined_wifi(&[]);
    let first = udp_client(&wifi);
    let stack = &wifi;

    let result = block_on(UdpStack::connect(
        &stack,
        "192.168.100.103:8089".parse().unwrap(),
    ));

    assert!(matches!(result, Err(SocketError::ConnectError)));
    assert_eq!(wifi_sent(&wifi).len(), 6);

    // When the close has run, the port is free again. A local port that is equal to the
    // remote port is good.
    drop(first);
    assert!(matches!(wifi.control.try_receive(), Ok(Control::Sweep)));
    assert_eq!(wifi.close_pending.get(), 1);
    feed(&wifi, &[OK, CLOSED]);
    block_on(block_on(wifi.adapter.lock()).close(0)).unwrap();
    feed(&wifi, &[OK, OK, OK, OK, UDP_OPENED, OK]);
    let result = block_on(UdpStack::connect_from(
        &stack,
        "0.0.0.0:8089".parse().unwrap(),
        ECHO.parse().unwrap(),
    ));
    assert!(result.is_ok());
}

#[test]
fn udp_send_sets_the_peer_before_each_datagram() {
    let wifi = joined_wifi(&[]);
    let mut socket = udp_client(&wifi);
    feed(&wifi, &[OK, OK, OK, SENT_5]);

    block_on(socket.send(b"hello")).unwrap();

    let writes = wifi_sent(&wifi);
    assert_eq!(
        writes[6..9],
        ["P0=0\x0D\x0A", "P3=192.168.100.102\x0D\x0A", "P4=8089\x0D"]
    );
    // "S3=5\r" has an odd length, so it takes the first data byte.
    let parts = block_on(wifi.adapter.lock()).bus.writes[9].clone();
    assert_eq!(parts, [b"S3=5\x0Dh".to_vec(), b"ello".to_vec()]);
}

#[test]
fn udp_send_takes_the_largest_datagram_in_one_transfer() {
    let wifi = joined_wifi(&[]);
    let mut socket = udp_client(&wifi);
    let data = vec![7u8; 1460];
    feed(&wifi, &[OK, OK, OK, b"\x0D\x0A1460\x0D\x0AOK\x0D\x0A> "]);

    block_on(socket.send(&data)).unwrap();

    let writes = block_on(wifi.adapter.lock()).bus.writes.clone();
    assert_eq!(writes.len(), 10);
    assert_eq!(writes[9], [b"S3=1460\x0D".to_vec(), data]);
}

#[test]
fn udp_send_rejects_empty_and_large_data_without_sending() {
    let wifi = joined_wifi(&[]);
    let mut socket = udp_client(&wifi);

    for data in [vec![], vec![0u8; 1461]] {
        let result = block_on(socket.send(&data));
        assert!(matches!(result, Err(SocketError::WriteError)));
    }
    assert_eq!(wifi_sent(&wifi).len(), 6);
}

#[test]
fn udp_send_fails_on_a_short_reply() {
    let wifi = joined_wifi(&[]);
    let mut socket = udp_client(&wifi);
    feed(&wifi, &[OK, OK, OK, b"\x0D\x0A3\x0D\x0AOK\x0D\x0A> "]);

    let result = block_on(socket.send(b"hello"));

    assert!(matches!(result, Err(SocketError::WriteError)));
}

#[test]
fn udp_receive_returns_one_datagram() {
    let wifi = joined_wifi(&[]);
    let mut socket = udp_client(&wifi);
    feed(&wifi, &[OK, OK, HELLO]);
    let mut buf = [0u8; 16];

    let len = block_on(socket.receive_into(&mut buf)).unwrap();

    assert_eq!(&buf[..len], b"hello");
    assert_eq!(
        wifi_sent(&wifi)[6..],
        ["P0=0\x0D\x0A", "R1=1460\x0D", "R0\x0D\x0A"]
    );
}

#[test]
fn udp_receive_reports_the_full_size_when_the_buffer_is_small() {
    let wifi = joined_wifi(&[]);
    let mut socket = udp_client(&wifi);
    feed(&wifi, &[OK, OK, HELLO]);
    let mut buf = [0u8; 2];

    let len = block_on(socket.receive_into(&mut buf)).unwrap();

    assert_eq!(len, 5);
    assert_eq!(&buf, b"he");
}

#[test]
fn udp_receive_takes_the_largest_datagram() {
    // The mock panics when the response buffer is smaller than the reply.
    let data: Vec<u8> = (0..1460u32).map(|i| (i % 251) as u8).collect();
    let reply = datagram(&data);
    let wifi = joined_wifi(&[]);
    let mut socket = udp_client(&wifi);
    feed(&wifi, &[OK, OK, reply.as_slice()]);
    let mut buf = [0u8; 1500];

    let len = block_on(socket.receive_into(&mut buf)).unwrap();

    assert_eq!(len, 1460);
    assert_eq!(&buf[..len], &data[..]);
}

#[test]
fn udp_receive_fails_when_the_module_sends_more_than_the_maximum() {
    let reply = datagram(&[1u8; 1461]);
    let wifi = joined_wifi(&[]);
    let mut socket = udp_client(&wifi);
    feed(&wifi, &[OK, OK, reply.as_slice()]);

    let result = block_on(socket.receive_into(&mut [0u8; 16]));

    assert!(matches!(result, Err(SocketError::ReadError)));
}

#[test]
fn udp_receive_asks_again_after_an_empty_read() {
    let wifi = joined_wifi(&[]);
    let mut socket = udp_client(&wifi);
    // Both shapes of "no datagram", then the datagram.
    feed(&wifi, &[OK, OK, UDP_NO_DATA, OK, OK, CLOSED, OK, OK, HELLO]);
    let mut buf = [0u8; 16];

    let len = within(5000, socket.receive_into(&mut buf))
        .unwrap()
        .unwrap();

    assert_eq!(len, 5);
    let reads = wifi_sent(&wifi)
        .iter()
        .filter(|c| c.as_str() == "R0\x0D\x0A")
        .count();
    assert_eq!(reads, 3);
}

#[test]
fn udp_receive_fails_on_an_error_reply() {
    let wifi = joined_wifi(&[]);
    let mut socket = udp_client(&wifi);
    feed(&wifi, &[OK, OK, ERROR]);

    let result = within(1000, socket.receive_into(&mut [0u8; 16])).unwrap();

    assert!(matches!(result, Err(SocketError::ReadError)));
    // P0, R1 and R0: an error is not "no datagram", so the driver does not ask again.
    assert_eq!(wifi_sent(&wifi).len(), 9);
}

#[test]
fn udp_bind_sends_the_server_settings() {
    let wifi = joined_wifi(&[OK, OK, OK, UDP_SERVER, OK]);
    let stack = &wifi;

    let (local, _socket) = block_on(UdpStack::bind_single(
        &stack,
        "0.0.0.0:8091".parse().unwrap(),
    ))
    .unwrap();

    assert_eq!(local.to_string(), "0.0.0.0:8091");
    assert_eq!(
        wifi_sent(&wifi),
        [
            "P0=0\x0D\x0A",
            "P1=1\x0D\x0A",
            "P2=8091\x0D",
            "P5=1\x0D\x0A",
            "R2=100\x0D\x0A"
        ]
    );
    assert_eq!(block_on(wifi.adapter.lock()).short_r2, 1);
}

#[test]
fn udp_bind_multiple_returns_the_socket() {
    let wifi = joined_wifi(&[OK, OK, OK, UDP_SERVER, OK]);
    let stack = &wifi;

    let socket: Result<EsWifiUdpBound<'_, Mock>, _> = block_on(UdpStack::bind_multiple(
        &stack,
        "0.0.0.0:8091".parse().unwrap(),
    ));

    assert!(socket.is_ok());
    assert_eq!(wifi_sent(&wifi).len(), 5);
    assert_eq!(block_on(wifi.adapter.lock()).servers, 0b1);
}

#[test]
fn udp_bind_returns_open_error_for_a_fourth_server() {
    let mut driver = driver(&[]);
    driver.servers = 0b0111;

    let result = block_on(driver.udp_bind(8091));

    assert!(matches!(result, Err(SocketError::OpenError)));
    assert!(sent(&driver).is_empty());
}

#[test]
fn udp_bind_rejects_bad_addresses_without_sending() {
    // Not joined: when the check is missing, the call waits and the timer wins.
    let wifi = EsWifi::new(Mock::default());
    let stack = &wifi;

    for local in ["0.0.0.0:0", "10.0.0.1:8091", "[::]:8091"] {
        let result = within(300, UdpStack::bind_single(&stack, local.parse().unwrap()));
        assert!(
            matches!(result, Some(Err(SocketError::ListenError))),
            "{local}"
        );
    }
    assert!(wifi_sent(&wifi).is_empty());
}

#[test]
fn udp_bind_fails_on_an_error_and_stops_the_server() {
    let wifi = joined_wifi(&[OK, OK, OK, ERROR, OK, UDP_KILLED]);
    let stack = &wifi;

    let result = block_on(UdpStack::bind_single(
        &stack,
        "0.0.0.0:8091".parse().unwrap(),
    ));

    assert!(matches!(result, Err(SocketError::ListenError)));
    assert_eq!(wifi_sent(&wifi)[4..], ["P0=0\x0D\x0A", "P5=0\x0D\x0A"]);
    assert_eq!(
        block_on(wifi.adapter.lock()).socket_pool.try_open(),
        Some(0)
    );
}

#[test]
fn udp_bind_fails_when_the_reply_of_r2_is_an_error() {
    let wifi = joined_wifi(&[OK, OK, OK, UDP_SERVER, ERROR, OK, UDP_KILLED]);
    let stack = &wifi;

    let result = block_on(UdpStack::bind_single(
        &stack,
        "0.0.0.0:8091".parse().unwrap(),
    ));

    assert!(matches!(result, Err(SocketError::ListenError)));
    assert_eq!(wifi_sent(&wifi).last().unwrap(), "P5=0\x0D\x0A");
    let adapter = block_on(wifi.adapter.lock());
    assert_eq!(adapter.udp_ports, [0; 4]);
    assert_eq!(adapter.socket_pool.try_open(), Some(0));
}

#[test]
fn udp_connect_fails_when_the_reply_of_r2_is_an_error() {
    let wifi = joined_wifi(&[OK, OK, OK, OK, UDP_OPENED, ERROR, OK, CLOSED]);
    let stack = &wifi;

    let result = block_on(UdpStack::connect(&stack, ECHO.parse().unwrap()));

    assert!(matches!(result, Err(SocketError::ConnectError)));
    assert_eq!(wifi_sent(&wifi).last().unwrap(), "P6=0\x0D\x0A");
    let adapter = block_on(wifi.adapter.lock());
    assert_eq!(adapter.udp_ports, [0; 4]);
    assert_eq!(adapter.socket_pool.try_open(), Some(0));
}

#[test]
fn udp_connect_frees_the_slot_when_the_close_runs_dry() {
    // The module has no reply for the close: the slot is free all the same.
    let wifi = joined_wifi(&[OK, OK, OK, OK, ERROR]);
    let stack = &wifi;

    let result = block_on(UdpStack::connect(&stack, ECHO.parse().unwrap()));

    assert!(matches!(result, Err(SocketError::ConnectError)));
    assert_eq!(
        block_on(wifi.adapter.lock()).socket_pool.try_open(),
        Some(0)
    );
}

#[test]
fn udp_bind_keeps_the_port_and_refuses_a_second_use() {
    let wifi = joined_wifi(&[]);
    block_on(wifi.adapter.lock()).started = true;
    let server = udp_server(&wifi);
    let stack = &wifi;
    assert_eq!(block_on(wifi.adapter.lock()).udp_ports, [8091, 0, 0, 0]);
    let writes = wifi_sent(&wifi).len();

    // A second bound socket and a client on the same port send nothing.
    let result = block_on(UdpStack::bind_single(
        &stack,
        "0.0.0.0:8091".parse().unwrap(),
    ));
    assert!(matches!(result, Err(SocketError::ListenError)));
    let result = block_on(UdpStack::connect(
        &stack,
        "192.168.100.102:8091".parse().unwrap(),
    ));
    assert!(matches!(result, Err(SocketError::ConnectError)));
    assert_eq!(wifi_sent(&wifi).len(), writes);

    // The port is free when the server is stopped.
    drop(server);
    feed(&wifi, &[OK, UDP_KILLED, OK, OK, OK, UDP_SERVER, OK]);
    assert!(block_on(UdpStack::bind_single(
        &stack,
        "0.0.0.0:8091".parse().unwrap()
    ))
    .is_ok());
}

#[test]
fn bound_receive_returns_the_sender() {
    let wifi = joined_wifi(&[]);
    let mut socket = udp_server(&wifi);
    feed(&wifi, &[OK, OK, HELLO, P_UDP_READ]);
    let mut buf = [0u8; 16];

    let (len, local, sender) = block_on(socket.receive_into(&mut buf)).unwrap();

    assert_eq!(&buf[..len], b"hello");
    assert_eq!(local.to_string(), "0.0.0.0:8091");
    assert_eq!(sender.to_string(), "192.168.100.102:50001");
    assert_eq!(
        wifi_sent(&wifi)[5..],
        ["P0=0\x0D\x0A", "R1=1460\x0D", "R0\x0D\x0A", "P?\x0D\x0A"]
    );
}

#[test]
fn bound_receive_fails_when_the_sender_is_unknown() {
    let wifi = joined_wifi(&[]);
    let mut socket = udp_server(&wifi);
    feed(&wifi, &[OK, OK, HELLO, P_UDP_IDLE]);

    let result = block_on(socket.receive_into(&mut [0u8; 16]));

    assert!(matches!(result, Err(SocketError::ReadError)));
}

#[test]
fn bound_receive_sends_no_status_request_after_an_empty_read() {
    let wifi = joined_wifi(&[]);
    let mut socket = udp_server(&wifi);
    feed(&wifi, &[OK, OK, UDP_NO_DATA, OK, OK, HELLO, P_UDP_READ]);

    within(5000, socket.receive_into(&mut [0u8; 16]))
        .unwrap()
        .unwrap();

    assert_eq!(
        wifi_sent(&wifi)[5..],
        [
            "P0=0\x0D\x0A",
            "R1=1460\x0D",
            "R0\x0D\x0A",
            "P0=0\x0D\x0A",
            "R1=1460\x0D",
            "R0\x0D\x0A",
            "P?\x0D\x0A"
        ]
    );
}

#[test]
fn bound_send_needs_a_datagram_first() {
    let wifi = joined_wifi(&[]);
    let mut socket = udp_server(&wifi);
    let local: SocketAddr = "0.0.0.0:8091".parse().unwrap();
    let remote: SocketAddr = "192.168.100.102:50001".parse().unwrap();

    // The module accepts the commands and sends nothing.
    let result = block_on(socket.send(local, remote, b"hello"));

    assert!(matches!(result, Err(SocketError::WriteError)));
    assert_eq!(wifi_sent(&wifi).len(), 5);
}

#[test]
fn bound_send_sets_the_peer_and_checks_the_addresses() {
    let wifi = joined_wifi(&[]);
    let mut socket = udp_server(&wifi);
    feed(&wifi, &[OK, OK, HELLO, P_UDP_READ]);
    block_on(socket.receive_into(&mut [0u8; 16])).unwrap();
    let before = wifi_sent(&wifi).len();
    let local: SocketAddr = "0.0.0.0:8091".parse().unwrap();
    let remote: SocketAddr = "192.168.100.102:50001".parse().unwrap();

    let bad = [
        ("0.0.0.0:9999", "192.168.100.102:50001"),
        ("10.0.0.1:8091", "192.168.100.102:50001"),
        ("0.0.0.0:8091", "0.0.0.0:1"),
        ("0.0.0.0:8091", "192.168.100.102:0"),
    ];
    for (local, remote) in bad {
        let result =
            block_on(socket.send(local.parse().unwrap(), remote.parse().unwrap(), b"hello"));
        assert!(
            matches!(result, Err(SocketError::WriteError)),
            "{local} {remote}"
        );
    }
    assert_eq!(wifi_sent(&wifi).len(), before);

    feed(&wifi, &[OK, OK, OK, SENT_5, OK, OK, OK, SENT_5]);
    block_on(socket.send(local, remote, b"hello")).unwrap();
    // Port 0 means the bound port.
    block_on(socket.send("0.0.0.0:0".parse().unwrap(), remote, b"hello")).unwrap();
    assert_eq!(
        wifi_sent(&wifi)[before..before + 3],
        [
            "P0=0\x0D\x0A",
            "P3=192.168.100.102\x0D\x0A",
            "P4=50001\x0D\x0A"
        ]
    );
    assert_eq!(wifi_sent(&wifi).len(), before + 8);
}

#[test]
fn udp_drop_frees_the_slot_the_right_way() {
    let wifi = joined_wifi(&[]);
    let client = udp_client(&wifi);

    drop(client);

    assert!(matches!(wifi.control.try_receive(), Ok(Control::Sweep)));
    assert_eq!(wifi.close_pending.get(), 1);
    let wifi = joined_wifi(&[]);
    let server = udp_server(&wifi);

    drop(server);

    // The server stops with P5, not with P6.
    assert_eq!(wifi.stop_pending.get(), 1);
    assert!(matches!(
        wifi.control.try_receive(),
        Ok(Control::Sweep)
    ));
}

#[test]
fn udp_bind_after_a_dropped_server_stops_the_old_one_first() {
    let wifi = joined_wifi(&[]);
    block_on(wifi.adapter.lock()).started = true;
    drop(udp_server(&wifi));
    // The reply of P5=0 on a UDP server is not "OK" alone.
    feed(&wifi, &[OK, UDP_KILLED, OK, OK, OK, UDP_SERVER, OK]);
    let stack = &wifi;

    let result = block_on(UdpStack::bind_single(
        &stack,
        "0.0.0.0:8092".parse().unwrap(),
    ));

    assert!(result.is_ok());
    assert_eq!(wifi.stop_pending.get(), 0);
    assert_eq!(
        wifi_sent(&wifi)[5..],
        [
            "P0=0\x0D\x0A",
            "P5=0\x0D\x0A",
            "P0=0\x0D\x0A",
            "P1=1\x0D\x0A",
            "P2=8092\x0D",
            "P5=1\x0D\x0A",
            "R2=100\x0D\x0A"
        ]
    );
    assert_eq!(block_on(wifi.adapter.lock()).short_r2, 1);
}

#[test]
fn udp_sockets_fail_after_a_reset() {
    let wifi = joined_wifi(&[]);
    let mut client = udp_client(&wifi);
    let mut server = udp_server(&wifi);
    block_on(wifi.adapter.lock()).generation += 1;
    let writes = wifi_sent(&wifi).len();

    let result = block_on(client.send(b"hello"));
    assert!(matches!(result, Err(SocketError::SocketClosed)));
    let result = block_on(client.receive_into(&mut [0u8; 16]));
    assert!(matches!(result, Err(SocketError::SocketClosed)));
    let result = block_on(server.receive_into(&mut [0u8; 16]));
    assert!(matches!(result, Err(SocketError::SocketClosed)));
    let result = block_on(server.send(
        "0.0.0.0:8091".parse().unwrap(),
        "192.168.100.102:50001".parse().unwrap(),
        b"hello",
    ));
    assert!(matches!(result, Err(SocketError::SocketClosed)));
    assert_eq!(wifi_sent(&wifi).len(), writes);
}

// The TLS replies were captured from a B-L475E-IOT01A board (firmware C3.5.2.7), joined.
const PLAIN_OK: &[u8] = b"\x0D\x0A\x0D\x0AOK\x0D\x0A> ";
const PG_MATCH: &[u8] = b"\x0D\x0A[CERTS   ] Match\x0D\x0AOK\x0D\x0A> ";
const PG_USED: &[u8] =
    b"\x0D\x0A[CERTS   ] Selected item unavailable (used)\x0D\x0AERROR\x0D\x0A> ";

/// A text that passes the PEM check, with `n` bytes.
fn pem(n: usize) -> Vec<u8> {
    let mut pem = b"-----BEGIN ".to_vec();
    pem.resize(n, b'A');
    pem
}

#[test]
fn set_tls_credentials_writes_set_3_with_a_nul() {
    let wifi = joined_wifi(&[PLAIN_OK, PLAIN_OK, PLAIN_OK]);
    let (ca, cert, key) = (pem(12), pem(13), pem(14));

    block_on(wifi.set_tls_credentials(&ca, &cert, &key)).unwrap();

    // One part for each write; the length counts the NUL.
    let writes = block_on(wifi.adapter.lock()).bus.writes.clone();
    assert_eq!(writes.len(), 3);
    for (write, (header, pem)) in writes.iter().zip([
        (&b"PG=3,0,13\x0D"[..], &ca),
        (&b"PG=3,1,14\x0D"[..], &cert),
        (&b"PG=3,2,15\x0D"[..], &key),
    ]) {
        assert_eq!(write.len(), 1);
        assert_eq!(write[0], [header, pem, b"\x00"].concat());
    }
}

#[test]
fn set_tls_credentials_accepts_match() {
    let wifi = joined_wifi(&[PG_MATCH, PG_MATCH, PG_MATCH]);

    let result = block_on(wifi.set_tls_credentials(&pem(12), &pem(13), &pem(14)));

    assert!(result.is_ok());
}

#[test]
fn set_tls_credentials_stops_at_the_first_error() {
    let wifi = joined_wifi(&[PLAIN_OK, PG_USED]);

    let result = block_on(wifi.set_tls_credentials(&pem(12), &pem(13), &pem(14)));

    assert!(matches!(result, Err(SocketError::CertificateError)));
    let writes = wifi_sent(&wifi);
    assert_eq!(writes.len(), 2);
    assert!(!writes.iter().any(|w| w.starts_with("PG=3,2")));
}

#[test]
fn set_tls_credentials_fails_on_a_bus_error() {
    let wifi = joined_wifi(&[]);

    let result = block_on(wifi.set_tls_credentials(&pem(12), &pem(13), &pem(14)));

    assert!(matches!(result, Err(SocketError::WriteError)));
}

#[test]
fn set_tls_credentials_rejects_bad_pem_without_sending() {
    // Not joined: when the check is missing, the call waits and the timer wins.
    let wifi = EsWifi::new(Mock::default());
    let good = pem(20);
    let bad: [&[u8]; 3] = [&[], b"\x30\x82\x01\x00", &pem(crate::tls::MAX_PEM + 1)];
    // A certificate over its own limit, in its own position.
    let long_cert = pem(crate::tls::MAX_CERT + 1);
    let result = within(300, wifi.set_tls_credentials(&good, &long_cert, &good));
    assert!(matches!(result, Some(Err(SocketError::CertificateError))));

    for bad in bad {
        for position in 0..3 {
            let mut pems = [&good[..]; 3];
            pems[position] = bad;
            let result = within(300, wifi.set_tls_credentials(pems[0], pems[1], pems[2]));
            assert!(
                matches!(result, Some(Err(SocketError::CertificateError))),
                "{position} {}",
                bad.len()
            );
        }
    }
    assert!(block_on(wifi.adapter.lock()).bus.writes.is_empty());
}

#[test]
fn set_tls_credentials_takes_the_largest_pem() {
    let wifi = joined_wifi(&[PLAIN_OK, PLAIN_OK, PLAIN_OK]);
    let big = pem(crate::tls::MAX_PEM);
    let cert = pem(crate::tls::MAX_CERT);

    block_on(wifi.set_tls_credentials(&big, &cert, &big)).unwrap();

    let writes = block_on(wifi.adapter.lock()).bus.writes.clone();
    assert_eq!(writes.len(), 3);
    assert_eq!(
        writes[0][0],
        [&b"PG=3,0,1709\x0D"[..], &big, b"\x00"].concat()
    );
}

const TLS_OPENED: &[u8] = b"\x0D\x0A[TCP SSL] Connecting to 192.168.100.102\x0D\x0AOK\x0D\x0A> ";
const TLS_REJECTED: &[u8] = b"\x0D\x0A[TCP SSL] Connecting to 192.168.100.102\x0D\x0A[TCP SSL] Advanced context, failed to connect\x0D\x0AERROR\x0D\x0A> ";
const TLS_PEER: &str = "192.168.100.102:8461";

#[test]
fn tls_connect_sends_the_tls_settings() {
    let wifi = joined_wifi(&[OK, OK, OK, OK, OK, OK, TLS_OPENED]);

    let socket = block_on(wifi.tls_connect(TLS_PEER.parse().unwrap())).unwrap();

    assert_eq!(
        wifi_sent(&wifi),
        [
            "P0=0\x0D\x0A",
            "PF=0,3\x0D\x0A",
            "P1=3\x0D\x0A",
            "P9=2\x0D\x0A",
            "P3=192.168.100.102\x0D\x0A",
            "P4=8461\x0D",
            "P6=1\x0D\x0A"
        ]
    );
    assert!(block_on(wifi.adapter.lock()).socket_pool.is_connected(0));
    drop(socket);
}

#[test]
fn tls_connect_insecure_sends_p9_0_and_no_pf() {
    let wifi = joined_wifi(&[OK, OK, OK, OK, OK, TLS_OPENED]);

    let socket = block_on(wifi.tls_connect_insecure(TLS_PEER.parse().unwrap())).unwrap();

    assert_eq!(
        wifi_sent(&wifi),
        [
            "P0=0\x0D\x0A",
            "P1=3\x0D\x0A",
            "P9=0\x0D\x0A",
            "P3=192.168.100.102\x0D\x0A",
            "P4=8461\x0D",
            "P6=1\x0D\x0A"
        ]
    );
    assert!(block_on(wifi.adapter.lock()).socket_pool.is_connected(0));
    drop(socket);
}

#[test]
fn tls_connect_fails_on_a_rejected_handshake_and_frees_the_slot() {
    let wifi = joined_wifi(&[OK, OK, OK, OK, OK, OK, TLS_REJECTED, PLAIN_OK, PLAIN_OK]);

    let result = within(1000, wifi.tls_connect(TLS_PEER.parse().unwrap()));

    assert!(matches!(result, Some(Err(SocketError::ConnectError))));
    let writes = wifi_sent(&wifi);
    assert_eq!(writes.iter().filter(|w| w.starts_with("P6=1")).count(), 1);
    assert_eq!(writes[7..], ["P0=0\x0D\x0A", "P6=0\x0D\x0A"]);
    assert_eq!(
        block_on(wifi.adapter.lock()).socket_pool.try_open(),
        Some(0)
    );
    // No `Close` for `run`: the driver closed the slot itself.
    assert!(wifi.control.try_receive().is_err());
}

#[test]
fn tls_connect_stops_when_a_setting_fails() {
    // `P9=2` fails.
    let wifi = joined_wifi(&[OK, OK, OK, ERROR, PLAIN_OK, PLAIN_OK]);

    let result = within(1000, wifi.tls_connect(TLS_PEER.parse().unwrap()));

    assert!(matches!(result, Some(Err(SocketError::ConnectError))));
    assert!(!wifi_sent(&wifi).iter().any(|w| w.starts_with("P6=1")));
    assert_eq!(
        block_on(wifi.adapter.lock()).socket_pool.try_open(),
        Some(0)
    );
}

#[test]
fn tls_connect_resets_the_module_when_the_handshake_does_not_answer() {
    // After the settings the mock has no reply: the bus fails, as a wedged module does.
    let wifi = joined_wifi(&[OK, OK, OK, OK, OK, OK]);
    block_on(wifi.adapter.lock()).started = true;

    let result = within(1000, wifi.tls_connect(TLS_PEER.parse().unwrap()));

    assert!(matches!(result, Some(Err(SocketError::Timeout))));
    let writes = wifi_sent(&wifi);
    assert_eq!(writes.len(), 7);
    assert!(!writes.iter().any(|w| w.starts_with("P6=0")));
    assert_eq!(
        block_on(wifi.adapter.lock()).socket_pool.try_open(),
        Some(0)
    );
    assert!(wifi.rejoin_pending.get());
    // New calls wait for the join, not for the wedged module.
    assert!(!block_on(wifi.adapter.lock()).joined);
    // A scan waits too: it must not send `F0` to a wedged module.
    assert!(!block_on(wifi.adapter.lock()).started);
    assert!(within(300, wifi.scan()).is_none());
}

#[test]
fn tls_connect_frees_the_slot_when_the_close_fails() {
    // No replies for the close commands: the bus fails.
    let wifi = joined_wifi(&[OK, OK, OK, OK, OK, OK, TLS_REJECTED]);

    let result = within(1000, wifi.tls_connect(TLS_PEER.parse().unwrap()));

    assert!(matches!(result, Some(Err(SocketError::ConnectError))));
    assert_eq!(
        block_on(wifi.adapter.lock()).socket_pool.try_open(),
        Some(0)
    );
}

#[test]
fn tls_connect_works_again_after_a_failure() {
    let wifi = joined_wifi(&[OK, OK, OK, OK, OK, OK, TLS_REJECTED, PLAIN_OK, PLAIN_OK]);
    let result = within(1000, wifi.tls_connect(TLS_PEER.parse().unwrap()));
    assert!(matches!(result, Some(Err(SocketError::ConnectError))));
    feed(&wifi, &[OK, OK, OK, OK, OK, OK, TLS_OPENED]);

    let socket = within(1000, wifi.tls_connect(TLS_PEER.parse().unwrap()));

    // The slot is free again, and the settings (also `PF`) are sent again.
    assert!(matches!(socket, Some(Ok(_))));
    let writes = wifi_sent(&wifi);
    assert_eq!(writes.len(), 16);
    assert_eq!(writes[9..11], ["P0=0\x0D\x0A", "PF=0,3\x0D\x0A"]);
    assert!(block_on(wifi.adapter.lock()).socket_pool.is_connected(0));
}

#[test]
fn tls_connect_rejects_bad_addresses_without_sending() {
    // Not joined: when the check is missing, the call waits and the timer wins.
    let wifi = EsWifi::new(Mock::default());

    for remote in ["[::1]:8461", "0.0.0.0:8461", "1.2.3.4:0"] {
        let result = within(300, wifi.tls_connect(remote.parse().unwrap()));
        assert!(
            matches!(result, Some(Err(SocketError::ConnectError))),
            "{remote}"
        );
    }
    assert!(block_on(wifi.adapter.lock()).bus.writes.is_empty());
}

#[test]
fn tls_connect_waits_for_the_join_and_sends_nothing_before() {
    let wifi = EsWifi::new(Mock::default());

    let result = within(300, wifi.tls_connect(TLS_PEER.parse().unwrap()));

    assert!(result.is_none());
    assert!(block_on(wifi.adapter.lock()).bus.writes.is_empty());
}

#[test]
fn tls_socket_writes_like_tcp_and_closes_on_drop() {
    use embedded_io_async::Write as _;
    let wifi = joined_wifi(&[OK, OK, OK, OK, OK, OK, TLS_OPENED]);
    let mut socket = block_on(wifi.tls_connect(TLS_PEER.parse().unwrap())).unwrap();
    feed(&wifi, &[OK, b"\x0D\x0A5\x0D\x0AOK\x0D\x0A> "]);

    assert_eq!(block_on(socket.write(b"hello")).unwrap(), 5);

    drop(socket);
    assert!(matches!(wifi.control.try_receive(), Ok(Control::Sweep)));
    assert_eq!(wifi.close_pending.get(), 1);
}

#[test]
fn set_tls_credentials_waits_for_the_join_and_sends_nothing_before() {
    let wifi = EsWifi::new(Mock::default());

    let result = within(300, wifi.set_tls_credentials(&pem(12), &pem(13), &pem(14)));

    assert!(result.is_none());
    assert!(block_on(wifi.adapter.lock()).bus.writes.is_empty());
}

// Captured from a B-L475E-IOT01A board (firmware C3.5.2.7), joined. The SSIDs and the BSSIDs
// are replaced.
const F0_REPLY: &[u8] = b"\x0D\x0A\
#001,\"net-1\",02:00:00:00:00:01,-65,300.0,Infrastructure,WPA2 AES,2.4GHz,9\x0D\x0A\
#002,\"\",02:00:00:00:00:02,-78,144.4,Infrastructure,Open,2.4GHz,6\x0D\x0A\
#003,\"net 3\",02:00:00:00:00:03,-51,144.4,Infrastructure,WPA2 Mixed,2.4GHz,1\x0D\x0A\
OK\x0D\x0A> ";
const F0_EMPTY: &[u8] = b"\x0D\x0AOK\x0D\x0A> ";
const T0_REPLY: &[u8] = b"\x0D\x0A192.168.100.102,15\x0D\x0AOK\x0D\x0A> ";
const T0_DEAD: &[u8] = b"\x0D\x0A192.168.100.250,Timeout\x0D\x0AOK\x0D\x0A> ";

const PING_HOST: core::net::Ipv4Addr = core::net::Ipv4Addr::new(192, 168, 100, 102);

/// An adapter that is reset but not joined, with the given replies.
fn started_wifi(replies: &[&[u8]]) -> EsWifi<Mock> {
    let wifi = EsWifi::new(Mock::default());
    block_on(wifi.adapter.lock()).started = true;
    feed(&wifi, replies);
    wifi
}

fn ssids(aps: &[AccessPoint]) -> Vec<&str> {
    aps.iter().map(|ap| ap.ssid.as_str()).collect()
}

#[test]
fn scan_sends_f0_and_returns_the_access_points() {
    let mut driver = driver(&[F0_REPLY]);

    let aps = block_on(driver.scan(None)).unwrap();

    assert_eq!(ssids(&aps), ["net-1", "", "net 3"]);
    assert_eq!(aps[0].bssid, [2, 0, 0, 0, 0, 1]);
    assert_eq!(aps[0].rssi, -65);
    assert_eq!(aps[0].channel, 9);
    assert_eq!(aps[0].security, "WPA2 AES");
    assert_eq!(sent(&driver), ["F0\x0D\x0A"]);
}

#[test]
fn scan_returns_an_empty_list_when_there_is_no_access_point() {
    let mut driver = driver(&[F0_EMPTY]);

    assert!(block_on(driver.scan(None)).unwrap().is_empty());
}

#[test]
fn scan_keeps_the_complete_lines_of_a_long_reply() {
    // 40 lines of about 80 bytes do not fit in the buffer. The last line is the strongest.
    let mut reply = b"\x0D\x0A".to_vec();
    for i in 0..40 {
        let rssi = if i == 39 { -30 } else { -90 + i };
        let line = format!(
            "#{i:03},\"net-{i}\",02:00:00:00:00:01,{rssi},300.0,Infrastructure,WPA2 AES,2.4GHz,9\x0D\x0A"
        );
        reply.extend(line.as_bytes());
    }
    reply.extend(b"OK\x0D\x0A> ");
    let mut driver = driver(&[&reply]);

    let aps = block_on(driver.scan(None)).unwrap();

    assert_eq!(aps.len(), 10);
    assert!(!ssids(&aps).contains(&"net-39"));
}

#[test]
fn scan_fails_on_an_error_reply() {
    let mut driver = driver(&[ERROR]);

    assert!(matches!(
        block_on(driver.scan(None)),
        Err(SocketError::ReadError)
    ));
}

#[test]
fn scan_fails_on_a_bus_error() {
    let wifi = started_wifi(&[]);

    assert!(matches!(block_on(wifi.scan()), Err(SocketError::ReadError)));
}

#[test]
fn scan_channel_filters_and_sets_the_filter_back() {
    let wifi = started_wifi(&[OK, F0_REPLY, OK]);

    let aps = block_on(wifi.scan_channel(6)).unwrap();

    // The module also sends the access points of channels 9 and 1: the driver removes them.
    assert_eq!(ssids(&aps), [""]);
    assert_eq!(wifi_sent(&wifi), ["F3=6\x0D\x0A", "F0\x0D\x0A", "F3=0\x0D\x0A"]);
    assert!(!wifi.rejoin_pending.get());
}

#[test]
fn scan_channel_returns_an_empty_list_when_no_line_is_on_the_channel() {
    let wifi = started_wifi(&[OK, F0_REPLY, OK]);

    assert!(block_on(wifi.scan_channel(11)).unwrap().is_empty());
    assert_eq!(wifi_sent(&wifi)[0], "F3=11\x0D");
}

#[test]
fn scan_channel_refuses_a_channel_out_of_range_and_sends_nothing() {
    // Not started: the check comes before the wait for the module.
    let wifi = EsWifi::new(Mock::default());

    for channel in [0, 12, 14] {
        assert!(matches!(
            block_on(wifi.scan_channel(channel)),
            Err(SocketError::ReadError)
        ));
    }
    assert!(wifi_sent(&wifi).is_empty());
}

/// An `F0` reply with one row for each `(channel, id, rssi)`. The BSSID ends with `id`.
fn f0_rows(rows: &[(u8, u8, i16)]) -> Vec<u8> {
    let mut reply = b"\x0D\x0A".to_vec();
    for (i, (ch, id, rssi)) in rows.iter().enumerate() {
        let line = format!(
            "#{i:03},\"net-{id}\",02:00:00:00:00:{id:02x},{rssi},300.0,Infrastructure,WPA2 AES,2.4GHz,{ch}\x0D\x0A"
        );
        reply.extend(line.as_bytes());
    }
    reply.extend(b"OK\x0D\x0A> ");
    reply
}

/// The replies of 11 channel scans: `F3`, `F0`, `F3=0` each. `rows(ch)` gives the rows of `F0`.
fn channel_replies(rows: impl Fn(u8) -> Vec<(u8, u8, i16)>) -> Vec<Vec<u8>> {
    (1..=11)
        .flat_map(|ch| [OK.to_vec(), f0_rows(&rows(ch)), OK.to_vec()])
        .collect()
}

#[test]
fn scan_all_channels_scans_channels_1_to_11_and_merges_the_rows() {
    // Each reply has a row of its channel and a row of the next channel: the driver removes it.
    let replies = channel_replies(|ch| vec![(ch, ch, -60), (ch + 1, 100 + ch, -20)]);
    let wifi = started_wifi(&replies.iter().map(Vec::as_slice).collect::<Vec<_>>());

    let aps = block_on(wifi.scan_all_channels()).unwrap();

    assert_eq!(aps.len(), 10);
    assert!(aps.iter().all(|ap| ap.rssi == -60 && ap.channel <= 11));
    let sent = wifi_sent(&wifi);
    assert_eq!(sent.len(), 33);
    for ch in 1..=11 {
        let i = (ch - 1) * 3;
        // A command of an even length gets no LF from the bus: `F3=10` has none.
        assert!(sent[i].starts_with(&format!("F3={ch}\x0D")));
        assert_eq!(sent[i + 1..i + 3], ["F0\x0D\x0A", "F3=0\x0D\x0A"]);
    }
}

#[test]
fn scan_all_channels_keeps_the_10_strongest_of_all_channels() {
    // 11 access points: the weakest is on channel 4.
    let replies = channel_replies(|ch| vec![(ch, ch, if ch == 4 { -90 } else { -50 - ch as i16 })]);
    let wifi = started_wifi(&replies.iter().map(Vec::as_slice).collect::<Vec<_>>());

    let aps = block_on(wifi.scan_all_channels()).unwrap();

    assert_eq!(aps.len(), 10);
    assert!(!ssids(&aps).contains(&"net-4"));
}

#[test]
fn scan_all_channels_stops_at_the_first_error() {
    // Channel 3: `F0` gets ERROR. The filter is set back, and no channel 4 follows.
    let wifi = started_wifi(&[OK, F0_REPLY, OK, OK, F0_REPLY, OK, OK, ERROR, OK]);

    assert!(matches!(
        block_on(wifi.scan_all_channels()),
        Err(SocketError::ReadError)
    ));
    assert_eq!(wifi_sent(&wifi).len(), 9);
}

#[test]
fn scan_all_channels_fails_when_the_filter_stays() {
    // `F3=0` of channel 1 gets ERROR: the module resets, so the list is not complete.
    let wifi = started_wifi(&[OK, F0_REPLY, ERROR]);

    assert!(matches!(
        block_on(wifi.scan_all_channels()),
        Err(SocketError::ReadError)
    ));
    assert_eq!(wifi_sent(&wifi).len(), 3);
    assert!(wifi.rejoin_pending.get());
}

#[test]
fn merge_access_point_keeps_the_stronger_rssi_of_a_bssid() {
    let ap = |id, rssi| {
        crate::parser::f0_access_points(&f0_rows(&[(1, id, rssi)]), None).unwrap()[0].clone()
    };
    let mut aps = heapless::Vec::new();

    crate::parser::merge_access_point(&mut aps, ap(1, -70));
    crate::parser::merge_access_point(&mut aps, ap(1, -40));
    crate::parser::merge_access_point(&mut aps, ap(1, -80));

    assert_eq!(aps.len(), 1);
    assert_eq!(aps[0].rssi, -40);
}

#[test]
fn scan_channel_sets_the_filter_back_after_an_error_reply() {
    let wifi = started_wifi(&[OK, ERROR, OK]);

    assert!(matches!(
        block_on(wifi.scan_channel(6)),
        Err(SocketError::ReadError)
    ));
    assert_eq!(wifi_sent(&wifi)[2], "F3=0\x0D\x0A");
    assert!(!wifi.rejoin_pending.get());
}

#[test]
fn scan_channel_resets_the_module_when_the_filter_stays() {
    // `F3=0` gets ERROR: only a reset clears the filter.
    let wifi = started_wifi(&[OK, F0_REPLY, ERROR]);

    assert_eq!(block_on(wifi.scan_channel(6)).unwrap().len(), 1);
    assert!(wifi.rejoin_pending.get());
    assert!(!block_on(wifi.adapter.lock()).started);
}

#[test]
fn scan_channel_resets_the_module_when_f3_fails() {
    let wifi = started_wifi(&[ERROR]);

    assert!(matches!(
        block_on(wifi.scan_channel(6)),
        Err(SocketError::ReadError)
    ));
    assert_eq!(wifi_sent(&wifi), ["F3=6\x0D\x0A"]);
    assert!(wifi.rejoin_pending.get());
}

#[test]
fn scan_channel_sends_no_f3_0_after_a_bus_timeout() {
    let wifi = started_wifi(&[OK]);
    block_on(wifi.adapter.lock()).bus.timeout = true;

    assert!(block_on(wifi.scan_channel(6)).is_err());
    assert_eq!(wifi_sent(&wifi), ["F3=6\x0D\x0A", "F0\x0D\x0A"]);
    assert!(wifi.rejoin_pending.get());
}

#[test]
fn scan_channel_sends_no_f3_0_to_a_module_that_does_not_answer() {
    let wifi = started_wifi(&[OK]);
    block_on(wifi.adapter.lock()).bus.hang = true;

    let result = within(1000, wifi.scan_channel(6));

    assert!(matches!(result, Some(Err(SocketError::Timeout))));
    assert_eq!(wifi_sent(&wifi), ["F3=6\x0D\x0A", "F0\x0D\x0A"]);
    assert!(wifi.rejoin_pending.get());
}

#[test]
fn scan_resets_the_module_when_the_module_does_not_answer() {
    let wifi = started_wifi(&[]);
    block_on(wifi.adapter.lock()).bus.hang = true;

    let result = within(1000, wifi.scan());

    assert!(matches!(result, Some(Err(SocketError::Timeout))));
    assert!(wifi.rejoin_pending.get());
    // New calls wait for the reset: no command goes to the module that does not answer.
    assert!(!block_on(wifi.adapter.lock()).started);
}

#[test]
fn scan_waits_for_the_module_start_and_sends_nothing_before() {
    let wifi = EsWifi::new(Mock::default());

    let result = within(300, wifi.scan());

    assert!(result.is_none());
    assert!(block_on(wifi.adapter.lock()).bus.writes.is_empty());
}

#[test]
fn scan_works_before_the_join() {
    let wifi = started_wifi(&[F0_REPLY]);

    let aps = block_on(wifi.scan()).unwrap();

    assert_eq!(aps.len(), 3);
    assert_eq!(wifi_sent(&wifi), ["F0\x0D\x0A"]);
}

#[test]
fn scan_works_after_a_failed_join() {
    let failed = b"\r\n[JOIN   ] Failed\r\nERROR\r\n> ";
    let wifi = EsWifi::new(Mock {
        replies: [OK, OK, OK, OK, OK, OK, failed]
            .iter()
            .map(|reply| reply.to_vec())
            .collect(),
        ..Mock::default()
    });
    assert!(block_on(wifi.reset("mynet", "secret", Security::Wpa2, IpConfig::Dhcp)).is_err());
    feed(&wifi, &[F0_REPLY]);

    let aps = block_on(wifi.scan()).unwrap();

    assert_eq!(aps.len(), 3);
    assert_eq!(wifi_sent(&wifi).last().unwrap(), "F0\x0D\x0A");
}

#[test]
fn scan_runs_between_the_start_and_the_join() {
    let wifi = EsWifi::new(Mock {
        // MT=1 and ZP=4,0, then the scan, then the join commands.
        replies: [OK, OK, F0_REPLY, OK, OK, OK, OK, OK, JOINED]
            .iter()
            .map(|reply| reply.to_vec())
            .collect(),
        yield_in_reset: true,
        ..Mock::default()
    });

    let (reset, scan) = block_on(embassy_futures::join::join(
        wifi.reset("mynet", "secret", Security::Wpa2, IpConfig::Dhcp),
        wifi.scan(),
    ));

    assert!(reset.is_ok());
    assert_eq!(scan.unwrap().len(), 3);
    let sent = wifi_sent(&wifi);
    assert_eq!(sent[..4], ["MT=1\r\n", "ZP=4,0\r\n", "F0\r\n", "CB=2\r\n"]);
}

#[test]
fn ping_sends_the_target_and_returns_the_time() {
    let mut driver = driver(&[OK, OK, OK, T0_REPLY]);

    let time = block_on(driver.ping(PING_HOST)).unwrap();

    assert_eq!(time, Duration::from_millis(15));
    assert_eq!(
        sent(&driver),
        [
            "T1=192.168.100.102\x0D\x0A",
            "T2=0\x0D\x0A",
            "T3=0\x0D\x0A",
            "T0\x0D\x0A"
        ]
    );
}

#[test]
fn ping_returns_timeout_for_a_dead_host() {
    let mut driver = driver(&[OK, OK, OK, T0_DEAD]);

    assert!(matches!(
        block_on(driver.ping(PING_HOST)),
        Err(SocketError::Timeout)
    ));
}

#[test]
fn ping_fails_when_the_module_is_not_connected() {
    let not_connected = b"\r\n192.168.100.102,Not connected\r\nERROR\r\n> ";
    let mut driver = driver(&[OK, OK, OK, not_connected]);

    assert!(matches!(
        block_on(driver.ping(PING_HOST)),
        Err(SocketError::ReadError)
    ));
}

#[test]
fn ping_stops_when_a_setting_fails() {
    for (replies, commands) in [
        (&[ERROR][..], 1),
        (&[OK, ERROR][..], 2),
        (&[OK, OK, ERROR][..], 3),
    ] {
        let mut driver = driver(replies);

        let result = block_on(driver.ping(PING_HOST));

        assert!(matches!(result, Err(SocketError::ReadError)));
        assert_eq!(sent(&driver).len(), commands);
    }
}

#[test]
fn ping_fails_on_a_bus_error() {
    let wifi = joined_wifi(&[OK, OK, OK]);

    assert!(matches!(
        block_on(wifi.ping(PING_HOST)),
        Err(SocketError::ReadError)
    ));
}

#[test]
fn ping_fits_the_longest_address() {
    let wifi = joined_wifi(&[OK, OK, OK, T0_DEAD]);

    let result = block_on(wifi.ping(core::net::Ipv4Addr::new(255, 255, 255, 255)));

    assert!(matches!(result, Err(SocketError::Timeout)));
    assert_eq!(wifi_sent(&wifi)[0], "T1=255.255.255.255\x0D\x0A");
}

#[test]
fn ping_waits_for_the_join_and_sends_nothing_before() {
    // Started, but not joined: a ping would get `Not connected`.
    let wifi = started_wifi(&[]);

    let result = within(300, wifi.ping(PING_HOST));

    assert!(result.is_none());
    assert!(block_on(wifi.adapter.lock()).bus.writes.is_empty());
}

// Captured from a B-L475E-IOT01A board (firmware C3.5.2.7): `S3` to a peer that takes no data.
// The bytes are the same as `ERROR`.
const S3_TIMEOUT: &[u8] = b"\x0D\x0A-1\x0D\x0AERROR\x0D\x0A> ";
const TCP_CONNECTED: &[u8] =
    b"\x0D\x0A[TCP  RC] Connecting to 192.168.100.102:8088\x0D\x0AOK\x0D\x0A> ";

/// The reply of an `S3` that took `n` bytes.
fn s3_reply(n: usize) -> Vec<u8> {
    format!("\r\n{n}\r\nOK\r\n> ").into_bytes()
}

#[test]
fn write_of_an_empty_buffer_sends_nothing() {
    let mut driver = driver(&[]);

    assert_eq!(block_on(driver.write(0, b"", PY_DEFAULT_MS)).unwrap(), 0);

    assert!(driver.bus.writes.is_empty());
}

#[test]
fn write_returns_the_count_that_the_module_sent() {
    let mut driver = driver(&[OK, &s3_reply(3)]);

    assert_eq!(
        block_on(driver.write(0, b"hello", PY_DEFAULT_MS)).unwrap(),
        3
    );
}

#[test]
fn write_stops_after_a_short_count() {
    let buf = [7u8; 2401];
    let mut driver = driver(&[OK, &s3_reply(1000)]);

    assert_eq!(
        block_on(driver.write(0, &buf, PY_DEFAULT_MS)).unwrap(),
        1000
    );

    // P0 and one S3: no second S3.
    assert_eq!(driver.bus.writes.len(), 2);
}

#[test]
fn write_caps_a_count_above_the_chunk() {
    let mut driver = driver(&[OK, &s3_reply(9)]);

    assert_eq!(
        block_on(driver.write(0, b"hello", PY_DEFAULT_MS)).unwrap(),
        5
    );
}

#[test]
fn write_returns_timeout_when_the_peer_takes_nothing() {
    let mut driver = driver(&[OK, S3_TIMEOUT]);
    driver.bus.delay = SLOW;

    let result = block_on(driver.write(0, b"hello", PY_DEFAULT_MS));

    assert!(matches!(result, Err(SocketError::Timeout)));
    assert_eq!(driver.peer_closed, 0);
}

/// A `-1` slower than this is a stall. A dead peer answers at once (the limit is 100 ms).
const SLOW: std::time::Duration = std::time::Duration::from_millis(150);

#[test]
fn write_returns_socket_closed_for_a_fast_minus_one() {
    let mut driver = driver(&[OK, S3_TIMEOUT]);

    let result = block_on(driver.write(0, b"hello", PY_DEFAULT_MS));

    assert!(matches!(result, Err(SocketError::SocketClosed)));
    assert_eq!(driver.peer_closed, 0b1);
}

#[test]
fn write_keeps_timeout_below_a_short_py() {
    // PY 5 ms: the limit is 5 ms, not 100 ms.
    let mut driver = driver(&[OK, OK, S3_TIMEOUT]);
    driver.bus.delay = std::time::Duration::from_millis(50);

    let result = block_on(driver.write(0, b"hello", 5));

    assert!(matches!(result, Err(SocketError::Timeout)));
    assert_eq!(driver.peer_closed, 0);
}

#[test]
fn write_returns_the_chunks_before_a_peer_close() {
    let buf = [7u8; 1201];
    let mut driver = driver(&[OK, &s3_reply(1200), S3_TIMEOUT]);

    assert_eq!(
        block_on(driver.write(0, &buf, PY_DEFAULT_MS)).unwrap(),
        1200
    );
    assert_eq!(driver.peer_closed, 0b1);
}

#[test]
fn a_write_after_a_stall_keeps_timeout() {
    let buf = [7u8; 1201];
    let mut driver = driver(&[OK, &s3_reply(1200), S3_TIMEOUT]);
    driver.bus.delay = SLOW;

    // A stall after a chunk: `Ok(1200)`, and no peer close mark.
    assert_eq!(
        block_on(driver.write(0, &buf, PY_DEFAULT_MS)).unwrap(),
        1200
    );
    assert_eq!(driver.peer_closed, 0);

    // Every later `S3` answers `-1` in about 230 ms (board), slower than a dead peer.
    driver.bus.replies.extend([OK.to_vec(), S3_TIMEOUT.to_vec()]);
    let result = block_on(driver.write(0, b"hello", PY_DEFAULT_MS));

    assert!(matches!(result, Err(SocketError::Timeout)));
    assert_eq!(driver.peer_closed, 0);
}

#[test]
fn read_ends_after_a_write_saw_the_peer_close() {
    let mut driver = driver(&[]);
    let read = |driver: &mut DriverState<Mock>, reply: &[u8]| {
        driver.bus.replies.extend([OK, OK, OK, reply].map(<[u8]>::to_vec));
        block_on(driver.read(0, &mut [0u8; 16]))
    };

    // No mark: an empty reply is "no data yet".
    assert_eq!(read(&mut driver, PLAIN_OK).unwrap(), 0);
    driver.bus.replies.extend([OK.to_vec(), S3_TIMEOUT.to_vec()]);
    assert!(block_on(driver.write(0, b"hello", PY_DEFAULT_MS)).is_err());
    // Data first, then the end.
    assert_eq!(read(&mut driver, b"\r\nhello\r\nOK\r\n> ").unwrap(), 5);
    let result = read(&mut driver, PLAIN_OK);
    assert!(matches!(result, Err(SocketError::SocketClosed)));

    // `rearm` and `socket` clear the mark.
    driver.bus.replies.extend([OK.to_vec(), OK.to_vec()]);
    block_on(driver.rearm(0)).unwrap();
    assert_eq!(driver.peer_closed, 0);
    driver.peer_closed = 0b1;
    driver.socket().unwrap();
    assert_eq!(driver.peer_closed, 0);
}

#[test]
fn write_fails_when_a_later_chunk_gets_minus_one() {
    let buf = [7u8; 1201];
    let mut driver = driver(&[OK, &s3_reply(1200), b"\r\n-1\r\nOK\r\n> "]);

    let result = block_on(driver.write(0, &buf, PY_DEFAULT_MS));

    assert!(matches!(result, Err(SocketError::WriteError)));
}

#[test]
fn write_sends_no_py_for_the_default() {
    let mut driver = driver(&[OK, SENT_5]);

    block_on(driver.write(0, b"hello", PY_DEFAULT_MS)).unwrap();

    assert_eq!(sent(&driver).len(), 2);
    assert_eq!(sent(&driver)[0], "P0=0\r\n");
    assert!(sent(&driver)[1].starts_with("S3=5"));
}

#[test]
fn write_sends_py_once_for_a_new_value() {
    let mut driver = driver(&[OK, OK, SENT_5, OK, SENT_5]);

    block_on(driver.write(0, b"hello", 250)).unwrap();
    block_on(driver.write(0, b"hello", 250)).unwrap();

    let sent = sent(&driver);
    assert_eq!(sent[1], "PY=250\x0D\x0A");
    // The second write sends P0 and S3 only.
    assert_eq!(sent.len(), 5);
    assert_eq!(driver.py, 250);
}

#[test]
fn write_stops_when_the_module_rejects_py() {
    let mut driver = driver(&[OK, ERROR]);

    let result = block_on(driver.write(0, b"hello", 250));

    assert!(matches!(result, Err(SocketError::WriteError)));
    assert_eq!(sent(&driver).len(), 2);
    assert_eq!(driver.py, 0);
}

#[test]
fn connect_sets_the_default_py_before_p6() {
    let mut driver = driver(&[OK, OK, OK, OK, OK, TCP_CONNECTED]);
    driver.py = 250;
    let handle = driver.socket().unwrap();

    block_on(driver.connect(handle, "192.168.100.102:8088".parse().unwrap())).unwrap();

    let sent = sent(&driver);
    assert_eq!(sent[4], "PY=10000\x0D\x0A");
    assert_eq!(sent[5], "P6=1\x0D\x0A");
    assert_eq!(driver.py, PY_DEFAULT_MS);
}

#[test]
fn connect_fails_when_the_module_rejects_py() {
    let mut driver = driver(&[OK, OK, OK, OK, ERROR]);
    driver.py = 250;
    let handle = driver.socket().unwrap();

    let result = block_on(driver.connect(handle, "192.168.100.102:8088".parse().unwrap()));

    assert!(matches!(result, Err(SocketError::ConnectError)));
    assert_eq!(sent(&driver).len(), 5);
}

#[test]
fn tls_connect_sets_the_default_py_before_p6() {
    let wifi = joined_wifi(&[OK, OK, OK, OK, OK, OK, OK, TLS_OPENED]);
    block_on(wifi.adapter.lock()).py = 250;

    block_on(wifi.tls_connect(TLS_PEER.parse().unwrap())).unwrap();

    let sent = wifi_sent(&wifi);
    assert_eq!(sent[6], "PY=10000\x0D\x0A");
    assert_eq!(sent[7], "P6=1\x0D\x0A");
}

#[test]
fn start_restores_the_py_cache() {
    let mut driver = driver(&[OK, OK]);
    driver.py = 250;

    block_on(driver.start()).unwrap();

    assert_eq!(driver.py, PY_DEFAULT_MS);
}

#[test]
fn udp_send_keeps_minus_one_error_as_write_error() {
    let wifi = joined_wifi(&[]);
    let mut socket = udp_client(&wifi);
    feed(&wifi, &[OK, OK, OK, S3_TIMEOUT]);

    let result = block_on(ConnectedUdp::send(&mut socket, b"hello"));

    assert!(matches!(result, Err(SocketError::WriteError)));
}

#[test]
fn socket_takes_the_global_default_and_its_own_value() {
    use embedded_io_async::Write as _;
    let wifi = joined_wifi(&[OK, OK, OK, OK, TCP_CONNECTED]);
    wifi.set_write_timeout(Duration::from_secs(2));
    let mut socket = block_on(wifi.connect("192.168.100.102:8088".parse().unwrap())).unwrap();
    let py = |wifi: &EsWifi<Mock>| {
        wifi_sent(wifi)
            .into_iter()
            .filter(|command| command.starts_with("PY="))
            .collect::<Vec<_>>()
    };

    feed(&wifi, &[OK, OK, SENT_5]);
    block_on(socket.write(b"hello")).unwrap();
    assert_eq!(py(&wifi), ["PY=2000\x0D"]);

    // A long value is cut to 30 s, a short one to 1 ms.
    feed(&wifi, &[OK, OK, SENT_5]);
    socket.set_write_timeout(Duration::MAX);
    block_on(socket.write(b"hello")).unwrap();
    feed(&wifi, &[OK, OK, SENT_5]);
    socket.set_write_timeout(Duration::from_micros(500));
    block_on(socket.write(b"hello")).unwrap();
    assert_eq!(
        py(&wifi),
        ["PY=2000\x0D", "PY=30000\x0D\x0A", "PY=1\x0D\x0A"]
    );
}

#[test]
fn socket_write_all_ends_with_timeout() {
    use embedded_io_async::Write as _;
    let wifi = joined_wifi(&[OK, OK, OK, OK, TCP_CONNECTED]);
    let mut socket = block_on(wifi.connect("192.168.100.102:8088".parse().unwrap())).unwrap();
    feed(&wifi, &[OK, S3_TIMEOUT]);
    block_on(wifi.adapter.lock()).bus.delay = SLOW;

    let result = block_on(socket.write_all(b"hello"));

    assert!(matches!(result, Err(SocketError::Timeout)));
}

#[test]
fn timeout_has_the_timed_out_kind() {
    use embedded_io::{Error as _, ErrorKind};

    assert_eq!(SocketError::Timeout.kind(), ErrorKind::TimedOut);
    assert_eq!(SocketError::WriteError.kind(), ErrorKind::Other);
    assert_eq!(SocketError::SocketClosed.kind(), ErrorKind::ConnectionReset);
}

// Captured from a B-L475E-IOT01A board (firmware C3.5.2.7): the time after the join, and the
// uptime before.
const GT_SYNCED: &[u8] = b"\x0D\x0A1796565838\x0D\x0AOK\x0D\x0A> ";
const GT_UPTIME: &[u8] = b"\x0D\x0A1\x0D\x0AOK\x0D\x0A> ";

#[test]
fn utc_time_returns_the_time_when_synced() {
    let mut driver = driver(&[GT_SYNCED]);

    assert_eq!(block_on(driver.utc_time()).unwrap(), Some(1796565838));
    assert_eq!(sent(&driver), ["GT\x0D\x0A"]);
}

#[test]
fn utc_time_returns_none_for_the_uptime() {
    let mut driver = driver(&[GT_UPTIME, b"\x0D\x0A1699999999\x0D\x0AOK\x0D\x0A> "]);

    assert_eq!(block_on(driver.utc_time()).unwrap(), None);
    assert_eq!(block_on(driver.utc_time()).unwrap(), None);
}

#[test]
fn utc_time_fails_on_an_error_reply() {
    let mut driver = driver(&[ERROR]);

    assert!(matches!(
        block_on(driver.utc_time()),
        Err(SocketError::ReadError)
    ));
}

#[test]
fn utc_time_fails_on_a_bus_error() {
    let wifi = joined_wifi(&[]);

    assert!(matches!(
        block_on(wifi.utc_time()),
        Err(SocketError::ReadError)
    ));
}

#[test]
fn utc_time_waits_for_the_join_and_sends_nothing_before() {
    let wifi = EsWifi::new(Mock::default());

    let result = within(300, wifi.utc_time());

    assert!(result.is_none());
    assert!(block_on(wifi.adapter.lock()).bus.writes.is_empty());
}

#[test]
fn write_timeout_is_cut_to_the_range() {
    use crate::transport::write_timeout_ms;

    assert_eq!(write_timeout_ms(Duration::MAX), 30_000);
    assert_eq!(write_timeout_ms(Duration::from_secs(30)), 30_000);
    assert_eq!(write_timeout_ms(Duration::from_secs(0)), 1);
    assert_eq!(write_timeout_ms(Duration::from_micros(500)), 1);
    assert_eq!(write_timeout_ms(Duration::from_millis(250)), 250);
}

#[test]
fn utc_time_accepts_the_smallest_time() {
    let mut driver = driver(&[b"\x0D\x0A1700000000\x0D\x0AOK\x0D\x0A> "]);

    assert_eq!(block_on(driver.utc_time()).unwrap(), Some(1_700_000_000));
}

#[test]
fn write_all_with_a_short_count_then_socket_closed() {
    use embedded_io_async::Write as _;
    let wifi = joined_wifi(&[OK, OK, OK, OK, TCP_CONNECTED]);
    let mut socket = block_on(wifi.connect("192.168.100.102:8088".parse().unwrap())).unwrap();
    feed(&wifi, &[OK, &s3_reply(3), OK, S3_TIMEOUT]);

    let result = block_on(socket.write_all(b"hello"));

    assert!(matches!(result, Err(SocketError::SocketClosed)));
}

#[test]
fn write_py_survives_a_connect_of_another_socket() {
    use embedded_io_async::Write as _;
    let wifi = joined_wifi(&[OK, OK, OK, OK, TCP_CONNECTED]);
    let peer = "192.168.100.102:8088".parse().unwrap();
    let mut a = block_on(wifi.connect(peer)).unwrap();
    a.set_write_timeout(Duration::from_millis(250));
    feed(&wifi, &[OK, OK, SENT_5]);
    block_on(a.write(b"hello")).unwrap();
    // The connect sets 10 s again, so the next write of `a` sends 250 again.
    feed(&wifi, &[OK, OK, OK, OK, OK, TCP_CONNECTED]);
    let _b = block_on(wifi.connect(peer)).unwrap();
    feed(&wifi, &[OK, OK, SENT_5]);
    block_on(a.write(b"hello")).unwrap();

    let py: Vec<String> = wifi_sent(&wifi)
        .into_iter()
        .filter(|command| command.starts_with("PY="))
        .collect();
    assert_eq!(py, ["PY=250\r\n", "PY=10000\r\n", "PY=250\r\n"]);
}

#[test]
fn accepted_socket_takes_the_global_default() {
    use embedded_io_async::Write as _;
    let busy = b"\r\n0,192.168.100.101,8080,0.0.0.0,54885,1,0,1,1,0,1,3000\r\nOK\r\n> ";
    let wifi = joined_wifi(&[OK, OK, OK, OK, OK, OK, OK, OK, busy]);
    wifi.set_write_timeout(Duration::from_secs(2));
    let mut listener = block_on(wifi.listen(8080)).unwrap();
    let (mut socket, _peer) = block_on(listener.accept(Duration::from_secs(1))).unwrap();
    feed(&wifi, &[OK, OK, SENT_5]);

    block_on(socket.write(b"hello")).unwrap();

    assert!(wifi_sent(&wifi).contains(&"PY=2000\x0D".to_string()));
}

fn static_ip() -> StaticIp {
    StaticIp {
        ip: "192.168.100.250".parse().unwrap(),
        netmask: "255.255.255.0".parse().unwrap(),
        gateway: "192.168.100.1".parse().unwrap(),
        dns1: "192.168.100.1".parse().unwrap(),
        dns2: None,
    }
}

#[test]
fn join_sends_the_static_ip() {
    let joined = b"\x0D\x0A[JOIN   ] mynet,192.168.100.250,0,0\x0D\x0AOK\x0D\x0A> ";
    let mut driver = driver(&[OK, OK, OK, OK, OK, OK, OK, OK, OK, OK, joined]);

    let ip = block_on(driver.join(
        "mynet",
        "secret",
        Security::WpaWpa2,
        IpConfig::Static(static_ip()),
    ))
    .unwrap();

    assert_eq!(ip.to_string(), "192.168.100.250");
    assert_eq!(
        sent(&driver),
        [
            "CB=2\x0D\x0A",
            "C1=mynet\x0D\x0A",
            "C2=secret\x0D",
            "C3=4\x0D\x0A",
            "C4=0\x0D\x0A",
            "C6=192.168.100.250\x0D\x0A",
            "C7=255.255.255.0\x0D\x0A",
            "C8=192.168.100.1\x0D\x0A",
            "C9=192.168.100.1\x0D\x0A",
            "CA=0.0.0.0\x0D\x0A",
            "C0\x0D\x0A"
        ]
    );
}

#[test]
fn join_sends_the_second_dns() {
    let mut driver = driver(&[OK, OK, OK, OK, OK, OK, OK, OK, OK, OK, JOINED]);
    let config = StaticIp {
        dns2: Some("8.8.8.8".parse().unwrap()),
        ..static_ip()
    };

    block_on(driver.join("mynet", "secret", Security::Wpa2, IpConfig::Static(config))).unwrap();

    assert_eq!(sent(&driver)[9], "CA=8.8.8.8\x0D\x0A");
}

#[test]
fn join_fails_when_the_module_rejects_the_static_ip() {
    let mut driver = driver(&[OK, OK, OK, OK, OK, ERROR]);

    let result = block_on(driver.join(
        "mynet",
        "secret",
        Security::Wpa2,
        IpConfig::Static(static_ip()),
    ));

    assert!(matches!(result, Err(JoinError::InvalidIpConfig)));
    // The join command is not sent: the module would join with a wrong address.
    assert_eq!(sent(&driver).last().unwrap(), "C6=192.168.100.250\x0D\x0A");
}

#[test]
fn join_fails_when_the_module_rejects_dhcp() {
    let mut driver = driver(&[OK, OK, OK, OK, ERROR]);

    let result = block_on(driver.join("mynet", "secret", Security::Wpa2, IpConfig::Dhcp));

    assert!(matches!(result, Err(JoinError::InvalidIpConfig)));
    assert_eq!(sent(&driver).len(), 5);
}

#[test]
fn run_rejects_an_invalid_static_ip_without_sending() {
    let bad = [
        StaticIp { ip: "0.0.0.0".parse().unwrap(), ..static_ip() },
        StaticIp { netmask: "255.255.255.255".parse().unwrap(), ..static_ip() },
        StaticIp { gateway: "0.0.0.0".parse().unwrap(), ..static_ip() },
        StaticIp { dns1: "255.255.255.255".parse().unwrap(), ..static_ip() },
        StaticIp { dns2: Some("255.255.255.255".parse().unwrap()), ..static_ip() },
        StaticIp { ip: "255.255.255.255".parse().unwrap(), ..static_ip() },
    ];
    for config in bad {
        let wifi = EsWifi::new(Mock::default());

        let result = block_on(wifi.run("mynet", "secret", Security::Wpa2, IpConfig::Static(config)));

        assert!(matches!(result, Err(crate::Error::Join(JoinError::InvalidIpConfig))));
        let adapter = block_on(wifi.adapter.lock());
        assert_eq!(adapter.bus.resets, 0);
        assert!(adapter.bus.writes.is_empty());
    }
}

#[test]
fn run_rejects_bad_ssid_and_password_with_no_reset() {
    let long_ssid = "a".repeat(33);
    let long_psk = "p".repeat(65);
    let bad = [
        ("", "secret", JoinError::InvalidSsid),
        (long_ssid.as_str(), "secret", JoinError::InvalidSsid),
        ("a\rb", "secret", JoinError::InvalidSsid),
        ("a\nAT", "secret", JoinError::InvalidSsid),
        ("mynet", long_psk.as_str(), JoinError::InvalidPassword),
        ("mynet", "pass\r\nword", JoinError::InvalidPassword),
    ];
    for (ssid, psk, error) in bad {
        let wifi = EsWifi::new(Mock::default());

        let result = block_on(wifi.run(ssid, psk, Security::Wpa2, IpConfig::Dhcp));

        assert!(matches!(result, Err(crate::Error::Join(e)) if e as u8 == error as u8));
        let adapter = block_on(wifi.adapter.lock());
        assert_eq!(adapter.bus.resets, 0);
        assert!(adapter.bus.writes.is_empty());
    }
}

#[test]
fn run_does_not_check_the_password_of_an_open_network() {
    // The password is not sent for `Open`: a reset follows and the mock has no reply for it.
    let wifi = EsWifi::new(Mock::default());

    let run = wifi.run("mynet", "a\r", Security::Open, IpConfig::Dhcp);

    assert!(!matches!(
        within(300, run),
        Some(Err(crate::Error::Join(JoinError::InvalidPassword)))
    ));
    assert_eq!(block_on(wifi.adapter.lock()).bus.resets, 1);
}

#[test]
fn run_sends_the_static_ip_on_every_join() {
    // Each start sends MT=1 and ZP=4,0; each join sends 4 credential commands and 6 IP commands, then C0.
    let mut replies = vec![OK, OK];
    replies.extend([OK; 10]);
    replies.push(JOINED);
    replies.extend([OK; 2]);
    replies.extend([OK; 10]);
    replies.push(JOINED);
    let wifi = EsWifi::new(Mock::default());
    feed(&wifi, &replies);
    // Two calls give one reset: a third reset has no reply in the mock.
    block_on(wifi.rejoin());
    block_on(wifi.rejoin());

    let run = wifi.run("mynet", "secret", Security::Wpa2, IpConfig::Static(static_ip()));
    assert!(within(300, run).is_none());
    let sent = wifi_sent(&wifi);
    assert_eq!(sent.iter().filter(|c| c.starts_with("C6=192.168.100.250")).count(), 2);
    assert_eq!(sent.iter().filter(|c| c.starts_with("C0")).count(), 2);
}

// Captured from a board (firmware C3.5.2.7). The password is the fake `secret`.
const C_DHCP: &[u8] = b"\x0D\x0Amynet,secret,4,1,0,192.168.100.27,255.255.255.0,192.168.100.1,192.168.100.1,8.8.8.8,2,0,0,US,1\x0D\x0AOK\x0D\x0A> ";
const C_STATIC: &[u8] = b"\x0D\x0Amynet,secret,4,0,0,192.168.100.250,255.255.255.0,192.168.100.1,192.168.100.1,0.0.0.0,2,0,0,US,1\x0D\x0AOK\x0D\x0A> ";
const C_RESET: &[u8] = b"\x0D\x0Assid,password,0,1,0,255.255.255.255,255.255.255.255,255.255.255.255,255.255.255.255,255.255.255.255,3,0,0,US,0\x0D\x0AOK\x0D\x0A> ";
const Z5_REPLY: &[u8] = b"\x0D\x0AC4:7F:51:8D:17:83\x0D\x0AOK\x0D\x0A> ";

#[test]
fn mac_reads_the_address() {
    let mut driver = driver(&[Z5_REPLY]);

    let mac = block_on(driver.mac()).unwrap();

    assert_eq!(mac, [0xC4, 0x7F, 0x51, 0x8D, 0x17, 0x83]);
    assert_eq!(sent(&driver), ["Z5\x0D\x0A"]);
}

#[test]
fn mac_fails_on_bad_replies() {
    let bad: [&[u8]; 3] = [
        ERROR,
        b"\x0D\x0AC4:7F:51:8D:17\x0D\x0AOK\x0D\x0A> ",
        b"\x0D\x0AC4:7F:51:8D:17:83:00\x0D\x0AOK\x0D\x0A> ",
    ];
    for reply in bad {
        let mut driver = driver(&[reply]);

        assert!(matches!(block_on(driver.mac()), Err(SocketError::ReadError)));
    }
}

#[test]
fn mac_works_before_the_join() {
    let wifi = started_wifi(&[Z5_REPLY]);

    assert_eq!(block_on(wifi.mac()).unwrap()[0], 0xC4);
    assert_eq!(wifi_sent(&wifi), ["Z5\x0D\x0A"]);
}

#[test]
fn mac_waits_for_the_module_start_and_sends_nothing_before() {
    let wifi = EsWifi::new(Mock::default());
    feed(&wifi, &[Z5_REPLY]);

    assert!(within(300, wifi.mac()).is_none());
    assert!(wifi_sent(&wifi).is_empty());
}

#[test]
fn network_info_reads_the_dhcp_settings() {
    let mut driver = driver(&[C_DHCP]);

    let info = block_on(driver.network_info()).unwrap();

    assert!(info.dhcp);
    assert_eq!(info.ip.to_string(), "192.168.100.27");
    assert_eq!(info.netmask.to_string(), "255.255.255.0");
    assert_eq!(info.gateway.to_string(), "192.168.100.1");
    assert_eq!(info.dns1.to_string(), "192.168.100.1");
    assert_eq!(info.dns2.to_string(), "8.8.8.8");
    assert!(info.joined);
    assert_eq!(sent(&driver), ["C?\x0D\x0A"]);
}

#[test]
fn network_info_reads_the_static_settings() {
    let mut driver = driver(&[C_STATIC]);

    let info = block_on(driver.network_info()).unwrap();

    assert!(!info.dhcp);
    assert_eq!(info.ip.to_string(), "192.168.100.250");
    assert_eq!(info.dns2.to_string(), "0.0.0.0");
    assert!(info.joined);
}

#[test]
fn network_info_before_the_join() {
    let wifi = started_wifi(&[C_RESET]);

    let info = block_on(wifi.network_info()).unwrap();

    assert!(info.dhcp);
    assert!(info.ip.is_broadcast());
    assert!(info.dns2.is_broadcast());
    assert!(!info.joined);
}

#[test]
fn network_info_counts_the_fields_from_the_end() {
    let replies: [&[u8]; 3] = [
        b"\x0D\x0Amynet,se,cr,et,4,1,0,10.0.0.2,255.0.0.0,10.0.0.1,10.0.0.1,0.0.0.0,2,0,0,US,1\x0D\x0AOK\x0D\x0A> ",
        b"\x0D\x0Amy,net,secret,4,1,0,10.0.0.2,255.0.0.0,10.0.0.1,10.0.0.1,0.0.0.0,2,0,0,US,1\x0D\x0AOK\x0D\x0A> ",
        b"\x0D\x0Amynet,xERRORx,4,1,0,10.0.0.2,255.0.0.0,10.0.0.1,10.0.0.1,0.0.0.0,2,0,0,US,1\x0D\x0AOK\x0D\x0A> ",
    ];
    for reply in replies {
        let mut driver = driver(&[reply]);

        let info = block_on(driver.network_info()).unwrap();

        assert_eq!(info.ip.to_string(), "10.0.0.2");
        assert!(info.joined);
    }
}

#[test]
fn network_info_fails_on_bad_replies() {
    let bad: [&[u8]; 6] = [
        ERROR,
        // 14 fields.
        b"\x0D\x0Asecret,4,1,0,192.168.100.27,255.255.255.0,192.168.100.1,192.168.100.1,8.8.8.8,2,0,0,US,1\x0D\x0AOK\x0D\x0A> ",
        // dhcp is 2.
        b"\x0D\x0Amynet,secret,4,2,0,192.168.100.27,255.255.255.0,192.168.100.1,192.168.100.1,8.8.8.8,2,0,0,US,1\x0D\x0AOK\x0D\x0A> ",
        // status is x.
        b"\x0D\x0Amynet,secret,4,1,0,192.168.100.27,255.255.255.0,192.168.100.1,192.168.100.1,8.8.8.8,2,0,0,US,x\x0D\x0AOK\x0D\x0A> ",
        // ip is 300.1.1.1.
        b"\x0D\x0Amynet,secret,4,1,0,300.1.1.1,255.255.255.0,192.168.100.1,192.168.100.1,8.8.8.8,2,0,0,US,1\x0D\x0AOK\x0D\x0A> ",
        // The reply is cut.
        b"\x0D\x0Amynet,secret,4,1,0,192.168.100.27,255.255.255.0,192.168.100.1,192.168.100.1,8.8.8.8,2,0,0,U",
    ];
    for reply in bad {
        let mut driver = driver(&[reply]);

        assert!(matches!(block_on(driver.network_info()), Err(SocketError::ReadError)));
    }
}

#[test]
fn network_info_maps_a_bus_error() {
    let mut driver = driver(&[]);

    assert!(matches!(block_on(driver.network_info()), Err(SocketError::ReadError)));
}

#[test]
fn network_info_waits_for_the_module_start_and_sends_nothing_before() {
    let wifi = EsWifi::new(Mock::default());
    feed(&wifi, &[C_DHCP]);

    assert!(within(300, wifi.network_info()).is_none());
    assert!(wifi_sent(&wifi).is_empty());
}

// The MQTT replies were captured from a B-L475E-IOT01A board (firmware C3.5.2.7), joined.
const MQTT_OPENED: &[u8] = b"\x0D\x0A[MQTT   ] Connecting to 192.168.100.102\x0D\x0AOK\x0D\x0A> ";
const R0_WORLD: &[u8] = b"\x0D\x0Aworld\x0D\x0AOK\x0D\x0A> ";
const BROKER: &str = "192.168.100.102:1883";

fn broker() -> SocketAddrV4 {
    BROKER.parse().unwrap()
}

/// A config without a login, with one topic.
fn mqtt_config() -> MqttConfig<'static> {
    MqttConfig {
        client_id: "eswifi01",
        keep_alive_secs: 60,
        subscribe: &["es/in"],
        user: None,
        password: None,
    }
}

/// The replies of a connect: 13 settings, `P6=1` and `R2`.
fn mqtt_replies() -> [&'static [u8]; 15] {
    let mut replies = [OK; 15];
    replies[13] = MQTT_OPENED;
    replies
}

/// An MQTT session on slot 0. It has sent 15 commands.
fn mqtt_session(wifi: &EsWifi<Mock>) -> EsWifiMqtt<'_, Mock> {
    feed(wifi, &mqtt_replies());
    match within(1000, wifi.mqtt_connect(broker(), &mqtt_config())) {
        Some(Ok(session)) => session,
        _ => panic!("no session"),
    }
}

/// A command that is only `PM` shows the settings, with the password.
fn bare_pm(sent: &[String]) -> bool {
    sent.iter().any(|w| w.starts_with("PM\x0D"))
}

#[test]
fn mqtt_connect_sends_the_settings() {
    let wifi = joined_wifi(&[]);

    let session = mqtt_session(&wifi);

    let writes = wifi_sent(&wifi);
    assert_eq!(
        writes,
        [
            "P0=0\x0D\x0A",
            "P1=4\x0D\x0A",
            "P3=192.168.100.102\x0D\x0A",
            "P4=1883\x0D",
            "PM=0,es-wifi\x0D\x0A",
            "PM=1,0,es/in\x0D\x0A",
            "PM=1,1,es/in\x0D\x0A",
            "PM=1,2,es/in\x0D\x0A",
            "PM=2,0\x0D\x0A",
            "PM=3,\x0D",
            "PM=4,\x0D",
            "PM=5,eswifi01\x0D",
            "PM=6,60\x0D",
            "P6=1\x0D\x0A",
            "R2=100\x0D\x0A"
        ]
    );
    assert!(!bare_pm(&writes));
    let adapter = block_on(wifi.adapter.lock());
    assert!(adapter.socket_pool.is_connected(0));
    assert_eq!(adapter.mqtt, Some((0, 0)));
    assert_eq!(adapter.short_r2, 1);
    assert!(wifi.mqtt_owned.get());
    drop(adapter);
    drop(session);
}

#[test]
fn mqtt_connect_sends_the_login() {
    let wifi = joined_wifi(&mqtt_replies());
    let config = MqttConfig {
        user: Some("esuser"),
        password: Some("secret"),
        ..mqtt_config()
    };

    let result = within(1000, wifi.mqtt_connect(broker(), &config));

    assert!(matches!(result, Some(Ok(_))));
    let writes = wifi_sent(&wifi);
    assert_eq!(
        writes[8..11],
        ["PM=2,1\x0D\x0A", "PM=3,esuser\x0D", "PM=4,secret\x0D"]
    );
    assert!(!bare_pm(&writes));
}

#[test]
fn mqtt_connect_copies_topic_0_to_unused_indexes_and_clears_login() {
    let wifi = joined_wifi(&mqtt_replies());
    let config = MqttConfig {
        subscribe: &["a/1", "b/2"],
        ..mqtt_config()
    };

    let result = within(1000, wifi.mqtt_connect(broker(), &config));

    assert!(matches!(result, Some(Ok(_))));
    assert_eq!(
        wifi_sent(&wifi)[5..11],
        [
            "PM=1,0,a/1\x0D\x0A",
            "PM=1,1,b/2\x0D\x0A",
            "PM=1,2,a/1\x0D\x0A",
            "PM=2,0\x0D\x0A",
            "PM=3,\x0D",
            "PM=4,\x0D"
        ]
    );
}

#[test]
fn mqtt_connect_without_topics_sets_the_quote_topic_for_all_indexes() {
    let wifi = joined_wifi(&mqtt_replies());
    let config = MqttConfig {
        subscribe: &[],
        ..mqtt_config()
    };

    let result = within(1000, wifi.mqtt_connect(broker(), &config));

    assert!(matches!(result, Some(Ok(_))));
    assert_eq!(
        wifi_sent(&wifi)[5..8],
        ["PM=1,0,\"\x0D\x0A", "PM=1,1,\"\x0D\x0A", "PM=1,2,\"\x0D\x0A"]
    );
}

#[test]
fn mqtt_connect_rejects_bad_settings_without_sending() {
    // Not joined: when a check is missing, the call waits and the timer wins.
    let wifi = EsWifi::new(Mock::default());
    let id25 = "a".repeat(25);
    let topic65 = "t".repeat(65);
    let user33 = "u".repeat(33);
    let password33 = "p".repeat(33);
    let configs = [
        MqttConfig {
            client_id: "",
            ..mqtt_config()
        },
        MqttConfig {
            client_id: &id25,
            ..mqtt_config()
        },
        MqttConfig {
            client_id: "a,b",
            ..mqtt_config()
        },
        MqttConfig {
            client_id: "a\x0D",
            ..mqtt_config()
        },
        MqttConfig {
            client_id: "\u{e9}",
            ..mqtt_config()
        },
        MqttConfig {
            subscribe: &[""],
            ..mqtt_config()
        },
        MqttConfig {
            subscribe: &[&topic65],
            ..mqtt_config()
        },
        MqttConfig {
            subscribe: &["a", "b", "c", "d"],
            ..mqtt_config()
        },
        MqttConfig {
            user: Some(""),
            ..mqtt_config()
        },
        MqttConfig {
            user: Some(&user33),
            ..mqtt_config()
        },
        MqttConfig {
            password: Some("secret"),
            ..mqtt_config()
        },
        MqttConfig {
            user: Some("u"),
            password: Some(""),
            ..mqtt_config()
        },
        MqttConfig {
            user: Some("u"),
            password: Some(&password33),
            ..mqtt_config()
        },
    ];
    for (i, config) in configs.iter().enumerate() {
        let result = within(300, wifi.mqtt_connect(broker(), config));
        assert!(
            matches!(result, Some(Err(SocketError::ConnectError))),
            "{i}"
        );
    }
    for bad in ["0.0.0.0:1883", "255.255.255.255:1883", "192.168.100.102:0"] {
        let result = within(300, wifi.mqtt_connect(bad.parse().unwrap(), &mqtt_config()));
        assert!(
            matches!(result, Some(Err(SocketError::ConnectError))),
            "{bad}"
        );
    }
    assert!(wifi_sent(&wifi).is_empty());
    assert!(!wifi.mqtt_owned.get());
}

#[test]
fn mqtt_connect_waits_for_the_join_and_sends_nothing_before() {
    let wifi = EsWifi::new(Mock::default());
    feed(&wifi, &mqtt_replies());

    assert!(within(300, wifi.mqtt_connect(broker(), &mqtt_config())).is_none());
    assert!(wifi_sent(&wifi).is_empty());
}

#[test]
fn second_mqtt_connect_returns_open_error() {
    let wifi = joined_wifi(&[]);
    let session = mqtt_session(&wifi);
    feed(&wifi, &mqtt_replies());

    let result = within(300, wifi.mqtt_connect(broker(), &mqtt_config()));

    assert!(matches!(result, Some(Err(SocketError::OpenError))));
    assert_eq!(wifi_sent(&wifi).len(), 15);
    drop(session);
    assert!(!wifi.mqtt_owned.get());
    assert!(matches!(wifi.control.try_receive(), Ok(Control::Sweep)));
    assert_eq!(wifi.close_pending.get(), 1);
}

#[test]
fn mqtt_connect_waits_for_the_close_of_a_dropped_session() {
    let wifi = joined_wifi(&[]);
    drop(mqtt_session(&wifi));
    feed(&wifi, &mqtt_replies());

    // `run` has not closed the old session yet.
    assert!(within(300, wifi.mqtt_connect(broker(), &mqtt_config())).is_none());
    assert_eq!(wifi_sent(&wifi).len(), 15);
    // `run` closes the old session, and the connect goes on. The mock answers the two close
    // commands first, so the replies of the connect come after them.
    {
        let mut adapter = block_on(wifi.adapter.lock());
        adapter.bus.replies.push_front(PLAIN_OK.to_vec());
        adapter.bus.replies.push_front(OK.to_vec());
        block_on(adapter.close(0)).unwrap();
        assert_eq!(adapter.mqtt, None);
    }
    let result = within(1000, wifi.mqtt_connect(broker(), &mqtt_config()));

    assert!(matches!(result, Some(Ok(_))));
    assert_eq!(wifi_sent(&wifi).len(), 15 + 2 + 15);
}

#[test]
fn mqtt_connect_fails_on_error_and_frees_the_slot() {
    // `P3` fails: the module has no session, so the driver sends no close.
    let wifi = joined_wifi(&[OK, OK, ERROR]);

    let result = within(1000, wifi.mqtt_connect(broker(), &mqtt_config()));

    assert!(matches!(result, Some(Err(SocketError::ConnectError))));
    assert_eq!(wifi_sent(&wifi).len(), 3);
    assert_eq!(
        block_on(wifi.adapter.lock()).socket_pool.try_open(),
        Some(0)
    );
    assert_eq!(block_on(wifi.adapter.lock()).mqtt, None);
    assert!(!wifi.mqtt_owned.get());
    assert!(wifi.control.try_receive().is_err());
}

#[test]
fn mqtt_connect_closes_the_session_when_the_module_answered_p6() {
    // `P6=1` gives an error, `P6=1` gives another text, and `R2` gives an error.
    let tails: [&[&[u8]]; 3] = [
        &[ERROR, OK, PLAIN_OK],
        &[R0_WORLD, OK, PLAIN_OK],
        &[MQTT_OPENED, ERROR, OK, PLAIN_OK],
    ];
    for tail in tails {
        let wifi = joined_wifi(&[OK; 13]);
        feed(&wifi, tail);

        let result = within(1000, wifi.mqtt_connect(broker(), &mqtt_config()));

        assert!(matches!(result, Some(Err(SocketError::ConnectError))));
        let writes = wifi_sent(&wifi);
        assert_eq!(writes[writes.len() - 2..], ["P0=0\x0D\x0A", "P6=0\x0D\x0A"]);
        assert_eq!(
            block_on(wifi.adapter.lock()).socket_pool.try_open(),
            Some(0)
        );
        assert_eq!(block_on(wifi.adapter.lock()).mqtt, None);
        assert!(!wifi.mqtt_owned.get());
    }
}

#[test]
fn mqtt_connect_resets_the_module_when_p6_does_not_answer() {
    // After the settings the mock has no reply: the bus fails, as a wedged module does.
    let wifi = joined_wifi(&[OK; 13]);
    block_on(wifi.adapter.lock()).started = true;

    let result = within(1000, wifi.mqtt_connect(broker(), &mqtt_config()));

    assert!(matches!(result, Some(Err(SocketError::Timeout))));
    let writes = wifi_sent(&wifi);
    assert_eq!(writes.len(), 14);
    assert!(!writes.iter().any(|w| w.starts_with("P6=0")));
    let adapter = block_on(wifi.adapter.lock());
    assert_eq!(adapter.socket_pool.try_open(), Some(0));
    assert_eq!(adapter.mqtt, None);
    assert!(!adapter.joined);
    assert!(!adapter.started);
    drop(adapter);
    assert!(!wifi.mqtt_owned.get());
    assert!(wifi.rejoin_pending.get());
    // A scan waits for the reset too.
    assert!(within(300, wifi.scan()).is_none());
}

#[test]
fn close_clears_the_mqtt_slot() {
    let mut driver = driver(&[OK, PLAIN_OK]);
    driver.mqtt = Some((0, 0));

    block_on(driver.close(0)).unwrap();

    assert_eq!(driver.mqtt, None);
    assert_eq!(sent(&driver), ["P0=0\x0D\x0A", "P6=0\x0D\x0A"]);
}

#[test]
fn close_keeps_another_mqtt_slot() {
    let mut driver = driver(&[OK, PLAIN_OK]);
    driver.mqtt = Some((0, 0));

    block_on(driver.close(1)).unwrap();

    assert_eq!(driver.mqtt, Some((0, 0)));
}

#[test]
fn close_of_a_session_from_before_a_reset_sends_nothing() {
    let mut driver = driver(&[OK, OK]);
    // The session is on slot 0, from generation 0.
    driver.socket_pool.try_open();
    driver.socket_pool.set_connected(0);
    driver.mqtt = Some((0, driver.generation));
    block_on(driver.start()).unwrap();
    let writes = sent(&driver).len();

    block_on(driver.close(0)).unwrap();

    assert_eq!(sent(&driver).len(), writes);
    assert_eq!(driver.mqtt, None);
    assert_eq!(driver.socket_pool.try_open(), Some(0));
}

#[test]
fn publish_sends_the_topic_only_when_it_changes() {
    let wifi = joined_wifi(&[]);
    let mut session = mqtt_session(&wifi);
    feed(&wifi, &[OK, SENT_5, OK, SENT_5]);

    // The connect set `es-wifi`: a publish to it sends no `PM=0`.
    block_on(session.publish("es-wifi", b"hello")).unwrap();
    block_on(session.publish("es-wifi", b"hello")).unwrap();
    assert_eq!(
        wifi_sent(&wifi)[15..],
        [
            "P0=0\x0D\x0A",
            "S3=5\x0Dhello",
            "P0=0\x0D\x0A",
            "S3=5\x0Dhello"
        ]
    );
    feed(&wifi, &[OK, OK, SENT_5, OK, SENT_5, OK, OK, SENT_5]);
    block_on(session.publish("es/out", b"hello")).unwrap();
    block_on(session.publish("es/out", b"hello")).unwrap();
    block_on(session.publish("es/other", b"hello")).unwrap();

    assert_eq!(
        wifi_sent(&wifi)[19..],
        [
            "P0=0\x0D\x0A",
            "PM=0,es/out\x0D",
            "S3=5\x0Dhello",
            "P0=0\x0D\x0A",
            "S3=5\x0Dhello",
            "P0=0\x0D\x0A",
            "PM=0,es/other\x0D",
            "S3=5\x0Dhello"
        ]
    );
}

#[test]
fn publish_sends_the_topic_again_after_a_failed_pm0() {
    let wifi = joined_wifi(&[]);
    let mut session = mqtt_session(&wifi);
    feed(&wifi, &[OK, ERROR]);

    let result = block_on(session.publish("es/out", b"hello"));

    assert!(matches!(result, Err(SocketError::WriteError)));
    // An error reply is not a hang: no reset.
    assert!(wifi.control.try_receive().is_err());
    // The module may have taken the topic, so even the old topic goes out again.
    feed(&wifi, &[OK, OK, SENT_5, OK, OK, SENT_5]);
    block_on(session.publish("es-wifi", b"hello")).unwrap();
    block_on(session.publish("es/out", b"hello")).unwrap();
    assert_eq!(
        wifi_sent(&wifi)[17..],
        [
            "P0=0\x0D\x0A",
            "PM=0,es-wifi\x0D\x0A",
            "S3=5\x0Dhello",
            "P0=0\x0D\x0A",
            "PM=0,es/out\x0D",
            "S3=5\x0Dhello"
        ]
    );
}

#[test]
fn publish_rejects_bad_input_without_sending() {
    let wifi = joined_wifi(&[]);
    let mut session = mqtt_session(&wifi);
    let topic65 = "t".repeat(65);
    let payload = vec![b'x'; 1201];
    let topics = ["", &topic65, "a,b", "a/+", "a/#", "a\x0A", "\u{e9}"];
    for topic in topics {
        let result = block_on(session.publish(topic, b"hello"));
        assert!(matches!(result, Err(SocketError::WriteError)), "{topic:?}");
    }
    for payload in [&[][..], &payload] {
        let result = block_on(session.publish("es/out", payload));
        assert!(matches!(result, Err(SocketError::WriteError)));
    }

    assert_eq!(wifi_sent(&wifi).len(), 15);
}

#[test]
fn publish_takes_the_largest_payload_in_one_transfer() {
    let wifi = joined_wifi(&[]);
    let mut session = mqtt_session(&wifi);
    feed(&wifi, &[OK, b"\x0D\x0A1200\x0D\x0AOK\x0D\x0A> "]);

    block_on(session.publish("es-wifi", &[b'x'; 1200])).unwrap();

    let adapter = block_on(wifi.adapter.lock());
    assert_eq!(adapter.bus.writes.len(), 17);
    assert_eq!(adapter.bus.writes[16].concat().len(), 8 + 1200);
}

#[test]
fn publish_resets_the_module_when_the_module_does_not_answer() {
    let wifi = joined_wifi(&[]);
    let mut session = mqtt_session(&wifi);
    block_on(wifi.adapter.lock()).started = true;

    // No reply for `P0`: the bus fails, as a wedged module does.
    let result = block_on(session.publish("es/out", b"hello"));

    assert!(matches!(result, Err(SocketError::Timeout)));
    assert_eq!(wifi_sent(&wifi).len(), 16);
    assert!(wifi.rejoin_pending.get());
    assert!(!block_on(wifi.adapter.lock()).joined);
    assert!(!block_on(wifi.adapter.lock()).started);
    // Until the join, and after it (a new generation), the session is closed.
    let result = block_on(session.publish("es/out", b"hello"));
    assert!(matches!(result, Err(SocketError::SocketClosed)));
    {
        let mut adapter = block_on(wifi.adapter.lock());
        adapter.joined = true;
        adapter.generation += 1;
    }
    let result = block_on(session.publish("es/out", b"hello"));
    assert!(matches!(result, Err(SocketError::SocketClosed)));
    assert_eq!(wifi_sent(&wifi).len(), 16);
}

#[test]
fn publish_resets_the_module_when_s3_answers_minus_one() {
    let wifi = joined_wifi(&[]);
    let mut session = mqtt_session(&wifi);
    feed(&wifi, &[OK, ERROR]);

    let result = block_on(session.publish("es-wifi", b"hello"));

    assert!(matches!(result, Err(SocketError::Timeout)));
    assert!(wifi.rejoin_pending.get());
}

#[test]
fn publish_gives_write_error_for_a_bus_error_in_s3_and_the_next_call_resets() {
    let wifi = joined_wifi(&[]);
    let mut session = mqtt_session(&wifi);
    // `P0` works, `S3` gets no reply.
    feed(&wifi, &[OK]);

    let result = block_on(session.publish("es-wifi", b"hello"));

    assert!(matches!(result, Err(SocketError::WriteError)));
    assert!(wifi.control.try_receive().is_err());
    assert!(block_on(wifi.adapter.lock()).joined);
    // The module can still hold the reply: the next call gets a bus error on `P0`, and the
    // driver resets the module.
    let result = block_on(session.publish("es-wifi", b"hello"));

    assert!(matches!(result, Err(SocketError::Timeout)));
    assert!(wifi.rejoin_pending.get());
}

#[test]
fn receive_into_returns_a_message_then_none() {
    let wifi = joined_wifi(&[]);
    let mut session = mqtt_session(&wifi);
    feed(&wifi, &[OK, R0_WORLD, OK, PLAIN_OK]);
    // The buffer is small: the length is the full length.
    let mut buf = [0u8; 3];

    let len = block_on(session.receive_into(&mut buf)).unwrap();

    assert_eq!(len, Some(5));
    assert_eq!(&buf, b"wor");
    let mut buf = [0u8; 16];
    assert_eq!(block_on(session.receive_into(&mut buf)).unwrap(), None);
    assert_eq!(
        wifi_sent(&wifi)[15..],
        ["P0=0\x0D\x0A", "R0\x0D\x0A", "P0=0\x0D\x0A", "R0\x0D\x0A"]
    );
}

#[test]
fn receive_into_fails_on_a_too_long_message() {
    let wifi = joined_wifi(&[]);
    let mut session = mqtt_session(&wifi);
    let mut buf = [0u8; 2000];
    // 1461 bytes fit in the reply buffer, and 2000 bytes do not: the bus drops the rest.
    for len in [1461, 2000] {
        feed(&wifi, &[OK, &datagram(&vec![b'x'; len])]);

        let result = block_on(session.receive_into(&mut buf));

        assert!(matches!(result, Err(SocketError::ReadError)), "{len}");
    }
    // No reset, and the next call works. The largest message passes.
    assert!(wifi.control.try_receive().is_err());
    feed(&wifi, &[OK, &datagram(&[b'y'; 1460]), OK, R0_WORLD]);
    assert_eq!(
        block_on(session.receive_into(&mut buf)).unwrap(),
        Some(1460)
    );
    assert_eq!(block_on(session.receive_into(&mut buf)).unwrap(), Some(5));
}

#[test]
fn receive_into_resets_the_module_when_r0_does_not_answer() {
    let wifi = joined_wifi(&[]);
    let mut session = mqtt_session(&wifi);
    // `P0` works, `R0` gets no reply.
    feed(&wifi, &[OK]);

    let result = block_on(session.receive_into(&mut [0u8; 16]));

    assert!(matches!(result, Err(SocketError::Timeout)));
    assert!(wifi.rejoin_pending.get());
    assert!(!block_on(wifi.adapter.lock()).joined);
    let writes = wifi_sent(&wifi).len();
    let result = block_on(session.receive_into(&mut [0u8; 16]));
    assert!(matches!(result, Err(SocketError::SocketClosed)));
    assert_eq!(wifi_sent(&wifi).len(), writes);
}

#[test]
fn a_failed_close_keeps_the_mqtt_slot_and_the_connect_waits() {
    let wifi = joined_wifi(&[]);
    drop(mqtt_session(&wifi));
    feed(&wifi, &[OK, ERROR]);

    let result = block_on(block_on(wifi.adapter.lock()).close(0));

    assert!(matches!(result, Err(SocketError::CloseError)));
    assert_eq!(block_on(wifi.adapter.lock()).mqtt, Some((0, 0)));
    assert!(within(300, wifi.mqtt_connect(broker(), &mqtt_config())).is_none());
}

#[test]
fn mqtt_connect_resets_the_module_when_an_early_command_does_not_answer() {
    let wifi = joined_wifi(&[OK; 3]);
    block_on(wifi.adapter.lock()).started = true;

    let result = within(1000, wifi.mqtt_connect(broker(), &mqtt_config()));

    assert!(matches!(result, Some(Err(SocketError::Timeout))));
    let writes = wifi_sent(&wifi);
    assert_eq!(writes.len(), 4);
    assert!(!writes.iter().any(|w| w.starts_with("P6=")));
    assert!(wifi.rejoin_pending.get());
}

#[test]
fn mqtt_connect_returns_open_error_when_all_slots_are_in_use() {
    let wifi = joined_wifi(&[]);
    for _ in 0..4 {
        block_on(wifi.adapter.lock()).socket_pool.try_open();
    }

    let result = within(300, wifi.mqtt_connect(broker(), &mqtt_config()));

    assert!(matches!(result, Some(Err(SocketError::OpenError))));
    assert!(wifi_sent(&wifi).is_empty());
    assert!(!wifi.mqtt_owned.get());
}

#[test]
fn a_session_from_before_a_reset_is_closed_without_a_command_and_a_new_one_works() {
    let wifi = joined_wifi(&[]);
    let session = mqtt_session(&wifi);
    feed(&wifi, &[OK, OK]);
    block_on(block_on(wifi.adapter.lock()).start()).unwrap();
    block_on(wifi.adapter.lock()).joined = true;
    drop(session);
    let writes = wifi_sent(&wifi).len();

    block_on(block_on(wifi.adapter.lock()).close(0)).unwrap();

    assert_eq!(wifi_sent(&wifi).len(), writes);
    feed(&wifi, &mqtt_replies());
    let result = within(1000, wifi.mqtt_connect(broker(), &mqtt_config()));
    assert!(matches!(result, Some(Ok(_))));
}

#[test]
fn a_close_retry_does_not_hit_a_new_owner() {
    let wifi = joined_wifi(&[]);
    feed(&wifi, &[OK, OK, OK, OK, OK, OK, OK, JOINED]);
    let stack = &wifi;

    let result = within(
        3000,
        select(
            wifi.run("mynet", "secret", Security::Wpa2, IpConfig::Dhcp),
            async {
                // The client is younger than the reset: its close is a real one.
                Timer::after(Duration::from_millis(100)).await;
                let client = udp_client(&wifi);
                // The failed close, the close that works, then the connect of a new owner.
                feed(&wifi, &[OK, ERROR, OK, CLOSED]);
                feed(&wifi, &[OK, OK, OK, OK, UDP_OPENED, OK]);
                drop(client);
                Timer::after(Duration::from_millis(10)).await;
                UdpStack::connect(&stack, ECHO.parse().unwrap()).await
            },
        ),
    );

    assert!(matches!(result, Some(Either::Second(Ok(_)))));
    let sent = wifi_sent(&wifi);
    let closes: Vec<_> = sent.iter().enumerate().filter(|(_, c)| *c == "P6=0\x0D\x0A").collect();
    let connect = sent.iter().rposition(|c| c.starts_with("P1=1")).unwrap();
    assert_eq!(closes.len(), 2);
    assert!(closes[1].0 < connect);
}

#[test]
fn a_drop_with_a_full_channel_is_closed_by_run() {
    let wifi = joined_wifi(&[]);
    feed(&wifi, &[OK, OK, OK, OK, OK, OK, OK, JOINED]);

    let result = within(
        1000,
        select(
            wifi.run("mynet", "secret", Security::Wpa2, IpConfig::Dhcp),
            async {
                // The client is younger than the reset: its close is a real one.
                Timer::after(Duration::from_millis(100)).await;
                let client = udp_client(&wifi);
                feed(&wifi, &[OK, CLOSED]);
                for _ in 0..4 {
                    assert!(wifi.control.try_send(Control::Sweep).is_ok());
                }
                assert!(wifi.control.try_send(Control::Sweep).is_err());
                drop(client);
                assert_eq!(wifi.close_pending.get(), 1);
                Timer::after(Duration::from_millis(200)).await;
            },
        ),
    );

    assert!(matches!(result, Some(Either::Second(()))));
    assert_eq!(wifi.close_pending.get(), 0);
    assert!(wifi_sent(&wifi).iter().any(|c| c == "P6=0\x0D\x0A"));
    assert_eq!(block_on(wifi.adapter.lock()).socket_pool.try_open(), Some(0));
}

#[test]
fn a_drop_while_run_waits_is_closed() {
    let wifi = joined_wifi(&[]);
    feed(&wifi, &[OK, OK, OK, OK, OK, OK, OK, JOINED]);

    let result = within(
        1000,
        select(
            wifi.run("mynet", "secret", Security::Wpa2, IpConfig::Dhcp),
            async {
                // `run` has joined and waits in `control.receive()`. The client is younger than the reset.
                Timer::after(Duration::from_millis(100)).await;
                let client = udp_client(&wifi);
                feed(&wifi, &[OK, CLOSED]);
                drop(client);
                Timer::after(Duration::from_millis(200)).await;
            },
        ),
    );

    assert!(matches!(result, Some(Either::Second(()))));
    assert_eq!(wifi.close_pending.get(), 0);
    assert!(wifi_sent(&wifi).iter().any(|c| c == "P6=0\x0D\x0A"));
}

#[test]
fn a_call_waits_for_the_reset_after_3_failed_closes() {
    let wifi = joined_wifi(&[]);
    feed(&wifi, &[OK, OK, OK, OK, OK, OK, OK, JOINED]);
    let stack = &wifi;

    let result = within(
        3000,
        select(
            wifi.run("mynet", "secret", Security::Wpa2, IpConfig::Dhcp),
            async {
                Timer::after(Duration::from_millis(100)).await;
                let client = udp_client(&wifi);
                feed(&wifi, &[ERROR, ERROR, ERROR]);
                drop(client);
                // The call waits for the adapter lock during the close tries.
                Timer::after(Duration::from_millis(10)).await;
                let _ = UdpStack::connect(&stack, ECHO.parse().unwrap()).await;
            },
        ),
    );

    // The reset fails: the mock has no reply left. The call sent nothing to the bad module.
    assert!(matches!(result, Some(Either::First(Err(_)))));
    assert!(!block_on(wifi.adapter.lock()).joined);
    let sent = wifi_sent(&wifi);
    let last_close = sent.iter().rposition(|c| c == "P6=0\x0D\x0A").unwrap();
    assert!(!sent[last_close..].iter().any(|c| c.starts_with("P1=")));
}

#[test]
fn an_mqtt_close_error_frees_the_session_with_no_reset() {
    let wifi = joined_wifi(&[]);
    // The join comes first: the session must be younger than the join, or its close sends nothing.
    feed(&wifi, &join_replies(JOINED));
    feed(&wifi, &mqtt_replies());
    feed(&wifi, &[OK, ERROR]);

    let result = within(
        3000,
        select(
            wifi.run("mynet", "secret", Security::Wpa2, IpConfig::Dhcp),
            async {
                Timer::after(Duration::from_millis(100)).await;
                let session = wifi.mqtt_connect(broker(), &mqtt_config()).await.unwrap();
                drop(session);
                Timer::after(Duration::from_millis(100)).await;
                feed(&wifi, &mqtt_replies());
                wifi.mqtt_connect(broker(), &mqtt_config()).await.map(|_| ())
            },
        ),
    );

    assert!(matches!(result, Some(Either::Second(Ok(())))));
    assert_eq!(count(&wifi, "P6=0"), 1);
    assert_eq!(block_on(wifi.adapter.lock()).bus.resets, 1);
    assert!(block_on(wifi.adapter.lock()).mqtt.is_some());
}

#[test]
fn an_mqtt_close_bus_error_resets_the_module() {
    let wifi = joined_wifi(&[]);
    feed(&wifi, &join_replies(JOINED));
    feed(&wifi, &mqtt_replies());
    // `P0` gets OK, and `P6=0` gets no reply.
    feed(&wifi, &[OK]);

    let result = within(
        3000,
        select(
            wifi.run("mynet", "secret", Security::Wpa2, IpConfig::Dhcp),
            async {
                Timer::after(Duration::from_millis(100)).await;
                let session = wifi.mqtt_connect(broker(), &mqtt_config()).await.unwrap();
                drop(session);
                Timer::after(Duration::from_millis(500)).await;
            },
        ),
    );

    // The reset gets no reply either: the mock has no reply left.
    assert!(matches!(result, Some(Either::First(Err(_)))));
    assert_eq!(block_on(wifi.adapter.lock()).bus.resets, 2);
    assert_eq!(block_on(wifi.adapter.lock()).mqtt, None);
    assert_eq!(count(&wifi, "P6=0"), 1);
    // One `P0=0` for the connect and one for the only close try. The slot is free after it.
    assert_eq!(count(&wifi, "P0=0"), 2);
    assert_eq!(block_on(wifi.adapter.lock()).socket_pool.in_use(), 0);
}

#[test]
fn an_mqtt_close_bus_timeout_resets_the_module() {
    let wifi = joined_wifi(&[]);
    feed(&wifi, &join_replies(JOINED));
    feed(&wifi, &mqtt_replies());
    block_on(wifi.adapter.lock()).bus.timeout = true;

    let result = within(
        3000,
        select(
            wifi.run("mynet", "secret", Security::Wpa2, IpConfig::Dhcp),
            async {
                Timer::after(Duration::from_millis(100)).await;
                let session = wifi.mqtt_connect(broker(), &mqtt_config()).await.unwrap();
                drop(session);
                Timer::after(Duration::from_millis(500)).await;
            },
        ),
    );

    assert!(matches!(result, Some(Either::First(Err(_)))));
    assert_eq!(block_on(wifi.adapter.lock()).bus.resets, 2);
    assert_eq!(block_on(wifi.adapter.lock()).mqtt, None);
    assert_eq!(count(&wifi, "P6=0"), 0);
    // One `P0=0` for the connect and one for the only close try. The slot is free after it.
    assert_eq!(count(&wifi, "P0=0"), 2);
    assert_eq!(block_on(wifi.adapter.lock()).socket_pool.in_use(), 0);
}

#[test]
fn mqtt_connect_after_a_lost_close_works() {
    let wifi = joined_wifi(&[]);
    let session = mqtt_session(&wifi);
    for _ in 0..4 {
        assert!(wifi.control.try_send(Control::Sweep).is_ok());
    }

    drop(session);

    assert_eq!(wifi.close_pending.get(), 1);
    assert_eq!(block_on(wifi.adapter.lock()).mqtt, Some((0, 0)));
    // The join raises the generation, so the stale close sends nothing.
    feed(&wifi, &[OK, OK, OK, OK, OK, OK, OK, JOINED]);
    feed(&wifi, &mqtt_replies());
    let result = within(
        3000,
        select(
            wifi.run("mynet", "secret", Security::Wpa2, IpConfig::Dhcp),
            wifi.mqtt_connect(broker(), &mqtt_config()),
        ),
    );

    assert!(matches!(result, Some(Either::Second(Ok(_)))));
}

#[test]
fn connect_returns_open_error_when_all_slots_are_in_use() {
    let wifi = joined_wifi(&[]);
    for _ in 0..4 {
        block_on(wifi.adapter.lock()).socket_pool.try_open();
    }

    let result = within(300, wifi.connect("192.168.100.102:8088".parse().unwrap()));

    assert!(matches!(result, Some(Err(SocketError::OpenError))));
    assert!(wifi_sent(&wifi).is_empty());
}

#[test]
fn tls_connect_returns_open_error_when_all_slots_are_in_use() {
    let wifi = joined_wifi(&[]);
    for _ in 0..4 {
        block_on(wifi.adapter.lock()).socket_pool.try_open();
    }

    let result = within(300, wifi.tls_connect(TLS_PEER.parse().unwrap()));

    assert!(matches!(result, Some(Err(SocketError::OpenError))));
    assert!(wifi_sent(&wifi).is_empty());
}

#[test]
fn listen_returns_open_error_when_all_slots_are_in_use() {
    let wifi = joined_wifi(&[]);
    for _ in 0..4 {
        block_on(wifi.adapter.lock()).socket_pool.try_open();
    }

    let result = within(300, wifi.listen(8080));

    assert!(matches!(result, Some(Err(SocketError::OpenError))));
    assert!(wifi_sent(&wifi).is_empty());
}

#[test]
fn listen_returns_open_error_for_a_fourth_server() {
    let wifi = joined_wifi(&[]);
    block_on(wifi.adapter.lock()).servers = 0b0111;

    let result = within(300, wifi.listen(8080));

    assert!(matches!(result, Some(Err(SocketError::OpenError))));
    assert!(wifi_sent(&wifi).is_empty());
    // `stop_server` frees the count.
    feed(&wifi, &[OK, OK]);
    block_on(wifi.adapter.lock()).servers = 0b1000;
    block_on(block_on(wifi.adapter.lock()).stop_server(3));
    assert_eq!(block_on(wifi.adapter.lock()).servers, 0);
}

#[test]
fn a_reset_frees_the_server_count() {
    let wifi = joined_wifi(&[]);
    {
        let mut adapter = block_on(wifi.adapter.lock());
        for _ in 0..3 {
            adapter.socket_pool.try_open();
        }
        adapter.servers = 0b0111;
        adapter.bus.replies.extend([OK.to_vec(), OK.to_vec()]);
        block_on(adapter.start()).unwrap();
        adapter.joined = true;
        adapter.bus.replies.extend(std::iter::repeat_n(OK.to_vec(), 6));
    }

    let result = within(300, wifi.listen(8080));

    assert!(matches!(result, Some(Ok(_))));
    assert_eq!(block_on(wifi.adapter.lock()).servers, 0b0111 | 0b1000);
}

#[test]
fn a_socket_dropped_after_a_reset_is_freed_without_commands() {
    let wifi = joined_wifi(&[]);
    feed(&wifi, &[OK, OK, OK, OK, OK, OK, OK, JOINED]);

    let result = within(
        1000,
        select(
            wifi.run("mynet", "secret", Security::Wpa2, IpConfig::Dhcp),
            async {
                Timer::after(Duration::from_millis(100)).await;
                feed(&wifi, &[OK, OK, OK, OK, TCP_CONNECTED]);
                let socket = wifi.connect("192.168.100.102:8088".parse().unwrap()).await.unwrap();
                // The reset ends the socket in the module.
                feed(&wifi, &[OK, OK, OK, OK, OK, OK, OK, JOINED]);
                wifi.rejoin().await;
                Timer::after(Duration::from_millis(100)).await;
                drop(socket);
                Timer::after(Duration::from_millis(200)).await;
            },
        ),
    );

    assert!(matches!(result, Some(Either::Second(()))));
    assert_eq!(wifi.close_pending.get(), 0);
    assert!(!wifi_sent(&wifi).iter().any(|c| c == "P6=0\x0D\x0A"));
    let adapter = block_on(wifi.adapter.lock());
    assert_eq!(adapter.bus.resets, 2);
    assert_eq!(adapter.stale, 0);
    assert_eq!(adapter.socket_pool.try_open(), Some(0));
}

const CS_UP: &[u8] = b"\r\n1\r\nOK\r\n> ";
const CS_DOWN: &[u8] = b"\r\n0\r\nOK\r\n> ";
const JOIN_FAILED: &[u8] = b"\r\n[JOIN   ] Failed\r\nERROR\r\n> ";

/// The replies of one join: `MT`, `ZP`, `CB`, `C1`, `C2`, `C3`, `C4`, then `C0`.
fn join_replies(last: &'static [u8]) -> [&'static [u8]; 8] {
    [OK, OK, OK, OK, OK, OK, OK, last]
}

fn count(wifi: &EsWifi<Mock>, command: &str) -> usize {
    wifi_sent(wifi).iter().filter(|c| c.starts_with(command)).count()
}

#[test]
fn link_check_rejoins_when_the_link_is_down() {
    let wifi = EsWifi::new(Mock::default());
    wifi.set_link_check(Some(Duration::from_millis(50)));
    feed(&wifi, &join_replies(JOINED));
    feed(&wifi, &[CS_DOWN]);
    feed(&wifi, &join_replies(JOINED));

    let run = wifi.run("mynet", "secret", Security::Wpa2, IpConfig::Dhcp);
    assert!(within(300, run).is_none());

    assert_eq!(count(&wifi, "C0"), 2);
    assert_eq!(block_on(wifi.adapter.lock()).bus.resets, 2);
}

#[test]
fn link_check_does_not_rejoin_after_disconnect() {
    let wifi = EsWifi::new(Mock::default());
    wifi.set_link_check(Some(Duration::from_millis(100)));
    feed(&wifi, &join_replies(JOINED));

    let result = within(
        400,
        select(
            wifi.run("mynet", "secret", Security::Wpa2, IpConfig::Dhcp),
            async {
                Timer::after(Duration::from_millis(20)).await;
                feed(&wifi, &[OK]);
                wifi.disconnect().await.unwrap();
                Timer::after(Duration::from_millis(300)).await;
            },
        ),
    );

    assert!(matches!(result, Some(Either::Second(()))));
    assert_eq!(count(&wifi, "CS"), 0);
    assert_eq!(count(&wifi, "C0"), 1);
}

#[test]
fn a_failed_rejoin_is_tried_again_at_the_next_check() {
    let wifi = EsWifi::new(Mock::default());
    wifi.set_link_check(Some(Duration::from_millis(50)));
    feed(&wifi, &join_replies(JOINED));
    feed(&wifi, &join_replies(JOIN_FAILED));
    feed(&wifi, &join_replies(JOINED));
    block_on(wifi.rejoin());

    let run = wifi.run("mynet", "secret", Security::Wpa2, IpConfig::Dhcp);
    assert!(within(300, run).is_none());

    assert_eq!(count(&wifi, "C0"), 3);
    assert!(block_on(wifi.adapter.lock()).joined);
}

#[test]
fn a_failed_rejoin_returns_the_error_when_the_link_check_is_off() {
    let wifi = EsWifi::new(Mock::default());
    wifi.set_link_check(None);
    feed(&wifi, &join_replies(JOINED));
    feed(&wifi, &join_replies(JOIN_FAILED));
    block_on(wifi.rejoin());

    let run = wifi.run("mynet", "secret", Security::Wpa2, IpConfig::Dhcp);

    let result = within(300, run);
    assert!(matches!(result, Some(Err(crate::Error::Join(JoinError::UnableToAssociate)))));
}

#[test]
fn run_returns_a_failed_first_join() {
    let wifi = EsWifi::new(Mock::default());
    feed(&wifi, &join_replies(JOIN_FAILED));

    let result = block_on(wifi.run("mynet", "secret", Security::Wpa2, IpConfig::Dhcp));

    assert!(matches!(result, Err(crate::Error::Join(JoinError::UnableToAssociate))));
}

#[test]
fn a_disconnect_stops_the_join_retries() {
    let wifi = EsWifi::new(Mock::default());
    wifi.set_link_check(Some(Duration::from_millis(100)));
    feed(&wifi, &join_replies(JOINED));
    feed(&wifi, &join_replies(JOIN_FAILED));
    block_on(wifi.rejoin());

    let result = within(
        400,
        select(
            wifi.run("mynet", "secret", Security::Wpa2, IpConfig::Dhcp),
            async {
                Timer::after(Duration::from_millis(20)).await;
                feed(&wifi, &[OK]);
                wifi.disconnect().await.unwrap();
                Timer::after(Duration::from_millis(300)).await;
            },
        ),
    );

    assert!(matches!(result, Some(Either::Second(()))));
    assert_eq!(count(&wifi, "C0"), 2);
}

#[test]
fn join_sends_the_join_retries_and_auto_connect() {
    let wifi = EsWifi::new(Mock::default());
    wifi.set_join_retries(5);
    wifi.set_auto_connect(true);
    let mut replies = vec![OK, OK, OK, OK, OK, OK, OK, OK, JOINED];
    replies.extend([OK, OK, OK, OK, OK, OK, OK, OK, JOINED]);
    feed(&wifi, &replies);
    block_on(wifi.rejoin());

    let run = wifi.run("mynet", "secret", Security::Wpa2, IpConfig::Dhcp);
    assert!(within(300, run).is_none());
    let sent = wifi_sent(&wifi);
    // The join order: CB, CC, then C1.
    let join: Vec<_> = sent.iter().map(String::as_str).collect();
    assert_eq!(&join[2..5], ["CB=5\r\n", "CC=2\r\n", "C1=mynet\r\n"]);
    assert_eq!(count(&wifi, "CC=2"), 2);
    assert_eq!(count(&wifi, "CB=5"), 2);
}

#[test]
fn join_sends_no_cc_by_default() {
    let wifi = EsWifi::new(Mock::default());
    feed(&wifi, &join_replies(JOINED));

    block_on(wifi.reset("mynet", "secret", Security::Wpa2, IpConfig::Dhcp)).unwrap();

    assert_eq!(count(&wifi, "CC"), 0);
    assert_eq!(count(&wifi, "CB=2"), 1);
}

#[test]
fn set_join_retries_cuts_the_value_to_1_and_10() {
    for (retries, command) in [(0, "CB=1\r\n"), (11, "CB=10\r"), (255, "CB=10\r")] {
        let wifi = EsWifi::new(Mock::default());
        wifi.set_join_retries(retries);
        feed(&wifi, &join_replies(JOINED));

        block_on(wifi.reset("mynet", "secret", Security::Wpa2, IpConfig::Dhcp)).unwrap();

        assert_eq!(wifi_sent(&wifi)[2], command);
    }
}

#[test]
fn run_takes_a_link_check_interval_of_the_maximum() {
    let wifi = EsWifi::new(Mock::default());
    wifi.set_link_check(Some(Duration::MAX));
    feed(&wifi, &join_replies(JOINED));

    // No panic, and no check: the deadline does not exist.
    let run = wifi.run("mynet", "secret", Security::Wpa2, IpConfig::Dhcp);
    assert!(within(100, run).is_none());
    assert_eq!(count(&wifi, "CS"), 0);
}

#[test]
fn link_check_keeps_the_link_when_the_module_says_connected() {
    let wifi = EsWifi::new(Mock::default());
    wifi.set_link_check(Some(Duration::from_millis(50)));
    feed(&wifi, &join_replies(JOINED));
    feed(&wifi, &[CS_UP]);

    let run = wifi.run("mynet", "secret", Security::Wpa2, IpConfig::Dhcp);
    assert!(within(120, run).is_none());

    assert!(count(&wifi, "CS") >= 1);
    assert_eq!(count(&wifi, "C0"), 1);
}

#[test]
fn stop_server_sends_nothing_to_a_stale_slot() {
    let mut driver = driver(&[]);
    driver.stale = 1;

    block_on(driver.stop_server(0));

    assert!(sent(&driver).is_empty());
    assert_eq!(driver.stale, 0);
}

/// The reply of `P6=0`.
const P6_CLOSED: &[u8] = b"\r\n\r\nOK\r\n> ";

#[test]
fn a_connect_that_waits_for_the_lock_across_a_reset_closes_with_p6() {
    let wifi = joined_wifi(&[]);
    feed(&wifi, &[OK, OK, OK, OK, OK, OK, TCP_CONNECTED]);

    let (_, socket, _) = block_on(embassy_futures::join::join3(
        // It holds the lock: `connect` and the reset queue behind it, in this order.
        async {
            let _adapter = wifi.adapter.lock().await;
            Timer::after(Duration::from_millis(20)).await;
        },
        wifi.connect("192.168.100.102:8088".parse().unwrap()),
        // `connect` takes the slot and unlocks, and the reset gets the lock before `connect` again.
        async {
            let mut adapter = wifi.adapter.lock().await;
            adapter.start().await.unwrap();
            // The join after the reset: `connect` waits for it.
            adapter.joined = true;
        },
    ));
    drop(socket.unwrap());
    feed(&wifi, &[OK, P6_CLOSED]);
    assert!(block_on(wifi.close_dropped(0)));

    assert!(wifi_sent(&wifi).iter().any(|c| c == "P6=0\r\n"));
}

#[test]
fn a_disconnect_between_start_and_join_is_not_undone() {
    let wifi = EsWifi::new(Mock {
        yield_in_reset: true,
        ..Mock::default()
    });
    feed(&wifi, &[OK, OK, OK]);

    let (result, disconnected) = block_on(embassy_futures::join::join(
        wifi.reset("mynet", "secret", Security::Wpa2, IpConfig::Dhcp),
        // It waits for the lock during `start` and gets it before the join.
        wifi.disconnect(),
    ));

    assert!(result.is_ok());
    assert!(disconnected.is_ok());
    assert!(!block_on(wifi.adapter.lock()).joined);
    assert_eq!(count(&wifi, "C0"), 0);
}

// The AD reply was captured from a B-L475E-IOT01A board (firmware C3.5.2.7).
const AD_UP: &[u8] = b"\r\n[AP     ] SSID: es-ap  MAC: C4:7F:51:8D:17:83,6,192.168.10.1,255.255.255.0\r\n[WEB SVR] CSO Server started\r\n[JOIN   ] !DIRECTCONNECT,192.168.10.1\r\nOK\r\n> ";
const AP: ApConfig = ApConfig { ssid: "es-ap", key: "testkey1", channel: 6 };

/// The replies of one AP start: `MT`, `ZP`, `MS`, `AS`, `A1`, `A2`, `AC`, then `AD`.
fn ap_replies(last: &'static [u8]) -> [&'static [u8]; 8] {
    [OK, OK, OK, OK, OK, OK, OK, last]
}

#[test]
fn run_ap_starts_the_access_point() {
    let wifi = EsWifi::new(Mock::default());
    feed(&wifi, &ap_replies(AD_UP));

    assert!(within(200, wifi.run_ap(AP)).is_none());

    assert_eq!(
        wifi_sent(&wifi),
        ["MT=1\r\n", "ZP=4,0\r\n", "MS=1\r\n", "AS=0,es-ap\r\n", "A1=3\r\n", "A2=testkey1\r", "AC=6\r\n", "AD\r\n"]
    );
    let adapter = block_on(wifi.adapter.lock());
    assert!(adapter.joined);
    assert!(adapter.ap);
}

#[test]
fn run_ap_takes_an_ssid_with_error_in_it() {
    let wifi = EsWifi::new(Mock::default());
    let up: &[u8] = b"\r\n[AP     ] SSID: ERROR  MAC: C4:7F:51:8D:17:83,6,192.168.10.1,255.255.255.0\r\n[WEB SVR] CSO Server started\r\n[JOIN   ] !DIRECTCONNECT,192.168.10.1\r\nOK\r\n> ";
    feed(&wifi, &ap_replies(up));

    assert!(within(200, wifi.run_ap(ApConfig { ssid: "ERROR", ..AP })).is_none());

    assert!(block_on(wifi.adapter.lock()).joined);
}

#[test]
fn run_ap_takes_the_longest_ssid_and_key() {
    for n in [31, 32] {
        let (ssid, key) = ("s".repeat(n), "k".repeat(n));
        let wifi = EsWifi::new(Mock::default());
        feed(&wifi, &ap_replies(AD_UP));

        assert!(within(200, wifi.run_ap(ApConfig { ssid: &ssid, key: &key, channel: 11 })).is_none());

        // An odd command is padded with a newline: 31 bytes give one, 32 do not.
        let pad = if n % 2 == 0 { "" } else { "\n" };
        let sent = wifi_sent(&wifi);
        assert_eq!(sent[3], format!("AS=0,{ssid}\r{pad}"));
        assert_eq!(sent[5], format!("A2={key}\r{pad}"));
        assert_eq!(sent[6], "AC=11\r");
    }
}

#[test]
fn run_ap_rejects_a_bad_config_and_sends_nothing() {
    let long = "x".repeat(33);
    let configs = [
        ApConfig { ssid: "", ..AP },
        ApConfig { ssid: &long, ..AP },
        ApConfig { ssid: "a\rb", ..AP },
        ApConfig { ssid: "a,b", ..AP },
        ApConfig { ssid: "caf\u{e9}", ..AP },
        ApConfig { key: "abcdefg", ..AP },
        ApConfig { key: &long, ..AP },
        ApConfig { key: "abcdefg\n", ..AP },
        ApConfig { key: "abcd,efgh", ..AP },
        ApConfig { key: "abcdefg\u{e9}", ..AP },
        ApConfig { channel: 0, ..AP },
        // The module refuses 12 and 13 with the country `ww` (board).
        ApConfig { channel: 12, ..AP },
        ApConfig { channel: 13, ..AP },
        ApConfig { channel: 14, ..AP },
    ];
    for config in configs {
        let wifi = EsWifi::new(Mock::default());

        let result = block_on(wifi.run_ap(config));

        assert!(matches!(result, Err(crate::Error::Join(JoinError::InvalidApConfig))));
        let adapter = block_on(wifi.adapter.lock());
        assert!(adapter.bus.writes.is_empty());
        assert_eq!(adapter.bus.resets, 0);
    }
}

#[test]
fn run_ap_fails_when_ad_does_not_start_the_ap() {
    let failed: [&[u8]; 3] = [
        OK,
        ERROR,
        // The SSID can contain "ERROR", so `command_ok` is not the check: the end of the reply is.
        b"\r\n[JOIN   ] !DIRECTCONNECT,192.168.10.1\r\nERROR\r\n> ",
    ];
    for last in failed {
        let wifi = EsWifi::new(Mock::default());
        feed(&wifi, &ap_replies(last));

        let result = block_on(wifi.run_ap(AP));

        assert!(matches!(result, Err(crate::Error::Join(JoinError::UnableToAssociate))));
    }
}

#[test]
fn link_check_sends_no_cs_in_ap_mode() {
    let wifi = EsWifi::new(Mock::default());
    wifi.set_link_check(Some(Duration::from_millis(50)));
    feed(&wifi, &ap_replies(AD_UP));

    assert!(within(300, wifi.run_ap(AP)).is_none());

    assert_eq!(count(&wifi, "CS"), 0);
    assert_eq!(block_on(wifi.adapter.lock()).bus.resets, 1);
}

#[test]
fn rejoin_in_ap_mode_starts_the_ap_again() {
    let wifi = EsWifi::new(Mock::default());
    feed(&wifi, &ap_replies(AD_UP));
    feed(&wifi, &ap_replies(AD_UP));
    block_on(wifi.rejoin());

    assert!(within(300, wifi.run_ap(AP)).is_none());

    assert_eq!(count(&wifi, "AD"), 2);
    assert_eq!(count(&wifi, "C0"), 0);
    assert_eq!(count(&wifi, "CB"), 0);
    assert_eq!(block_on(wifi.adapter.lock()).bus.resets, 2);
}

#[test]
fn disconnect_in_ap_mode_stops_the_ap() {
    let mut driver = driver(&[b"\r\n\r\nOK\r\n> "]);
    driver.ap = true;
    driver.joined = true;

    block_on(driver.disconnect()).unwrap();

    assert!(!driver.joined);
    assert_eq!(driver.generation, 1);
    assert_eq!(sent(&driver), ["AE\r\n"]);
}

#[test]
fn wedged_returns_at_once_when_the_channel_is_full() {
    let wifi = joined_wifi(&[OK; 3]);
    block_on(wifi.adapter.lock()).started = true;
    for _ in 0..4 {
        assert!(wifi.control.try_send(Control::Sweep).is_ok());
    }

    let result = within(1000, wifi.mqtt_connect(broker(), &mqtt_config()));

    assert!(matches!(result, Some(Err(SocketError::Timeout))));
    assert!(wifi.rejoin_pending.get());
}

#[test]
fn rejoin_with_a_full_channel_returns_and_run_joins_again() {
    let wifi = EsWifi::new(Mock::default());
    feed(&wifi, &join_replies(JOINED));
    feed(&wifi, &join_replies(JOINED));
    for _ in 0..4 {
        assert!(wifi.control.try_send(Control::Sweep).is_ok());
    }

    assert!(within(100, wifi.rejoin()).is_some());
    let run = wifi.run("mynet", "secret", Security::Wpa2, IpConfig::Dhcp);
    assert!(within(300, run).is_none());

    assert_eq!(count(&wifi, "C0"), 2);
    assert!(!wifi.rejoin_pending.get());
}

#[test]
fn a_pending_close_after_a_wedge_sends_no_command() {
    let wifi = joined_wifi(&[]);
    let socket = udp_client(&wifi);
    wifi.wedged(&mut block_on(wifi.adapter.lock()));
    drop(socket);

    assert_eq!(within(1000, wifi.close_dropped(0)), Some(true));

    assert_eq!(wifi_sent(&wifi).len(), 6);
    assert_eq!(wifi.close_pending.get(), 0);
    assert_eq!(block_on(wifi.adapter.lock()).socket_pool.try_open(), Some(0));
}

#[test]
fn a_pending_mqtt_close_after_a_wedge_frees_the_session() {
    let wifi = joined_wifi(&[]);
    let session = mqtt_session(&wifi);
    wifi.wedged(&mut block_on(wifi.adapter.lock()));
    drop(session);

    assert_eq!(within(1000, wifi.close_dropped(0)), Some(true));

    assert_eq!(wifi_sent(&wifi).len(), 15);
    assert_eq!(block_on(wifi.adapter.lock()).mqtt, None);
}

#[test]
fn a_pending_stop_after_a_wedge_sends_no_command() {
    let wifi = joined_wifi(&[]);
    block_on(wifi.adapter.lock()).started = true;
    let server = udp_server(&wifi);
    wifi.wedged(&mut block_on(wifi.adapter.lock()));
    drop(server);

    let result = within(1000, async {
        let mut adapter = wifi.adapter.lock().await;
        wifi.stop_servers(&mut adapter).await;
    });

    assert!(result.is_some());
    assert_eq!(wifi_sent(&wifi).len(), 5);
    assert_eq!(wifi.stop_pending.get(), 0);
    assert_eq!(block_on(wifi.adapter.lock()).servers, 0);
    assert_eq!(block_on(wifi.adapter.lock()).socket_pool.try_open(), Some(0));
}

#[test]
fn a_stop_server_with_no_reply_resets_the_module() {
    let wifi = joined_wifi(&[]);
    block_on(wifi.adapter.lock()).started = true;
    drop(udp_server(&wifi));
    assert!(matches!(wifi.control.try_receive(), Ok(Control::Sweep)));
    block_on(wifi.adapter.lock()).bus.hang = true;

    let result = within(1000, async {
        let mut adapter = wifi.lock().await;
        wifi.stop_servers(&mut adapter).await;
    });

    assert!(result.is_some());
    assert!(wifi.rejoin_pending.get());
    assert!(!block_on(wifi.adapter.lock()).joined);
    assert_eq!(wifi_sent(&wifi).last().unwrap(), "P0=0\x0D\x0A");
    assert_eq!(block_on(wifi.adapter.lock()).socket_pool.try_open(), Some(0));
    assert_eq!(block_on(wifi.adapter.lock()).servers, 0);
    assert_eq!(wifi.stop_pending.get(), 0);
}

#[test]
fn a_listen_after_a_stop_with_no_reply_waits_for_the_reset() {
    let wifi = joined_wifi(&[]);
    block_on(wifi.adapter.lock()).started = true;
    drop(udp_server(&wifi));
    assert!(matches!(wifi.control.try_receive(), Ok(Control::Sweep)));
    block_on(wifi.adapter.lock()).bus.hang = true;

    let result = within(600, wifi.listen(8080));

    assert!(result.is_none());
    assert_eq!(wifi_sent(&wifi).last().unwrap(), "P0=0\x0D\x0A");
    assert!(wifi.rejoin_pending.get());
    assert_eq!(count(&wifi, "P2=8080"), 0);
    assert_eq!(count(&wifi, "P5=11"), 0);
}

#[test]
fn a_udp_bind_dropped_at_p5_frees_the_slot_and_resets() {
    let wifi = joined_wifi(&[OK, OK, OK]);
    block_on(wifi.adapter.lock()).started = true;
    block_on(wifi.adapter.lock()).bus.hang = true;

    let result = within(300, UdpStack::bind_single(&&wifi, "0.0.0.0:8091".parse().unwrap()));

    assert!(result.is_none());
    assert_eq!(wifi_sent(&wifi).last().unwrap(), "P5=1\x0D\x0A");
    assert!(wifi.rejoin_pending.get());
    assert!(!block_on(wifi.adapter.lock()).joined);
    assert_eq!(block_on(wifi.adapter.lock()).socket_pool.try_open(), Some(0));
    assert_eq!(block_on(wifi.adapter.lock()).servers, 0);
}

#[test]
fn a_listen_dropped_at_p5_frees_the_slot_and_resets() {
    let wifi = joined_wifi(&[OK, OK, OK, OK, OK]);
    block_on(wifi.adapter.lock()).started = true;
    block_on(wifi.adapter.lock()).bus.hang = true;

    let result = within(300, wifi.listen(8080));

    assert!(result.is_none());
    assert_eq!(wifi_sent(&wifi).last().unwrap(), "P5=11\x0D");
    assert!(wifi.rejoin_pending.get());
    assert!(!block_on(wifi.adapter.lock()).joined);
    assert_eq!(block_on(wifi.adapter.lock()).socket_pool.try_open(), Some(0));
    assert_eq!(block_on(wifi.adapter.lock()).servers, 0);
}

#[test]
fn a_wedge_in_run_resets_before_the_dropped_session_is_closed() {
    let wifi = EsWifi::new(Mock::default());
    feed(&wifi, &join_replies(JOINED));

    let result = within(
        1000,
        select(
            wifi.run("mynet", "secret", Security::Wpa2, IpConfig::Dhcp),
            async {
                Timer::after(Duration::from_millis(100)).await;
                let mut session = mqtt_session(&wifi);
                let server = udp_server(&wifi);
                // No reply for `P0`: the module is wedged.
                let result = session.publish("es/out", b"hello").await;
                assert!(matches!(result, Err(SocketError::Timeout)));
                // No await between the `Timeout` and this feed: else `run` resets with no replies.
                feed(&wifi, &join_replies(JOINED));
                drop(server);
                drop(session);
                Timer::after(Duration::from_millis(200)).await;
            },
        ),
    );

    assert!(matches!(result, Some(Either::Second(()))));
    assert_eq!(block_on(wifi.adapter.lock()).bus.resets, 2);
    assert_eq!(count(&wifi, "P6=0"), 0);
    assert_eq!(count(&wifi, "P5=0"), 0);
    assert_eq!(wifi.close_pending.get(), 0);
    assert_eq!(block_on(wifi.adapter.lock()).mqtt, None);
}

#[test]
fn udp_receive_timeout_asks_once_when_the_time_is_up() {
    let wifi = joined_wifi(&[]);
    let mut socket = udp_client(&wifi);
    feed(&wifi, &[OK, OK, UDP_NO_DATA]);

    let result = block_on(socket.receive_timeout(&mut [0u8; 16], Duration::from_millis(0)));

    assert!(matches!(result, Ok(None)));
    assert_eq!(wifi_sent(&wifi)[6..], ["P0=0\x0D\x0A", "R1=1460\x0D", "R0\x0D\x0A"]);
    assert!(block_on(wifi.adapter.lock()).bus.replies.is_empty());
}

#[test]
fn udp_receive_timeout_returns_a_datagram() {
    let wifi = joined_wifi(&[]);
    let mut socket = udp_client(&wifi);
    feed(&wifi, &[OK, OK, UDP_NO_DATA, OK, OK, HELLO]);

    let result = within(
        5000,
        socket.receive_timeout(&mut [0u8; 16], Duration::from_secs(1)),
    );

    assert!(matches!(result, Some(Ok(Some(5)))));
    assert_eq!(count(&wifi, "R0"), 2);
}

#[test]
fn bound_receive_timeout_sends_no_status_request_when_nothing_came() {
    let wifi = joined_wifi(&[]);
    let mut socket = udp_server(&wifi);
    feed(&wifi, &[OK, OK, UDP_NO_DATA]);

    let result = block_on(socket.receive_timeout(&mut [0u8; 16], Duration::from_millis(0)));

    assert!(matches!(result, Ok(None)));
    assert_eq!(count(&wifi, "P?"), 0);
    // No datagram came, so the socket cannot send yet.
    let sent = wifi_sent(&wifi).len();
    let local = "0.0.0.0:8091".parse().unwrap();
    let remote = "192.168.100.101:50001".parse().unwrap();
    let result = block_on(socket.send(local, remote, b"hi"));
    assert!(matches!(result, Err(SocketError::WriteError)));
    assert_eq!(wifi_sent(&wifi).len(), sent);
}

#[test]
fn bus_timeout_on_any_command_resets_the_module() {
    let wifi = joined_wifi(&[]);
    {
        let mut adapter = block_on(wifi.adapter.lock());
        adapter.started = true;
        adapter.bus.timeout = true;
    }

    // The mock has no reply for `CS`: the bus times out.
    let result = block_on(wifi.link_up());

    assert!(matches!(result, Err(SocketError::ReadError)));
    assert!(wifi.rejoin_pending.get());
    assert!(matches!(wifi.control.try_receive(), Ok(Control::Sweep)));
    let adapter = block_on(wifi.adapter.lock());
    assert!(!adapter.joined);
    assert!(!adapter.wedge);
}

#[test]
fn bus_timeout_on_tcp_read_resets_the_module() {
    use embedded_io_async::Read as _;
    let connected = b"\r\n[TCP  RC] Connecting to 192.168.100.102\r\nOK\r\n> ";
    let wifi = joined_wifi(&[OK, OK, OK, OK, connected]);
    let mut socket = block_on(wifi.connect("192.168.100.102:8088".parse().unwrap())).unwrap();
    feed(&wifi, &[OK, OK, OK]);
    block_on(wifi.adapter.lock()).bus.timeout = true;
    let mut buf = [0u8; 16];

    // `P0`, `R1` and `R3` work, then `R0` gets no reply.
    let result = block_on(socket.read(&mut buf));

    assert!(matches!(result, Err(SocketError::ReadError)));
    assert!(wifi.rejoin_pending.get());
    assert!(!block_on(wifi.adapter.lock()).joined);
}

#[test]
fn error_reply_does_not_reset_the_module() {
    let wifi = joined_wifi(&[ERROR]);
    block_on(wifi.adapter.lock()).bus.timeout = true;

    let result = block_on(wifi.link_up());

    assert!(matches!(result, Err(SocketError::ReadError)));
    assert!(!wifi.rejoin_pending.get());
    assert!(block_on(wifi.adapter.lock()).joined);
}

#[test]
fn read_returns_end_of_stream_after_peer_close() {
    use embedded_io_async::Read as _;
    let wifi = joined_wifi(&[OK, OK, OK, OK, TCP_CONNECTED]);
    block_on(wifi.adapter.lock()).started = true;
    let mut socket = block_on(wifi.connect("192.168.100.102:8088".parse().unwrap())).unwrap();
    // Two reads: `P0`, `R1`, `R3`, then `R0` gets `-1` + `ERROR`.
    feed(&wifi, &[OK, OK, OK, ERROR, OK, OK, OK, ERROR]);
    let mut buf = [0u8; 16];

    assert_eq!(block_on(socket.read(&mut buf)).unwrap(), 0);
    assert_eq!(block_on(socket.read(&mut buf)).unwrap(), 0);

    // The socket stays open until the drop: the close sends `P0` and `P6=0`.
    feed(&wifi, &[OK, PLAIN_OK]);
    drop(socket);
    assert_eq!(within(1000, wifi.close_dropped(0)), Some(true));
    let sent = wifi_sent(&wifi);
    assert_eq!(&sent[sent.len() - 2..], ["P0=0\r\n", "P6=0\r\n"]);
}

#[test]
fn read_keeps_end_of_stream_after_one_minus_one() {
    use embedded_io_async::Read as _;
    let wifi = joined_wifi(&[OK, OK, OK, OK, TCP_CONNECTED]);
    let mut socket = block_on(wifi.connect("192.168.100.102:8088".parse().unwrap())).unwrap();
    // The module gives `-1` once after a FIN, then an empty OK.
    feed(&wifi, &[OK, OK, OK, ERROR, OK, OK, OK, PLAIN_OK]);
    let mut buf = [0u8; 16];

    assert_eq!(block_on(socket.read(&mut buf)).unwrap(), 0);
    assert_eq!(within(1000, socket.read(&mut buf)).map(Result::unwrap), Some(0));
}

#[test]
fn tcp_connect_sets_the_default_r2_on_a_slot_with_the_short_r2() {
    let wifi = joined_wifi(&[OK, OK, OK, OK, OK, TCP_CONNECTED]);
    block_on(wifi.adapter.lock()).short_r2 = 1;

    let _socket = block_on(wifi.connect("192.168.100.102:8088".parse().unwrap())).unwrap();

    let sent = wifi_sent(&wifi);
    assert_eq!(&sent[..2], ["P0=0\r\n", "R2=5000\r"]);
    assert_eq!(block_on(wifi.adapter.lock()).short_r2, 0);
}

#[test]
fn read_returns_data_then_end_of_stream() {
    use embedded_io_async::Read as _;
    let wifi = joined_wifi(&[OK, OK, OK, OK, TCP_CONNECTED]);
    let mut socket = block_on(wifi.connect("192.168.100.102:8088".parse().unwrap())).unwrap();
    let hello: &[u8] = b"\r\nhello\r\nOK\r\n> ";
    feed(&wifi, &[OK, OK, OK, hello, OK, OK, OK, ERROR]);
    let mut buf = [0u8; 16];

    let len = block_on(socket.read(&mut buf)).unwrap();
    assert_eq!(&buf[..len], b"hello");
    assert_eq!(block_on(socket.read(&mut buf)).unwrap(), 0);
}

#[test]
fn two_wedges_in_a_row_give_one_reset() {
    let wifi = EsWifi::new(Mock::default());
    wifi.set_link_check(None);
    feed(&wifi, &join_replies(JOINED));
    feed(&wifi, &join_replies(JOINED));

    let result = within(
        500,
        select(
            wifi.run("mynet", "secret", Security::Wpa2, IpConfig::Dhcp),
            async {
                Timer::after(Duration::from_millis(100)).await;
                // Task A wedges the module. Task B waits for the lock and wedges it too.
                let mut a = wifi.lock().await;
                a.wedge = true;
                let b = async {
                    wifi.lock().await.wedge = true;
                };
                embassy_futures::join::join(b, async { drop(a) }).await;
                Timer::after(Duration::from_millis(300)).await;
            },
        ),
    );

    // The first reset of `run` and one for both wedges.
    assert!(matches!(result, Some(Either::Second(()))));
    assert_eq!(block_on(wifi.adapter.lock()).bus.resets, 2);
    assert!(!wifi.rejoin_pending.get());
}

#[test]
fn a_bus_timeout_in_the_reset_or_the_join_does_not_reset_again() {
    // No reply for `MT=1`, then none for `ZP=4,0`, then none for the join commands.
    for replies in [&[][..], &[OK][..], &[OK, OK][..]] {
        let wifi = EsWifi::new(Mock { timeout: true, ..Mock::default() });
        wifi.set_link_check(Some(Duration::from_millis(50)));
        feed(&wifi, replies);

        let result = within(300, wifi.run("mynet", "secret", Security::Wpa2, IpConfig::Dhcp));

        assert!(matches!(result, Some(Err(_))));
        assert!(!wifi.rejoin_pending.get());
        assert_eq!(block_on(wifi.adapter.lock()).bus.resets, 1);
    }
}
