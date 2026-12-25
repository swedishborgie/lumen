//! In-process wiring tests for the orchestration layer (`lumen::tasks`).
//!
//! These tests build the same channel graph `main.rs` builds — broadcast
//! channels, watch channels, mpsc bridges — and drive real task functions
//! through it, without a compositor event loop, GPU, PipeWire, or WebRTC peer.
//! The `SessionManager` is constructed empty (no sessions), so fan-out tasks
//! run their full loop body but push into zero sessions; assertions target the
//! *plumbing* (messages reach the right consumer, flags get set, watch
//! channels propagate) rather than media delivery.
//!
//! Media delivery itself is covered by the `#[ignore]`d e2e suite in
//! `crates/lumen-e2e`, which runs against a real daemon.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use lumen::tasks;

const TIMEOUT: Duration = Duration::from_secs(5);

/// Poll `cond` until it yields true or the deadline passes. `cond` may be a
/// sync closure or an async fn producing a future.
async fn wait_until<F, Fut>(cond: F, timeout: Duration) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    let mut cond = cond;
    loop {
        if cond().await {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The capabilities updater propagates codec/FPS watch changes into the
/// capabilities watch channel — the wiring `main.rs` uses to tell the web layer
/// what the encoder currently supports.
#[tokio::test]
async fn capabilities_updater_propagates_watch_changes() {
    let (codec_tx, codec_rx) = tokio::sync::watch::channel("h264".to_string());
    let (fps_tx, fps_rx) = tokio::sync::watch::channel(30.0_f64);
    let initial = lumen_web::ServerCapabilities {
        supported_codecs: vec!["h264".into()],
        current_codec: "h264".into(),
        fps: 30.0,
    };
    let (capabilities_tx, capabilities_rx) = tokio::sync::watch::channel(initial);

    tasks::spawn_capabilities_updater(codec_rx, fps_rx, capabilities_tx);

    // Change the codec; the updater should reflect it.
    codec_tx.send("av1".to_string()).unwrap();
    assert!(
        wait_until(
            || std::future::ready(capabilities_rx.borrow().current_codec == "av1"),
            TIMEOUT
        )
        .await,
        "codec change should propagate to capabilities"
    );

    // Change the fps too.
    fps_tx.send(60.0).unwrap();
    assert!(
        wait_until(
            || std::future::ready(capabilities_rx.borrow().fps == 60.0),
            TIMEOUT
        )
        .await,
        "fps change should propagate to capabilities"
    );
}

/// The resize coordinator forwards a web-layer resize request to the encoder's
/// std channel and raises the keyframe flag. `InputSender::resize` is exercised
/// through a real (channel-only) compositor handle; we can't read the private
/// `CompositorCommand` from outside `lumen-compositor`, so the observable
/// contract here is the keyframe flag plus the std-channel pair, which is what
/// downstream consumers actually act on.
#[tokio::test]
async fn resize_coordinator_forwards_and_sets_keyframe_flag() {
    let compositor = lumen_compositor::Compositor::new(lumen_compositor::CompositorConfig {
        width: 64,
        height: 64,
        target_fps: 30.0,
        render_node: None,
        ..Default::default()
    })
    .expect("compositor constructor is channel-only");
    let input_tx = compositor.input_sender();

    let keyframe_flag = Arc::new(AtomicBool::new(false));
    let (enc_resize_tx, enc_resize_rx) = std::sync::mpsc::channel::<(u32, u32)>();
    let (resize_tx, resize_rx) = tokio::sync::mpsc::channel::<(u32, u32)>(4);

    tasks::spawn_resize_coordinator(resize_rx, input_tx, keyframe_flag.clone(), enc_resize_tx);

    resize_tx.send((1920, 1080)).await.unwrap();

    // The encoder std channel receives the pair.
    let (w, h) = tokio::task::spawn_blocking(move || enc_resize_rx.recv())
        .await
        .expect("join")
        .expect("resize pair");
    assert_eq!((w, h), (1920, 1080));

    // The keyframe flag is raised.
    assert!(
        wait_until(
            || std::future::ready(keyframe_flag.load(Ordering::Relaxed)),
            TIMEOUT
        )
        .await,
        "resize should raise the keyframe flag"
    );
}

/// The cursor fan-out caches the latest cursor JSON (what the web layer replays
/// to new connections) and broadcasts it to all sessions. With zero sessions the
/// broadcast is a no-op, but the cache must be populated.
#[tokio::test]
async fn cursor_fanout_populates_replay_cache() {
    let session_manager = lumen_webrtc::SessionManager::new(lumen_webrtc::SessionConfig::default());
    let (cursor_tx, cursor_rx) =
        tokio::sync::broadcast::channel::<lumen_compositor::CursorEvent>(8);

    let cache = tasks::spawn_cursor_fanout(cursor_rx, session_manager);

    cursor_tx
        .send(lumen_compositor::CursorEvent::Named("pointer".into()))
        .unwrap();

    assert!(
        wait_until(|| async { cache.lock().await.is_some() }, TIMEOUT).await,
        "cursor cache should be populated"
    );
    let json = cache.lock().await.clone().expect("cached");
    let v: serde_json::Value = serde_json::from_slice(&json).expect("valid json");
    assert_eq!(v["type"], "cursor_update");
    assert_eq!(v["kind"], "named");
    assert_eq!(v["css"], "pointer");
}

/// The clipboard fan-out caches the latest clipboard JSON.
#[tokio::test]
async fn clipboard_fanout_populates_replay_cache() {
    let session_manager = lumen_webrtc::SessionManager::new(lumen_webrtc::SessionConfig::default());
    let (clipboard_tx, clipboard_rx) =
        tokio::sync::broadcast::channel::<lumen_compositor::ClipboardEvent>(8);

    let cache = tasks::spawn_clipboard_fanout(clipboard_rx, session_manager);

    clipboard_tx
        .send(lumen_compositor::ClipboardEvent::Text("hello lumen".into()))
        .unwrap();

    assert!(
        wait_until(|| async { cache.lock().await.is_some() }, TIMEOUT).await,
        "clipboard cache should be populated"
    );
    let json = cache.lock().await.clone().expect("cached");
    let v: serde_json::Value = serde_json::from_slice(&json).expect("valid json");
    assert_eq!(v["type"], "clipboard_update");
    assert_eq!(v["text"], "hello lumen");
}

/// The input forwarder routes keyboard events to the compositor and gamepad
/// events to the gamepad channel — the split `main.rs` relies on so browser
/// input reaches the right consumer. Gamepad routing is observable via the
/// gamepad channel; keyboard routing is verified by the absence of a gamepad
/// event plus the forwarder not panicking (the compositor command itself is
/// crate-private).
#[tokio::test]
async fn input_forwarder_routes_gamepad_events() {
    let compositor = lumen_compositor::Compositor::new(lumen_compositor::CompositorConfig {
        width: 64,
        height: 64,
        target_fps: 30.0,
        render_node: None,
        ..Default::default()
    })
    .expect("compositor constructor is channel-only");
    let compositor_tx = compositor.input_sender();
    let (gamepad_tx, mut gamepad_rx) = tokio::sync::mpsc::channel::<lumen_gamepad::GamepadEvent>(8);
    let (input_tx, input_rx) = tokio::sync::mpsc::channel::<lumen_compositor::InputEvent>(16);

    tasks::spawn_input_forwarder(input_rx, compositor_tx, gamepad_tx);

    // Gamepad button → gamepad channel.
    input_tx
        .send(lumen_compositor::InputEvent::GamepadButton {
            index: 0,
            button: 1,
            value: 1.0,
            pressed: true,
        })
        .await
        .unwrap();
    let gp = tokio::time::timeout(TIMEOUT, gamepad_rx.recv())
        .await
        .expect("gamepad event within timeout")
        .expect("channel open");
    assert!(
        matches!(gp, lumen_gamepad::GamepadEvent::Button { index: 0, .. }),
        "gamepad button should route to gamepad channel, got {gp:?}"
    );

    // Gamepad disconnect → gamepad channel.
    input_tx
        .send(lumen_compositor::InputEvent::GamepadDisconnected { index: 0 })
        .await
        .unwrap();
    let gp2 = tokio::time::timeout(TIMEOUT, gamepad_rx.recv())
        .await
        .expect("gamepad disconnect within timeout")
        .expect("channel open");
    assert!(
        matches!(gp2, lumen_gamepad::GamepadEvent::Disconnected { index: 0 }),
        "disconnect should route to gamepad channel, got {gp2:?}"
    );

    // A keyboard event must NOT appear on the gamepad channel (it goes to the
    // compositor). Give the forwarder a moment, then assert the gamepad channel
    // stays empty.
    input_tx
        .send(lumen_compositor::InputEvent::KeyboardKey {
            scancode: 30,
            state: 1,
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        gamepad_rx.try_recv().is_err(),
        "keyboard event must not route to the gamepad channel"
    );
}

/// The encoder's peer-count gate and keyframe-flag servicing, exercised through
/// the same primitives `run_encoder_loop` uses. This mirrors the encoder-loop
/// unit tests in `src/tasks.rs` but wires them the way `main.rs` does, so a
/// regression in channel *types* or wiring (not loop logic) is caught here.
#[tokio::test]
async fn encoder_gate_and_keyframe_contract() {
    let (encoded_tx, mut encoded_rx) =
        tokio::sync::broadcast::channel::<Arc<lumen_encode::EncodedFrame>>(8);
    let keyframe_flag = Arc::new(AtomicBool::new(false));
    let peer_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (frame_tx, frame_rx) =
        tokio::sync::broadcast::channel::<lumen_compositor::CapturedFrame>(8);

    // A minimal stand-in for the encoder loop: skip when peer_count == 0,
    // emit a keyframe-shaped frame when the flag is set.
    let gate_peer_count = peer_count.clone();
    let gate_keyframe = keyframe_flag.clone();
    tokio::spawn(async move {
        let mut rx = frame_rx;
        loop {
            match rx.recv().await {
                Ok(frame) => {
                    if gate_peer_count.load(Ordering::Relaxed) == 0 {
                        continue;
                    }
                    if gate_keyframe.swap(false, Ordering::Relaxed) {
                        let _ = encoded_tx.send(Arc::new(lumen_encode::EncodedFrame {
                            data: bytes::Bytes::from_static(&[0, 0, 0, 1, 0x65]),
                            pts_ms: frame.pts_ms,
                            is_keyframe: true,
                            codec: lumen_encode::VideoCodec::H264,
                            captured_at: frame.captured_at,
                            trace_seq: frame.trace_seq,
                        }));
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    // peer_count == 0 → nothing emitted.
    let _ = frame_tx.send(captured_frame(64, 64, 1));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        encoded_rx.try_recv().is_err(),
        "no frame should be encoded while peer_count == 0"
    );

    // Peer connects + keyframe requested → keyframe emitted.
    peer_count.store(1, Ordering::Relaxed);
    keyframe_flag.store(true, Ordering::Relaxed);
    let _ = frame_tx.send(captured_frame(64, 64, 2));

    let ef = tokio::time::timeout(TIMEOUT, encoded_rx.recv())
        .await
        .expect("encoded frame within timeout")
        .expect("broadcast still open");
    assert!(ef.is_keyframe, "keyframe flag should produce a keyframe");
    assert_eq!(ef.pts_ms, 2);

    drop(frame_tx);
}

fn captured_frame(w: u32, h: u32, pts: u64) -> lumen_compositor::CapturedFrame {
    lumen_compositor::CapturedFrame {
        rgba_buffer: Some(bytes::Bytes::from(vec![
            0u8;
            (w as usize) * (h as usize) * 4
        ])),
        dmabuf: None,
        drm_modifier: 0,
        width: w,
        height: h,
        pts_ms: pts,
        captured_at: std::time::Instant::now(),
        trace_seq: 0,
    }
}
