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

mod bus;
mod dns;
mod error;
mod fmt;
mod parser;
mod server;
mod socket;
mod socket_pool;
mod tcp;
mod tls;
mod transport;
mod udp;
mod wifi;

#[cfg(all(test, feature = "std"))]
mod tests;

pub use bus::{Bus, PinError, Pins};
pub use error::{Error, JoinError, SocketError};
pub use server::EsWifiListener;
pub use socket::EsWifiSocket;
pub use udp::{EsWifiUdpBound, EsWifiUdpSocket};

use transport::DriverState;

use {
    core::cell::Cell,
    embassy_sync::{blocking_mutex::raw::NoopRawMutex, channel::Channel},
    embassy_time::{Duration, Timer, with_timeout},
    futures_intrusive::sync::LocalMutex,
};

type DriverMutex = NoopRawMutex;

/// eS-WiFi driver.
pub struct EsWifi<B>
where
    B: Bus,
{
    pub(crate) adapter: LocalMutex<DriverState<B>>,
    pub(crate) control: Channel<DriverMutex, Control, 4>,
    /// Bit n is set when the server on socket n has been dropped and not yet stopped.
    pub(crate) stop_pending: Cell<u8>,
}

impl<B> EsWifi<B>
where
    B: Bus,
{
    /// Create a new instance of the driver.
    pub fn new(bus: B) -> Self {
        let state = DriverState::new(bus);
        Self {
            adapter: LocalMutex::new(state, true),
            control: Channel::new(),
            stop_pending: Cell::new(0),
        }
    }

    /// Open a socket. Waits until `run` has joined the network: before that, the module is not
    /// reset and the commands fail or get garbage as the reply.
    pub(crate) async fn new_socket(&self) -> Result<u8, SocketError> {
        loop {
            {
                let mut adapter = self.adapter.lock().await;
                if adapter.joined {
                    return adapter.socket().await;
                }
            }
            Timer::after(Duration::from_millis(100)).await;
        }
    }

    pub(crate) async fn reset(&self, ssid: &str, psk: &str) -> Result<(), Error<B::Error>> {
        let mut adapter = self.adapter.lock().await;
        adapter.start().await.map_err(Error::Bus)?;
        debug!("Joining Wi-Fi network...");
        adapter.join_wep(ssid, psk).await.map_err(Error::Join)?;
        debug!("Wi-Fi network joined");
        adapter.joined = true;
        Ok(())
    }

    /// Return `true` when the module is connected to the Wi-Fi network (command `CS`).
    ///
    /// The module sends no message when the link is lost, so poll this function to detect it,
    /// then call [`EsWifi::rejoin`].
    ///
    /// The errors are [`SocketError`], like the other socket calls, so that the type has no bus
    /// parameter: `ReadError` when the command fails. A failed command is not "disconnected".
    pub async fn link_up(&self) -> Result<bool, SocketError> {
        self.adapter.lock().await.link_up().await
    }

    /// Return the signal strength in dB (command `CR`), or `None` when no access point is
    /// associated. Returns `ReadError` when the command fails.
    pub async fn rssi(&self) -> Result<Option<i16>, SocketError> {
        self.adapter.lock().await.rssi().await
    }

    /// Return the firmware and module information (command `I?`). Waits until `run` has
    /// joined the network: before that, the module is not reset. Returns `ReadError` when
    /// the command fails or the reply has a bad format.
    pub async fn app_info(&self) -> Result<AppInfo, SocketError> {
        loop {
            {
                let mut adapter = self.adapter.lock().await;
                if adapter.joined {
                    return adapter.app_info().await;
                }
            }
            Timer::after(Duration::from_millis(100)).await;
        }
    }

    /// Return the system settings (command `Z?`). Waits until `run` has joined the network:
    /// before that, the module is not reset. Returns `ReadError` when the command fails or
    /// the reply has a bad format.
    pub async fn system_settings(&self) -> Result<SystemSettings, SocketError> {
        loop {
            {
                let mut adapter = self.adapter.lock().await;
                if adapter.joined {
                    return adapter.system_settings().await;
                }
            }
            Timer::after(Duration::from_millis(100)).await;
        }
    }

    /// Leave the Wi-Fi network (command `CD`). Returns `CloseError` when the command fails.
    ///
    /// Listeners return `AcceptError` after this call, and `listen` waits until the network
    /// is joined again. Open client sockets are not closed by the driver: do not use them.
    /// The driver stays off the network until you call [`EsWifi::rejoin`].
    pub async fn disconnect(&self) -> Result<(), SocketError> {
        self.adapter.lock().await.disconnect().await
    }

    /// Ask `run` to reset the module and join the network again, for example after
    /// [`EsWifi::disconnect`] or a lost link. Returns before the join is done: `listen` waits
    /// for it. When the join fails, `run` returns the error.
    pub async fn rejoin(&self) {
        self.control.send(Control::Rejoin).await;
    }

    /// Run driver stack
    pub async fn run(&self, ssid: &str, psk: &str) -> Result<(), Error<B::Error>> {
        self.reset(ssid, psk).await?;
        loop {
            match self.control.receive().await {
                Control::Rejoin => self.reset(ssid, psk).await?,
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

/// The reply of the `I?` command. Each text field has a maximum of 32 bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppInfo {
    /// Product ID, for example `ISM43362-M3G-L44-SPI`.
    pub product_id: heapless::String<32>,
    /// Firmware revision, for example `C3.5.2.5.STM`.
    pub firmware: heapless::String<32>,
    /// API revision.
    pub api: heapless::String<32>,
    /// IP stack revision.
    pub stack: heapless::String<32>,
    /// RTOS revision.
    pub rtos: heapless::String<32>,
    /// CPU clock in Hz.
    pub cpu_clock_hz: u32,
    /// Product name, set with the `ZN` command. It can contain spaces.
    pub product_name: heapless::String<32>,
}

/// The reply of the `Z?` command. The numbers are raw values: the manual does not give
/// their meanings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemSettings {
    /// Configuration, for example `1`.
    pub configuration: u8,
    /// WPS pin (`Z7`), as text: it can start with zeros.
    pub wps_pin: heapless::String<8>,
    /// Two reserved fields, for example `0000`. The manual shows only one.
    pub reserved: [heapless::String<8>; 2],
    /// MAC address (`Z4`, `Z5`).
    pub mac: [u8; 6],
    /// Access point IP address (`Z6`).
    pub ap_ip: core::net::Ipv4Addr,
    /// Power save mode.
    pub power_save_mode: u8,
    /// Radio mode.
    pub radio_mode: u8,
    /// Current beacon.
    pub current_beacon: u16,
    /// Previous beacon.
    pub previous_beacon: u16,
    /// Product name, set with the `ZN` command. It can contain spaces.
    pub product_name: heapless::String<32>,
}

pub(crate) enum Control {
    Close(u8),
    StopServer,
    Rejoin,
}
