use crate::EsWifi;
use crate::bus::Bus;
use crate::error::SocketError;
use crate::parser;
use crate::transport::DriverState;
use core::net::IpAddr;
use embassy_time::{Duration, Timer};
use embedded_nal_async::AddrType;

/// The manual limits the name to 64 characters.
const MAX_HOST: usize = 64;

/// 1 to 64 printable ASCII characters. A CR would end the command early and start a new
/// one. A longer name would panic in `command!`.
fn valid_host(host: &str) -> bool {
    (1..=MAX_HOST).contains(&host.len()) && host.bytes().all(|b| b.is_ascii_graphic())
}

impl<B> DriverState<B>
where
    B: Bus,
{
    pub(crate) async fn dns_lookup(&mut self, host: &str) -> Result<IpAddr, SocketError> {
        let mut response = [0u8; 128];
        // The caller checks the host with `valid_host`: a longer host panics in `command!`.
        let reply = self
            .at(
                command!(68, "D0={}", host),
                &mut response,
                SocketError::ReadError,
            )
            .await?;
        parser::d0_addr(reply)
            .map(IpAddr::V4)
            .ok_or(SocketError::DnsError)
    }
}

/// DNS lookup with the module (command `D0`).
///
/// IPv4 only: `AddrType::IPv6` and `get_host_by_address` return `DnsError`. The name has 1 to
/// 64 printable ASCII characters. Waits until `run` has joined the network. A name that is
/// not found returns `DnsError` after about 10 s. A bus failure returns `ReadError`; this
/// includes a lookup that takes longer than the ready timeout of the bus.
///
/// Other sockets and `accept` wait while a lookup runs (about 10 s for a name that is not
/// found; longer when no DNS server answers).
///
/// Do not drop the future (for example with `with_timeout`): the reply stays in the module
/// and corrupts the next command.
///
/// `D0` also stores the result as the remote IP of the selected socket (`P3`). `connect`
/// always sends `P3`, so a client socket is not affected. The effect on a listening socket
/// was checked on hardware: a lookup after `listen` causes no phantom client and `accept`
/// still gets a real one.
impl<B> embedded_nal_async::Dns for EsWifi<B>
where
    B: Bus,
{
    type Error = SocketError;

    async fn get_host_by_name(
        &self,
        host: &str,
        addr_type: AddrType,
    ) -> Result<IpAddr, Self::Error> {
        // Check first: a bad host must not wait for the join and must not be sent.
        if !valid_host(host) || matches!(addr_type, AddrType::IPv6) {
            return Err(SocketError::DnsError);
        }
        loop {
            {
                let mut adapter = self.adapter.lock().await;
                if adapter.joined {
                    return adapter.dns_lookup(host).await;
                }
            }
            Timer::after(Duration::from_millis(100)).await;
        }
    }

    async fn get_host_by_address(
        &self,
        _addr: IpAddr,
        _result: &mut [u8],
    ) -> Result<usize, Self::Error> {
        // The module has no reverse lookup command.
        Err(SocketError::DnsError)
    }
}
