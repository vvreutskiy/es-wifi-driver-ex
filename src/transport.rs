use crate::bus::Bus;
use crate::error::SocketError;
use crate::parser;
use crate::socket_pool::SocketPool;
use heapless::String;

/// Es-WiFi driver state
pub(crate) struct DriverState<B: Bus> {
    pub(crate) bus: B,
    pub(crate) socket_pool: SocketPool,
    pub(crate) joined: bool,
    /// The module has been reset and answers commands, but it may not be on a network.
    pub(crate) started: bool,
    pub(crate) generation: u32,
    /// The local UDP port of each slot, or 0: the remote port of a client (the module takes the
    /// local port from it) or the port of a bound socket. A second socket on a port fails.
    pub(crate) udp_ports: [u16; 4],
}

impl<B: Bus> DriverState<B> {
    pub(crate) fn new(bus: B) -> Self {
        Self {
            bus,
            socket_pool: SocketPool::new(),
            joined: false,
            started: false,
            generation: 0,
            udp_ports: [0; 4],
        }
    }

    pub(crate) async fn start(&mut self) -> Result<(), B::Error> {
        info!("Starting eS-WiFi adapter!");
        // A reset drops the Wi-Fi connection and every listening socket.
        self.joined = false;
        self.started = false;
        self.generation = self.generation.wrapping_add(1);
        self.udp_ports = [0; 4];

        self.bus.reset().await;

        let mut response = [0; 4];
        let pos = self.bus.read_prompt(&mut response).await?;

        let needle = b"\x0D\x0A> ";

        if !response[0..pos].starts_with(needle) {
            info!(
                "eS-WiFi adapter failed to initialize {:?}",
                &response[0..pos]
            );
        } else {
            // disable verbosity
            let mut resp = [0; 16];
            self.send_string(command!(8, "MT=1"), &mut resp).await?;
            info!("eS-WiFi adapter is ready");
        }

        self.started = true;
        Ok(())
    }

    pub(crate) async fn send_string<'m, const N: usize>(
        &'m mut self,
        mut command: String<N>,
        response: &'m mut [u8],
    ) -> Result<&'m [u8], B::Error> {
        if !command.len().is_multiple_of(2) {
            command.push('\x0A').unwrap();
        }
        self.send(command.as_bytes(), response).await
    }

    pub(crate) async fn send<'m>(
        &'m mut self,
        command: &[u8],
        response: &'m mut [u8],
    ) -> Result<&'m [u8], B::Error> {
        self.bus.write(&[command]).await?;
        self.receive(response).await
    }

    pub(crate) async fn receive<'m>(
        &'m mut self,
        response: &'m mut [u8],
    ) -> Result<&'m [u8], B::Error> {
        let len = self.bus.read(response).await?;
        Ok(&response[0..len])
    }

    pub(crate) async fn socket(&mut self) -> Result<u8, SocketError> {
        let h = self
            .socket_pool
            .open()
            .await
            .map_err(|_| SocketError::OpenError)?;
        trace!("Opened socket {}", h);
        Ok(h)
    }

    /// Send a command and return the reply. A bus error becomes `err`, and the log shows
    /// the command that failed. The reply is not checked.
    pub(crate) async fn at<'m, const N: usize, E>(
        &'m mut self,
        mut command: String<N>,
        response: &'m mut [u8],
        err: E,
    ) -> Result<&'m [u8], E> {
        if !command.len().is_multiple_of(2) {
            command.push('\n').unwrap();
        }
        match self.send(command.as_bytes(), response).await {
            Ok(reply) => Ok(reply),
            Err(_) => {
                debug!("AT command failed: {:?}", command.as_str());
                Err(err)
            }
        }
    }

    /// Send a command and check that the reply is OK. Any failure becomes `err`.
    pub(crate) async fn at_ok<const N: usize, E: Copy>(
        &mut self,
        command: String<N>,
        err: E,
    ) -> Result<(), E> {
        let mut response = [0u8; 128];
        let reply = self.at(command, &mut response, err).await?;
        if parser::command_ok(reply) {
            Ok(())
        } else {
            Err(err)
        }
    }
}
