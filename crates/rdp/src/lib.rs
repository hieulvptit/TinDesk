//! RDP client core: `.rdp` parsing and an IronRDP-backed session that produces RGBA frames.
pub mod clipboard;
pub mod files;
pub mod log;
pub mod rdpfile;
pub mod session;
pub use files::{FileEvent, FileSink};
pub use rdpfile::RdpFile;
pub use session::{Button, CertPrompt, ConnectParams, Frame, Input, RdpSession, Secret, connect};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid .rdp file: {0}")]
    RdpFile(String),
    #[error("connection failed: {0}")]
    Connect(String),
    #[error("authentication failed: {0}")]
    Auth(String),
    #[error("TLS error: {0}")]
    Tls(String),
    #[error("network error: {0}")]
    Io(#[source] std::io::Error),
    #[error("session error: {0}")]
    Session(String),
}
