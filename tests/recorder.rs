//! The recorder against a fake SPICE server on a unix socket (the `record unix` path).

use std::path::PathBuf;

use otterspice_core::{
    proto::{consts::*, read_msg, write_msg},
    recorder::record,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
};

const PUB_DER: &[u8] = include_bytes!("fixtures/spice_test_pub.der");
const SESSION: u32 = 0xabcd;

fn u32s(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// Server side of the link handshake; returns (connection_id, channel_type).
async fn accept_link(s: &mut UnixStream) -> (u32, u8) {
    let mut hdr = [0u8; 16];
    s.read_exact(&mut hdr).await.unwrap();
    let mut mess = vec![0u8; u32::from_le_bytes(hdr[12..].try_into().unwrap()) as usize];
    s.read_exact(&mut mess).await.unwrap();
    let mut body = 0u32.to_le_bytes().to_vec();
    body.extend_from_slice(PUB_DER);
    // the display channel advertises PREF_COMPRESSION, the others no channel caps
    let display = mess[4] == SPICE_CHANNEL_DISPLAY;
    body.extend(u32s(&[
        1,
        display as u32,
        178,
        1 << SPICE_COMMON_CAP_MINI_HEADER,
    ]));
    if display {
        body.extend(u32s(&[1 << SPICE_DISPLAY_CAP_PREF_COMPRESSION]));
    }
    let mut out = b"REDQ".to_vec();
    out.extend(u32s(&[2, 2, body.len() as u32]));
    out.extend(body);
    s.write_all(&out).await.unwrap();
    let mut ticket = [0u8; SPICE_TICKET_BYTES];
    s.read_exact(&mut ticket).await.unwrap();
    s.write_all(&0u32.to_le_bytes()).await.unwrap();
    (u32::from_le_bytes(mess[..4].try_into().unwrap()), mess[4])
}

async fn serve_main(s: &mut UnixStream) {
    write_msg(
        s,
        SPICE_MSG_MAIN_INIT,
        &u32s(&[SESSION, 1, 3, 1, 1, 10, 0, 0]),
    )
    .await
    .unwrap();
    assert_eq!(
        read_msg(s).await.unwrap().0,
        SPICE_MSGC_MAIN_ATTACH_CHANNELS
    );
    assert_eq!(
        read_msg(s).await.unwrap(),
        (SPICE_MSGC_MAIN_MOUSE_MODE_REQUEST, vec![2, 0])
    );
    assert_eq!(read_msg(s).await.unwrap().0, SPICE_MSGC_MAIN_AGENT_START);
    assert_eq!(read_msg(s).await.unwrap().0, SPICE_MSGC_MAIN_AGENT_DATA);
    let list = [&1u32.to_le_bytes()[..], &[SPICE_CHANNEL_DISPLAY, 0]].concat();
    write_msg(s, SPICE_MSG_MAIN_CHANNELS_LIST, &list)
        .await
        .unwrap();
    // keep the session open until the recorder's deadline
    let _ = read_msg(s).await;
}

async fn serve_display(s: &mut UnixStream) {
    let (ty, init) = read_msg(s).await.unwrap();
    assert_eq!(ty, SPICE_MSGC_DISPLAY_INIT);
    assert_eq!(init.len(), 14);
    // the server advertised PREF_COMPRESSION, so LZ is requested right after INIT
    assert_eq!(
        read_msg(s).await.unwrap(),
        (SPICE_MSGC_DISPLAY_PREFERRED_COMPRESSION, vec![6])
    );
    let mut ping = 7u32.to_le_bytes().to_vec();
    ping.extend(99u64.to_le_bytes());
    write_msg(s, SPICE_MSG_PING, &ping).await.unwrap();
    assert_eq!(read_msg(s).await.unwrap(), (SPICE_MSGC_PONG, ping));
    // DRAW_COPY: base (surface 0, box, clip NONE), then src_bitmap offset 41 -> SpiceImage of type QUIC (1)
    let mut draw = u32s(&[0, 0, 0, 1, 1]);
    draw.push(0);
    draw.extend(41u32.to_le_bytes());
    draw.extend([0u8; 16]);
    assert_eq!(draw.len(), 41);
    draw.extend(1u64.to_le_bytes());
    draw.push(1);
    write_msg(s, SPICE_MSG_DISPLAY_DRAW_COPY, &draw)
        .await
        .unwrap();
    let _ = read_msg(s).await;
}

#[tokio::test]
async fn records_main_and_display_over_unix_socket() {
    let dir: PathBuf = std::env::temp_dir().join(format!("otterspice-rec-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("spice.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                match accept_link(&mut s).await {
                    (0, SPICE_CHANNEL_MAIN) => serve_main(&mut s).await,
                    (SESSION, SPICE_CHANNEL_DISPLAY) => serve_display(&mut s).await,
                    other => panic!("unexpected link {other:?}"),
                }
            });
        }
    });

    let out = dir.join("rec");
    let report = record(|| UnixStream::connect(&sock), &out, 2)
        .await
        .unwrap();

    assert_eq!(report.main.session_id, SESSION);
    assert_eq!(report.main.channels, [(SPICE_CHANNEL_DISPLAY, 0)]);
    assert_eq!(report.draw_copy_image_types.get(&1), Some(&1));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(
        report.channels["main"].keys().copied().collect::<Vec<_>>(),
        [SPICE_MSG_MAIN_INIT, SPICE_MSG_MAIN_CHANNELS_LIST]
    );
    // files: body only, `<nnnn>-<type>.bin`
    assert_eq!(
        std::fs::read(out.join("main/0000-103.bin")).unwrap().len(),
        32
    );
    assert_eq!(
        std::fs::read(out.join("display/0000-4.bin")).unwrap().len(),
        12
    );
    assert!(out.join("display/0001-304.bin").exists());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn draw_copy_image_type_survives_hostile_clip_counts() {
    use otterspice_core::recorder::draw_copy_image_type;
    // clip type RECTS with num_rects = u32::MAX must not overflow or panic
    let mut b = vec![0u8; 20];
    b.push(1);
    b.extend(u32::MAX.to_le_bytes());
    assert_eq!(draw_copy_image_type(&b), None);
}
