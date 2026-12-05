use crate::error::SocketError;
use crate::socket::EsWifiSocket;
use crate::transport::DriverState;
use crate::{Control, EsWifi, parser};
use core::net::SocketAddr;
use embassy_sync::channel::DynamicSender;
use embassy_time::{Duration, Instant, Timer, with_timeout};
use embedded_hal::digital::{InputPin, OutputPin};
use embedded_hal_async::{digital::Wait, spi::*};

impl<SPI, CS, RESET, WAKEUP, READY> DriverState<SPI, CS, RESET, WAKEUP, READY>
where
    SPI: SpiBus<u8>,
    CS: OutputPin,
    RESET: OutputPin,
    WAKEUP: OutputPin,
    READY: InputPin + Wait,
{
    pub(crate) async fn listen(&mut self, handle: u8, port: u16) -> Result<(), SocketError> {
        let ok = self.command_ok(command!(8, "P0={}", handle)).await
            && self.command_ok(command!(16, "PK=1,3000")).await
            && self.command_ok(command!(8, "P1=0")).await
            && self.command_ok(command!(8, "P8=1")).await
            && self.command_ok(command!(16, "P2={}", port)).await
            && self.command_ok(command!(8, "P5=11")).await;
        if ok {
            Ok(())
        } else {
            Err(SocketError::ListenError)
        }
    }

    /// Return the address of the client, when one is connected.
    pub(crate) async fn poll_accept(&mut self, handle: u8) -> Result<Option<SocketAddr>, SocketError> {
        let mut response = [0u8; 128];
        // Read and discard the async messages, such as "Accepted".
        self.send_string(command!(4, "MR"), &mut response)
            .await
            .map_err(|_| SocketError::AcceptError)?;
        self.send_string(command!(8, "P0={}", handle), &mut response)
            .await
            .map_err(|_| SocketError::AcceptError)?;
        let response = self
            .send_string(command!(4, "P?"), &mut response)
            .await
            .map_err(|_| SocketError::AcceptError)?;
        Ok(parser::p_status(response))
    }

    /// Close the client and wait for the next one. The module does not do it by itself.
    pub(crate) async fn rearm(&mut self, handle: u8) -> Result<(), SocketError> {
        if self.command_ok(command!(8, "P0={}", handle)).await
            && self.command_ok(command!(8, "P5=10")).await
        {
            Ok(())
        } else {
            Err(SocketError::AcceptError)
        }
    }

    pub(crate) async fn stop_server(&mut self, handle: u8) {
        if !(self.command_ok(command!(8, "P0={}", handle)).await
            && self.command_ok(command!(8, "P5=0")).await)
        {
            debug!("[{}] Error stopping the server", handle);
        }
        // Open -> HalfClosed -> Closed
        self.socket_pool.close(handle);
        self.socket_pool.close(handle);
    }
}

impl<SPI, CS, RESET, WAKEUP, READY> EsWifi<SPI, CS, RESET, WAKEUP, READY>
where
    SPI: SpiBus<u8>,
    CS: OutputPin,
    RESET: OutputPin,
    WAKEUP: OutputPin,
    READY: InputPin + Wait,
{
    /// Stop the servers whose listener was dropped. A new `listen` must run it first,
    /// because the module has one server task and the old one would block the new one.
    pub(crate) async fn stop_servers(&self, adapter: &mut DriverState<SPI, CS, RESET, WAKEUP, READY>) {
        for handle in 0..4u8 {
            if self.stop_pending.get() & (1 << handle) != 0 {
                self.stop_pending
                    .set(self.stop_pending.get() & !(1 << handle));
                // One attempt: the module frees the listener on its own at the next reset.
                let _ = with_timeout(Duration::from_secs(10), adapter.stop_server(handle)).await;
            }
        }
    }
}

impl<SPI, CS, RESET, WAKEUP, READY> EsWifi<SPI, CS, RESET, WAKEUP, READY>
where
    SPI: SpiBus<u8>,
    CS: OutputPin,
    RESET: OutputPin,
    WAKEUP: OutputPin,
    READY: InputPin + Wait,
{
    /// Start a TCP server on `port`. The module serves one client at a time. A second client
    /// connects, but it waits until the first client is gone.
    ///
    /// Waits until `run` has joined the network. Wrap the call in `with_timeout` to limit that wait.
    pub async fn listen(
        &self,
        port: u16,
    ) -> Result<EsWifiListener<'_, SPI, CS, RESET, WAKEUP, READY>, SocketError> {
        let (handle, generation) = loop {
            {
                let mut adapter = self.adapter.lock().await;
                if adapter.joined {
                    self.stop_servers(&mut adapter).await;
                    let handle = adapter.socket().await?;
                    if let Err(e) = adapter.listen(handle, port).await {
                        // Open -> HalfClosed -> Closed
                        adapter.socket_pool.close(handle);
                        adapter.socket_pool.close(handle);
                        return Err(e);
                    }
                    break (handle, adapter.generation);
                }
            }
            Timer::after(Duration::from_millis(100)).await;
        };
        Ok(EsWifiListener {
            handle,
            generation,
            served: false,
            adapter: self,
            control: self.control.sender().into(),
        })
    }
}

/// A TCP server socket, created with [`EsWifi::listen`]. Dropping it stops the server.
pub struct EsWifiListener<'a, SPI, CS, RESET, WAKEUP, READY>
where
    SPI: SpiBus<u8> + 'a,
    CS: OutputPin + 'a,
    RESET: OutputPin + 'a,
    WAKEUP: OutputPin + 'a,
    READY: InputPin + Wait + 'a,
{
    handle: u8,
    generation: u32,
    served: bool,
    adapter: &'a EsWifi<SPI, CS, RESET, WAKEUP, READY>,
    control: DynamicSender<'a, Control>,
}

impl<'a, SPI, CS, RESET, WAKEUP, READY> EsWifiListener<'a, SPI, CS, RESET, WAKEUP, READY>
where
    SPI: SpiBus<u8> + 'a,
    CS: OutputPin + 'a,
    RESET: OutputPin + 'a,
    WAKEUP: OutputPin + 'a,
    READY: InputPin + Wait + 'a,
{
    /// Wait up to `timeout` for a client. Returns the socket of the client and its address.
    ///
    /// The previous client is disconnected when you call this function again. Returns
    /// `AcceptError` when the adapter has been reset: call [`EsWifi::listen`] again.
    ///
    /// To stop early, use the `timeout` argument. Do not drop the future, because that can
    /// cut a command to the module in the middle.
    pub async fn accept(
        &mut self,
        timeout: Duration,
    ) -> Result<(EsWifiSocket<'_, SPI, CS, RESET, WAKEUP, READY>, SocketAddr), SocketError> {
        let deadline = Instant::now() + timeout;
        if self.served {
            let mut adapter = self.adapter.adapter.lock().await;
            if adapter.generation != self.generation {
                return Err(SocketError::AcceptError);
            }
            adapter.rearm(self.handle).await?;
            self.served = false;
        }
        loop {
            {
                let mut adapter = self.adapter.adapter.lock().await;
                if adapter.generation != self.generation {
                    return Err(SocketError::AcceptError);
                }
                if let Some(peer) = adapter.poll_accept(self.handle).await? {
                    self.served = true;
                    let socket = EsWifiSocket {
                        handle: self.handle,
                        adapter: self.adapter,
                        control: self.control,
                        connect_timeout: Duration::from_secs(60),
                        server: true,
                    };
                    return Ok((socket, peer));
                }
            }
            if Instant::now() >= deadline {
                return Err(SocketError::Timeout);
            }
            Timer::after(Duration::from_millis(250)).await;
        }
    }
}

impl<'a, SPI, CS, RESET, WAKEUP, READY> Drop for EsWifiListener<'a, SPI, CS, RESET, WAKEUP, READY>
where
    SPI: SpiBus<u8> + 'a,
    CS: OutputPin + 'a,
    RESET: OutputPin + 'a,
    WAKEUP: OutputPin + 'a,
    READY: InputPin + Wait + 'a,
{
    fn drop(&mut self) {
        self.adapter
            .stop_pending
            .set(self.adapter.stop_pending.get() | 1 << self.handle);
        let _ = self.control.try_send(Control::StopServer);
    }
}
