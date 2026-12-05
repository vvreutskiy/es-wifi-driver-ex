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
use core::net::SocketAddr;
use embedded_io_async::{Read, Write};
use embedded_nal_async::{AddrType, Dns, TcpConnect};
use es_wifi_driver::*;
use static_cell::StaticCell;

use defmt_rtt as _;
use panic_probe as _;

// The text to send, from the MESSAGE variable in .env.
const MESSAGE: &[u8] = env!("MESSAGE").as_bytes();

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

    // Check the DNS lookup (command D0).
    match network.get_host_by_name("example.com", AddrType::IPv4).await {
        Ok(ip) => info!("example.com is {}", defmt::Debug2Format(&ip)),
        Err(e) => warn!("DNS lookup failed: {:?}", e),
    }

    let target = SocketAddr::new(
        env!("TARGET_HOST").parse().unwrap(),
        env!("TARGET_PORT").parse().unwrap(),
    );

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
    connection.write_all(MESSAGE).await?;

    let mut rx = [0; 256];
    let expected = MESSAGE.len().min(rx.len());
    let mut received = 0;
    // The echo can arrive in several pieces.
    while received < expected {
        received += connection.read(&mut rx[received..expected]).await?;
    }
    if rx[..expected] == MESSAGE[..expected] {
        info!("Echo received: {} bytes", received);
    } else {
        warn!("The echo differs from the message");
    }
    Ok(())
}

#[embassy_executor::task]
async fn network_task(adapter: &'static WifiAdapter) {
    loop {
        // Set the values in the .env file. See .env.example.
        if let Err(e) = adapter.run(env!("WIFI_SSID"), env!("WIFI_PSK")).await {
            warn!("The driver stopped: {:?}", defmt::Debug2Format(&e));
        }
        Timer::after(Duration::from_secs(1)).await;
    }
}
