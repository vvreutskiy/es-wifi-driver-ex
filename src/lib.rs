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
mod mqtt;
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
pub use mqtt::{EsWifiMqtt, MqttConfig};
pub use server::EsWifiListener;
pub use socket::EsWifiSocket;
pub use udp::{EsWifiUdpBound, EsWifiUdpSocket};

use transport::DriverState;

use {
    core::cell::Cell,
    embassy_sync::{blocking_mutex::raw::NoopRawMutex, channel::Channel},
    embassy_time::{Duration, Instant, Timer, with_deadline, with_timeout},
    futures_intrusive::sync::{LocalMutex, LocalMutexGuard},
};

type DriverMutex = NoopRawMutex;

/// The adapter lock. When the bus timed out (`wedge`), the drop wakes `run` to reset the module.
pub(crate) struct Guard<'a, B: Bus> {
    guard: LocalMutexGuard<'a, DriverState<B>>,
    wifi: &'a EsWifi<B>,
}

impl<B: Bus> core::ops::Deref for Guard<'_, B> {
    type Target = DriverState<B>;

    fn deref(&self) -> &DriverState<B> {
        &self.guard
    }
}

impl<B: Bus> core::ops::DerefMut for Guard<'_, B> {
    fn deref_mut(&mut self) -> &mut DriverState<B> {
        &mut self.guard
    }
}

impl<B: Bus> Drop for Guard<'_, B> {
    fn drop(&mut self) {
        if let Some(h) = self.guard.cut.take() {
            // Open -> HalfClosed -> Closed
            self.guard.socket_pool.close(h);
            self.guard.socket_pool.close(h);
            self.guard.wedge = true;
        }
        // Clear the flag: a task that waits for the lock must not reset the module again.
        if core::mem::take(&mut self.guard.wedge) {
            self.wifi.wedged(&mut self.guard);
        }
    }
}

/// eS-WiFi driver.
pub struct EsWifi<B>
where
    B: Bus,
{
    pub(crate) adapter: LocalMutex<DriverState<B>>,
    /// Only `run` receives from it: a wake is lost when it is full, and the pending bits cover that.
    pub(crate) control: Channel<DriverMutex, Control, 4>,
    /// Bit n is set when the server on socket n has been dropped and not yet stopped.
    pub(crate) stop_pending: Cell<u8>,
    /// Bit n is set when the client on socket n has been dropped and not yet closed.
    pub(crate) close_pending: Cell<u8>,
    /// `rejoin` or a wedge asked `run` to reset the module and join again.
    pub(crate) rejoin_pending: Cell<bool>,
    /// The `PY` value, in ms, that new sockets start with.
    pub(crate) write_timeout_ms: Cell<u16>,
    /// An `EsWifiMqtt` exists. The module has one MQTT client.
    pub(crate) mqtt_owned: Cell<bool>,
    /// The `CB` value of the next join.
    pub(crate) join_retries: Cell<u8>,
    /// Send `CC=2` at each join.
    pub(crate) auto_connect: Cell<bool>,
    /// The time between two link checks in `run`, or `None` for no check.
    pub(crate) link_check: Cell<Option<Duration>>,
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
            close_pending: Cell::new(0),
            rejoin_pending: Cell::new(false),
            write_timeout_ms: Cell::new(transport::PY_DEFAULT_MS),
            mqtt_owned: Cell::new(false),
            join_retries: Cell::new(transport::JOIN_RETRIES_DEFAULT),
            auto_connect: Cell::new(false),
            link_check: Cell::new(Some(Duration::from_secs(30))),
        }
    }

    /// Set how many times the module tries to join the network (command `CB`), for the next
    /// join. The value is cut to 1 .. 10, the range that the module takes (checked on the board;
    /// the manual says 0 .. 10). The default is 2: the module default is 3. A failed try takes 6
    /// to 10 s, so a failed join takes about 20 s with 2 tries.
    pub fn set_join_retries(&self, retries: u8) {
        self.join_retries.set(retries.clamp(1, 10));
    }

    /// Send `CC=2` (auto-reconnect of the module) at each join. The default is off: the driver
    /// sends no `CC`. The module keeps `CC` in RAM only, and the driver never sends `Z1`.
    ///
    /// The module values are: 0 off, 1 join at power-up and reset (needs `Z1`, so nothing in RAM
    /// to join with), 2 reconnect, 3 both. The driver uses 2. Checked on the board: the module
    /// does not join again after `CD`, and a reset clears `CC`. On a real loss of the access
    /// point (hostapd), the module did not join again by itself (3 of 3). When the module joins again before the next link check, `CS` says
    /// connected and the driver does nothing: the old sockets then work when the IP address is
    /// the same and fail when it is not, so drop them on errors. When the link check sees the
    /// link down first, the driver resets the module and joins, and all sockets end.
    pub fn set_auto_connect(&self, on: bool) {
        self.auto_connect.set(on);
    }

    /// Set the time between two link checks in [`EsWifi::run`], or `None` for no check. The
    /// default is 30 s. At each check, `run` sends `CS` when the network is joined. When the
    /// module says "not connected", `run` resets the module and joins again, and all sockets end.
    /// When that join fails, `run` does not return: it tries again at the next check. With
    /// `None`, a failed join returns the error from `run`. There is no check after
    /// [`EsWifi::disconnect`], and a short interval sends `CS` all the time. In AP mode, `run_ap`
    /// sends no `CS`: only a failed start is tried again. Call it before `run`.
    pub fn set_link_check(&self, interval: Option<Duration>) {
        self.link_check.set(interval);
    }

    /// Set the write timeout of the sockets that are opened after this call (TCP, TLS and the
    /// clients of a listener). See [`EsWifiSocket::set_write_timeout`]. The default is 10 s.
    pub fn set_write_timeout(&self, timeout: Duration) {
        self.write_timeout_ms
            .set(transport::write_timeout_ms(timeout));
    }

    /// The module does not answer. New calls wait for the join, and `run` resets the module: the
    /// pin reset drops the reply that a cut command left in it.
    pub(crate) fn wedged(&self, adapter: &mut DriverState<B>) {
        adapter.joined = false;
        adapter.started = false;
        self.rejoin_pending.set(true);
        // A full channel already holds a wake for `run`.
        let _ = self.control.try_send(Control::Sweep);
    }

    /// Lock the adapter. A bus timeout while the lock is held resets the module (see `Guard`).
    pub(crate) async fn lock(&self) -> Guard<'_, B> {
        Guard { guard: self.adapter.lock().await, wifi: self }
    }

    /// Open a socket. Waits until `run` has joined the network: before that, the module is not
    /// reset and the commands fail or get garbage as the reply.
    pub(crate) async fn new_socket(&self) -> Result<u8, SocketError> {
        loop {
            {
                let mut adapter = self.lock().await;
                if adapter.joined {
                    return adapter.socket();
                }
            }
            Timer::after(Duration::from_millis(100)).await;
        }
    }

    #[cfg(test)]
    pub(crate) async fn reset(
        &self,
        ssid: &str,
        psk: &str,
        security: Security,
        ip_config: IpConfig,
    ) -> Result<(), Error<B::Error>> {
        self.reset_mode(Mode::Sta { ssid, psk, security, ip_config }, false).await
    }

    async fn reset_mode(&self, mode: Mode<'_>, covers_rejoin: bool) -> Result<(), Error<B::Error>> {
        let generation = {
            let mut adapter = self.lock().await;
            let started = adapter.start().await;
            // A reset from `try_join` covers a pending rejoin. Cleared under the lock: a task that
            // waited for the lock can set it again before this point, and one reset covers both.
            // The first reset of `run` keeps it: a `rejoin` before `run` gives a second reset.
            if covers_rejoin {
                self.rejoin_pending.set(false);
            }
            // A timeout in the reset or the join is handled here: the guard must not reset again.
            adapter.wedge = false;
            started.map_err(Error::Bus)?;
            // Set here, not in `start_ap`: a `disconnect` between the locks must send `AE`.
            adapter.ap = matches!(mode, Mode::Ap(_));
            adapter.generation
        };
        // Two locks, not one: a scan that waits during `start` runs before the join.
        let mut adapter = self.lock().await;
        // `disconnect` came between the locks: the user left on purpose, so do not join.
        if adapter.generation != generation {
            return Ok(());
        }
        adapter.join_retries = self.join_retries.get();
        adapter.auto_connect = self.auto_connect.get();
        debug!("Joining Wi-Fi network...");
        let result = match mode {
            Mode::Sta { ssid, psk, security, ip_config } => {
                adapter.join(ssid, psk, security, ip_config).await.map(drop)
            }
            Mode::Ap(config) => adapter.start_ap(&config).await,
        };
        adapter.wedge = false;
        adapter.join_failed = result.is_err();
        result.map_err(Error::Join)?;
        debug!("Wi-Fi network joined");
        adapter.joined = true;
        Ok(())
    }

    /// Return `true` when the module is connected to the Wi-Fi network (command `CS`).
    ///
    /// The module sends no message when the link is lost. [`EsWifi::run`] checks it by itself
    /// (see [`EsWifi::set_link_check`]). Poll this function and call [`EsWifi::rejoin`] only when
    /// the check is off: with it on, both can reset the module, two resets for one loss.
    ///
    /// The errors are [`SocketError`], like the other socket calls, so that the type has no bus
    /// parameter: `ReadError` when the command fails. A failed command is not "disconnected", but a bus `Timeout` of `CS` resets the module.
    pub async fn link_up(&self) -> Result<bool, SocketError> {
        self.lock().await.link_up().await
    }

    /// Return the signal strength in dB (command `CR`), or `None` when no access point is
    /// associated. Returns `ReadError` when the command fails.
    pub async fn rssi(&self) -> Result<Option<i16>, SocketError> {
        self.lock().await.rssi().await
    }

    /// Return the UTC time in seconds since 1970-01-01 (command `GT`), at the time of the call
    /// (pair it with an `Instant` if you keep it), or `None` while the module has no time from
    /// the internet (the module then sends its uptime in seconds). On the test network the time
    /// was there at the first call after the join. Without internet it returns `None` after about
    /// 9 s. Waits until `run` has joined the network,
    /// also after [`EsWifi::disconnect`], until [`EsWifi::rejoin`]. Takes about 0.1 s with internet. Returns `ReadError` when
    /// the command fails or the reply has a bad format.
    ///
    /// Do not call it before [`EsWifi::mqtt_connect`]: after it, the MQTT connect hung in almost
    /// all board runs (see TODO).
    ///
    /// Do not drop the future: the reply stays in the module and corrupts the next command.
    pub async fn utc_time(&self) -> Result<Option<u64>, SocketError> {
        loop {
            {
                let mut adapter = self.lock().await;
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
                let mut adapter = self.lock().await;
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
                let mut adapter = self.lock().await;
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
    /// join, and after [`EsWifi::disconnect`]. Waits while a join attempt runs (a failed join
    /// takes about 20 s, and with the link check on it repeats at each check while the access
    /// point is away), and for ever when `run` is not called. Other sockets wait while a scan runs. A
    /// reply of more than 2560 bytes (about 28 access points) is cut after its last complete
    /// line: a strong access point in the cut part is missing. Returns `ReadError` when the
    /// command fails or the reply has a bad format. Returns `Timeout` when the module does not
    /// answer in 10 s: `run` then resets the module and joins the network again.
    ///
    /// The module cannot send a reply of more than about 2039 bytes. With about 25 access points
    /// in range, the reply is too long and the scan returns `Timeout` (10 of 30 on the board). Use
    /// [`EsWifi::scan_channel`] there.
    ///
    /// Do not drop the future: the reply stays in the module and corrupts the next command.
    pub async fn scan(&self) -> Result<heapless::Vec<AccessPoint, MAX_ACCESS_POINTS>, SocketError> {
        self.scan_on(None).await
    }

    /// Scan for the access points on one channel, 1 to 11 (commands `F3` and `F0`). The reply
    /// is shorter than the one of [`EsWifi::scan`], so it stays below the reply limit of the
    /// module. A scan takes about 0.2 to 0.3 s, also on a channel with no access point. The
    /// driver sets the filter back with `F3=0`. Channels 12 to 14 are not valid with the
    /// default country `ww` (firmware source): the module then does a full scan of about 2 s,
    /// and it can hang when the reply is too long (`Timeout`, 5 of 14 on the board). So they
    /// give `ReadError`.
    ///
    /// The module also sends access points of the channels next to the asked one. They are real
    /// access points on other channels (firmware source): the driver removes them. Returns `ReadError` at once
    /// for a channel out of range, with no command sent. When `F3` or `F3=0` fails, the filter
    /// can stay, so `run` resets the module and joins the network again (after `F3=0`, the
    /// result is still returned). The other errors and the waits are the same as for
    /// [`EsWifi::scan`].
    ///
    /// Do not drop the future: the reply stays in the module and corrupts the next command.
    pub async fn scan_channel(
        &self,
        channel: u8,
    ) -> Result<heapless::Vec<AccessPoint, MAX_ACCESS_POINTS>, SocketError> {
        if !(1..=11).contains(&channel) {
            return Err(SocketError::ReadError);
        }
        self.scan_on(Some(channel)).await
    }

    /// Scan the channels 1 to 11, one after the other, and return the 10 strongest access
    /// points, each BSSID once. It takes about 3 s. Use it instead of [`EsWifi::scan`] when
    /// many access points are in range (about 25): a plain scan can hang then, and a scan of
    /// one channel is short. The channels 12 and 13 are not scanned.
    ///
    /// The adapter lock stays taken for the whole scan, so other sockets wait. The waits and
    /// the errors are the same as for [`EsWifi::scan`]. The first error ends the scan. When the
    /// module must be reset after a channel (also after the last one), the call returns
    /// `ReadError`.
    ///
    /// Do not drop the future: the reply stays in the module and corrupts the next command.
    pub async fn scan_all_channels(
        &self,
    ) -> Result<heapless::Vec<AccessPoint, MAX_ACCESS_POINTS>, SocketError> {
        loop {
            {
                let mut adapter = self.lock().await;
                if adapter.started {
                    let mut all = heapless::Vec::new();
                    for channel in 1..=11 {
                        for ap in adapter.scan(Some(channel)).await? {
                            parser::merge_access_point(&mut all, ap);
                        }
                        // A failed `F3=0` returns Ok, but the module resets: the list is short.
                        if adapter.wedge {
                            return Err(SocketError::ReadError);
                        }
                    }
                    return Ok(all);
                }
            }
            Timer::after(Duration::from_millis(100)).await;
        }
    }

    async fn scan_on(
        &self,
        channel: Option<u8>,
    ) -> Result<heapless::Vec<AccessPoint, MAX_ACCESS_POINTS>, SocketError> {
        loop {
            {
                let mut adapter = self.lock().await;
                if adapter.started {
                    return adapter.scan(channel).await;
                }
            }
            Timer::after(Duration::from_millis(100)).await;
        }
    }

    /// Return the MAC address (command `Z5`). Works at any time after `run` has reset the
    /// module, also before the join. Waits for the module start, and for ever when `run` is
    /// not called. Returns `ReadError` when the command fails or the reply has a bad format.
    ///
    /// Do not drop the future: the reply stays in the module and corrupts the next command.
    pub async fn mac(&self) -> Result<[u8; 6], SocketError> {
        loop {
            {
                let mut adapter = self.lock().await;
                if adapter.started {
                    return adapter.mac().await;
                }
            }
            Timer::after(Duration::from_millis(100)).await;
        }
    }

    /// Return the IP settings (command `C?`). Works at any time after `run` has reset the
    /// module. Before the first join, the addresses are 255.255.255.255 and `joined` is
    /// `false`. Waits for the module start, and for ever when `run` is not called. Returns
    /// `ReadError` when the command fails or the reply has a bad format.
    ///
    /// The reply of `C?` holds the Wi-Fi password in plain text. The driver does not return it
    /// and does not log it. The driver clears its reply buffer, but only as well as safe Rust
    /// can. A dropped future or a bus timeout can leave the reply, with the password, in the
    /// module: a later command can read it into its buffer and its trace log.
    ///
    /// Do not drop the future: the reply stays in the module and corrupts the next command.
    pub async fn network_info(&self) -> Result<NetworkInfo, SocketError> {
        loop {
            {
                let mut adapter = self.lock().await;
                if adapter.started {
                    return adapter.network_info().await;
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
                let mut adapter = self.lock().await;
                if adapter.joined {
                    return adapter.ping(host).await;
                }
            }
            Timer::after(Duration::from_millis(100)).await;
        }
    }

    /// Leave the Wi-Fi network (command `CD`), or in AP mode stop the access point (command `AE`,
    /// about 0.3 s). Returns `CloseError` when the command fails. In AP mode, stations and clients
    /// get no message. A station shows "connected" for about 30 s.
    /// The link check and the join retries of `run` stop until [`EsWifi::rejoin`].
    ///
    /// Listeners return `AcceptError` after this call, and `listen` waits until the network
    /// is joined again. Open client sockets are not closed by the driver: do not use them.
    /// The driver stays off the network until you call [`EsWifi::rejoin`].
    pub async fn disconnect(&self) -> Result<(), SocketError> {
        self.lock().await.disconnect().await
    }

    /// Ask `run` to reset the module and join the network again, for example after
    /// [`EsWifi::disconnect`] or a lost link. Returns at once, before the join is done: `listen`
    /// waits for it. In AP mode, `run_ap` starts the access point again. When the join fails, `run`
    /// returns the error, but only when the link check is off: else it tries again at the next
    /// check (see [`EsWifi::set_link_check`]). Two calls before `run` handles the first give one
    /// reset.
    pub async fn rejoin(&self) {
        self.rejoin_pending.set(true);
        // A full channel already holds a wake for `run`.
        let _ = self.control.try_send(Control::Sweep);
    }

    /// Reset the module, join the network with `security` and `ip_config`, and run the driver.
    /// Returns when the first join fails or the bus fails. A later failed join (after
    /// [`EsWifi::rejoin`], a lost link or a failed close) does not return when the link check is
    /// on: `run` tries again at each check. The module resets its IP settings to DHCP at each reset, so
    /// the driver sends `ip_config` again at each join (after [`EsWifi::rejoin`] and after a
    /// module reset). An invalid [`StaticIp`] gives `Join(InvalidIpConfig)`, and the driver
    /// sends nothing to the module. The module is then not reset: `scan`, `mac` and
    /// `network_info` wait. The same for an SSID that is not 1 to 32 bytes or has a control byte
    /// (`InvalidSsid`), and a password of more than 64 bytes or with a control byte
    /// (`InvalidPassword`; not checked for `Security::Open`).
    ///
    /// Do not drop the future: a drop in the middle of a close leaks the socket slot.
    pub async fn run(
        &self,
        ssid: &str,
        psk: &str,
        security: Security,
        ip_config: IpConfig,
    ) -> Result<(), Error<B::Error>> {
        if let IpConfig::Static(s) = ip_config {
            // C4=0 with the default address joins with 255.255.255.255 and no error.
            let ok = |a: core::net::Ipv4Addr| !a.is_unspecified() && !a.is_broadcast();
            if ![s.ip, s.netmask, s.gateway, s.dns1].into_iter().chain(s.dns2).all(ok) {
                return Err(Error::Join(JoinError::InvalidIpConfig));
            }
        }
        // A control byte (CR, LF) would end the command and start another one.
        let bad = |s: &str| s.bytes().any(|b| b.is_ascii_control());
        if !(1..=32).contains(&ssid.len()) || bad(ssid) {
            return Err(Error::Join(JoinError::InvalidSsid));
        }
        if security != Security::Open && (psk.len() > 64 || bad(psk)) {
            return Err(Error::Join(JoinError::InvalidPassword));
        }
        self.run_mode(Mode::Sta { ssid, psk, security, ip_config }).await
    }

    /// Reset the module, start a WPA2 access point (commands `MS`, `AS`, `A1`, `A2`, `AC`, `AD`),
    /// and run the driver. The same rules as [`EsWifi::run`]: it returns when the first start
    /// fails or the bus fails, and a later failed start does not return when the link check is on.
    /// An invalid [`ApConfig`] gives `Join(InvalidApConfig)`, and the driver sends nothing to the
    /// module. The module is then not reset: `scan`, `mac` and `network_info` wait. The driver
    /// never sends a command that writes to the flash, and never logs the key.
    ///
    /// After the start, the sockets work as in station mode: the module is at 192.168.10.1, and
    /// the first station gets 192.168.10.100. `dns` returns `DnsError` and `utc_time` returns
    /// `None` (not checked). [`EsWifi::link_up`] returns `Ok(false)`, and the link check sends no `CS`. The
    /// driver does not report stations. [`EsWifi::disconnect`] sends `AE`: stations and clients
    /// get no message. [`EsWifi::rejoin`], a wedge, 3 failed closes, a server stop with no reply
    /// and an MQTT close with no reply reset the module and start the access point again: all
    /// stations must join again.
    ///
    /// To change to station mode, drop this future when no close is pending, then call
    /// [`EsWifi::run`]. Do not call `run` and `run_ap` at the same time. Do not drop the future
    /// in the middle of a close: it leaks the socket slot.
    pub async fn run_ap(&self, config: ApConfig<'_>) -> Result<(), Error<B::Error>> {
        if !config.valid() {
            return Err(Error::Join(JoinError::InvalidApConfig));
        }
        self.run_mode(Mode::Ap(config)).await
    }

    async fn run_mode(&self, mode: Mode<'_>) -> Result<(), Error<B::Error>> {
        self.reset_mode(mode, false).await?;
        let mut last_check = Instant::now();
        loop {
            // A wedge or `rejoin`: reset first, so the sweeps send nothing to a dead module.
            if self.rejoin_pending.get() {
                self.try_join(mode, &mut last_check).await?;
            }
            // A wake is lost when the channel is full, but the bits stay. Every wake sweeps them all.
            if self.stop_pending.get() != 0 {
                let mut adapter = self.lock().await;
                self.stop_servers(&mut adapter).await;
            }
            for id in 0..4u8 {
                if self.close_pending.get() & (1 << id) == 0 {
                    continue;
                }
                if !self.close_dropped(id).await {
                    // Resetting adapter to get it out of the bad state.
                    self.try_join(mode, &mut last_check).await?;
                }
            }
            // A deadline, not a timeout: a sweep wake must not push the check back. `None`: no check.
            let woke = match self.link_check.get().and_then(|d| last_check.checked_add(d)) {
                Some(at) => with_deadline(at, self.control.receive()).await.ok(),
                None => Some(self.control.receive().await),
            };
            match woke {
                Some(Control::Sweep) => {}
                None => {
                    let lost = self.link_lost().await;
                    last_check = Instant::now();
                    if lost {
                        self.try_join(mode, &mut last_check).await?;
                    }
                }
            }
        }
    }

    /// Reset and join. A failed join is not an error when the link check is on: `run` tries again
    /// at the next check. `last_check` restarts, so the interval counts from the end of the join.
    async fn try_join(
        &self,
        mode: Mode<'_>,
        last_check: &mut Instant,
    ) -> Result<(), Error<B::Error>> {
        let result = match self.reset_mode(mode, true).await {
            Err(Error::Join(e)) if self.link_check.get().is_some() => {
                warn!("Join failed: {:?}", e);
                Ok(())
            }
            r => r,
        };
        *last_check = Instant::now();
        result
    }

    /// The last join failed, or the module says that it is not connected.
    async fn link_lost(&self) -> bool {
        let mut adapter = self.lock().await;
        // `CS` only after a join: not after `disconnect` (joined is false) or `wedged` (started is false).
        // No `CS` in AP mode: it is 0 when only the access point is on, so it would reset the module.
        adapter.join_failed
            || (adapter.joined
                && adapter.started
                && !adapter.ap
                && matches!(adapter.link_up().await, Ok(false)))
    }

    /// Close the dropped client on socket `id`, with 3 tries (1 for MQTT). Returns `false` when a
    /// reset must follow.
    async fn close_dropped(&self, id: u8) -> bool {
        // One lock for all tries: a new owner must not get the freed slot between two tries.
        let mut adapter = self.lock().await;
        // Clear after the lock, so a dropped `run` keeps the bit. Clear before the close: when the
        // close frees the slot, a new owner can set the bit again.
        self.close_pending.set(self.close_pending.get() & !(1 << id));
        // Only `wedged` gets here with `started == false`: a reset follows, and the module forgets
        // the slot. `close` then frees it with no command.
        if !adapter.started {
            adapter.stale |= 1 << id;
        }
        // Before the close: a close that works clears `mqtt`.
        let mqtt = adapter.mqtt.is_some_and(|(slot, _)| slot == id);
        let mut retries = if mqtt { 1 } else { 3 };
        while retries > 0 {
            match with_timeout(Duration::from_secs(10), adapter.close(id)).await {
                Ok(r) => {
                    if let Err(e) = r {
                        warn!("Error closing connection {}: {:?}", id, e);
                        // ERROR can follow an MQTT `P6=0` that worked: a reply means closed.
                        if mqtt && adapter.socket_pool.in_use() & (1 << id) == 0 {
                            adapter.mqtt = None;
                            break;
                        }
                        retries -= 1;
                    } else {
                        break;
                    }
                }
                Err(_) => {
                    warn!("Timed out closing connection");
                    retries -= 1;
                }
            }
            // No pause after the last try: the lock is not held for nothing.
            if retries > 0 {
                Timer::after(Duration::from_millis(50)).await;
            }
        }
        // The module is in a bad state: queued calls must wait for the reset.
        if retries == 0 {
            adapter.joined = false;
            adapter.started = false;
            // The owner is gone: no later `close` frees the slot that a failed try left half closed.
            adapter.socket_pool.close(id);
            adapter.socket_pool.close(id);
            // The reset ends the session: `mqtt_connect` must not wait for it.
            if adapter.mqtt.is_some_and(|(slot, _)| slot == id) {
                adapter.mqtt = None;
            }
        }
        retries > 0
    }
}

/// The Wi-Fi security mode of the join (command `C3`, table 4.2 of the manual).
///
/// On a WPA2 AES network, `Wpa2` and `WpaWpa2` join; `Wpa`, `Wpa2Tkip`, `Wep` and `Open` do not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Security {
    /// No security (`C3=0`). The password is not sent. Checked on an open hostapd access point.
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

/// The reply of `C?`, without the SSID and the password.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetworkInfo {
    /// `true` when the module uses DHCP (`C4`).
    pub dhcp: bool,
    /// IP address. 255.255.255.255 before the first join.
    pub ip: core::net::Ipv4Addr,
    /// Network mask.
    pub netmask: core::net::Ipv4Addr,
    /// Gateway.
    pub gateway: core::net::Ipv4Addr,
    /// First DNS server.
    pub dns1: core::net::Ipv4Addr,
    /// Second DNS server. 0.0.0.0 when there is none.
    pub dns2: core::net::Ipv4Addr,
    /// `true` when the module is joined to a network (the last field of `C?`).
    pub joined: bool,
}

/// The IP settings of the join. The module resets them to DHCP at each module reset, so the
/// driver sends them before each join (commands `C4`, `C6` to `CA`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpConfig {
    /// DHCP (`C4=1`).
    Dhcp,
    /// Fixed addresses (`C4=0`).
    Static(StaticIp),
}

/// The settings of the access point of [`EsWifi::run_ap`]. WPA2 only. It has no `Debug`: it holds
/// the key.
///
/// The module takes only printable ASCII. A comma gives an error in the SSID and ends the key, so
/// `valid` rejects a comma.
#[derive(Clone, Copy)]
pub struct ApConfig<'a> {
    /// 1 to 32 bytes, printable ASCII, no comma.
    pub ssid: &'a str,
    /// The WPA2 key, 8 to 32 bytes, printable ASCII, no comma.
    pub key: &'a str,
    /// 1 to 11. The station joins on this channel. The module refuses 12 and 13 with the default
    /// country `ww` (board), so the driver refuses them before any command.
    pub channel: u8,
}

impl ApConfig<'_> {
    fn valid(&self) -> bool {
        let text = |s: &str, len: core::ops::RangeInclusive<usize>| {
            len.contains(&s.len()) && s.bytes().all(|b| (0x20..0x7f).contains(&b) && b != b',')
        };
        text(self.ssid, 1..=32) && text(self.key, 8..=32) && (1..=11).contains(&self.channel)
    }
}

#[derive(Clone, Copy)]
enum Mode<'a> {
    Sta { ssid: &'a str, psk: &'a str, security: Security, ip_config: IpConfig },
    Ap(ApConfig<'a>),
}

/// Fixed IPv4 settings. No address can be 0.0.0.0 or 255.255.255.255: `run` then returns
/// `Join(InvalidIpConfig)` and sends nothing to the module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaticIp {
    /// IP address of the module (`C6`).
    pub ip: core::net::Ipv4Addr,
    /// Network mask (`C7`).
    pub netmask: core::net::Ipv4Addr,
    /// Gateway (`C8`).
    pub gateway: core::net::Ipv4Addr,
    /// First DNS server (`C9`).
    pub dns1: core::net::Ipv4Addr,
    /// Second DNS server (`CA`). `None` sends 0.0.0.0. Set a second server: the module sends
    /// one query per lookup and does not send it again. On the board, about 4% of the lookups
    /// with `None` failed with `DnsError` after 10 s.
    pub dns2: Option<core::net::Ipv4Addr>,
}

pub(crate) enum Control {
    Sweep,
}
