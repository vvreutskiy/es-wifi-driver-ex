use crate::error::SocketError;
use crate::{Control, EsWifi};
use core::net::SocketAddr;
use embassy_sync::channel::DynamicSender;
use embassy_time::{Duration, Instant, Timer, with_timeout};
use embedded_hal::digital::{InputPin, OutputPin};
use embedded_hal_async::{digital::Wait, spi::*};

/// Socket representing a single connection.
pub struct EsWifiSocket<'a, SPI, CS, RESET, WAKEUP, READY>
where
    SPI: SpiBus<u8> + 'a,
    CS: OutputPin + 'a,
    RESET: OutputPin + 'a,
    WAKEUP: OutputPin + 'a,
    READY: InputPin + Wait + 'a,
{
    pub(crate) handle: u8,
    pub(crate) adapter: &'a EsWifi<SPI, CS, RESET, WAKEUP, READY>,
    pub(crate) control: DynamicSender<'a, Control>,
    pub(crate) connect_timeout: Duration,
    pub(crate) server: bool,
}

impl<SPI, CS, RESET, WAKEUP, READY> embedded_nal_async::TcpConnect
    for EsWifi<SPI, CS, RESET, WAKEUP, READY>
where
    SPI: SpiBus<u8>,
    CS: OutputPin,
    RESET: OutputPin,
    WAKEUP: OutputPin,
    READY: InputPin + Wait,
{
    type Error = SocketError;
    type Connection<'m>
        = EsWifiSocket<'m, SPI, CS, RESET, WAKEUP, READY>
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
            server: false,
        };
        socket.connect(remote).await?;
        Ok(socket)
    }
}

impl<'a, SPI, CS, RESET, WAKEUP, READY> EsWifiSocket<'a, SPI, CS, RESET, WAKEUP, READY>
where
    SPI: SpiBus<u8> + 'a,
    CS: OutputPin + 'a,
    RESET: OutputPin + 'a,
    WAKEUP: OutputPin + 'a,
    READY: InputPin + Wait + 'a,
{
    async fn connect(&mut self, remote: SocketAddr) -> Result<(), SocketError> {
        let timeout = Instant::now() + self.connect_timeout;
        while Instant::now() < timeout {
            let mut adapter = self.adapter.adapter.lock().await;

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

impl<'a, SPI, CS, RESET, WAKEUP, READY> embedded_io_async::ErrorType
    for EsWifiSocket<'a, SPI, CS, RESET, WAKEUP, READY>
where
    SPI: SpiBus<u8> + 'a,
    CS: OutputPin + 'a,
    RESET: OutputPin + 'a,
    WAKEUP: OutputPin + 'a,
    READY: InputPin + Wait + 'a,
{
    type Error = SocketError;
}

impl embedded_io::Error for SocketError {
    fn kind(&self) -> embedded_io::ErrorKind {
        embedded_io::ErrorKind::Other
    }
}

impl<'a, SPI, CS, RESET, WAKEUP, READY> embedded_io_async::Write
    for EsWifiSocket<'a, SPI, CS, RESET, WAKEUP, READY>
where
    SPI: SpiBus<u8> + 'a,
    CS: OutputPin + 'a,
    RESET: OutputPin + 'a,
    WAKEUP: OutputPin + 'a,
    READY: InputPin + Wait + 'a,
{
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        let mut adapter = self.adapter.adapter.lock().await;
        adapter.write(self.handle, buf).await
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

impl<'a, SPI, CS, RESET, WAKEUP, READY> embedded_io_async::Read
    for EsWifiSocket<'a, SPI, CS, RESET, WAKEUP, READY>
where
    SPI: SpiBus<u8> + 'a,
    CS: OutputPin + 'a,
    RESET: OutputPin + 'a,
    WAKEUP: OutputPin + 'a,
    READY: InputPin + Wait + 'a,
{
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        if buf.is_empty() {
            return Ok(0);
        }
        // Lock for one read at a time: an empty read waits for the module read timeout,
        // and other sockets must get the adapter between reads. Ok(0) would mean end of
        // stream, so keep waiting until some data arrives.
        loop {
            let n = {
                let mut adapter = self.adapter.adapter.lock().await;
                adapter.read(self.handle, buf).await?
            };
            if n > 0 {
                return Ok(n);
            }
        }
    }
}

impl<'a, SPI, CS, RESET, WAKEUP, READY> Drop for EsWifiSocket<'a, SPI, CS, RESET, WAKEUP, READY>
where
    SPI: SpiBus<u8> + 'a,
    CS: OutputPin + 'a,
    RESET: OutputPin + 'a,
    WAKEUP: OutputPin + 'a,
    READY: InputPin + Wait + 'a,
{
    fn drop(&mut self) {
        // The listener owns the socket of an accepted client.
        if !self.server {
            let _ = self.control.try_send(Control::Close(self.handle));
        }
    }
}
