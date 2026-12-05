#![cfg_attr(not(feature = "std"), no_std)]
#![doc = include_str!("../README.md")]
#![warn(missing_docs)]
mod fmt;
mod parser;
mod socket_pool;

use socket_pool::SocketPool;

use embedded_hal::digital::{InputPin, OutputPin};

use {
    core::cell::Cell,
    core::fmt::{Debug, Write as FmtWrite},
    core::net::{IpAddr, SocketAddr},
    embassy_sync::{
        blocking_mutex::raw::NoopRawMutex,
        channel::{Channel, DynamicSender},
    },
    embassy_time::{Duration, Instant, Timer, block_for, with_timeout},
    embedded_hal_async::{digital::Wait, spi::*},
    futures_intrusive::sync::LocalMutex,
    heapless::String,
    parser::{CloseResponse, ConnectResponse, JoinResponse, ReadResponse, WriteResponse},
};

type DriverMutex = NoopRawMutex;

/// Socket error variants
#[derive(Debug, Clone, Copy)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum SocketError {
    /// Error opening socket
    OpenError,
    /// Error connecting with socket
    ConnectError,
    /// Error reading from socket
    ReadError,
    /// Error writing to socket
    WriteError,
    /// Error closing socket
    CloseError,
    /// Attempting to use closed socket
    SocketClosed,
    /// Error starting the TCP server
    ListenError,
    /// The server is not listening any more, for example after an adapter reset
    AcceptError,
    /// Timeout waiting for a client
    Timeout,
}

/// WiFi join errors
#[derive(Debug, Clone, Copy)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum JoinError {
    /// Invalid SSID
    InvalidSsid,
    /// Invalid passkey
    InvalidPassword,
    /// Unknown error
    Unknown,
    /// Error associating to AP
    UnableToAssociate,
}

/// Error type for driver
#[derive(Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Error<SPI, CS, RESET, READY> {
    /// Chip select error
    CS(CS),
    /// Reset pin error
    Reset(RESET),
    /// SPI error
    SPI(SPI),
    /// Ready pin error
    READY(READY),
    /// Socket error
    Socket(SocketError),
    /// Join error
    Join(JoinError),
}

const NAK: u8 = 0x15;

macro_rules! command {
    ($size:tt, $($arg:tt)*) => ({
        //let mut c = String::new();
        //c
        let mut c = String::<$size>::new();
        write!(c, $($arg)*).unwrap();
        c.push_str("\r").unwrap();
        c
    })
}

struct Cs<'a, CS: OutputPin + 'a> {
    cs: &'a mut CS,
}

impl<'a, CS: OutputPin + 'a> Cs<'a, CS> {
    fn new(cs: &'a mut CS) -> Result<Self, CS::Error> {
        cs.set_low()?;
        block_for(Duration::from_micros(1000));
        Ok(Self { cs })
    }
}

impl<'a, CS: OutputPin + 'a> Drop for Cs<'a, CS> {
    fn drop(&mut self) {
        let _ = self.cs.set_high();
        block_for(Duration::from_micros(15));
    }
}

/// Es-WiFi driver state
struct DriverState<SPI, CS, RESET, WAKEUP, READY>
where
    SPI: SpiBus<u8>,
    CS: OutputPin,
    RESET: OutputPin,
    WAKEUP: OutputPin,
    READY: InputPin + Wait,
{
    spi: SPI,
    cs: CS,
    reset: RESET,
    wakeup: WAKEUP,
    ready: READY,
    socket_pool: SocketPool,
    joined: bool,
    generation: u32,
}

impl<SPI, CS, RESET, WAKEUP, READY> DriverState<SPI, CS, RESET, WAKEUP, READY>
where
    SPI: SpiBus<u8>,
    CS: OutputPin,
    RESET: OutputPin,
    WAKEUP: OutputPin,
    READY: InputPin + Wait,
{
    /// Create a new instance of the es-wifi driver using the provided peripheral and pins.
    fn new(spi: SPI, cs: CS, reset: RESET, wakeup: WAKEUP, ready: READY) -> Self {
        Self {
            spi,
            cs,
            reset,
            wakeup,
            ready,
            socket_pool: SocketPool::new(),
            joined: false,
            generation: 0,
        }
    }

    async fn wakeup(&mut self) {
        self.wakeup.set_low().ok().unwrap();
        Timer::after(Duration::from_millis(50)).await;
        self.wakeup.set_high().ok().unwrap();
        Timer::after(Duration::from_millis(50)).await;
    }

    async fn reset(&mut self) {
        self.reset.set_low().ok().unwrap();
        Timer::after(Duration::from_millis(50)).await;
        self.reset.set_high().ok().unwrap();
        Timer::after(Duration::from_millis(50)).await;
    }

    async fn wait_ready(
        &mut self,
    ) -> Result<(), Error<SPI::Error, CS::Error, RESET::Error, READY::Error>> {
        // Level-sensitive wait: an edge can be missed between the level check and the wait.
        self.ready.wait_for_high().await.map_err(Error::READY)?;
        Ok(())
    }

    async fn start(
        &mut self,
    ) -> Result<(), Error<SPI::Error, CS::Error, RESET::Error, READY::Error>> {
        info!("Starting eS-WiFi adapter!");
        // A reset drops the WiFi connection and every listening socket.
        self.joined = false;
        self.generation = self.generation.wrapping_add(1);

        self.reset().await;
        self.wakeup().await;

        let mut response = [0; 4];
        let mut pos = 0;

        self.wait_ready().await?;
        {
            let _cs = Cs::new(&mut self.cs).map_err(Error::CS)?;
            loop {
                if self.ready.is_low().map_err(Error::READY)? {
                    break;
                }

                if pos >= response.len() {
                    break;
                }

                let mut chunk = [0x0A, 0x0A];
                Self::spi_transfer(&mut self.spi, &mut chunk, &[0x0A, 0x0A]).await?;

                // reverse order going from 16 -> 2*8 bits
                if chunk[1] != NAK {
                    response[pos] = chunk[1];
                    pos += 1;
                }
                if chunk[0] != NAK {
                    response[pos] = chunk[0];
                    pos += 1;
                }
            }
        }

        let needle = &[b'\r', b'\n', b'>', b' '];

        if !response[0..pos].starts_with(needle) {
            info!(
                "eS-WiFi adapter failed to initialize {:?}",
                &response[0..pos]
            );
        } else {
            // disable verbosity
            let mut resp = [0; 16];
            self.send_string(command!(8, "MT=1"), &mut resp).await?;
            //self.state = State::Ready;
            info!("eS-WiFi adapter is ready");
        }

        Ok(())
    }

    async fn join_wep(&mut self, ssid: &str, password: &str) -> Result<IpAddr, JoinError> {
        let mut response = [0; 1024];

        self.send_string(command!(36, "CB=2"), &mut response)
            .await
            .map_err(|_| JoinError::InvalidSsid)?;

        self.send_string(command!(36, "C1={}", ssid), &mut response)
            .await
            .map_err(|_| JoinError::InvalidSsid)?;

        self.send_string(command!(72, "C2={}", password), &mut response)
            .await
            .map_err(|_| JoinError::InvalidPassword)?;

        self.send_string(command!(8, "C3=4"), &mut response)
            .await
            .map_err(|_| JoinError::Unknown)?;

        let response = self
            .send_string(command!(4, "C0"), &mut response)
            .await
            .map_err(|_| JoinError::Unknown)?;

        //info!("[[{}]]", response);

        let parse_result = parser::join_response(&response);

        match parse_result {
            Ok((_, response)) => match response {
                JoinResponse::Ok(ip) => Ok(ip),
                JoinResponse::JoinError => Err(JoinError::UnableToAssociate),
            },
            Err(_) => {
                trace!("{:?}", &response);
                Err(JoinError::UnableToAssociate)
            }
        }
    }

    async fn send_string<'m, const N: usize>(
        &'m mut self,
        mut command: String<N>,
        response: &'m mut [u8],
    ) -> Result<&'m [u8], Error<SPI::Error, CS::Error, RESET::Error, READY::Error>> {
        if command.len() % 2 != 0 {
            command.push('\n').unwrap();
        }
        self.send(command.as_bytes(), response).await
    }

    async fn send<'m>(
        &'m mut self,
        command: &[u8],
        response: &'m mut [u8],
    ) -> Result<&'m [u8], Error<SPI::Error, CS::Error, RESET::Error, READY::Error>> {
        //trace!("send {:?}", core::str::from_utf8(&command[..]).unwrap());

        self.wait_ready().await?;
        {
            let _cs = Cs::new(&mut self.cs).map_err(Error::CS)?;
            for chunk in command.chunks(2) {
                let mut xfer: [u8; 2] = [0; 2];
                xfer[1] = chunk[0];
                if chunk.len() == 2 {
                    xfer[0] = chunk[1]
                } else {
                    xfer[0] = 0x0A
                }

                let a = xfer[0];
                let b = xfer[1];
                Self::spi_transfer(&mut self.spi, &mut xfer[..], &[a, b]).await?;
            }
            /*assert!(command.len() % 2 == 0);
            self.spi.transfer(&mut command[..]).map_err(SPI)?;*/
        }
        //info!("sent! awaiting response");

        self.receive(response).await
    }

    async fn spi_transfer(
        spi: &mut SPI,
        rx: &mut [u8],
        _tx: &[u8],
    ) -> Result<(), Error<SPI::Error, CS::Error, RESET::Error, READY::Error>> {
        spi.transfer_in_place(rx).await.map_err(Error::SPI)?;
        Ok(())
    }

    async fn receive<'m>(
        &'m mut self,
        response: &'m mut [u8],
    ) -> Result<&'m [u8], Error<SPI::Error, CS::Error, RESET::Error, READY::Error>> {
        let mut pos = 0;

        //trace!("Awaiting response ready");
        self.wait_ready().await?;
        //trace!("Response ready... reading");

        let _cs = Cs::new(&mut self.cs).map_err(Error::CS)?;

        while self.ready.is_high().map_err(Error::READY)? && response.len() - pos > 0 {
            //trace!("Receive pos({}), len({})", pos, response.len());

            let mut xfer: [u8; 2] = [0x0A, 0x0A];
            Self::spi_transfer(&mut self.spi, &mut xfer, &[0x0A, 0x0A]).await?;

            if xfer[0] == NAK {
                block_for(Duration::from_micros(1));
            }

            if !self.ready.is_high().map_err(Error::READY)? {
                if xfer[0] == NAK {
                    if xfer[1] != NAK {
                        response[pos] = xfer[1];
                        pos += 1;
                    }
                    break;
                }
            }
            response[pos] = xfer[1];
            pos += 1;

            response[pos] = xfer[0];
            pos += 1;
        }
        Ok(&response[0..pos])
    }

    async fn socket(&mut self) -> Result<u8, SocketError> {
        let h = self
            .socket_pool
            .open()
            .await
            .map_err(|_| SocketError::OpenError)?;
        trace!("Opened socket {}", h);
        Ok(h)
    }

    /// Send a command and check that the reply is OK.
    async fn command_ok<const N: usize>(&mut self, command: String<N>) -> bool {
        let mut response = [0u8; 128];
        match self.send_string(command, &mut response).await {
            Ok(r) => parser::command_ok(r),
            Err(_) => false,
        }
    }

    async fn listen(&mut self, handle: u8, port: u16) -> Result<(), SocketError> {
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
    async fn poll_accept(&mut self, handle: u8) -> Result<Option<SocketAddr>, SocketError> {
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
    async fn rearm(&mut self, handle: u8) -> Result<(), SocketError> {
        if self.command_ok(command!(8, "P0={}", handle)).await
            && self.command_ok(command!(8, "P5=10")).await
        {
            Ok(())
        } else {
            Err(SocketError::AcceptError)
        }
    }

    async fn stop_server(&mut self, handle: u8) {
        if !(self.command_ok(command!(8, "P0={}", handle)).await
            && self.command_ok(command!(8, "P5=0")).await)
        {
            debug!("[{}] Error stopping the server", handle);
        }
        // Open -> HalfClosed -> Closed
        self.socket_pool.close(handle);
        self.socket_pool.close(handle);
    }

    fn is_connected(&mut self, handle: u8) -> Result<bool, SocketError> {
        Ok(self.socket_pool.is_connected(handle))
    }

    async fn connect(&mut self, handle: u8, remote: SocketAddr) -> Result<(), SocketError> {
        let mut response = [0u8; 1024];
        let result = async {
            self.send_string(command!(8, "P0={}", handle), &mut response)
                .await
                .map_err(|_| {
                    trace!("[{}] CONNECT 1", handle);
                    SocketError::ConnectError
                })?;

            self.send_string(command!(8, "P1=0"), &mut response)
                .await
                .map_err(|_| {
                    trace!("[{}] CONNECT 2", handle);

                    SocketError::ConnectError
                })?;
            /*
            IpProtocol::Udp => {
                self.send_string(command!(8, "P1=1"), &mut response)
                    .await
                    .map_err(|_| SocketError::ConnectError)?;
            }
            */

            self.send_string(command!(32, "P3={}", remote.ip()), &mut response)
                .await
                .map_err(|_| {
                    trace!("[{}] CONNECT 3", handle);
                    SocketError::ConnectError
                })?;

            self.send_string(command!(32, "P4={}", remote.port()), &mut response)
                .await
                .map_err(|_| {
                    trace!("[{}] CONNECT 4", handle);
                    SocketError::ConnectError
                })?;

            let response = self
                .send_string(command!(8, "P6=1"), &mut response)
                .await
                .map_err(|_| {
                    trace!("[{}] CONNECT 5", handle);
                    SocketError::ConnectError
                })?;

            match parser::connect_response(&response) {
                Ok((_, ConnectResponse::Ok)) => {
                    self.socket_pool.set_connected(handle);
                    Ok(())
                }
                Ok((_, _)) => {
                    trace!("[{}] CONNECT 6", handle);
                    Err(SocketError::ConnectError)
                }
                Err(_) => {
                    trace!("[{}] CONNECT 7", handle);
                    Err(SocketError::ConnectError)
                }
            }
        }
        .await;
        result
    }

    async fn write(&mut self, handle: u8, buf: &[u8]) -> Result<usize, SocketError> {
        let mut response = [0u8; 32];
        let mut remaining = buf.len();
        trace!("Write request with {} bytes", remaining);
        self.send_string(command!(8, "P0={}", handle), &mut response)
            .await
            .map_err(|_| SocketError::WriteError)?;
        while remaining > 0 {
            // info!("Writing buf with len {}", len);

            let to_send = core::cmp::min(1200, remaining);
            trace!("Writing {} bytes to adapter", to_send);

            async {
                let mut prefix = command!(16, "S3={}", to_send).into_bytes();

                let (prefix, data) = if prefix.len() % 2 == 0 {
                    (&prefix[..], &buf[..to_send])
                } else {
                    prefix.push(buf[0]).unwrap();
                    (&prefix[..], &buf[1..to_send])
                };

                self.wait_ready()
                    .await
                    .map_err(|_| SocketError::WriteError)?;

                {
                    let _cs = Cs::new(&mut self.cs).map_err(|_| SocketError::WriteError)?;

                    trace!("Writing prefix of {} bytes", prefix.len());
                    for chunk in prefix.chunks(2) {
                        let mut xfer: [u8; 2] = [0; 2];
                        xfer[1] = chunk[0];
                        if chunk.len() == 2 {
                            xfer[0] = chunk[1]
                        } else {
                            xfer[0] = 0x0A
                        }

                        let a = xfer[0];
                        let b = xfer[1];

                        Self::spi_transfer(&mut self.spi, &mut xfer, &[a, b])
                            .await
                            .map_err(|_| SocketError::WriteError)?;
                    }

                    trace!("Writing data of {} bytes", data.len());
                    for chunk in data.chunks(2) {
                        let mut xfer: [u8; 2] = [0; 2];
                        xfer[1] = chunk[0];
                        if chunk.len() == 2 {
                            xfer[0] = chunk[1]
                        } else {
                            xfer[0] = 0x0A
                        }

                        let a = xfer[0];
                        let b = xfer[1];

                        Self::spi_transfer(&mut self.spi, &mut xfer, &[a, b])
                            .await
                            .map_err(|_| SocketError::WriteError)?;
                    }
                }

                let response = self
                    .receive(&mut response)
                    .await
                    .map_err(|_| SocketError::WriteError)?;

                if let Ok((_, WriteResponse::Ok(len))) = parser::write_response(response) {
                    remaining -= to_send;
                    Ok(len)
                } else {
                    trace!("Error reading response");
                    trace!("response:  {:?}", core::str::from_utf8(&response).unwrap());
                    Err(SocketError::WriteError)
                }
            }
            .await?;
        }
        Ok(buf.len())
    }

    async fn read(&mut self, handle: u8, buf: &mut [u8]) -> Result<usize, SocketError> {
        let pos = 0;
        //let buf_len = buf.len();
        let result = async {
            let mut response = [0u8; 1470];

            self.send_string(command!(8, "P0={}", handle), &mut response)
                .await
                .map_err(|_| {
                    debug!("[{}] READ 1", handle);
                    SocketError::ReadError
                })?;

            let maxlen = buf.len() - pos;
            let len = core::cmp::min(response.len() - 10, maxlen);

            self.send_string(command!(16, "R1={}", len), &mut response)
                .await
                .map_err(|_| {
                    debug!("[{}] READ 2", handle);
                    SocketError::ReadError
                })?;

            /*
            self.send_string(&command!(8, "R2=10000"), &mut response)
                .await
                .map_err(|_| SocketError::ReadError)?;
            */

            self.send_string(command!(8, "R3=1"), &mut response)
                .await
                .map_err(|_| {
                    debug!("[{}] READ 3", handle);
                    SocketError::ReadError
                })?;

            self.wait_ready().await.map_err(|_| {
                debug!("[{}] READ 4", handle);
                SocketError::ReadError
            })?;

            {
                let _cs = Cs::new(&mut self.cs).map_err(|_| {
                    debug!("[{}] READ 5", handle);
                    SocketError::ReadError
                })?;

                let mut xfer = [b'0', b'R'];
                Self::spi_transfer(&mut self.spi, &mut xfer, &[b'0', b'R'])
                    .await
                    .map_err(|_| {
                        debug!("[{}] READ 6", handle);
                        SocketError::ReadError
                    })?;

                xfer = [b'\n', b'\r'];
                Self::spi_transfer(&mut self.spi, &mut xfer, &[b'\n', b'\r'])
                    .await
                    .map_err(|_| {
                        debug!("[{}] READ 7", handle);
                        SocketError::ReadError
                    })?;
            }

            trace!(
                "Receiving {} bytes, total buffer size is {}, pos is {}",
                len,
                buf.len(),
                pos
            );
            let response = self.receive(&mut response).await.map_err(|_| {
                debug!("[{}] READ 8", handle);
                SocketError::ReadError
            })?;

            trace!("Response is {} bytes", response.len());
            //trace!("{:02x}", response);

            match parser::parse_response(&response) {
                Ok((_, ReadResponse::Ok(data))) => {
                    if pos + data.len() > buf.len() {
                        trace!(
                            "Buf len is {}, pos is {}, Len is {}, data len is {}",
                            buf.len(),
                            pos,
                            len,
                            data.len()
                        );
                        if let Ok(s) = core::str::from_utf8(&data) {
                            trace!("response parsed:  {:?}", s);
                        }
                        trace!("response raw data: {:?}", response);
                        Err(SocketError::ReadError)
                    } else {
                        for (i, b) in data.iter().enumerate() {
                            buf[pos + i] = *b;
                        }
                        trace!("Read {} bytes", data.len());
                        Ok(data.len())
                    }
                }
                Ok((_, ReadResponse::Err)) => {
                    trace!("[{}] READ 9 ReadResponse::Err", handle);
                    //      warn!("response raw data: {:02x}", response);
                    Err(SocketError::ReadError)
                }
                _ => {
                    warn!("[{}] READ 9 parse error", handle);
                    if let Ok(s) = core::str::from_utf8(&response[..]) {
                        trace!("response parsed:  {:?}", s);
                    }
                    trace!("response raw data: {:?}", response);
                    Err(SocketError::ReadError)
                }
            }
        }
        .await;

        result
    }

    async fn close(&mut self, handle: u8) -> Result<(), SocketError> {
        trace!("Closing connection for {}", handle);
        self.socket_pool.close(handle);
        let mut response = [0u8; 32];

        self.send_string(command!(8, "P0={}", handle), &mut response)
            .await
            .map_err(|_| {
                debug!("[{}] CLOSE 1", handle);
                SocketError::CloseError
            })?;

        let response = self
            .send_string(command!(8, "P6=0"), &mut response)
            .await
            .map_err(|_| {
                debug!("[{}] CLOSE 2", handle);
                SocketError::CloseError
            })?;

        match parser::close_response(&response) {
            Ok((_, CloseResponse::Ok)) => {
                debug!("[{}] Connection closed", handle);
                self.socket_pool.close(handle);
                Ok(())
            }
            Ok((_, _)) => {
                debug!("[{}] Error1 closing connection", handle);
                /*info!(
                    "[{}] close response:  {:?}",
                    handle,
                    core::str::from_utf8(&response).unwrap()
                );*/
                self.socket_pool.close(handle);
                Err(SocketError::CloseError)
            }
            Err(_) => {
                debug!("[{}] Error2 closing connection", handle);
                //info!("[{}] close response: {:x}", handle, response,);
                if let Ok(s) = core::str::from_utf8(&response) {
                    debug!("response parsed:  {:?}", s);
                }
                self.socket_pool.close(handle);
                Err(SocketError::CloseError)
            }
        }
    }
}

/// eS-WiFi driver.
pub struct EsWifi<SPI, CS, RESET, WAKEUP, READY>
where
    SPI: SpiBus<u8>,
    CS: OutputPin,
    RESET: OutputPin,
    WAKEUP: OutputPin,
    READY: InputPin + Wait,
{
    adapter: LocalMutex<DriverState<SPI, CS, RESET, WAKEUP, READY>>,
    control: Channel<DriverMutex, Control, 4>,
    /// Bit n is set when the server on socket n has been dropped and not yet stopped.
    stop_pending: Cell<u8>,
}

impl<SPI, CS, RESET, WAKEUP, READY> EsWifi<SPI, CS, RESET, WAKEUP, READY>
where
    SPI: SpiBus<u8>,
    CS: OutputPin,
    RESET: OutputPin,
    WAKEUP: OutputPin,
    READY: InputPin + Wait,
{
    /// Create a new instance of the driver.
    pub fn new(spi: SPI, cs: CS, reset: RESET, wakeup: WAKEUP, ready: READY) -> Self {
        let state = DriverState::new(spi, cs, reset, wakeup, ready);
        Self {
            adapter: LocalMutex::new(state, true),
            control: Channel::new(),
            stop_pending: Cell::new(0),
        }
    }

    /// Stop the servers whose listener was dropped. A new `listen` must run it first,
    /// because the module has one server task and the old one would block the new one.
    async fn stop_servers(&self, adapter: &mut DriverState<SPI, CS, RESET, WAKEUP, READY>) {
        for handle in 0..4u8 {
            if self.stop_pending.get() & (1 << handle) != 0 {
                self.stop_pending
                    .set(self.stop_pending.get() & !(1 << handle));
                // One attempt: the module frees the listener on its own at the next reset.
                let _ = with_timeout(Duration::from_secs(10), adapter.stop_server(handle)).await;
            }
        }
    }

    async fn new_socket(&self) -> Result<u8, SocketError> {
        let mut adapter = self.adapter.lock().await;
        let handle = adapter.socket().await?;
        Ok(handle)
    }

    async fn reset(
        &self,
        ssid: &str,
        psk: &str,
    ) -> Result<(), Error<SPI::Error, CS::Error, RESET::Error, READY::Error>> {
        let mut adapter = self.adapter.lock().await;
        adapter.start().await?;
        debug!("Joining WiFi network...");
        adapter
            .join_wep(ssid, psk)
            .await
            .map_err(|e| Error::Join(e))?;
        debug!("WiFi network joined");
        adapter.joined = true;
        Ok(())
    }

    /// Run driver stack
    pub async fn run(
        &self,
        ssid: &str,
        psk: &str,
    ) -> Result<(), Error<SPI::Error, CS::Error, RESET::Error, READY::Error>> {
        self.reset(ssid, psk).await?;
        loop {
            match self.control.receive().await {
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

/// Socket representing a single connection.
pub struct EsWifiSocket<'a, SPI, CS, RESET, WAKEUP, READY>
where
    SPI: SpiBus<u8> + 'a,
    CS: OutputPin + 'a,
    RESET: OutputPin + 'a,
    WAKEUP: OutputPin + 'a,
    READY: InputPin + Wait + 'a,
{
    handle: u8,
    adapter: &'a EsWifi<SPI, CS, RESET, WAKEUP, READY>,
    control: DynamicSender<'a, Control>,
    connect_timeout: Duration,
    server: bool,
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
                        control: self.control.clone(),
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

enum Control {
    Close(u8),
    StopServer,
}

impl core::fmt::Display for SocketError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Debug::fmt(self, f)
    }
}

impl core::error::Error for SocketError {}
