use crate::EsWifi;
use crate::bus::Bus;
use crate::error::SocketError;
use crate::parser;
use crate::transport::DriverState;
use embassy_time::{Duration, Timer};

/// The largest PEM that `set_tls_credentials` takes, without the NUL that the driver adds.
/// An RSA-2048 key PEM has about 1680 bytes, and 1688 bytes in one transfer worked on the board.
/// Above 1688 is not tested.
// shortcut: one 2 KB buffer for one transfer, change to a 2-part write if the stack is short.
pub(crate) const MAX_PEM: usize = 2047;

/// A PEM text of 1 to `MAX_PEM` bytes. A DER file would be written to the flash and fail only
/// at connect.
fn valid_pem(pem: &[u8]) -> bool {
    pem.len() <= MAX_PEM && pem.starts_with(b"-----BEGIN ")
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
        self.bus
            .write(&[buf.as_slice()])
            .await
            .map_err(|_| SocketError::WriteError)?;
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

impl<B> EsWifi<B>
where
    B: Bus,
{
    /// Store the TLS credentials in certificate set 3 of the module flash (command `PG`), for
    /// `EsWifi::tls_connect`. Pass the PEM texts as they are, for example
    /// `include_bytes!("ca.pem")`: the driver adds the NUL that the module needs.
    ///
    /// All three are needed, because the module verifies the server (`P9=2`) only when it has the
    /// CA, a client certificate and a client key together:
    /// - `ca`: the CA of the server certificate.
    /// - `cert`: a client certificate.
    /// - `key`: the key of `cert`. It must be RSA-2048 (`BEGIN RSA PRIVATE KEY`): an EC key makes
    ///   every connect fail. The server does not have to ask for the client certificate.
    ///
    /// Each PEM has 1 to 2047 bytes and starts with `-----BEGIN `. A bad PEM returns
    /// `CertificateError` at once, also when the network is not joined, and nothing is sent.
    /// After that the call waits until `run` has joined the network. It stops at the first write
    /// that the module refuses and returns `CertificateError`; a bus failure returns `WriteError`.
    /// The module does not check the PEM text here, but at `tls_connect`. A PEM above 1688 bytes
    /// is not tested on the board.
    ///
    /// Set 3 is the only set that can be written again: sets 0 to 2 are write-once. The call
    /// writes flash each time (it is not known if the module skips an identical write), so call
    /// it only when the files change. The certificates stay in the module after a reset.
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
        if !pems.iter().all(|&(_, pem)| valid_pem(pem)) {
            return Err(SocketError::CertificateError);
        }
        loop {
            {
                let mut adapter = self.adapter.lock().await;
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
