// Test code may use unwrap/expect freely — a failed assertion should panic.
#![allow(clippy::unwrap_used, clippy::expect_used)]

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
    // Bound the whole test so a stalled handshake fails fast instead of hanging
    // the suite. The connect + channel phases each have their own inner
    // deadlines well under this.
    tokio::time::timeout(Duration::from_secs(60), async {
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
        let (session, answer_sdp) = WebRtcSession::new(config, &offer_sdp)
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
        // output. Run it in a background task; expose the session through a shared
        // mutex so the main task can inspect input-event state after the fact.
        let session = Arc::new(tokio::sync::Mutex::new(session));
        let drive_session = session.clone();
        let drive_task = tokio::spawn(async move {
            loop {
                // Acquire the lock per iteration so the main task can interleave
                // (drain_input_events, take_pressed_keys) without deadlocking.
                let _ = drive_session.lock().await.drive().await;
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

        assert!(
            connected,
            "ICE/DTLS never completed over loopback after {ticks} ticks"
        );

        // ── Data-channel input path ─────────────────────────────────────────────
        // Wait for the offerer's `input` channel to open (ChannelOpen fires once
        // SCTP is up), then send a key-press and key-release. The session's drive
        // loop must parse them into InputEvents and track the pressed-key set.
        use lumen_compositor::InputEvent;
        use str0m::channel::ChannelId;

        let mut offerer_channel_id: Option<ChannelId> = None;
        let input_deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < input_deadline && offerer_channel_id.is_none() {
            let events = drive_offerer(&mut offerer, &offer_socket, session_addr, Instant::now());
            for ev in events {
                if let Event::ChannelOpen(cid, _label) = ev {
                    offerer_channel_id = Some(cid);
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let offerer_channel_id =
            offerer_channel_id.expect("offerer data channel never opened over loopback");

        // The session side should also report its data channel open by now.
        {
            let s = session.lock().await;
            assert!(
                s.is_dc_open(),
                "session data channel not open after connect"
            );
        }

        // Send a key press (state=1) then release (state=0) for scancode 30 (a).
        let press = serde_json::to_vec(&serde_json::json!({
            "type": "keyboard_key", "scancode": 30, "state": 1
        }))
        .unwrap();
        let release = serde_json::to_vec(&serde_json::json!({
            "type": "keyboard_key", "scancode": 30, "state": 0
        }))
        .unwrap();

        let mut sent_press = false;
        let mut sent_release = false;
        let send_deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < send_deadline && !(sent_press && sent_release) {
            if !sent_press {
                if let Some(mut ch) = offerer.channel(offerer_channel_id) {
                    if ch.write(false, &press).unwrap_or(false) {
                        sent_press = true;
                    }
                }
            }
            // Small gap so the session drive loop can process the press before the
            // release arrives (otherwise both may coalesce and ordering is lost).
            tokio::time::sleep(Duration::from_millis(20)).await;
            if sent_press && !sent_release {
                if let Some(mut ch) = offerer.channel(offerer_channel_id) {
                    if ch.write(false, &release).unwrap_or(false) {
                        sent_release = true;
                    }
                }
            }
            // Keep both sides ticking so SCTP/DTLS keepalives flow.
            drive_offerer(&mut offerer, &offer_socket, session_addr, Instant::now());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            sent_press && sent_release,
            "failed to write input on data channel"
        );

        // Give the session a moment to drain the channel into input_events.
        let drain_deadline = Instant::now() + Duration::from_secs(10);
        let mut saw_press = false;
        let mut saw_release = false;
        while Instant::now() < drain_deadline && !(saw_press && saw_release) {
            let events = {
                let mut s = session.lock().await;
                s.drain_input_events()
            };
            for ev in events {
                match ev {
                    InputEvent::KeyboardKey { scancode, state } if scancode == 30 && state == 1 => {
                        saw_press = true;
                    }
                    InputEvent::KeyboardKey { scancode, state } if scancode == 30 && state == 0 => {
                        saw_release = true;
                    }
                    _ => {}
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        assert!(
            saw_press,
            "session never received the key-press InputEvent over the data channel"
        );
        assert!(
            saw_release,
            "session never received the key-release InputEvent over the data channel"
        );

        // After press+release, no keys should remain pressed. take_pressed_keys
        // drains the set and emits synthetic releases; since both were processed in
        // order the set is empty.
        {
            let mut s = session.lock().await;
            let leftover = s.take_pressed_keys();
            assert!(
                leftover.is_empty(),
                "pressed-key set should be empty after release, got {leftover:?}"
            );
        }

        // push_dc_message queues an outbound message without panic (delivery to the
        // browser is covered by the e2e suite).
        {
            let mut s = session.lock().await;
            s.push_dc_message(b"{\"type\":\"ping\"}".to_vec());
        }

        drive_task.abort();
    })
    .await
    .expect("loopback input-path test exceeded 60s — handshake or channel stalled");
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
                trace_seq: 0,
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
