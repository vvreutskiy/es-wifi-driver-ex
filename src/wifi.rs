use crate::error::JoinError;
use crate::parser::{self, JoinResponse};
use crate::transport::DriverState;
use core::net::IpAddr;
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
    pub(crate) async fn join_wep(
        &mut self,
        ssid: &str,
        password: &str,
    ) -> Result<IpAddr, JoinError> {
        let mut response = [0; 1024];

        self.at(command!(36, "CB=2"), &mut response, JoinError::InvalidSsid)
            .await?;
        self.at(
            command!(36, "C1={}", ssid),
            &mut response,
            JoinError::InvalidSsid,
        )
        .await?;
        self.at(
            command!(72, "C2={}", password),
            &mut response,
            JoinError::InvalidPassword,
        )
        .await?;
        self.at(command!(8, "C3=4"), &mut response, JoinError::Unknown)
            .await?;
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
}
