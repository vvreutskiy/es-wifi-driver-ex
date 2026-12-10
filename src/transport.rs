use crate::bus::Bus;
use crate::error::SocketError;
use crate::parser;
use crate::socket_pool::SocketPool;
use embassy_time::Duration;
use heapless::String;

/// The module default of `PY`, the timeout of the TCP stack (connect and `S3`), in ms.
pub(crate) const PY_DEFAULT_MS: u16 = 10_000;

/// The `CB` value that the driver sends by default. The module default is 3.
pub(crate) const JOIN_RETRIES_DEFAULT: u8 = 2;

/// The `PY` value for a write timeout, in ms. `PY=0` means "no limit": the module hangs on a
/// stalled write. 30 s stays below the 60 s ready timeout of the bus, so the module answers first.
pub(crate) fn write_timeout_ms(timeout: Duration) -> u16 {
    // Clamp before the conversion: `Duration::MAX` overflows `as_millis` at some tick rates.
    timeout.min(Duration::from_secs(30)).as_millis().max(1) as u16
}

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
    /// The `PY` value of the module, or 0 when it is not known. The driver never sends 0.
    pub(crate) py: u16,
    /// The slot that can hold an MQTT session in the module, and the generation of the connect.
    /// `close` clears it. A reset does not clear it: the sweep in `run` does.
    pub(crate) mqtt: Option<(u8, u32)>,
    /// Bit n is set when slot n was in use at the last reset: the module has forgotten it, so
    /// `close` frees it with no command. `socket` clears the bit.
    pub(crate) stale: u8,
    /// Bit n: slot n is a TCP listener or a bound UDP socket. The module serves at most 3.
    pub(crate) servers: u8,
    /// Bit n: a write (a fast `-1`) or a read (`R0` gave `-1`) saw the peer of slot n close. `socket` and `rearm` clear it.
    pub(crate) peer_closed: u8,
    /// Bit n: slot n has the short UDP and MQTT read timeout (`R2`). The module keeps `R2` on
    /// the slot. A reset clears it.
    pub(crate) short_r2: u8,
    /// The `CB` value of the next join.
    pub(crate) join_retries: u8,
    /// Send `CC=2` at the next join.
    pub(crate) auto_connect: bool,
    /// The last join failed, and no join or `disconnect` came after it.
    pub(crate) join_failed: bool,
    /// The module runs the access point (`run_ap`), not a station.
    pub(crate) ap: bool,
    /// The bus had a timeout: the module may not answer. The lock guard resets it when it drops.
    pub(crate) wedge: bool,
    /// The slot of a listen, bind or server stop whose commands run. A drop of the future then
    /// leaves a reply in the module: the lock guard frees the slot and resets the module.
    pub(crate) cut: Option<u8>,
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
            py: PY_DEFAULT_MS,
            mqtt: None,
            stale: 0,
            servers: 0,
            peer_closed: 0,
            short_r2: 0,
            join_retries: JOIN_RETRIES_DEFAULT,
            auto_connect: false,
            join_failed: false,
            ap: false,
            wedge: false,
            cut: None,
        }
    }

    pub(crate) async fn start(&mut self) -> Result<(), B::Error> {
        info!("Starting eS-WiFi adapter!");
        // A reset drops the Wi-Fi connection and every listening socket.
        self.joined = false;
        self.started = false;
        self.ap = false;
        self.wedge = false;
        self.generation = self.generation.wrapping_add(1);
        self.udp_ports = [0; 4];
        self.stale = self.socket_pool.in_use();
        // A reset restores the default.
        self.py = PY_DEFAULT_MS;
        self.short_r2 = 0;
        // `mqtt` stays: the module forgets the session, but the sweep in `run` must still close
        // the dropped session, and it sends nothing when the generation is old.

        self.bus.reset().await?;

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
            // The RESET pin resets only the module MCU: a stale Wi-Fi chip state made MQTT
            // connects hang until a power cycle. `ZP=4,0` resets the chip (about 260 ms, RAM
            // only). The module refuses it when joined, which it is not after a reset.
            self.send_string(command!(8, "ZP=4,0"), &mut resp).await?;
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
        self.write_bus(&[command]).await?;
        self.receive(response).await
    }

    /// Write to the bus. A bus timeout sets `wedge`. Every write goes through here.
    pub(crate) async fn write_bus(&mut self, parts: &[&[u8]]) -> Result<(), B::Error> {
        let result = self.bus.write(parts).await;
        if let Err(e) = &result {
            self.wedge |= B::is_timeout(e);
        }
        result
    }

    pub(crate) async fn receive<'m>(
        &'m mut self,
        response: &'m mut [u8],
    ) -> Result<&'m [u8], B::Error> {
        let len = match self.bus.read(response).await {
            Ok(len) => len,
            Err(e) => {
                self.wedge |= B::is_timeout(&e);
                return Err(e);
            }
        };
        Ok(&response[0..len])
    }

    pub(crate) fn socket(&mut self) -> Result<u8, SocketError> {
        let h = self.socket_pool.try_open().ok_or(SocketError::OpenError)?;
        self.stale &= !(1 << h);
        self.peer_closed &= !(1 << h);
        trace!("Opened socket {}", h);
        Ok(h)
    }

    /// Send a command and return the reply. A bus error becomes `err`, and the log shows
    /// the two letters of the command that failed, not its arguments: they can hold a password.
    /// The reply is not checked.
    pub(crate) async fn at<'m, const N: usize, E>(
        &'m mut self,
        mut command: String<N>,
        response: &'m mut [u8],
        err: E,
    ) -> Result<&'m [u8], E> {
        if !command.len().is_multiple_of(2) {
            command.push('\n').unwrap();
        }
        let result = self.send(command.as_bytes(), response).await;
        if result.is_err() {
            // Only the command name: the arguments can hold the PSK (C2).
            debug!("AT command failed: {:?}", command.get(..2).unwrap_or(""));
        }
        // The command can hold a password (C2, A2, PM=4). Zero bytes are valid UTF-8.
        unsafe { command.as_mut_vec() }.fill(0);
        core::hint::black_box(&command);
        result.map_err(|_| err)
    }

    /// Set the module default `R2` (5000 ms) on slot `handle` (selected with `P0`), when a UDP
    /// or MQTT socket left the short read timeout on it.
    pub(crate) async fn default_r2<E: Copy>(&mut self, handle: u8, err: E) -> Result<(), E> {
        if self.short_r2 & (1 << handle) != 0 {
            self.at_ok(command!(16, "R2=5000"), err).await?;
            self.short_r2 &= !(1 << handle);
        }
        Ok(())
    }

    /// Send `PY` only when the module has another value. `PY` is one value for the whole module.
    pub(crate) async fn set_py<E: Copy>(&mut self, ms: u16, err: E) -> Result<(), E> {
        if self.py == ms {
            return Ok(());
        }
        // Not known until the module says OK.
        self.py = 0;
        self.at_ok(command!(16, "PY={}", ms), err).await?;
        self.py = ms;
        Ok(())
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
