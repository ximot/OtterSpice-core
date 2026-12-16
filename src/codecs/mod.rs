//! Image codecs for the display channel. QUIC, GLZ and JPEG are not implemented yet.

pub mod lz;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CodecError {
    #[error("malformed image data: {0}")]
    Malformed(&'static str),
    /// A valid stream of a kind this client does not decode (e.g. palette images).
    #[error("unsupported image data: {0}")]
    Unsupported(&'static str),
}
