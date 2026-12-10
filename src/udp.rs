use crate::bus::Bus;
use crate::error::SocketError;
use crate::transport::DriverState;
use crate::{parser, Control, EsWifi};
use core::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use embassy_sync::channel::DynamicSender;
use embassy_time::{Duration, Instant, Timer};
use embedded_nal_async::{ConnectedUdp, UdpStack, UnconnectedUdp};

/// The largest datagram, for `send` and for `R1`. The module accepts `R1=1460` and replies
/// ERROR to `R1=1472`. A longer datagram is cut by the module.
const MAX_DATAGRAM: usize = 1460;

/// Read timeout of a UDP socket in ms (`R2`). Without it an empty read takes 5000 ms, and the
/// adapter stays locked for that time.
const READ_TIMEOUT_MS: u16 = 100;

/// A remote address that the module can use: IPv4, a known IP, a port.
pub(crate) fn remote_v4(addr: SocketAddr) -> Option<SocketAddrV4> {
    match addr {
        SocketAddr::V4(a) if !a.ip().is_unspecified() && a.port() != 0 => Some(a),
        _ => None,
    }
}

/// A local address: IPv4 `0.0.0.0` with port 0 or `port`.
fn local_ok(addr: SocketAddr, port: u16) -> bool {
    matches!(addr, SocketAddr::V4(a) if a.ip().is_unspecified() && (a.port() == 0 || a.port() == port))
}

fn any_ip(port: u16) -> SocketAddr {
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port))
}

impl<B> DriverState<B>
where
    B: Bus,
{
    /// Open a UDP client. Returns the handle.
    pub(crate) async fn udp_connect(&mut self, remote: SocketAddrV4) -> Result<u8, SocketError> {
        // A second client with the same port, or a client on the port of a bound socket, fails
        // in the module and can block it.
        if self.udp_ports.contains(&remote.port()) {
            return Err(SocketError::ConnectError);
        }
        let handle = self.socket()?;
        match self.udp_client_setup(handle, remote).await {
            Ok(()) => {
                self.udp_ports[handle as usize] = remote.port();
                Ok(handle)
            }
            Err(e) => {
                // Best effort: the module can have opened the socket.
                let _ = self.close(handle).await;
                self.socket_pool.close(handle);
                Err(e)
            }
        }
    }

    async fn udp_client_setup(
        &mut self,
        handle: u8,
        remote: SocketAddrV4,
    ) -> Result<(), SocketError> {
        let err = SocketError::ConnectError;
        let mut response = [0u8; 128];
        self.at_ok(command!(8, "P0={}", handle), err).await?;
        self.at_ok(command!(8, "P1=1"), err).await?;
        self.at_ok(command!(32, "P3={}", remote.ip()), err).await?;
        self.at_ok(command!(16, "P4={}", remote.port()), err)
            .await?;
        let reply = self.at(command!(8, "P6=1"), &mut response, err).await?;
        // The module opens the local port that is equal to the remote port.
        if parser::udp_opened(reply) != Some(remote.port()) {
            return Err(err);
        }
        self.short_r2 |= 1 << handle;
        self.at_ok(command!(16, "R2={}", READ_TIMEOUT_MS), err)
            .await
    }

    /// Start a UDP server. Returns the handle.
    pub(crate) async fn udp_bind(&mut self, port: u16) -> Result<u8, SocketError> {
        // The port is used by a client or by another bound socket.
        if self.udp_ports.contains(&port) {
            return Err(SocketError::ListenError);
        }
        // A reset ended the stale servers in the module.
        if (self.servers & !self.stale).count_ones() >= 3 {
            return Err(SocketError::OpenError);
        }
        let handle = self.socket()?;
        self.cut = Some(handle);
        let result = match self.udp_server_setup(handle, port).await {
            Ok(()) => {
                self.udp_ports[handle as usize] = port;
                self.servers |= 1 << handle;
                Ok(handle)
            }
            Err(e) => {
                self.stop_server(handle).await;
                Err(e)
            }
        };
        self.cut = None;
        result
    }

    async fn udp_server_setup(&mut self, handle: u8, port: u16) -> Result<(), SocketError> {
        let err = SocketError::ListenError;
        let mut response = [0u8; 128];
        self.at_ok(command!(8, "P0={}", handle), err).await?;
        self.at_ok(command!(8, "P1=1"), err).await?;
        self.at_ok(command!(16, "P2={}", port), err).await?;
        let reply = self.at(command!(8, "P5=1"), &mut response, err).await?;
        if !parser::udp_server_started(reply) {
            return Err(err);
        }
        self.short_r2 |= 1 << handle;
        self.at_ok(command!(16, "R2={}", READ_TIMEOUT_MS), err)
            .await
    }

    /// Send one datagram. `P3` is set each time, because `D0` can change it.
    pub(crate) async fn udp_send(
        &mut self,
        handle: u8,
        remote: SocketAddrV4,
        data: &[u8],
    ) -> Result<(), SocketError> {
        let err = SocketError::WriteError;
        if data.is_empty() || data.len() > MAX_DATAGRAM {
            return Err(err);
        }
        self.at_ok(command!(8, "P0={}", handle), err).await?;
        self.at_ok(command!(32, "P3={}", remote.ip()), err).await?;
        self.at_ok(command!(16, "P4={}", remote.port()), err)
            .await?;
        // A `-1` reply is a write error here: `PY` does not bound a UDP send.
        if self.s3(data).await.map_err(|_| err)? == data.len() {
            Ok(())
        } else {
            Err(err)
        }
    }

    /// Try to read one datagram. `Ok(None)`: no datagram came. A server socket also gets the
    /// sender (`P?`), in the same lock hold: `P?` shows the sender of the last read.
    pub(crate) async fn udp_receive(
        &mut self,
        handle: u8,
        buf: &mut [u8],
        server: bool,
    ) -> Result<Option<(usize, Option<SocketAddr>)>, SocketError> {
        let err = SocketError::ReadError;
        // The reply is 2 + data + 8 bytes. The bus read drops the bytes that do not fit.
        let mut response = [0u8; MAX_DATAGRAM + 16];
        self.at_ok(command!(8, "P0={}", handle), err).await?;
        self.at_ok(command!(16, "R1={}", MAX_DATAGRAM), err).await?;
        // The read command goes out alone: the reply is the data.
        self.write_bus(&[b"R0\x0D\x0A"]).await.map_err(|_| err)?;
        let reply = self.receive(&mut response).await.map_err(|_| err)?;
        let Some(data) = parser::udp_read(reply).map_err(|_| err)? else {
            return Ok(None);
        };
        if data.len() > MAX_DATAGRAM {
            return Err(err);
        }
        let len = data.len();
        let copied = len.min(buf.len());
        buf[..copied].copy_from_slice(&data[..copied]);
        if !server {
            return Ok(Some((len, None)));
        }
        let reply = self.at(command!(4, "P?"), &mut response, err).await?;
        let sender = parser::p_status(reply).ok_or(err)?;
        Ok(Some((len, Some(sender))))
    }
}

impl<B> EsWifi<B>
where
    B: Bus,
{
    async fn udp_bind(&self, local: SocketAddr) -> Result<EsWifiUdpBound<'_, B>, SocketError> {
        let port = match local {
            SocketAddr::V4(a) if a.ip().is_unspecified() && a.port() != 0 => a.port(),
            _ => return Err(SocketError::ListenError),
        };
        let (handle, generation) = loop {
            {
                let mut adapter = self.lock().await;
                if adapter.joined {
                    // The module has one server task: stop the dropped servers first.
                    self.stop_servers(&mut adapter).await;
                    // A stop timed out: wait for the reset.
                    if adapter.cut.is_some() {
                        continue;
                    }
                    break (adapter.udp_bind(port).await?, adapter.generation);
                }
            }
            Timer::after(Duration::from_millis(100)).await;
        };
        Ok(EsWifiUdpBound {
            handle,
            generation,
            port,
            has_received: false,
            adapter: self,
            control: self.control.sender().into(),
        })
    }
}

/// UDP with the module, IPv4 only. Use it as `UdpStack::connect(&network, remote)`, where
/// `network` is a `&EsWifi`, or as `(&network).connect(remote)`. `network.connect(remote)` is
/// always TCP. `bind_single`, `bind_multiple` and `connect_from` also work with the method syntax.
///
/// A connected socket is a UDP client ([`EsWifiUdpSocket`]). A bound socket is a UDP server
/// ([`EsWifiUdpBound`]); `bind_single` and `bind_multiple` return the same type. The local
/// address is always `0.0.0.0` with a port: the driver does not know its own IP. Waits until
/// `run` has joined the network. A bad address returns `ConnectError` (connect) or
/// `ListenError` (bind) at once, also when the network is not joined. `OpenError` means that
/// the 4 sockets of the module are in use (TCP and UDP together), or 3 servers (TCP listeners
/// and bound UDP sockets together) already run: a 4th makes `S3` time out on all server sockets.
///
/// A datagram has 1 to 1460 bytes. A datagram of 0 bytes is not sent and not received. A larger
/// datagram that arrives is cut by the module, so `receive_into` returns at most 1460, not the
/// real size. A send of 1000 bytes or more takes 2 to 3.4 s, and the adapter is locked for that
/// time. `receive_into` returns the size of the datagram, also when the buffer is smaller.
///
/// A UDP client has the same local port as its remote port. For this reason `connect_from` takes
/// only the local port 0 or the remote port. Two connected sockets with the same remote port are
/// not possible: the second `connect` returns `ConnectError` and sends nothing.
///
/// A bound socket can send only after it has received a datagram: the module sends nothing
/// before. Before that, `send` returns `WriteError` and sends nothing.
///
/// `receive_into` waits until a datagram comes. Each ask to the module takes about 130 ms, and the
/// adapter is free between two asks. Other sockets, `accept` and DNS wait for a short time.
/// `receive_timeout` returns `Ok(None)` after the time, between two asks.
///
/// After [`EsWifi::disconnect`] or a reset, the sockets return `SocketClosed`: drop them.
///
/// Do not drop the futures (for example with `with_timeout`): the reply stays in the module
/// and corrupts the next command.
impl<'a, B> UdpStack for &'a EsWifi<B>
where
    B: Bus + 'a,
{
    type Error = SocketError;
    type Connected = EsWifiUdpSocket<'a, B>;
    type UniquelyBound = EsWifiUdpBound<'a, B>;
    type MultiplyBound = EsWifiUdpBound<'a, B>;

    async fn connect_from(
        &self,
        local: SocketAddr,
        remote: SocketAddr,
    ) -> Result<(SocketAddr, Self::Connected), Self::Error> {
        let &wifi = self;
        let err = SocketError::ConnectError;
        let remote = remote_v4(remote).ok_or(err)?;
        if !local_ok(local, remote.port()) {
            return Err(err);
        }
        let (handle, generation) = loop {
            {
                let mut adapter = wifi.lock().await;
                if adapter.joined {
                    break (adapter.udp_connect(remote).await?, adapter.generation);
                }
            }
            Timer::after(Duration::from_millis(100)).await;
        };
        let socket = EsWifiUdpSocket {
            handle,
            generation,
            remote,
            adapter: wifi,
            control: wifi.control.sender().into(),
        };
        Ok((any_ip(remote.port()), socket))
    }

    async fn bind_single(
        &self,
        local: SocketAddr,
    ) -> Result<(SocketAddr, Self::UniquelyBound), Self::Error> {
        let &wifi = self;
        Ok((local, wifi.udp_bind(local).await?))
    }

    async fn bind_multiple(&self, local: SocketAddr) -> Result<Self::MultiplyBound, Self::Error> {
        let &wifi = self;
        wifi.udp_bind(local).await
    }
}

/// A connected UDP socket (a UDP client). Dropping it closes the socket.
pub struct EsWifiUdpSocket<'a, B>
where
    B: Bus + 'a,
{
    handle: u8,
    generation: u32,
    remote: SocketAddrV4,
    adapter: &'a EsWifi<B>,
    control: DynamicSender<'a, Control>,
}

impl<'a, B> ConnectedUdp for EsWifiUdpSocket<'a, B>
where
    B: Bus + 'a,
{
    type Error = SocketError;

    async fn send(&mut self, data: &[u8]) -> Result<(), Self::Error> {
        let mut adapter = self.adapter.lock().await;
        if adapter.generation != self.generation {
            return Err(SocketError::SocketClosed);
        }
        adapter.udp_send(self.handle, self.remote, data).await
    }

    async fn receive_into(&mut self, buffer: &mut [u8]) -> Result<usize, Self::Error> {
        loop {
            if let Some(len) = self.receive_timeout(buffer, Duration::MAX).await? {
                return Ok(len);
            }
        }
    }
}

impl<'a, B> EsWifiUdpSocket<'a, B>
where
    B: Bus + 'a,
{
    /// Wait for one datagram for at most `timeout`. `Ok(None)`: no datagram came. Asks at least
    /// once. It stops only between two asks (about 0.13 s each), so it can end about 0.13 s late,
    /// or longer when another call holds the adapter. Use it, not `with_timeout`: the future must
    /// not be dropped.
    pub async fn receive_timeout(
        &mut self,
        buffer: &mut [u8],
        timeout: Duration,
    ) -> Result<Option<usize>, SocketError> {
        let deadline = Instant::now().checked_add(timeout).unwrap_or(Instant::MAX);
        loop {
            {
                let mut adapter = self.adapter.lock().await;
                if adapter.generation != self.generation {
                    return Err(SocketError::SocketClosed);
                }
                if let Some((len, _)) = adapter.udp_receive(self.handle, buffer, false).await? {
                    return Ok(Some(len));
                }
            }
            // Only here: a cut `R0` leaves its reply in the module.
            if Instant::now() >= deadline {
                return Ok(None);
            }
        }
    }
}

impl<'a, B> Drop for EsWifiUdpSocket<'a, B>
where
    B: Bus + 'a,
{
    fn drop(&mut self) {
        let pending = &self.adapter.close_pending;
        pending.set(pending.get() | 1 << self.handle);
        let _ = self.control.try_send(Control::Sweep);
    }
}

/// A bound UDP socket (a UDP server). Dropping it stops the server.
pub struct EsWifiUdpBound<'a, B>
where
    B: Bus + 'a,
{
    handle: u8,
    generation: u32,
    port: u16,
    /// The module sends to the sender of the last read: before the first read it sends nothing.
    has_received: bool,
    adapter: &'a EsWifi<B>,
    control: DynamicSender<'a, Control>,
}

impl<'a, B> UnconnectedUdp for EsWifiUdpBound<'a, B>
where
    B: Bus + 'a,
{
    type Error = SocketError;

    async fn send(
        &mut self,
        local: SocketAddr,
        remote: SocketAddr,
        data: &[u8],
    ) -> Result<(), Self::Error> {
        let err = SocketError::WriteError;
        let remote = remote_v4(remote).ok_or(err)?;
        if !local_ok(local, self.port) {
            return Err(err);
        }
        let mut adapter = self.adapter.lock().await;
        if adapter.generation != self.generation {
            return Err(SocketError::SocketClosed);
        }
        if !self.has_received {
            return Err(err);
        }
        adapter.udp_send(self.handle, remote, data).await
    }

    async fn receive_into(
        &mut self,
        buffer: &mut [u8],
    ) -> Result<(usize, SocketAddr, SocketAddr), Self::Error> {
        loop {
            if let Some(r) = self.receive_timeout(buffer, Duration::MAX).await? {
                return Ok(r);
            }
        }
    }
}

impl<'a, B> EsWifiUdpBound<'a, B>
where
    B: Bus + 'a,
{
    /// Wait for one datagram for at most `timeout`. `Ok(None)`: no datagram came. Asks at least
    /// once. It stops only between two asks (about 0.13 s each), so it can end about 0.13 s late,
    /// or longer when another call holds the adapter. Use it, not `with_timeout`: the future must
    /// not be dropped.
    pub async fn receive_timeout(
        &mut self,
        buffer: &mut [u8],
        timeout: Duration,
    ) -> Result<Option<(usize, SocketAddr, SocketAddr)>, SocketError> {
        let deadline = Instant::now().checked_add(timeout).unwrap_or(Instant::MAX);
        loop {
            {
                let mut adapter = self.adapter.lock().await;
                if adapter.generation != self.generation {
                    return Err(SocketError::SocketClosed);
                }
                if let Some((len, Some(sender))) =
                    adapter.udp_receive(self.handle, buffer, true).await?
                {
                    self.has_received = true;
                    return Ok(Some((len, any_ip(self.port), sender)));
                }
            }
            // Only here: a cut `R0` leaves its reply in the module.
            if Instant::now() >= deadline {
                return Ok(None);
            }
        }
    }
}

impl<'a, B> Drop for EsWifiUdpBound<'a, B>
where
    B: Bus + 'a,
{
    fn drop(&mut self) {
        self.adapter
            .stop_pending
            .set(self.adapter.stop_pending.get() | 1 << self.handle);
        let _ = self.control.try_send(Control::Sweep);
    }
}
