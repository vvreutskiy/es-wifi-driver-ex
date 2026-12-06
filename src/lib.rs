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
    /// The `PY` value, in ms, that new sockets start with.
    pub(crate) write_timeout_ms: Cell<u16>,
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
            write_timeout_ms: Cell::new(transport::PY_DEFAULT_MS),
        }
    }

    /// Set the write timeout of the sockets that are opened after this call (TCP, TLS and the
    /// clients of a listener). See [`EsWifiSocket::set_write_timeout`]. The default is 10 s.
    pub fn set_write_timeout(&self, timeout: Duration) {
        self.write_timeout_ms
            .set(transport::write_timeout_ms(timeout));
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

    pub(crate) async fn reset(
        &self,
        ssid: &str,
        psk: &str,
        security: Security,
    ) -> Result<(), Error<B::Error>> {
        self.adapter
            .lock()
            .await
            .start()
            .await
            .map_err(Error::Bus)?;
        // Two locks, not one: a scan that waits during `start` runs before the join.
        let mut adapter = self.adapter.lock().await;
        debug!("Joining Wi-Fi network...");
        adapter
            .join(ssid, psk, security)
            .await
            .map_err(Error::Join)?;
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

    /// Return the UTC time in seconds since 1970-01-01 (command `GT`), at the time of the call
    /// (pair it with an `Instant` if you keep it), or `None` while the module has no time from
    /// the internet (the module then sends its uptime in seconds). On the test network the time
    /// was there at the first call after the join. Waits until `run` has joined the network,
    /// also after [`EsWifi::disconnect`], until [`EsWifi::rejoin`]. Takes up to about 0.1 s. Returns `ReadError` when
    /// the command fails or the reply has a bad format.
    ///
    /// Do not drop the future: the reply stays in the module and corrupts the next command.
    pub async fn utc_time(&self) -> Result<Option<u64>, SocketError> {
        loop {
            {
                let mut adapter = self.adapter.lock().await;
                if adapter.joined {
                    return adapter.utc_time().await;
                }
            }
            Timer::after(Duration::from_millis(100)).await;
        }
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

    /// Scan for access points (command `F0`). Returns the 10 strongest, in no fixed order, and
    /// an empty list when the module finds none. A scan takes about 2 s.
    ///
    /// Works at any time after `run` has reset the module: before the join, after a failed
    /// join, and after [`EsWifi::disconnect`]. Waits while a join attempt runs (up to about
    /// 10 s), and for ever when `run` is not called. Other sockets wait while a scan runs. A
    /// reply of more than 2560 bytes (about 28 access points) is cut after its last complete
    /// line: a strong access point in the cut part is missing. Returns `ReadError` when the
    /// command fails or the reply has a bad format.
    ///
    /// Do not drop the future: the reply stays in the module and corrupts the next command.
    pub async fn scan(&self) -> Result<heapless::Vec<AccessPoint, MAX_ACCESS_POINTS>, SocketError> {
        loop {
            {
                let mut adapter = self.adapter.lock().await;
                if adapter.started {
                    return adapter.scan().await;
                }
            }
            Timer::after(Duration::from_millis(100)).await;
        }
    }

    /// Ping a host once (commands `T1` to `T3`, `T0`) and return the round-trip time. Waits
    /// until `run` has joined the network, also after [`EsWifi::disconnect`], until
    /// [`EsWifi::rejoin`].
    ///
    /// Returns `Timeout` when the host does not answer (after about 1 s). The first ping to a
    /// host can time out when the module has no address of it yet: ping again. Returns
    /// `ReadError` when a command fails or the reply has a bad format. Other sockets wait while
    /// a ping runs.
    ///
    /// Do not drop the future: the reply stays in the module and corrupts the next command.
    pub async fn ping(&self, host: core::net::Ipv4Addr) -> Result<Duration, SocketError> {
        loop {
            {
                let mut adapter = self.adapter.lock().await;
                if adapter.joined {
                    return adapter.ping(host).await;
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

    /// Reset the module, join the network with `security`, and run the driver. Returns when a
    /// join fails.
    pub async fn run(
        &self,
        ssid: &str,
        psk: &str,
        security: Security,
    ) -> Result<(), Error<B::Error>> {
        self.reset(ssid, psk, security).await?;
        loop {
            match self.control.receive().await {
                Control::Rejoin => self.reset(ssid, psk, security).await?,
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
                        // The module is in a bad state: a queued scan must wait for the reset.
                        if retries == 0 {
                            adapter.started = false;
                        }
                    }
                    // Resetting adapter to get it out of the bad state.
                    if retries == 0 {
                        self.reset(ssid, psk, security).await?;
                    }
                }
            }
        }
    }
}

/// The Wi-Fi security mode of the join (command `C3`, table 4.2 of the manual).
///
/// On a WPA2 AES network, `Wpa2` and `WpaWpa2` join; `Wpa`, `Wpa2Tkip`, `Wep` and `Open` do not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Security {
    /// No security (`C3=0`). The password is not sent. Not checked on a network.
    Open = 0,
    /// WEP (`C3=1`). Not checked on a network. The driver does not check the key format.
    Wep = 1,
    /// WPA with TKIP (`C3=2`).
    Wpa = 2,
    /// WPA2 with AES (`C3=3`).
    Wpa2 = 3,
    /// WPA or WPA2 (`C3=4`). The driver sent only this before.
    WpaWpa2 = 4,
    /// WPA2 with TKIP (`C3=5`).
    Wpa2Tkip = 5,
}

/// The maximum number of access points that [`EsWifi::scan`] returns.
pub const MAX_ACCESS_POINTS: usize = 10;

/// One access point in the reply of `F0`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessPoint {
    /// SSID, up to 32 bytes. Empty for a hidden network.
    pub ssid: heapless::String<32>,
    /// BSSID (the MAC address of the access point).
    pub bssid: [u8; 6],
    /// Signal strength in dBm, for example -51.
    pub rssi: i16,
    /// Channel, 1 to 14.
    pub channel: u8,
    /// Security as the module writes it, for example `WPA2 AES`, `WPA2 Mixed` or `Open`.
    pub security: heapless::String<24>,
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
