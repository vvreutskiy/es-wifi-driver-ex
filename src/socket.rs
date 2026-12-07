use crate::bus::Bus;
use crate::error::SocketError;
use crate::transport::write_timeout_ms;
use crate::{Control, EsWifi};
use core::net::SocketAddr;
use embassy_sync::channel::DynamicSender;
use embassy_time::{Duration, Instant, Timer, with_timeout};

/// Socket representing a single connection.
pub struct EsWifiSocket<'a, B>
where
    B: Bus + 'a,
{
    pub(crate) handle: u8,
    pub(crate) adapter: &'a EsWifi<B>,
    pub(crate) control: DynamicSender<'a, Control>,
    pub(crate) connect_timeout: Duration,
    pub(crate) write_timeout_ms: u16,
    pub(crate) server: bool,
}

impl<B> embedded_nal_async::TcpConnect for EsWifi<B>
where
    B: Bus,
{
    type Error = SocketError;
    type Connection<'m>
        = EsWifiSocket<'m, B>
    where
        Self: 'm;

    async fn connect<'m>(
        &'m self,
        remote: SocketAddr,
    ) -> Result<Self::Connection<'m>, Self::Error> {
        let handle = self.new_socket().await?;
        let mut socket = EsWifiSocket {
            handle,
            adapter: self,
            control: self.control.sender().into(),
            connect_timeout: Duration::from_secs(60),
            write_timeout_ms: self.write_timeout_ms.get(),
            server: false,
        };
        socket.connect(remote).await?;
        Ok(socket)
    }
}

impl<'a, B> EsWifiSocket<'a, B>
where
    B: Bus + 'a,
{
    pub(crate) async fn connect(&mut self, remote: SocketAddr) -> Result<(), SocketError> {
        let timeout = Instant::now() + self.connect_timeout;
        while Instant::now() < timeout {
            let mut adapter = self.adapter.lock().await;
            // A reset came between `new_socket` and this lock: wait for the join again.
            if !adapter.joined {
                drop(adapter);
                Timer::after(Duration::from_millis(100)).await;
                continue;
            }

            if adapter.is_connected(self.handle)? {
                adapter.close(self.handle).await?;
            }

            match with_timeout(self.connect_timeout, adapter.connect(self.handle, remote)).await {
                Ok(Err(_e)) => {
                    Timer::after(Duration::from_millis(100)).await;
                }
                Ok(r) => return r,
                Err(_) => return Err(SocketError::ConnectError),
            }
        }
        Err(SocketError::ConnectError)
    }
}

impl<'a, B> EsWifiSocket<'a, B>
where
    B: Bus + 'a,
{
    /// Set how long one `write` waits for the peer to take the data (command `PY`). The value
    /// is cut to 1 ms .. 30 s. The default comes from [`EsWifi::set_write_timeout`], else 10 s
    /// (the module default).
    ///
    /// When the peer takes no data in this time, `write` returns `Timeout` about 0.2 s after the
    /// timeout (`Ok(n)` when it had sent data). The connection is then dead: each later write
    /// returns `Timeout` in about 0.23 s and `read` does not end, so drop the socket. A peer that
    /// closed (FIN or RST) gives `SocketClosed`, and `read` then ends with `Ok(0)`. With a timeout under about 20 ms,
    /// a dead peer still shows as `Timeout`. Other sockets wait while a write waits (the adapter
    /// is locked).
    ///
    /// The module has one value for all sockets, and it also uses it for the connect. So the
    /// driver sends it before each write that needs another value, and sets 10 s again before
    /// each connect. A write count is the data that the module took, not the data that the peer
    /// got. UDP sends do not use this timeout.
    pub fn set_write_timeout(&mut self, timeout: Duration) {
        self.write_timeout_ms = write_timeout_ms(timeout);
    }
}

impl<'a, B> embedded_io_async::ErrorType for EsWifiSocket<'a, B>
where
    B: Bus + 'a,
{
    type Error = SocketError;
}

impl embedded_io::Error for SocketError {
    fn kind(&self) -> embedded_io::ErrorKind {
        match self {
            SocketError::Timeout => embedded_io::ErrorKind::TimedOut,
            SocketError::SocketClosed => embedded_io::ErrorKind::ConnectionReset,
            _ => embedded_io::ErrorKind::Other,
        }
    }
}

impl<'a, B> embedded_io_async::Write for EsWifiSocket<'a, B>
where
    B: Bus + 'a,
{
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        let mut adapter = self.adapter.lock().await;
        adapter.write(self.handle, buf, self.write_timeout_ms).await
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

impl<'a, B> embedded_io_async::Read for EsWifiSocket<'a, B>
where
    B: Bus + 'a,
{
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        if buf.is_empty() {
            return Ok(0);
        }
        // Lock for one read at a time: an empty read waits for the module read timeout,
        // and other sockets must get the adapter between reads. Ok(0) would mean end of
        // stream, so keep waiting until some data arrives, or the module says the peer closed.
        loop {
            let n = {
                let mut adapter = self.adapter.lock().await;
                match adapter.read(self.handle, buf).await {
                    Ok(n) => n,
                    // The module has no more data and the peer closed: end of stream.
                    Err(SocketError::SocketClosed) => return Ok(0),
                    Err(e) => return Err(e),
                }
            };
            if n > 0 {
                return Ok(n);
            }
        }
    }
}

impl<'a, B> Drop for EsWifiSocket<'a, B>
where
    B: Bus + 'a,
{
    fn drop(&mut self) {
        // The listener owns the socket of an accepted client.
        if !self.server {
            let pending = &self.adapter.close_pending;
            pending.set(pending.get() | 1 << self.handle);
            let _ = self.control.try_send(Control::Sweep);
        }
    }
}
