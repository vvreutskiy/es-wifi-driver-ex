use crate::bus::Bus;
use crate::error::SocketError;
use crate::socket::EsWifiSocket;
use crate::transport::DriverState;
use crate::{Control, EsWifi, parser};
use core::net::SocketAddr;
use embassy_sync::channel::DynamicSender;
use embassy_time::{Duration, Instant, Timer, with_timeout};

impl<B> DriverState<B>
where
    B: Bus,
{
    pub(crate) async fn listen(&mut self, handle: u8, port: u16) -> Result<(), SocketError> {
        let err = SocketError::ListenError;
        self.cut = Some(handle);
        let result = async {
            self.at_ok(command!(8, "P0={}", handle), err).await?;
            self.default_r2(handle, err).await?;
            self.at_ok(command!(16, "PK=1,3000"), err).await?;
            self.at_ok(command!(8, "P1=0"), err).await?;
            self.at_ok(command!(8, "P8=6"), err).await?;
            self.at_ok(command!(16, "P2={}", port), err).await?;
            self.at_ok(command!(8, "P5=11"), err).await
        }
        .await;
        self.cut = None;
        result
    }

    /// Return the address of the client, when one is connected.
    pub(crate) async fn poll_accept(
        &mut self,
        handle: u8,
    ) -> Result<Option<SocketAddr>, SocketError> {
        let err = SocketError::AcceptError;
        let mut response = [0u8; 128];
        // Read and discard the async messages, such as "Accepted".
        self.at(command!(4, "MR"), &mut response, err).await?;
        self.at(command!(8, "P0={}", handle), &mut response, err)
            .await?;
        let response = self.at(command!(4, "P?"), &mut response, err).await?;
        Ok(parser::p_status(response))
    }

    /// Close the client and wait for the next one. The module does not do it by itself.
    pub(crate) async fn rearm(&mut self, handle: u8) -> Result<(), SocketError> {
        // Before any await: the next client is a new connection.
        self.peer_closed &= !(1 << handle);
        let err = SocketError::AcceptError;
        self.at_ok(command!(8, "P0={}", handle), err).await?;
        self.at_ok(command!(8, "P5=10"), err).await
    }

    pub(crate) async fn stop_server(&mut self, handle: u8) {
        self.udp_ports[handle as usize] = 0;
        // Before any await: a dropped future must not keep the count.
        self.servers &= !(1 << handle);
        let err = SocketError::CloseError;
        // A reset ended the server in the module: send nothing to the dead slot.
        let stale = self.stale & (1 << handle) != 0;
        self.stale &= !(1 << handle);
        self.cut = Some(handle);
        let stopped = async {
            if stale {
                return Ok(());
            }
            self.at_ok(command!(8, "P0={}", handle), err).await?;
            self.at_ok(command!(8, "P5=0"), err).await
        }
        .await;
        self.cut = None;
        if stopped.is_err() {
            debug!("[{}] Error stopping the server", handle);
        }
        // Open -> HalfClosed -> Closed
        self.socket_pool.close(handle);
        self.socket_pool.close(handle);
    }
}

/// A stop with no reply in this time resets the module.
#[cfg(not(test))]
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
const STOP_TIMEOUT: Duration = Duration::from_millis(200);

impl<B> EsWifi<B>
where
    B: Bus,
{
    /// Stop the servers whose listener was dropped. A new `listen` must run it first,
    /// because the module has one server task and the old one would block the new one.
    /// A stop with no reply in 10 s resets the module.
    pub(crate) async fn stop_servers(&self, adapter: &mut DriverState<B>) {
        for handle in 0..4u8 {
            if self.stop_pending.get() & (1 << handle) != 0 {
                self.stop_pending
                    .set(self.stop_pending.get() & !(1 << handle));
                // Only `wedged` gets here with `started == false`: the reset ends the servers.
                if !adapter.started {
                    adapter.stale |= 1 << handle;
                }
                if with_timeout(STOP_TIMEOUT, adapter.stop_server(handle)).await.is_err() {
                    // `cut` stays: the lock guard frees the slot and resets the module.
                    return;
                }
            }
        }
    }
}

impl<B> EsWifi<B>
where
    B: Bus,
{
    /// Start a TCP server on `port`. The module serves one client at a time. Other clients
    /// connect and wait in a queue of up to 6 (`P8=6`). The next `accept` gets the oldest one.
    ///
    /// Waits until `run` has joined the network. Wrap the call in `with_timeout` to limit that wait.
    /// A drop of the future while the commands run resets the module.
    /// Returns `OpenError` when the 4 socket slots are in use, or when 3 servers (TCP listeners
    /// and bound UDP sockets together) already run: with a 4th, `S3` times out on all server sockets.
    pub async fn listen(&self, port: u16) -> Result<EsWifiListener<'_, B>, SocketError> {
        let (handle, generation) = loop {
            {
                let mut adapter = self.lock().await;
                if adapter.joined {
                    self.stop_servers(&mut adapter).await;
                    // A stop timed out: wait for the reset.
                    if adapter.cut.is_some() {
                        continue;
                    }
                    // A reset ended the stale servers in the module.
                    if (adapter.servers & !adapter.stale).count_ones() >= 3 {
                        return Err(SocketError::OpenError);
                    }
                    let handle = adapter.socket()?;
                    if let Err(e) = adapter.listen(handle, port).await {
                        // Open -> HalfClosed -> Closed
                        adapter.socket_pool.close(handle);
                        adapter.socket_pool.close(handle);
                        return Err(e);
                    }
                    adapter.servers |= 1 << handle;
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
pub struct EsWifiListener<'a, B>
where
    B: Bus + 'a,
{
    handle: u8,
    generation: u32,
    served: bool,
    adapter: &'a EsWifi<B>,
    control: DynamicSender<'a, Control>,
}

impl<'a, B> EsWifiListener<'a, B>
where
    B: Bus + 'a,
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
    ) -> Result<(EsWifiSocket<'_, B>, SocketAddr), SocketError> {
        let deadline = Instant::now() + timeout;
        if self.served {
            let mut adapter = self.adapter.lock().await;
            if adapter.generation != self.generation {
                return Err(SocketError::AcceptError);
            }
            adapter.rearm(self.handle).await?;
            self.served = false;
        }
        loop {
            {
                let mut adapter = self.adapter.lock().await;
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
                        write_timeout_ms: self.adapter.write_timeout_ms.get(),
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

impl<'a, B> Drop for EsWifiListener<'a, B>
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
