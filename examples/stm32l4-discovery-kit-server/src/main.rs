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
use embassy_time::{Duration, Timer};
use embedded_io_async::{Read, Write};
use embedded_nal_async::{AddrType, Dns};



use es_wifi_driver_ex::*;
use static_cell::StaticCell;

use defmt_rtt as _;
use panic_probe as _;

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

    spawner.spawn(network_task(network).unwrap());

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

    let port: u16 = env!("LISTEN_PORT").parse().unwrap();
    loop {
        // The server stops when the listener is dropped.
        let mut listener = match network.listen(port).await {
            Ok(listener) => listener,
            Err(e) => {
                warn!("Cannot listen: {:?}", e);
                Timer::after(Duration::from_secs(1)).await;
                continue;
            }
        };
        info!("Listening on port {}", port);
        // Check the DNS lookup (command D0). It also sets the remote IP of the selected
        // socket: no "Client connected" line must follow.
        match network.get_host_by_name("example.com", AddrType::IPv4).await {
            Ok(ip) => info!("example.com is {}", defmt::Debug2Format(&ip)),
            Err(e) => warn!("DNS lookup failed: {:?}", e),
        }
        loop {
            match listener.accept(Duration::from_secs(60)).await {
                Ok((mut socket, peer)) => {
                    info!("Client connected: {}", defmt::Debug2Format(&peer));
                    let mut buf = [0; 256];
                    // The read fails when the client has gone.
                    while let Ok(n) = socket.read(&mut buf).await {
                        // 0: the client closed the connection.
                        if n == 0 || socket.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                    info!("Client disconnected");
                }
                Err(SocketError::Timeout) => {}
                Err(_) => {
                    info!("Server lost, listening again");
                    break;
                }
            }
        }
    }
}

#[embassy_executor::task]
async fn network_task(adapter: &'static WifiAdapter) {
    loop {
        // Set the values in the .env file. See .env.example.
        // Change the security type for another network.
        let security = Security::WpaWpa2;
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
        // With AP_SSID the board is an access point (WPA2) at 192.168.10.1. The station values
        // above are then not used, but the build still needs WIFI_SSID and WIFI_PSK.
        let result = match option_env!("AP_SSID").filter(|s| !s.is_empty()) {
            Some(ssid) => {
                adapter
                    .run_ap(ApConfig {
                        ssid,
                        // AP_KEY is needed only when AP_SSID is set.
                        #[allow(clippy::option_env_unwrap)]
                        key: option_env!("AP_KEY").expect("AP_KEY"),
                        channel: option_env!("AP_CHANNEL").unwrap_or("6").parse().expect("AP_CHANNEL"),
                    })
                    .await
            }
            None => {
                adapter
                    .run(env!("WIFI_SSID"), env!("WIFI_PSK"), security, ip_config)
                    .await
            }
        };
        if let Err(e) = result {
            warn!("The driver stopped: {:?}", defmt::Debug2Format(&e));
        }
        Timer::after(Duration::from_secs(1)).await;
    }
}
