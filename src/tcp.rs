use crate::bus::Bus;
use crate::error::SocketError;
use crate::parser::{self, CloseResponse, ConnectResponse, ReadResponse, WriteResponse};
use crate::transport::{DriverState, PY_DEFAULT_MS};
use core::net::SocketAddr;
use embassy_time::{Duration, Instant};

impl<B> DriverState<B>
where
    B: Bus,
{
    pub(crate) fn is_connected(&mut self, handle: u8) -> Result<bool, SocketError> {
        Ok(self.socket_pool.is_connected(handle))
    }

    pub(crate) async fn connect(
        &mut self,
        handle: u8,
        remote: SocketAddr,
    ) -> Result<(), SocketError> {
        let err = SocketError::ConnectError;
        let mut response = [0u8; 1024];
        // A reset between `socket` and this lock marked the slot stale: it is ours again.
        self.stale &= !(1 << handle);

        async {
            self.at(command!(8, "P0={}", handle), &mut response, err)
                .await?;
            self.default_r2(handle, err).await?;
            self.at(command!(8, "P1=0"), &mut response, err).await?;
            self.at(command!(32, "P3={}", remote.ip()), &mut response, err)
                .await?;
            self.at(command!(32, "P4={}", remote.port()), &mut response, err)
                .await?;
            // `PY` is also the connect timeout: a short write timeout must not shorten it.
            self.set_py(PY_DEFAULT_MS, err).await?;
            let response = self.at(command!(8, "P6=1"), &mut response, err).await?;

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

    /// Send `data` (not empty) with one `S3` command. Returns the length that the module reports.
    pub(crate) async fn s3(&mut self, data: &[u8]) -> Result<usize, SocketError> {
        let mut response = [0u8; 32];
        let mut prefix = command!(16, "S3={}", data.len()).into_bytes();

        // An odd prefix takes the first data byte, so that the transfer has an even length.
        let (prefix, data) = if prefix.len() % 2 == 0 {
            (&prefix[..], data)
        } else {
            prefix.push(data[0]).unwrap();
            (&prefix[..], &data[1..])
        };

        trace!("Writing {} and {} bytes", prefix.len(), data.len());
        self.write_bus(&[prefix, data])
            .await
            .map_err(|_| SocketError::WriteError)?;

        let response = self
            .receive(&mut response)
            .await
            .map_err(|_| SocketError::WriteError)?;

        match parser::write_response(response) {
            Ok((_, WriteResponse::Ok(len))) => Ok(len),
            // The peer took no data within `PY`. The module sends the same reply for every
            // later `S3` on this connection.
            Ok((_, WriteResponse::Timeout)) => Err(SocketError::Timeout),
            _ => {
                trace!("Error reading response");
                trace!("response:  {:?}", response);
                Err(SocketError::WriteError)
            }
        }
    }

    /// Write `buf` to a TCP or TLS socket with one `S3` for each 1200 bytes. Returns the length
    /// that the module took, which can be less than `buf.len()`. `timeout_ms` is the `PY` value.
    pub(crate) async fn write(
        &mut self,
        handle: u8,
        buf: &[u8],
        timeout_ms: u16,
    ) -> Result<usize, SocketError> {
        // Ok(0) only for an empty buffer (embedded-io), and there is nothing to send.
        if buf.is_empty() {
            return Ok(0);
        }
        let mut response = [0u8; 32];
        trace!("Write request with {} bytes", buf.len());
        self.at(
            command!(8, "P0={}", handle),
            &mut response,
            SocketError::WriteError,
        )
        .await?;
        self.set_py(timeout_ms, SocketError::WriteError).await?;
        let mut sent = 0;
        for chunk in buf.chunks(1200) {
            trace!("Writing {} bytes to adapter", chunk.len());
            let start = Instant::now();
            match self.s3(chunk).await {
                Ok(n) => {
                    // A count above the chunk must not make `write_all` slice out of range.
                    sent += n.min(chunk.len());
                    if n < chunk.len() {
                        break;
                    }
                }
                // A dead peer (FIN or RST) answers `-1` in 8 to 16 ms. A stall takes `PY` and
                // about 220 ms more. With `PY` under about 20 ms the two look the same.
                Err(SocketError::Timeout)
                    if start.elapsed() < Duration::from_millis(timeout_ms.min(100).into()) =>
                {
                    self.peer_closed |= 1 << handle;
                    if sent > 0 {
                        break;
                    }
                    return Err(SocketError::SocketClosed);
                }
                // embedded-io: a write that sent data returns `Ok(n)`, and the next call returns
                // the error. Else a retry sends the chunks twice. The next write gets `SocketClosed`.
                Err(SocketError::Timeout) if sent > 0 => break,
                Err(e) => return Err(e),
            }
        }
        // The module took 0 bytes and said OK. `Ok(0)` would make `write_all` fail.
        if sent == 0 {
            return Err(SocketError::WriteError);
        }
        Ok(sent)
    }

    pub(crate) async fn read(&mut self, handle: u8, buf: &mut [u8]) -> Result<usize, SocketError> {
        let pos = 0;
        //let buf_len = buf.len();

        async {
            let mut response = [0u8; 1470];

            let err = SocketError::ReadError;
            self.at(command!(8, "P0={}", handle), &mut response, err)
                .await?;

            let max_len = buf.len() - pos;
            let len = core::cmp::min(response.len() - 10, max_len);

            self.at(command!(16, "R1={}", len), &mut response, err)
                .await?;
            self.at(command!(8, "R3=1"), &mut response, err).await?;

            // The read command goes out alone: the reply is the data.
            self.write_bus(&[b"R0\x0D\x0A"]).await.map_err(|_| {
                debug!("[{}] READ 4", handle);
                SocketError::ReadError
            })?;

            trace!(
                "Receiving {} bytes, total buffer size is {}, pos is {}",
                len,
                buf.len(),
                pos
            );
            let peer_closed = self.peer_closed & (1 << handle) != 0;
            let response = self.receive(&mut response).await.map_err(|_| {
                debug!("[{}] READ 8", handle);
                SocketError::ReadError
            })?;

            trace!("Response is {} bytes", response.len());
            //trace!("{:02x}", response);

            match parser::parse_response(response) {
                // A write or a read saw the peer close: an empty reply is the end of the stream.
                Ok((_, ReadResponse::Ok(data))) if data.is_empty() && peer_closed => {
                    Err(SocketError::SocketClosed)
                }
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
                    // `-1`: the peer closed (FIN), or the module has no such connection. The module
                    // gives `-1` once, then an empty OK: keep the close for the next read.
                    self.peer_closed |= 1 << handle;
                    Err(SocketError::SocketClosed)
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
        let mqtt_slot = self.mqtt.filter(|&(slot, _)| slot == handle);
        let stale = self.stale & (1 << handle) != 0;
        if stale || mqtt_slot.is_some_and(|(_, generation)| generation != self.generation) {
            self.stale &= !(1 << handle);
            if mqtt_slot.is_some() {
                self.mqtt = None;
            }
            // A reset ended the socket or the session. `P6=0` now could hit a new one on the same slot.
            self.socket_pool.close(handle);
            self.socket_pool.close(handle);
            return Ok(());
        }
        self.udp_ports[handle as usize] = 0;
        self.socket_pool.close(handle);
        let mut response = [0u8; 32];

        let err = SocketError::CloseError;
        self.at(command!(8, "P0={}", handle), &mut response, err)
            .await?;
        let response = self.at(command!(8, "P6=0"), &mut response, err).await?;

        match parser::close_response(response) {
            Ok((_, CloseResponse::Ok)) => {
                debug!("[{}] Connection closed", handle);
                // Not before: after a failed close, `run` tries again, and a new session must wait.
                if mqtt_slot.is_some() {
                    self.mqtt = None;
                }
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
