use crate::bus::Bus;
use crate::error::{JoinError, SocketError};
use crate::parser::{self, JoinResponse};
use crate::transport::DriverState;
use crate::{AccessPoint, IpConfig, MAX_ACCESS_POINTS, Security};
use core::net::{IpAddr, Ipv4Addr};
use embassy_time::{Duration, with_timeout};

/// The smallest `GT` value that is a time: 2023-11-14. Before the module has the time, `GT`
/// sends its uptime in seconds, which reaches this value only after 53 years.
const MIN_UTC_SECS: u64 = 1_700_000_000;

/// A scan took up to 2.6 s on the board. A module that did not answer in 10 s never answered
/// (spike 2026-12-09): only a reset recovers it.
#[cfg(not(test))]
const SCAN_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
const SCAN_TIMEOUT: Duration = Duration::from_millis(200);

impl<B> DriverState<B>
where
    B: Bus,
{
    pub(crate) async fn join(
        &mut self,
        ssid: &str,
        password: &str,
        security: Security,
        ip_config: IpConfig,
    ) -> Result<IpAddr, JoinError> {
        let mut response = [0; 1024];

        self.at(
            command!(36, "CB={}", self.join_retries),
            &mut response,
            JoinError::Unknown,
        )
        .await?;
        // After CB and before C1 (checked on the board). RAM only: a reset clears it.
        if self.auto_connect {
            self.at_ok(command!(8, "CC=2"), JoinError::Unknown).await?;
        }
        self.at(
            command!(36, "C1={}", ssid),
            &mut response,
            // `run` checked the SSID, and the module rejects only a long one: this is the bus.
            JoinError::Unknown,
        )
        .await?;
        if security != Security::Open {
            self.at(
                command!(72, "C2={}", password),
                &mut response,
                JoinError::InvalidPassword,
            )
            .await?;
        }
        // A rejected value is an error: the module would join with its old security type.
        self.at_ok(command!(8, "C3={}", security as u8), JoinError::Unknown)
            .await?;
        // A module reset restores DHCP and clears the static addresses: send them at each join.
        // C4 is always sent: a rejected C4 command stores 0 (no DHCP) without a sign.
        let err = JoinError::InvalidIpConfig;
        match ip_config {
            IpConfig::Dhcp => self.at_ok(command!(8, "C4=1"), err).await?,
            IpConfig::Static(s) => {
                self.at_ok(command!(8, "C4=0"), err).await?;
                self.at_ok(command!(20, "C6={}", s.ip), err).await?;
                self.at_ok(command!(20, "C7={}", s.netmask), err).await?;
                self.at_ok(command!(20, "C8={}", s.gateway), err).await?;
                self.at_ok(command!(20, "C9={}", s.dns1), err).await?;
                let dns2 = s.dns2.unwrap_or(Ipv4Addr::UNSPECIFIED);
                self.at_ok(command!(20, "CA={}", dns2), err).await?;
            }
        }
        let response = self
            .at(command!(4, "C0"), &mut response, JoinError::Unknown)
            .await?;

        let parse_result = parser::join_response(response);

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

    /// Start the access point. The key is not logged: `at` logs only the command name.
    pub(crate) async fn start_ap(&mut self, c: &crate::ApConfig<'_>) -> Result<(), JoinError> {
        // Else the DHCP message of a new station comes in front of the next reply (board).
        self.at_ok(command!(8, "MS=1"), JoinError::Unknown).await?;
        self.at_ok(command!(40, "AS=0,{}", c.ssid), JoinError::InvalidSsid).await?;
        self.at_ok(command!(8, "A1=3"), JoinError::Unknown).await?;
        self.at_ok(command!(40, "A2={}", c.key), JoinError::InvalidPassword).await?;
        self.at_ok(command!(8, "AC={}", c.channel), JoinError::Unknown).await?;
        let mut response = [0u8; 256]; // 159 bytes on the board
        let reply = self.at(command!(4, "AD"), &mut response, JoinError::Unknown).await?;
        // Not `command_ok`: the SSID in the reply can contain "ERROR".
        let up = reply.ends_with(b"\r\nOK\r\n> ")
            && reply.windows(24).any(|w| w == b"[JOIN   ] !DIRECTCONNECT");
        if up { Ok(()) } else { Err(JoinError::UnableToAssociate) }
    }

    pub(crate) async fn link_up(&mut self) -> Result<bool, SocketError> {
        let err = SocketError::ReadError;
        let mut response = [0u8; 32];
        let reply = self.at(command!(4, "CS"), &mut response, err).await?;
        parser::cs_status(reply).ok_or(err)
    }

    pub(crate) async fn rssi(&mut self) -> Result<Option<i16>, SocketError> {
        let err = SocketError::ReadError;
        let mut response = [0u8; 32];
        let reply = self.at(command!(4, "CR"), &mut response, err).await?;
        // 0 means that the module is not associated with an access point.
        let rssi = parser::cr_rssi(reply).ok_or(err)?;
        Ok((rssi != 0).then_some(rssi))
    }

    pub(crate) async fn utc_time(&mut self) -> Result<Option<u64>, SocketError> {
        let err = SocketError::ReadError;
        let mut response = [0u8; 32];
        let reply = self.at(command!(4, "GT"), &mut response, err).await?;
        let secs = parser::gt_value(reply).ok_or(err)?;
        Ok((secs >= MIN_UTC_SECS).then_some(secs))
    }

    pub(crate) async fn app_info(&mut self) -> Result<crate::AppInfo, SocketError> {
        let err = SocketError::ReadError;
        let mut response = [0u8; 160];
        let reply = self.at(command!(4, "I?"), &mut response, err).await?;
        parser::i_info(reply).ok_or(err)
    }

    pub(crate) async fn system_settings(&mut self) -> Result<crate::SystemSettings, SocketError> {
        let err = SocketError::ReadError;
        let mut response = [0u8; 256];
        let reply = self.at(command!(4, "Z?"), &mut response, err).await?;
        parser::z_settings(reply).ok_or(err)
    }

    pub(crate) async fn mac(&mut self) -> Result<[u8; 6], SocketError> {
        let err = SocketError::ReadError;
        let mut response = [0u8; 32];
        let reply = self.at(command!(4, "Z5"), &mut response, err).await?;
        parser::z5_mac(reply).ok_or(err)
    }

    pub(crate) async fn network_info(&mut self) -> Result<crate::NetworkInfo, SocketError> {
        let err = SocketError::ReadError;
        // About 120 bytes; 32-byte SSID and 64-byte password: about 210.
        let mut response = [0u8; 256];
        let info = self
            .at(command!(4, "C?"), &mut response, err)
            .await
            .ok()
            .and_then(parser::c_info);
        // The reply holds the password in plain text. Also cleared after a bus error (partial data).
        response.fill(0);
        core::hint::black_box(&response);
        info.ok_or(err)
    }

    /// Scan all channels, or only `channel` with the `F3` filter.
    pub(crate) async fn scan(
        &mut self,
        channel: Option<u8>,
    ) -> Result<heapless::Vec<AccessPoint, MAX_ACCESS_POINTS>, SocketError> {
        let err = SocketError::ReadError;
        if let Some(ch) = channel
            && self.at_ok(command!(8, "F3={}", ch), err).await.is_err()
        {
            // The filter state is not known: a reset clears it.
            self.wedge = true;
            return Err(err);
        }
        // The module sends about 80 bytes for each access point. The bus drops the rest.
        let mut response = [0u8; 2560];
        let Ok(reply) =
            with_timeout(SCAN_TIMEOUT, self.at(command!(4, "F0"), &mut response, err)).await
        else {
            // The lock guard resets the module: the dropped reply stays in it until then.
            self.wedge = true;
            return Err(SocketError::Timeout);
        };
        let aps = reply.map(|reply| parser::f0_access_points(reply, channel));
        // `F3` stays in RAM: without `F3=0`, the next plain scan finds only this channel.
        if channel.is_some() && !self.wedge && self.at_ok(command!(8, "F3=0"), err).await.is_err() {
            // A reset clears the filter.
            self.wedge = true;
        }
        aps?.ok_or(err)
    }

    pub(crate) async fn ping(&mut self, host: Ipv4Addr) -> Result<Duration, SocketError> {
        let err = SocketError::ReadError;
        self.at_ok(command!(20, "T1={}", host), err).await?;
        // One ping, and no wait after it (the module waits 1 s by default).
        self.at_ok(command!(8, "T2=0"), err).await?;
        self.at_ok(command!(8, "T3=0"), err).await?;
        let mut response = [0u8; 128];
        let reply = self.at(command!(4, "T0"), &mut response, err).await?;
        match parser::t0_ms(reply) {
            Ok(Some(ms)) => Ok(Duration::from_millis(ms.into())),
            Ok(None) => Err(SocketError::Timeout),
            Err(()) => Err(err),
        }
    }

    pub(crate) async fn disconnect(&mut self) -> Result<(), SocketError> {
        // Also on an error: the link state is then unknown, so the driver treats it as left.
        self.joined = false;
        // A deliberate leave stops the join retries of `run`.
        self.join_failed = false;
        self.generation = self.generation.wrapping_add(1);
        let cmd = if self.ap { command!(4, "AE") } else { command!(4, "CD") };
        self.at_ok(cmd, SocketError::CloseError).await
    }
}
