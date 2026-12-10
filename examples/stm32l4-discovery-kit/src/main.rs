#![no_std]
#![no_main]

use embassy_stm32::{
    bind_interrupts, dma,
    exti::{self, ExtiInput},
    gpio::{Level, Output, Pull, Speed},
    mode::Async,
    peripherals::{DMA2_CH1, DMA2_CH2},
    spi,
    time::Hertz,
};
use defmt::{info, warn};
use embassy_time::{Duration, Instant, Timer, with_timeout};
use core::net::{IpAddr, SocketAddr, SocketAddrV4};
use embedded_io_async::{Read, Write};
use embedded_nal_async::{AddrType, ConnectedUdp, Dns, TcpConnect, UdpStack, UnconnectedUdp};
use es_wifi_driver_ex::*;
use static_cell::StaticCell;

use defmt_rtt as _;
use panic_probe as _;

// The text to send, from the MESSAGE variable in .env.
const MESSAGE: &[u8] = env!("MESSAGE").as_bytes();

// The port of the UDP echo server on TARGET_HOST. Without it, the UDP check does not run.
const UDP_PORT: Option<&str> = option_env!("UDP_PORT");
// The board listens on this UDP port, and sends back each datagram that it gets.
const UDP_BIND_PORT: u16 = 8091;

// A TLS echo server (IPv4 address and port). Without TLS_HOST, the TLS check does not run.
const TLS_HOST: Option<&str> = option_env!("TLS_HOST");
const TLS_PORT: Option<&str> = option_env!("TLS_PORT");
// When set and not empty, tls/* is written to the module flash (certificate set 3). Flash wears:
// set it once, then remove it.
const TLS_WRITE_CERTS: Option<&str> = option_env!("TLS_WRITE_CERTS");
// An MQTT broker (IPv4 address, plain TCP; the port defaults to 1883). Without MQTT_HOST, the
// MQTT check does not run. MQTT_USER and MQTT_PASSWORD turn the login on when they are not
// empty. The example never logs them.
const MQTT_HOST: Option<&str> = option_env!("MQTT_HOST");
const MQTT_PORT: Option<&str> = option_env!("MQTT_PORT");
const MQTT_USER: Option<&str> = option_env!("MQTT_USER");
const MQTT_PASSWORD: Option<&str> = option_env!("MQTT_PASSWORD");
// Dummy files for this example only. The module needs a client certificate and an RSA client
// key to check the server; the server does not have to check them.
const TLS_CA: &[u8] = include_bytes!("../tls/ca.pem");
const TLS_CERT: &[u8] = include_bytes!("../tls/client.pem");
const TLS_KEY: &[u8] = include_bytes!("../tls/client.key");

bind_interrupts!(struct Irqs {
    DMA2_CHANNEL1 => dma::InterruptHandler<DMA2_CH1>;
    DMA2_CHANNEL2 => dma::InterruptHandler<DMA2_CH2>;
    EXTI1 => exti::InterruptHandler<embassy_stm32::interrupt::typelevel::EXTI1>;
});

// Makes it simpler to use the type:
type Spi = spi::Spi<'static, Async, spi::mode::Master>;
pub type WifiWake = Output<'static>;
pub type WifiReset = Output<'static>;
pub type WifiCs = Output<'static>;
pub type WifiReady = ExtiInput<'static, Async>;
pub type WifiAdapter = EsWifi<Pins<Spi, WifiCs, WifiReset, WifiWake, WifiReady>>;

#[embassy_executor::main]
async fn main(spawner: embassy_executor::Spawner) {
    let p = embassy_stm32::init(Default::default());
    let mut spi_config = spi::Config::default();
    spi_config.frequency = Hertz(4_000_000);
    let spi = spi::Spi::new(
        p.SPI3,
        p.PC10,
        p.PC12,
        p.PC11,
        p.DMA2_CH2,
        p.DMA2_CH1,
        Irqs,
        spi_config,
    );

    let _boot = Output::new(p.PB12, Level::Low, Speed::VeryHigh);
    let wake = Output::new(p.PB13, Level::Low, Speed::VeryHigh);
    let reset = Output::new(p.PE8, Level::Low, Speed::VeryHigh);
    let cs = Output::new(p.PE0, Level::High, Speed::VeryHigh);
    let ready = ExtiInput::new(p.PE1, p.EXTI1, Pull::Up, Irqs);

    let adapter = WifiAdapter::new(Pins::new(spi, cs, reset, wake, ready));
    static NETWORK: StaticCell<WifiAdapter> = StaticCell::new();
    let network = NETWORK.init(adapter);
    // A write that the server does not take fails after 5 s (command PY), not after 10 s.
    network.set_write_timeout(Duration::from_secs(5));

    spawner.spawn(network_task(network).unwrap());

    // Scan channels 1 to 11 one at a time (commands F3 and F0). This works before the join. A
    // scan of all channels at once hangs the module when about 25 access points are in range.
    match network.scan_all_channels().await {
        Ok(aps) => {
            info!("Scan: {} access points", aps.len());
            for ap in &aps {
                info!(
                    "  {} {} dBm, channel {}, {}",
                    ap.ssid.as_str(),
                    ap.rssi,
                    ap.channel,
                    ap.security.as_str()
                );
            }
        }
        Err(e) => warn!("Scan failed: {:?}", e),
    }

    // The MAC address (command Z5). This works before the join.
    match network.mac().await {
        Ok(mac) => info!("MAC: {:02x}", mac),
        Err(e) => warn!("Cannot read the MAC address: {:?}", e),
    }

    match network.app_info().await {
        Ok(info) => info!(
            "Module: {} {} (api {}, stack {}, rtos {}) {} Hz, {}",
            info.product_id.as_str(),
            info.firmware.as_str(),
            info.api.as_str(),
            info.stack.as_str(),
            info.rtos.as_str(),
            info.cpu_clock_hz,
            info.product_name.as_str()
        ),
        Err(e) => warn!("Cannot read the module information: {:?}", e),
    }

    // The IP settings (command C?). The driver does not return the password.
    match network.network_info().await {
        Ok(n) => info!(
            "Network: dhcp {}, ip {}, mask {}, gateway {}, dns {} {}, joined {}",
            n.dhcp,
            defmt::Debug2Format(&n.ip),
            defmt::Debug2Format(&n.netmask),
            defmt::Debug2Format(&n.gateway),
            defmt::Debug2Format(&n.dns1),
            defmt::Debug2Format(&n.dns2),
            n.joined
        ),
        Err(e) => warn!("Cannot read the network information: {:?}", e),
    }

    // Check the DNS lookup (command D0).
    match network.get_host_by_name("example.com", AddrType::IPv4).await {
        Ok(ip) => info!("example.com is {}", defmt::Debug2Format(&ip)),
        Err(e) => warn!("DNS lookup failed: {:?}", e),
    }

    // Check the TLS client once. A failure is not fatal.
    if let Some(host) = TLS_HOST.filter(|h| !h.is_empty()) {
        // A closed port hangs the module for 10 s: skip the check when the port is wrong.
        match (host.parse(), TLS_PORT.and_then(|p| p.parse().ok())) {
            (Ok(ip), Some(port)) => {
                if let Err(e) = tls_echo(network, SocketAddr::new(ip, port)).await {
                    warn!("TLS check failed: {:?}", e);
                }
            }
            _ => warn!("TLS check skipped: TLS_HOST and TLS_PORT must be an IPv4 address and a port"),
        }
    }

    // Check the MQTT client once. A failure is not fatal.
    if let Some(host) = MQTT_HOST.filter(|h| !h.is_empty()) {
        let port = MQTT_PORT.filter(|p| !p.is_empty()).map_or(Some(1883), |p| p.parse().ok());
        match (host.parse(), port) {
            (Ok(ip), Some(port)) => {
                if let Err(e) = mqtt_check(network, SocketAddrV4::new(ip, port)).await {
                    warn!("MQTT check failed: {:?}", e);
                }
            }
            _ => warn!("MQTT check skipped: MQTT_HOST must be an IPv4 address and MQTT_PORT a port"),
        }
    }

    let target = SocketAddr::new(
        env!("TARGET_HOST").parse().unwrap(),
        env!("TARGET_PORT").parse().unwrap(),
    );

    // Ping the echo host once (commands T1 to T3, T0).
    if let IpAddr::V4(ip) = target.ip() {
        match network.ping(ip).await {
            Ok(t) => info!("Ping {}: {} ms", defmt::Debug2Format(&ip), t.as_millis()),
            Err(e) => warn!("Ping failed: {:?}", e),
        }
    }

    // The UTC time (command GT). The module gets it from the internet.
    match network.utc_time().await {
        Ok(Some(secs)) => info!("UTC time: {} s since 1970", secs),
        Ok(None) => info!("UTC time: not known yet"),
        Err(e) => warn!("Cannot read the UTC time: {:?}", e),
    }

    if let Some(port) = UDP_PORT.filter(|p| !p.is_empty()) {
        let target = SocketAddr::new(target.ip(), port.parse().unwrap());
        // `network` is a `&'static mut`, and `UdpStack` is for `&EsWifi`: the task takes a
        // `&'static WifiAdapter`, and the UDP calls are in functions with that type.
        spawner.spawn(udp_task(network, target).unwrap());
    }

    loop {
        // An error is not fatal: the driver can join the network again. Try again.
        if let Err(e) = exchange(network, target).await {
            warn!("Exchange failed: {:?}", e);
        }
        Timer::after(Duration::from_secs(1)).await;
    }
}

/// Connect, send the message, and read the echo.
async fn exchange(network: &WifiAdapter, target: SocketAddr) -> Result<(), SocketError> {
    let mut connection = network.connect(target).await?;
    match echo(&mut connection).await? {
        Some(received) => info!("Echo received: {} bytes", received),
        None => warn!("The echo differs from the message"),
    }
    Ok(())
}

/// Send the message and read the echo. Returns the size of the echo, or `None` when it differs.
async fn echo(connection: &mut EsWifiSocket<'_, impl Bus>) -> Result<Option<usize>, SocketError> {
    connection.write_all(MESSAGE).await?;

    let mut rx = [0; 256];
    let expected = MESSAGE.len().min(rx.len());
    let mut received = 0;
    // The echo can arrive in several pieces.
    while received < expected {
        match connection.read(&mut rx[received..expected]).await? {
            0 => return Err(SocketError::SocketClosed), // The peer closed before the full echo.
            n => received += n,
        }
    }
    Ok((rx[..expected] == MESSAGE[..expected]).then_some(received))
}

/// Connect with TLS, send the message, and read the echo. The module checks the server against
/// the CA in `tls/ca.pem`.
async fn tls_echo(network: &WifiAdapter, target: SocketAddr) -> Result<(), SocketError> {
    if TLS_WRITE_CERTS.is_some_and(|v| !v.is_empty()) {
        network
            .set_tls_credentials(TLS_CA, TLS_CERT, TLS_KEY)
            .await?;
        info!("TLS credentials written to certificate set 3");
    }
    let mut connection = network.tls_connect(target).await?;
    // The read waits for ever when the server does not echo. Give up after 10 s. Dropping the
    // read can leave a reply in the module, which can corrupt the next command: use this for a
    // check only, and fix the server when it happens.
    match with_timeout(Duration::from_secs(10), echo(&mut connection)).await {
        Ok(Ok(Some(received))) => info!("TLS echo received: {} bytes", received),
        Ok(Ok(None)) => warn!("The TLS echo differs from the message"),
        Ok(Err(e)) => return Err(e),
        Err(_) => warn!("No TLS echo within 10 s: is the server an echo server?"),
    }
    Ok(())
}

/// Connect to the broker and subscribe to `es/in`. Publish two messages, then poll for 20 s: send
/// a message to `es/in` from another host to see it here. The module has one MQTT client, so a
/// second connect gives `OpenError`. Do not log the user or the password.
async fn mqtt_check(network: &WifiAdapter, broker: SocketAddrV4) -> Result<(), SocketError> {
    let user = MQTT_USER.filter(|u| !u.is_empty());
    let config = MqttConfig {
        client_id: "eswifi01",
        keep_alive_secs: 60,
        subscribe: &["es/in"],
        user,
        password: MQTT_PASSWORD.filter(|p| !p.is_empty()),
    };
    info!(
        "MQTT connect to {}, login {}",
        defmt::Debug2Format(&broker),
        user.is_some()
    );
    let mut session = network.mqtt_connect(broker, &config).await?;
    match network.mqtt_connect(broker, &config).await {
        Err(e) => info!("A second MQTT connect failed, as expected: {:?}", e),
        Ok(_) => warn!("A second MQTT connect worked: it must not"),
    }
    session.publish("es/out", MESSAGE).await?;
    session.publish("es/other", MESSAGE).await?;
    let mut rx = [0; 256];
    let end = Instant::now() + Duration::from_secs(20);
    while Instant::now() < end {
        if let Some(len) = session.receive_into(&mut rx).await? {
            info!("MQTT message: {} bytes {=[u8]:a}", len, &rx[..len.min(rx.len())]);
        }
        Timer::after(Duration::from_millis(200)).await;
    }
    session.publish("es/out", b"bye").await?;
    drop(session);
    info!("MQTT session closed");
    Ok(())
}

/// A UDP check. `UdpStack::connect(&network, ..)` is UDP: `network.connect(..)` is TCP.
/// Three echoes with the echo server, then the board waits for datagrams and sends them back.
#[embassy_executor::task]
async fn udp_task(network: &'static WifiAdapter, target: SocketAddr) {
    for _ in 0..3 {
        if let Err(e) = udp_echo(network, target).await {
            warn!("UDP echo failed: {:?}", e);
        }
        Timer::after(Duration::from_secs(1)).await;
    }
    loop {
        if let Err(e) = udp_serve(network).await {
            warn!("UDP server failed: {:?}", e);
        }
        Timer::after(Duration::from_secs(5)).await;
    }
}

/// Send the message from a connected socket and read the echo. This waits for ever when the
/// echo is lost: do not drop the future, because that can cut a command to the module.
async fn udp_echo(network: &'static WifiAdapter, target: SocketAddr) -> Result<(), SocketError> {
    let (local, mut socket) = UdpStack::connect(&network, target).await?;
    socket.send(MESSAGE).await?;
    let mut rx = [0; 128];
    let len = socket.receive_into(&mut rx).await?;
    let kept = len.min(rx.len());
    if len == MESSAGE.len() && rx[..kept] == MESSAGE[..kept] {
        info!(
            "UDP echo received: {} bytes, local {}",
            len,
            defmt::Debug2Format(&local)
        );
    } else {
        warn!("The UDP echo differs from the message");
    }
    Ok(())
}

/// Bind a port and send each datagram back to its sender. A bound socket can send only after
/// it has received a datagram, so the loop receives first.
async fn udp_serve(network: &'static WifiAdapter) -> Result<(), SocketError> {
    let (local, mut socket) =
        UdpStack::bind_single(&network, SocketAddr::from(([0, 0, 0, 0], UDP_BIND_PORT))).await?;
    info!("UDP server on {}", defmt::Debug2Format(&local));
    let mut rx = [0; 128];
    loop {
        let (len, local, sender) = socket.receive_into(&mut rx).await?;
        info!(
            "UDP datagram: {} bytes from {}",
            len,
            defmt::Debug2Format(&sender)
        );
        socket.send(local, sender, &rx[..len.min(rx.len())]).await?;
    }
}

#[embassy_executor::task]
async fn network_task(adapter: &'static WifiAdapter) {
    loop {
        // Set the values in the .env file. See .env.example.
        // The C3 number from WIFI_SECURITY; without it, WPA or WPA2.
        let security = match option_env!("WIFI_SECURITY") {
            None | Some("") => Security::WpaWpa2,
            Some("0") => Security::Open,
            Some("1") => Security::Wep,
            Some("2") => Security::Wpa,
            Some("3") => Security::Wpa2,
            Some("4") => Security::WpaWpa2,
            Some("5") => Security::Wpa2Tkip,
            Some(_) => panic!("WIFI_SECURITY must be 0 to 5"),
        };
        // The static IP from WIFI_STATIC_IP and the three values with it; without it, DHCP.
        let ip_config = match option_env!("WIFI_STATIC_IP").filter(|s| !s.is_empty()) {
            None => IpConfig::Dhcp,
            Some(ip) => {
                let addr = |v: Option<&str>, name| v.unwrap_or("").parse().expect(name);
                IpConfig::Static(StaticIp {
                    ip: ip.parse().expect("WIFI_STATIC_IP"),
                    netmask: addr(option_env!("WIFI_NETMASK"), "WIFI_NETMASK"),
                    gateway: addr(option_env!("WIFI_GATEWAY"), "WIFI_GATEWAY"),
                    dns1: addr(option_env!("WIFI_DNS"), "WIFI_DNS"),
                    // A second server: the module sends one query per lookup and no retry.
                    dns2: option_env!("WIFI_DNS2").filter(|s| !s.is_empty()).map(|s| s.parse().expect("WIFI_DNS2")),
                })
            }
        };
        if let Err(e) = adapter
            .run(env!("WIFI_SSID"), env!("WIFI_PSK"), security, ip_config)
            .await
        {
            warn!("The driver stopped: {:?}", defmt::Debug2Format(&e));
        }
        Timer::after(Duration::from_secs(1)).await;
    }
}
