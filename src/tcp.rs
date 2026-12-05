use crate::error::SocketError;
use crate::parser::{self, CloseResponse, ConnectResponse, ReadResponse, WriteResponse};
use crate::transport::{Cs, DriverState};
use core::net::SocketAddr;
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
    pub(crate) fn is_connected(&mut self, handle: u8) -> Result<bool, SocketError> {
        Ok(self.socket_pool.is_connected(handle))
    }

    pub(crate) async fn connect(&mut self, handle: u8, remote: SocketAddr) -> Result<(), SocketError> {
        let mut response = [0u8; 1024];

        async {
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

            match parser::connect_response(response) {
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
        .await
    }

    pub(crate) async fn write(&mut self, handle: u8, buf: &[u8]) -> Result<usize, SocketError> {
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
                    Self::write_words(&mut self.spi, prefix)
                        .await
                        .map_err(|_| SocketError::WriteError)?;

                    trace!("Writing data of {} bytes", data.len());
                    Self::write_words(&mut self.spi, data)
                        .await
                        .map_err(|_| SocketError::WriteError)?;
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
                    trace!("response:  {:?}", core::str::from_utf8(response).unwrap());
                    Err(SocketError::WriteError)
                }
            }
            .await?;
        }
        Ok(buf.len())
    }

    pub(crate) async fn read(&mut self, handle: u8, buf: &mut [u8]) -> Result<usize, SocketError> {
        let pos = 0;
        //let buf_len = buf.len();

        async {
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

                let mut xfer = *b"0R";
                Self::spi_transfer(&mut self.spi, &mut xfer, b"0R")
                    .await
                    .map_err(|_| {
                        debug!("[{}] READ 6", handle);
                        SocketError::ReadError
                    })?;

                xfer = *b"\n\r";
                Self::spi_transfer(&mut self.spi, &mut xfer, b"\n\r")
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

            match parser::parse_response(response) {
                Ok((_, ReadResponse::Ok(data))) => {
                    if pos + data.len() > buf.len() {
                        trace!(
                            "Buf len is {}, pos is {}, Len is {}, data len is {}",
                            buf.len(),
                            pos,
                            len,
                            data.len()
                        );
                        if let Ok(s) = core::str::from_utf8(data) {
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
                    if let Ok(s) = core::str::from_utf8(response) {
                        trace!("response parsed:  {:?}", s);
                    }
                    trace!("response raw data: {:?}", response);
                    Err(SocketError::ReadError)
                }
            }
        }
        .await
    }

    pub(crate) async fn close(&mut self, handle: u8) -> Result<(), SocketError> {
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

        match parser::close_response(response) {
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
                if let Ok(s) = core::str::from_utf8(response) {
                    debug!("response parsed:  {:?}", s);
                }
                self.socket_pool.close(handle);
                Err(SocketError::CloseError)
            }
        }
    }
}
