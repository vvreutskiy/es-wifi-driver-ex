use crate::error::{Error, SocketError};
use crate::parser;
use crate::socket_pool::SocketPool;
use embassy_time::{Duration, Timer, block_for};
use embedded_hal::digital::{InputPin, OutputPin};
use embedded_hal_async::{digital::Wait, spi::*};
use heapless::String;

const NAK: u8 = 0x15;

pub(crate) struct Cs<'a, CS: OutputPin + 'a> {
    cs: &'a mut CS,
}

impl<'a, CS: OutputPin + 'a> Cs<'a, CS> {
    pub(crate) fn new(cs: &'a mut CS) -> Result<Self, CS::Error> {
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
pub(crate) struct DriverState<SPI, CS, RESET, WAKEUP, READY>
where
    SPI: SpiBus<u8>,
    CS: OutputPin,
    RESET: OutputPin,
    WAKEUP: OutputPin,
    READY: InputPin + Wait,
{
    pub(crate) spi: SPI,
    pub(crate) cs: CS,
    pub(crate) reset: RESET,
    pub(crate) wakeup: WAKEUP,
    pub(crate) ready: READY,
    pub(crate) socket_pool: SocketPool,
    pub(crate) joined: bool,
    pub(crate) generation: u32,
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
    pub(crate) fn new(spi: SPI, cs: CS, reset: RESET, wakeup: WAKEUP, ready: READY) -> Self {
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

    pub(crate) async fn wakeup(&mut self) {
        self.wakeup.set_low().ok().unwrap();
        Timer::after(Duration::from_millis(50)).await;
        self.wakeup.set_high().ok().unwrap();
        Timer::after(Duration::from_millis(50)).await;
    }

    pub(crate) async fn reset(&mut self) {
        self.reset.set_low().ok().unwrap();
        Timer::after(Duration::from_millis(50)).await;
        self.reset.set_high().ok().unwrap();
        Timer::after(Duration::from_millis(50)).await;
    }

    pub(crate) async fn wait_ready(
        &mut self,
    ) -> Result<(), Error<SPI::Error, CS::Error, RESET::Error, READY::Error>> {
        // Level-sensitive wait: an edge can be missed between the level check and the wait.
        self.ready.wait_for_high().await.map_err(Error::READY)?;
        Ok(())
    }

    pub(crate) async fn start(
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

        let needle = b"\r\n> ";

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

    pub(crate) async fn send_string<'m, const N: usize>(
        &'m mut self,
        mut command: String<N>,
        response: &'m mut [u8],
    ) -> Result<&'m [u8], Error<SPI::Error, CS::Error, RESET::Error, READY::Error>> {
        if !command.len().is_multiple_of(2) {
            command.push('\n').unwrap();
        }
        self.send(command.as_bytes(), response).await
    }

    pub(crate) async fn send<'m>(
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

    pub(crate) async fn spi_transfer(
        spi: &mut SPI,
        rx: &mut [u8],
        _tx: &[u8],
    ) -> Result<(), Error<SPI::Error, CS::Error, RESET::Error, READY::Error>> {
        spi.transfer_in_place(rx).await.map_err(Error::SPI)?;
        Ok(())
    }

    /// Send bytes as 16-bit words, swapped. An odd last byte is padded with `\n`.
    pub(crate) async fn write_words(
        spi: &mut SPI,
        bytes: &[u8],
    ) -> Result<(), Error<SPI::Error, CS::Error, RESET::Error, READY::Error>> {
        for chunk in bytes.chunks(2) {
            let mut xfer = [if chunk.len() == 2 { chunk[1] } else { 0x0A }, chunk[0]];
            Self::spi_transfer(spi, &mut xfer, &[]).await?;
        }
        Ok(())
    }

    pub(crate) async fn receive<'m>(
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

            if !self.ready.is_high().map_err(Error::READY)? && xfer[0] == NAK {
                if xfer[1] != NAK {
                    response[pos] = xfer[1];
                    pos += 1;
                }
                break;
            }
            response[pos] = xfer[1];
            pos += 1;

            response[pos] = xfer[0];
            pos += 1;
        }
        Ok(&response[0..pos])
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
