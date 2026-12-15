//! SPICE wire protocol: link handshake and mini-header message framing.

pub mod consts;
mod framing;
mod link;

pub use framing::{read_msg, write_msg};
pub use link::{LinkResult, link};

#[derive(Debug, thiserror::Error)]
pub enum SpiceError {
    /// The server refused the link; the value is a `SPICE_LINK_ERR_*` code.
    #[error("SPICE link refused (error {0})")]
    Link(u32),
    #[error("SPICE message too large")]
    TooLarge,
    #[error("bad SPICE magic")]
    BadMagic,
    #[error("malformed SPICE message: {0}")]
    Malformed(&'static str),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("ticket encryption failed: {0}")]
    Crypto(String),
}
