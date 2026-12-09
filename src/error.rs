use core::fmt::Debug;

/// Socket error variants
#[derive(Debug, Clone, Copy)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum SocketError {
    /// All 4 socket slots are in use, or an MQTT session is already open. A dropped socket
    /// frees its slot when `run` has closed it.
    OpenError,
    /// Error connecting with socket
    ConnectError,
    /// Error reading from socket
    ReadError,
    /// Error writing to socket
    WriteError,
    /// Error closing socket
    CloseError,
    /// The peer closed the connection, or the socket is closed.
    SocketClosed,
    /// Error starting the TCP server
    ListenError,
    /// The server is not listening anymore, for example after an adapter reset
    AcceptError,
    /// Timeout waiting for a client, for the end of a TLS handshake, for a ping reply, for a
    /// write (the peer took no data in time), or for an MQTT command (the driver then resets
    /// the module)
    Timeout,
    /// The module could not resolve the name, or the request is not supported
    DnsError,
    /// The module did not take a TLS certificate or key, or it is not a PEM text of 1 to 1708
    /// bytes (1480 for the client certificate)
    CertificateError,
}

/// Wi-Fi join errors
#[derive(Debug, Clone, Copy)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum JoinError {
    /// Invalid SSID. The driver sends nothing.
    InvalidSsid,
    /// Invalid passkey
    InvalidPassword,
    /// Unknown error, also a bus failure on the commands `CB`, `CC` and `C1`
    Unknown,
    /// Error associating to AP
    UnableToAssociate,
    /// The static IP settings are not valid, or the module rejected an IP setting (commands `C4`, `C6` to `CA`),
    /// or the bus failed on these commands
    InvalidIpConfig,
    /// The `ApConfig` is not valid (SSID, key or channel). The driver sends nothing.
    InvalidApConfig,
}

/// Error type for driver
#[derive(Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Error<E> {
    /// Bus error
    Bus(E),
    /// Socket error
    Socket(SocketError),
    /// Join error
    Join(JoinError),
}

impl core::fmt::Display for SocketError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Debug::fmt(self, f)
    }
}

impl core::error::Error for SocketError {}
