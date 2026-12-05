#![cfg_attr(not(feature = "std"), no_std)]
#![doc = include_str!("../README.md")]
#![warn(missing_docs)]

// Defined before the modules, so that every module can use it.
macro_rules! command {
    ($size:tt, $($arg:tt)*) => ({
        use core::fmt::Write as _;
        let mut c = heapless::String::<$size>::new();
        write!(c, $($arg)*).unwrap();
        c.push('\x0D').unwrap();
        c
    })
}

mod error;
mod fmt;
mod parser;
mod server;
mod socket;
mod socket_pool;
mod tcp;
mod transport;
mod wifi;

pub use error::{Error, JoinError, SocketError};
pub use server::EsWifiListener;
pub use socket::EsWifiSocket;

use transport::DriverState;

use embedded_hal::digital::{InputPin, OutputPin};

use {
    core::cell::Cell,
    embassy_sync::{blocking_mutex::raw::NoopRawMutex, channel::Channel},
    embassy_time::{Duration, Timer, with_timeout},
    embedded_hal_async::{digital::Wait, spi::*},
    futures_intrusive::sync::LocalMutex,
};

type DriverMutex = NoopRawMutex;

/// eS-WiFi driver.
pub struct EsWifi<SPI, CS, RESET, WAKEUP, READY>
where
    SPI: SpiBus<u8>,
    CS: OutputPin,
    RESET: OutputPin,
    WAKEUP: OutputPin,
    READY: InputPin + Wait,
{
    pub(crate) adapter: LocalMutex<DriverState<SPI, CS, RESET, WAKEUP, READY>>,
    pub(crate) control: Channel<DriverMutex, Control, 4>,
    /// Bit n is set when the server on socket n has been dropped and not yet stopped.
    pub(crate) stop_pending: Cell<u8>,
}

impl<SPI, CS, RESET, WAKEUP, READY> EsWifi<SPI, CS, RESET, WAKEUP, READY>
where
    SPI: SpiBus<u8>,
    CS: OutputPin,
    RESET: OutputPin,
    WAKEUP: OutputPin,
    READY: InputPin + Wait,
{
    /// Create a new instance of the driver.
    pub fn new(spi: SPI, cs: CS, reset: RESET, wakeup: WAKEUP, ready: READY) -> Self {
        let state = DriverState::new(spi, cs, reset, wakeup, ready);
        Self {
            adapter: LocalMutex::new(state, true),
            control: Channel::new(),
            stop_pending: Cell::new(0),
        }
    }

    pub(crate) async fn new_socket(&self) -> Result<u8, SocketError> {
        let mut adapter = self.adapter.lock().await;
        let handle = adapter.socket().await?;
        Ok(handle)
    }

    pub(crate) async fn reset(
        &self,
        ssid: &str,
        psk: &str,
    ) -> Result<(), Error<SPI::Error, CS::Error, RESET::Error, READY::Error>> {
        let mut adapter = self.adapter.lock().await;
        adapter.start().await?;
        debug!("Joining WiFi network...");
        adapter.join_wep(ssid, psk).await.map_err(Error::Join)?;
        debug!("WiFi network joined");
        adapter.joined = true;
        Ok(())
    }

    /// Run driver stack
    pub async fn run(
        &self,
        ssid: &str,
        psk: &str,
    ) -> Result<(), Error<SPI::Error, CS::Error, RESET::Error, READY::Error>> {
        self.reset(ssid, psk).await?;
        loop {
            match self.control.receive().await {
                Control::StopServer => {
                    let mut adapter = self.adapter.lock().await;
                    self.stop_servers(&mut adapter).await;
                }
                Control::Close(id) => {
                    let mut retries = 3;
                    while retries > 0 {
                        let mut adapter = self.adapter.lock().await;
                        match with_timeout(Duration::from_secs(10), adapter.close(id)).await {
                            Ok(r) => {
                                if let Err(e) = r {
                                    warn!("Error closing connection {}: {:?}", id, e);
                                    Timer::after(Duration::from_millis(50)).await;
                                    retries -= 1;
                                } else {
                                    break;
                                }
                            }
                            Err(_) => {
                                warn!("Timed out closing connection");
                                Timer::after(Duration::from_millis(50)).await;
                                retries -= 1;
                            }
                        }
                    }
                    // Resetting adapter to get it out of the bad state.
                    if retries == 0 {
                        self.reset(ssid, psk).await?;
                    }
                }
            }
        }
    }
}

pub(crate) enum Control {
    Close(u8),
    StopServer,
}
