//! Handshake and framing tests against a hand-assembled server (layouts from spice/protocol.h).

use otterspice_core::proto::{LinkResult, SpiceError, consts::*, link, read_msg, write_msg};
use rsa::{
    PrivateKey, PublicKey,
    pkcs8::{DecodePrivateKey, DecodePublicKey},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

const KEY_PEM: &str = include_str!("fixtures/spice_test_key.pem");
const PUB_DER: &[u8] = include_bytes!("fixtures/spice_test_pub.der");

fn u32s(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// SpiceLinkHeader + SpiceLinkReply + caps, as the Incus/QEMU server sends them.
fn reply(error: u32, common: &[u32], chan: &[u32]) -> Vec<u8> {
    let mut body = error.to_le_bytes().to_vec();
    body.extend_from_slice(PUB_DER);
    assert_eq!(PUB_DER.len(), SPICE_TICKET_PUBKEY_BYTES);
    body.extend((common.len() as u32).to_le_bytes());
    body.extend((chan.len() as u32).to_le_bytes());
    body.extend(178u32.to_le_bytes()); // caps_offset = sizeof(SpiceLinkReply)
    body.extend(u32s(common));
    body.extend(u32s(chan));
    let mut out = b"REDQ".to_vec();
    out.extend(2u32.to_le_bytes());
    out.extend(2u32.to_le_bytes());
    out.extend((body.len() as u32).to_le_bytes());
    out.extend(body);
    out
}

#[tokio::test]
async fn link_ok_main() {
    let (mut client, mut server) = duplex(4096);
    let srv = tokio::spawn(async move {
        let mut hdr = [0u8; 16];
        server.read_exact(&mut hdr).await.unwrap();
        assert_eq!(&hdr[..4], b"REDQ");
        assert_eq!(u32::from_le_bytes(hdr[4..8].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(hdr[8..12].try_into().unwrap()), 2);
        let size = u32::from_le_bytes(hdr[12..].try_into().unwrap()) as usize;
        let mut mess = vec![0u8; size];
        server.read_exact(&mut mess).await.unwrap();
        // SpiceLinkMess: connection_id, channel_type, channel_id, n_common, n_chan, caps_offset
        assert_eq!(&mess[..4], &7u32.to_le_bytes());
        assert_eq!(&mess[4..6], &[SPICE_CHANNEL_MAIN, 0]);
        assert_eq!(&mess[6..10], &1u32.to_le_bytes());
        assert_eq!(&mess[10..14], &1u32.to_le_bytes());
        assert_eq!(&mess[14..18], &18u32.to_le_bytes());
        // common caps: only MINI_HEADER (bit 3); channel caps as given
        assert_eq!(
            &mess[18..22],
            &(1u32 << SPICE_COMMON_CAP_MINI_HEADER).to_le_bytes()
        );
        assert_eq!(&mess[22..26], &5u32.to_le_bytes());

        server
            .write_all(&reply(0, &[0b1011], &[0b11]))
            .await
            .unwrap();
        let mut ticket = [0u8; SPICE_TICKET_BYTES];
        server.read_exact(&mut ticket).await.unwrap();
        let key = PrivateKey::from_pkcs8_pem(KEY_PEM).unwrap();
        // SHA-1 OAEP, plaintext is the empty password plus NUL
        assert_eq!(key.oaep_decrypt::<sha1::Sha1>(&ticket).unwrap(), [0u8]);
        server.write_all(&0u32.to_le_bytes()).await.unwrap();
    });
    let r = link(&mut client, 7, SPICE_CHANNEL_MAIN, 0, &[5])
        .await
        .unwrap();
    srv.await.unwrap();
    assert_eq!(
        r,
        LinkResult {
            connection_id: 7,
            server_common_caps: vec![0b1011],
            server_channel_caps: vec![0b11],
        }
    );
}

#[tokio::test]
async fn link_error_reported() {
    let (mut client, mut server) = duplex(4096);
    tokio::spawn(async move {
        server
            .write_all(&reply(SPICE_LINK_ERR_PERMISSION_DENIED, &[], &[]))
            .await
            .unwrap();
        let _ = tokio::io::copy(&mut server, &mut tokio::io::sink()).await;
    });
    let e = link(&mut client, 0, SPICE_CHANNEL_MAIN, 0, &[])
        .await
        .unwrap_err();
    assert!(matches!(e, SpiceError::Link(7)), "{e:?}");
}

#[tokio::test]
async fn link_rejects_bad_magic_and_result_error() {
    let (mut client, mut server) = duplex(4096);
    tokio::spawn(async move {
        let mut r = reply(0, &[], &[]);
        r[..4].copy_from_slice(b"XXXX");
        server.write_all(&r).await.unwrap();
        let _ = tokio::io::copy(&mut server, &mut tokio::io::sink()).await;
    });
    let e = link(&mut client, 0, SPICE_CHANNEL_MAIN, 0, &[])
        .await
        .unwrap_err();
    assert!(matches!(e, SpiceError::BadMagic), "{e:?}");

    // server accepts the link header but rejects the ticket
    let (mut client, mut server) = duplex(4096);
    tokio::spawn(async move {
        // link header (16) + SpiceLinkMess (18) + one common cap (4), then the ticket
        server.read_exact(&mut [0u8; 38]).await.unwrap();
        server.write_all(&reply(0, &[0b1000], &[])).await.unwrap();
        server
            .read_exact(&mut [0u8; SPICE_TICKET_BYTES])
            .await
            .unwrap();
        server
            .write_all(&SPICE_LINK_ERR_PERMISSION_DENIED.to_le_bytes())
            .await
            .unwrap();
    });
    let e = link(&mut client, 0, SPICE_CHANNEL_MAIN, 0, &[])
        .await
        .unwrap_err();
    assert!(matches!(e, SpiceError::Link(7)), "{e:?}");
}

#[tokio::test]
async fn framing_roundtrip() {
    let (mut a, mut b) = duplex(64);
    write_msg(&mut a, 4, &[1, 2, 3]).await.unwrap();
    let mut raw = [0u8; 9];
    b.read_exact(&mut raw).await.unwrap();
    assert_eq!(raw, [4, 0, 3, 0, 0, 0, 1, 2, 3]);
    b.write_all(&raw).await.unwrap();
    assert_eq!(read_msg(&mut a).await.unwrap(), (4, vec![1, 2, 3]));

    // size = 64 MiB + 1 is rejected before allocating
    let mut big = 9u16.to_le_bytes().to_vec();
    big.extend(((64u32 << 20) + 1).to_le_bytes());
    b.write_all(&big).await.unwrap();
    assert!(matches!(read_msg(&mut a).await, Err(SpiceError::TooLarge)));
}

#[test]
fn fixture_key_matches_public_der() {
    let key = PrivateKey::from_pkcs8_pem(KEY_PEM).unwrap();
    assert_eq!(
        key.to_public_key(),
        PublicKey::from_public_key_der(PUB_DER).unwrap()
    );
}

#[tokio::test]
async fn link_requires_mini_header() {
    for common in [&[][..], &[0b0111][..]] {
        let (mut client, mut server) = duplex(4096);
        let r = reply(0, common, &[]);
        tokio::spawn(async move {
            server.write_all(&r).await.unwrap();
            let _ = tokio::io::copy(&mut server, &mut tokio::io::sink()).await;
        });
        let e = link(&mut client, 0, SPICE_CHANNEL_MAIN, 0, &[])
            .await
            .unwrap_err();
        assert!(matches!(e, SpiceError::Malformed(_)), "{e:?}");
    }
}

#[tokio::test]
async fn link_error_in_short_reply() {
    let (mut client, mut server) = duplex(4096);
    tokio::spawn(async move {
        // header + only the 4-byte error code
        let mut r = b"REDQ".to_vec();
        r.extend(2u32.to_le_bytes());
        r.extend(2u32.to_le_bytes());
        r.extend(4u32.to_le_bytes());
        r.extend(SPICE_LINK_ERR_PERMISSION_DENIED.to_le_bytes());
        server.write_all(&r).await.unwrap();
        let _ = tokio::io::copy(&mut server, &mut tokio::io::sink()).await;
    });
    let e = link(&mut client, 0, SPICE_CHANNEL_MAIN, 0, &[])
        .await
        .unwrap_err();
    assert!(matches!(e, SpiceError::Link(7)), "{e:?}");
}
