use crate::bus::Bus;
use crate::error::SocketError;
use crate::parser::{self, ConnectResponse};
use crate::transport::{DriverState, PY_DEFAULT_MS};
use crate::{EsWifi, EsWifiSocket, udp};
use core::net::{SocketAddr, SocketAddrV4};
use embassy_time::{Duration, Timer, with_timeout};

/// The slowest handshake seen on the board took 2.6 s. A wedged module never answers.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// The largest PEM that `set_tls_credentials` takes, without the NUL that the driver adds.
/// The largest PEM that worked on the board. A CA PEM of 1842 bytes got no reply and hung the
/// module until a reset. An RSA-2048 key PEM has about 1680 bytes.
pub(crate) const MAX_PEM: usize = 1708;

/// The largest client certificate PEM: the module limit for set 3 is 0x5C8 bytes (firmware
/// source). The module limits for the CA (0x700) and the key (0x6B8) are above `MAX_PEM`.
pub(crate) const MAX_CERT: usize = 1480;

/// A PEM text of 1 to `max` bytes. A DER file would be written to the flash and fail only at
/// connect.
fn valid_pem(pem: &[u8], max: usize) -> bool {
    pem.len() <= max && pem.starts_with(b"-----BEGIN ")
}

impl<B> DriverState<B>
where
    B: Bus,
{
    /// Write one PEM to certificate set 3 (`PG`). The module wants a NUL after the text, and the
    /// length counts it.
    pub(crate) async fn pg(&mut self, ty: u8, pem: &[u8]) -> Result<(), SocketError> {
        let mut buf = heapless::Vec::<u8, { MAX_PEM + 1 + 16 }>::new();
        let header = command!(24, "PG=3,{},{}", ty, pem.len() + 1);
        buf.extend_from_slice(header.as_bytes()).unwrap();
        buf.extend_from_slice(pem).unwrap();
        buf.push(0).unwrap();
        let written = self.write_bus(&[buf.as_slice()]).await;
        // The buffer can hold the client key. Zero it before the `?`.
        buf.fill(0);
        core::hint::black_box(&buf);
        written.map_err(|_| SocketError::WriteError)?;
        let mut response = [0u8; 128];
        let reply = self
            .receive(&mut response)
            .await
            .map_err(|_| SocketError::WriteError)?;
        // A rewrite of the same content on a used slot answers "Match" and OK.
        if parser::command_ok(reply) {
            Ok(())
        } else {
            Err(SocketError::CertificateError)
        }
    }
}

impl<B> DriverState<B>
where
    B: Bus,
{
    /// Set up a TLS client on socket `handle` and connect. With `verify`, `PF` is sent each time,
    /// because a module reset forgets it and the module then uses certificate set 0. Without it,
    /// `P9=0` needs no certificate set. `P6=1` is the only command that waits for the handshake.
    /// `Timeout`: the module did not answer.
    pub(crate) async fn tls_setup(
        &mut self,
        handle: u8,
        remote: SocketAddrV4,
        verify: bool,
    ) -> Result<(), SocketError> {
        let err = SocketError::ConnectError;
        // A reset between `socket` and this lock marked the slot stale: it is ours again.
        self.stale &= !(1 << handle);
        self.at_ok(command!(8, "P0={}", handle), err).await?;
        self.default_r2(handle, err).await?;
        if verify {
            self.at_ok(command!(8, "PF=0,3"), err).await?;
        }
        self.at_ok(command!(8, "P1=3"), err).await?;
        self.at_ok(command!(8, "P9={}", if verify { 2 } else { 0 }), err)
            .await?;
        self.at_ok(command!(32, "P3={}", remote.ip()), err).await?;
        self.at_ok(command!(16, "P4={}", remote.port()), err)
            .await?;
        // `PY` is also the connect timeout: the handshake runs with the module default.
        self.set_py(PY_DEFAULT_MS, err).await?;
        let mut response = [0u8; 256];
        let reply = with_timeout(
            HANDSHAKE_TIMEOUT,
            self.at(command!(8, "P6=1"), &mut response, ()),
        )
        .await
        .map_err(|_| SocketError::Timeout)?
        .map_err(|_| SocketError::Timeout)?;
        match parser::connect_response(reply) {
            Ok((_, ConnectResponse::Ok)) => {
                self.socket_pool.set_connected(handle);
                Ok(())
            }
            _ => Err(err),
        }
    }
}

impl<B> EsWifi<B>
where
    B: Bus,
{
    /// Store the TLS credentials in certificate set 3 of the module (command `PG`), for
    /// [`EsWifi::tls_connect`]. Pass the PEM texts as they are, for example
    /// `include_bytes!("ca.pem")`: the driver adds the NUL that the module needs.
    ///
    /// All three are needed, because the module verifies the server (`P9=2`) only when it has the
    /// CA, a client certificate and a client key together:
    /// - `ca`: the CA of the server certificate.
    /// - `cert`: a client certificate.
    /// - `key`: the key of `cert`. It must be RSA-2048 (`BEGIN RSA PRIVATE KEY`): an EC key makes
    ///   every connect fail. The server does not have to ask for the client certificate.
    ///
    /// Each PEM starts with `-----BEGIN `. The CA and the key have 1 to 1708 bytes, and `cert`
    /// has 1 to 1480 bytes (the module limit). A bad PEM returns
    /// `CertificateError` at once, also when the network is not joined, and nothing is sent.
    /// After that the call waits until `run` has joined the network. It stops at the first write
    /// that the module refuses and returns `CertificateError`; a bus failure returns `WriteError`.
    /// A failure after the first write leaves set 3 mixed (the new CA with the old certificate
    /// and key): call the function again.
    /// The module does not check the PEM text here, but at `tls_connect`. A PEM of 1842 bytes or
    /// more hangs the module (checked on the board), so the limit is 1708 bytes, the largest that
    /// worked.
    ///
    /// Set 3 is the only set that can be written again: sets 0 to 2 are write-once. An identical
    /// rewrite answers `Match` and writes nothing (firmware source). The certificates stay in the
    /// module after a reset and after a power cycle (checked on the board).
    ///
    /// The adapter is locked for the three writes (about 1.5 s). Do not drop the future (for
    /// example with `with_timeout`): the reply stays in the module and corrupts the next command.
    pub async fn set_tls_credentials(
        &self,
        ca: &[u8],
        cert: &[u8],
        key: &[u8],
    ) -> Result<(), SocketError> {
        // Check first: a bad PEM must not wait for the join and must not be sent.
        let pems = [(0u8, ca), (1, cert), (2, key)];
        let max = [MAX_PEM, MAX_CERT, MAX_PEM];
        if !pems.iter().zip(max).all(|(&(_, pem), max)| valid_pem(pem, max)) {
            return Err(SocketError::CertificateError);
        }
        loop {
            {
                let mut adapter = self.lock().await;
                if adapter.joined {
                    for (ty, pem) in pems {
                        adapter.pg(ty, pem).await?;
                    }
                    return Ok(());
                }
            }
            Timer::after(Duration::from_millis(100)).await;
        }
    }
}

impl<B> EsWifi<B>
where
    B: Bus,
{
    /// Open a TLS client connection to `remote`. The module checks the server certificate
    /// against the CA that [`EsWifi::set_tls_credentials`] stored, and the connection is the
    /// same [`EsWifiSocket`] as a TCP one. The limits of the module (firmware C3.5.2.7, checked
    /// on the board):
    /// - IPv4 only. A bad address (IPv6, `0.0.0.0`, port 0) returns `ConnectError` at once.
    /// - TLS 1.2 only, with the ECDHE-ECDSA suites of the module: the server certificate must be
    ///   ECDSA P-256 with SHA-256. RSA and P-384 servers fail.
    /// - No SNI, and no check of the host name or the IP address: any server with a certificate
    ///   from the CA passes. Use a private CA.
    /// - The server handshake must stay under about 1 KB: one leaf certificate, no chain.
    /// - The credentials need an RSA-2048 client identity, see [`EsWifi::set_tls_credentials`].
    ///
    /// Waits until `run` has joined the network. A failed verification or a bad certificate
    /// returns `ConnectError` (28 to 130 ms on the LAN; remote hosts took 280 ms to 2.8 s); there is no
    /// retry. A
    /// closed port or a server handshake of about 1 KB or more hangs the module: after 10 s the
    /// call returns `Timeout`, and the driver resets the module and joins the network again.
    /// That ends every socket, and the open ones return errors: drop them.
    ///
    /// Returns `OpenError` when the 4 socket slots are in use.
    ///
    /// The adapter is locked during the handshake (up to 10 s). Do not drop the future (for
    /// example with `with_timeout`): the reply stays in the module and corrupts the next command,
    /// and the socket slot is lost for good (it stays open, with no socket object to close it).
    pub async fn tls_connect(
        &self,
        remote: SocketAddr,
    ) -> Result<EsWifiSocket<'_, B>, SocketError> {
        self.tls_open(remote, true).await
    }

    /// Open a TLS client connection to `remote` without a server check (`P9=0`). The module
    /// accepts any certificate and does not check the host name, so any server passes. An
    /// attacker on the network can read and change the data. Use it only for tests or on a
    /// network that you trust.
    ///
    /// It does not use the credentials of [`EsWifi::set_tls_credentials`]. `P9=0` does not stay in
    /// the module: the next [`EsWifi::tls_connect`] verifies the server again. The other limits
    /// and the errors are the same as for [`EsWifi::tls_connect`].
    pub async fn tls_connect_insecure(
        &self,
        remote: SocketAddr,
    ) -> Result<EsWifiSocket<'_, B>, SocketError> {
        self.tls_open(remote, false).await
    }

    async fn tls_open(
        &self,
        remote: SocketAddr,
        verify: bool,
    ) -> Result<EsWifiSocket<'_, B>, SocketError> {
        // Check first: a bad address must not wait for the join and must not be sent.
        let remote = udp::remote_v4(remote).ok_or(SocketError::ConnectError)?;
        let handle = self.new_socket().await?;
        let mut adapter = self.lock().await;
        match adapter.tls_setup(handle, remote, verify).await {
            Ok(()) => {}
            Err(SocketError::Timeout) => {
                // The module is wedged and does not answer `P6=0`: reset it. An open slot needs
                // two `close` calls to be free.
                adapter.socket_pool.close(handle);
                adapter.socket_pool.close(handle);
                // New calls wait for `run` to join again, not 60 s on a wedged module.
                adapter.wedge = true;
                return Err(SocketError::Timeout);
            }
            Err(e) => {
                // Best effort: the module can have opened the socket.
                let _ = adapter.close(handle).await;
                adapter.socket_pool.close(handle);
                return Err(e);
            }
        }
        Ok(EsWifiSocket {
            handle,
            adapter: self,
            control: self.control.sender().into(),
            connect_timeout: Duration::from_secs(60),
            write_timeout_ms: self.write_timeout_ms.get(),
            server: false,
        })
    }
}
