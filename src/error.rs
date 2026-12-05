use core::fmt::Debug;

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

impl core::fmt::Display for SocketError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Debug::fmt(self, f)
    }
}

impl core::error::Error for SocketError {}
