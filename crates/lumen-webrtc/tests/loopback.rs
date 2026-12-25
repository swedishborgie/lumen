//! In-process WebRTC loopback test.
//!
//! Pairs a [`WebRtcSession`] (the server / answer side) with a minimal str0m
//! offerer over loopback UDP — no browser, no signaling daemon, no TURN. This
//! exercises the real SDP negotiation, ICE connectivity checks, and DTLS
//! handshake that the `#[ignore]`d e2e suite covers only against a live
//! compositor.
//!
//! Both endpoints bind to loopback and address each other directly: the
//! offerer sends to the session's candidate address, and the session replies
//! to the source address it learned from the offer, which lands on the
//! offerer's socket. Only the session's drive loop needs to run concurrently
//! (in a task) so it keeps reading its socket and emitting output.

use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lumen_webrtc::session::WebRtcSession;
use lumen_webrtc::types::SessionConfig;
use str0m::{
    change::SdpAnswer,
    media::{Direction, MediaKind},
    net::{Protocol, Receive},
    Candidate, Event, Input, Output, Rtc,
};

/// Bind a non-blocking UDP socket on loopback and return it with its address.
fn bind_udp() -> anyhow::Result<(Arc<UdpSocket>, SocketAddr)> {
    let socket = UdpSocket::bind("127.0.0.1:0")?;
    socket.set_nonblocking(true)?;
    let addr = socket.local_addr()?;
    Ok((Arc::new(socket), addr))
}

/// Drive a str0m offerer for one tick: feed it incoming packets from its
/// socket, emit outgoing ones to the peer's socket, and collect events.
fn drive_offerer(
    rtc: &mut Rtc,
    socket: &UdpSocket,
    peer_addr: SocketAddr,
    now: Instant,
) -> Vec<Event> {
    let mut events = Vec::new();
    let mut buf = [0u8; 2048];
    while let Ok((n, src)) = socket.recv_from(&mut buf) {
        let recv = Receive {
            proto: Protocol::Udp,
            source: src,
            destination: socket.local_addr().unwrap(),
            contents: buf[..n].try_into().unwrap(),
        };
        let _ = rtc.handle_input(Input::Receive(now, recv));
    }
    let _ = rtc.handle_input(Input::Timeout(now));
    loop {
        match rtc.poll_output() {
            Ok(Output::Transmit(t)) => {
                let _ = socket.send_to(&t.contents, peer_addr);
            }
            Ok(Output::Event(ev)) => events.push(ev),
            _ => break,
        }
    }
    events
}

#[tokio::test]
async fn two_endpoints_negotiate_and_connect_over_loopback() {
    // ── Offerer side (standalone str0m, mirrors the browser/e2e client) ─────
    let (offer_socket, offer_addr) = bind_udp().expect("bind offerer");
    let mut offerer = Rtc::builder().build(Instant::now());
    if let Ok(c) = Candidate::host(offer_addr, "udp") {
        offerer.add_local_candidate(c);
    }

    let mut changes = offerer.sdp_api();
    changes.add_media(
        MediaKind::Video,
        Direction::RecvOnly,
        Some("loopback-test".into()),
        Some("video".into()),
        None,
    );
    changes.add_channel("input".into());
    let (offer, pending) = changes.apply().expect("offer");
    let offer_sdp = offer.to_sdp_string();

    // ── Server side (WebRtcSession accepts the offer) ───────────────────────
    let config = SessionConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        ..Default::default()
    };
    let (mut session, answer_sdp) = WebRtcSession::new(config, &offer_sdp)
        .await
        .expect("create session");

    // Hand the answer back to the offerer.
    let answer = SdpAnswer::from_sdp_string(&answer_sdp).expect("parse answer");
    offerer
        .sdp_api()
        .accept_answer(pending, answer)
        .expect("accept answer");

    let session_addr = session.local_candidate_addrs()[0];

    // The session must keep driving so it reads its socket and emits ICE/DTLS
    // output. Run it in a background task.
    let drive_task = tokio::spawn(async move {
        loop {
            let _ = session.drive().await;
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    });

    // ── Drive the offerer until it reports Connected or we time out ─────────
    // str0m signals a completed handshake with `Event::Connected` (after DTLS),
    // matching how the e2e client detects connectivity.
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut connected = false;
    let mut ticks = 0u32;
    while Instant::now() < deadline && !connected {
        let events = drive_offerer(&mut offerer, &offer_socket, session_addr, Instant::now());
        for ev in &events {
            if matches!(ev, Event::Connected) {
                connected = true;
                break;
            }
        }
        ticks += 1;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    drive_task.abort();

    assert!(
        connected,
        "ICE/DTLS never completed over loopback after {ticks} ticks"
    );
}

#[tokio::test]
async fn session_accepts_video_push_after_loopback_connect() {
    use bytes::Bytes;
    use lumen_encode::{EncodedFrame, VideoCodec};
    use str0m::Event;

    // Verify the full media path up to (but not including) RTP wire delivery:
    // after a real loopback ICE/DTLS handshake, `push_video` must succeed
    // (writer exists, PT negotiated, frame queued). Actual RTP arrival is
    // covered by the e2e suite against a live browser; asserting it here adds
    // fragility without proportional value.
    let (offer_socket, offer_addr) = bind_udp().expect("bind offerer");
    let mut offerer = Rtc::builder().build(Instant::now());
    if let Ok(c) = Candidate::host(offer_addr, "udp") {
        offerer.add_local_candidate(c);
    }
    let mut changes = offerer.sdp_api();
    changes.add_media(
        MediaKind::Video,
        Direction::RecvOnly,
        Some("loopback-test".into()),
        Some("video".into()),
        None,
    );
    let (offer, pending) = changes.apply().expect("offer");

    let config = SessionConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        ..Default::default()
    };
    let (session, answer_sdp) = WebRtcSession::new(config, &offer.to_sdp_string())
        .await
        .expect("create session");
    let answer = SdpAnswer::from_sdp_string(&answer_sdp).expect("parse answer");
    offerer
        .sdp_api()
        .accept_answer(pending, answer)
        .expect("accept answer");
    let session_addr = session.local_candidate_addrs()[0];

    let session = Arc::new(tokio::sync::Mutex::new(session));
    // Shared counter: the drive task increments it every time push_video
    // returns Ok, so the main task can assert the media path actually worked.
    let push_successes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (push_tx, mut push_rx) = tokio::sync::mpsc::channel::<EncodedFrame>(16);

    let drive_session = session.clone();
    let push_counter = push_successes.clone();
    let drive_task = tokio::spawn(async move {
        let mut session = drive_session.lock().await;
        loop {
            while let Ok(frame) = push_rx.try_recv() {
                if session.push_video(&frame).is_ok() {
                    push_counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
            let _ = session.drive().await;
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    });

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut connected = false;

    while Instant::now() < deadline {
        let events = drive_offerer(&mut offerer, &offer_socket, session_addr, Instant::now());
        for ev in events {
            if matches!(ev, Event::Connected) {
                connected = true;
            }
        }

        // Once connected, push frames continuously. The drive task counts how
        // many succeeded; we stop as soon as a handful have landed.
        if connected && push_successes.load(std::sync::atomic::Ordering::Relaxed) < 5 {
            let frame = EncodedFrame {
                data: Bytes::from_static(&[0x00, 0x00, 0x00, 0x01, 0x65, 0x88]),
                pts_ms: 0,
                is_keyframe: true,
                codec: VideoCodec::H264,
                captured_at: Instant::now(),
            };
            let _ = push_tx.try_send(frame);
        }

        if push_successes.load(std::sync::atomic::Ordering::Relaxed) >= 5 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let successes = push_successes.load(std::sync::atomic::Ordering::Relaxed);
    drive_task.abort();

    assert!(connected, "ICE/DTLS never completed over loopback");
    assert!(
        successes >= 5,
        "push_video failed after connection (only {successes} successes) — \
         mid/PT resolution or writer path is broken"
    );
}
