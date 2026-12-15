//! `SpiceMiniDataHeader`: `u16 type`, `u32 size`, little-endian, followed by `size` bytes.

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::SpiceError;

/// Upper bound for one message body; a corrupt size must not trigger a huge allocation.
const MAX_MSG: u32 = 64 << 20;

pub async fn read_msg<S>(s: &mut S) -> Result<(u16, Vec<u8>), SpiceError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut h = [0u8; 6];
    s.read_exact(&mut h).await?;
    let ty = u16::from_le_bytes([h[0], h[1]]);
    let size = u32::from_le_bytes([h[2], h[3], h[4], h[5]]);
    if size > MAX_MSG {
        return Err(SpiceError::TooLarge);
    }
    let mut body = vec![0; size as usize];
    s.read_exact(&mut body).await?;
    Ok((ty, body))
}

pub async fn write_msg<S>(s: &mut S, ty: u16, body: &[u8]) -> Result<(), SpiceError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let size = u32::try_from(body.len())
        .ok()
        .filter(|&n| n <= MAX_MSG)
        .ok_or(SpiceError::TooLarge)?;
    let mut buf = Vec::with_capacity(6 + body.len());
    buf.extend_from_slice(&ty.to_le_bytes());
    buf.extend_from_slice(&size.to_le_bytes());
    buf.extend_from_slice(body);
    s.write_all(&buf).await?;
    s.flush().await?;
    Ok(())
}
