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
use embassy_time::{Duration, Timer};
use core::net::SocketAddr;
use embedded_io_async::{Read, Write};
use embedded_nal_async::TcpConnect;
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
type SPI = spi::Spi<'static, Async, spi::mode::Master>;
pub type WifiWake = Output<'static>;
pub type WifiReset = Output<'static>;
pub type WifiCs = Output<'static>;
pub type WifiReady = ExtiInput<'static, Async>;
pub type WifiAdapter = EsWifi<SPI, WifiCs, WifiReset, WifiWake, WifiReady>;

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

    let adapter = WifiAdapter::new(spi, cs, reset, wake, ready);
    static NETWORK: StaticCell<WifiAdapter> = StaticCell::new();
    let network = NETWORK.init(adapter);

    spawner.spawn(network_task(network).unwrap());

    // The adapter must join the network before the first connect.
    Timer::after(Duration::from_secs(40)).await;

    let target = SocketAddr::new(
        env!("TARGET_HOST").parse().unwrap(),
        env!("TARGET_PORT").parse().unwrap(),
    );

    loop {
        let mut connection = network.connect(target).await.unwrap();
        connection.write(MESSAGE).await.unwrap();
        let mut rx = [0; 256];
        let l = connection.read(&mut rx[..]).await.unwrap();
        assert_eq!(MESSAGE.len(), l);
        Timer::after(Duration::from_secs(40)).await;
    }
}

#[embassy_executor::task]
async fn network_task(adapter: &'static WifiAdapter) {
    loop {
        // Set the values in the .env file. See .env.example.
        let _ = adapter.run(env!("WIFI_SSID"), env!("WIFI_PSK")).await;
    }
}
