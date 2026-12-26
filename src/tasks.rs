use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};

use base64::Engine as _;
use tokio::sync::broadcast;

// ── Event serialization ───────────────────────────────────────────────────────

/// Encode a `CursorEvent` as a JSON byte string for the data channel.
pub fn cursor_event_to_json(ev: &lumen_compositor::CursorEvent) -> Vec<u8> {
    use lumen_compositor::CursorEvent;
    let json = match ev {
        CursorEvent::Default => br#"{"type":"cursor_update","kind":"default"}"#.to_vec(),
        CursorEvent::Named(css) => {
            // Escape via serde_json so cursor names containing quotes or
            // backslashes cannot produce malformed JSON (which would break the
            // browser's JSON.parse of the whole data-channel message).
            let css_json = serde_json::to_string(css).unwrap_or_else(|_| "\"\"".to_string());
            format!(r#"{{"type":"cursor_update","kind":"named","css":{css_json}}}"#).into_bytes()
        }
        CursorEvent::Hidden => br#"{"type":"cursor_update","kind":"hidden"}"#.to_vec(),
        CursorEvent::Image {
            width,
            height,
            hotspot_x,
            hotspot_y,
            rgba,
        } => {
            let data = base64::engine::general_purpose::STANDARD.encode(rgba);
            format!(
                r#"{{"type":"cursor_update","kind":"image","w":{width},"h":{height},"hotspot_x":{hotspot_x},"hotspot_y":{hotspot_y},"data":"{data}"}}"#
            ).into_bytes()
        }
    };
    tracing::debug!(
        "cursor -> browser: {}",
        String::from_utf8_lossy(&json)
            .chars()
            .take(120)
            .collect::<String>()
    );
    json
}

/// Encode a `ClipboardEvent` as a JSON byte string for the data channel.
/// Returns `None` for `Cleared` (no meaningful data to send to the browser).
pub fn clipboard_event_to_json(ev: &lumen_compositor::ClipboardEvent) -> Option<Vec<u8>> {
    use lumen_compositor::ClipboardEvent;
    match ev {
        ClipboardEvent::Text(text) => {
            let text_json = serde_json::to_string(text).unwrap_or_default();
            Some(format!(r#"{{"type":"clipboard_update","text":{text_json}}}"#).into_bytes())
        }
        ClipboardEvent::Cleared => None,
    }
}

// ── Blocking thread spawns ────────────────────────────────────────────────────

/// Spawn the compositor on a dedicated thread.
///
/// `launch_pid` is the desktop session PID (0 until spawned).  The
/// compositor runs on a bare std::thread, so when it crashes or panics we
/// exit directly (main never gets a chance to clean up) — the desktop
/// session must be torn down here or it leaks into user.slice.
pub fn spawn_compositor(
    mut compositor: lumen_compositor::Compositor,
    launch_pid: std::sync::Arc<std::sync::atomic::AtomicU32>,
) {
    std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| compositor.run()));
        match result {
            Ok(Ok(())) => {
                // Normal shutdown: Stop command was received and the event loop
                // exited cleanly. Main will call std::process::exit(0) shortly.
            }
            Ok(Err(e)) => {
                tracing::error!("Compositor crashed: {e:#}; exiting so systemd can restart");
                let pid = launch_pid.load(std::sync::atomic::Ordering::Relaxed);
                crate::launch::kill_session(if pid != 0 { Some(pid) } else { None });
                std::process::exit(1);
            }
            Err(_) => {
                tracing::error!("Compositor panicked; exiting so systemd can restart");
                let pid = launch_pid.load(std::sync::atomic::Ordering::Relaxed);
                crate::launch::kill_session(if pid != 0 { Some(pid) } else { None });
                std::process::exit(1);
            }
        }
    });
}

/// Spawn the audio capture loop on a blocking task.
pub fn spawn_audio(mut audio_capture: lumen_audio::AudioCapture) {
    tokio::task::spawn_blocking(move || {
        if let Err(e) = audio_capture.run() {
            tracing::error!("Audio capture: {e:#}");
        }
    });
}

/// Everything the encoder loop needs, bundled so `spawn_encoder` stays under
/// the argument-count lint threshold.  All fields are moved into the task.
pub struct EncoderTask {
    /// Initial (and fallback) encoder configuration; resizes arrive via `enc_resize_rx`.
    pub config: lumen_encode::EncoderConfig,
    /// Source of captured frames from the compositor.
    pub frame_rx: broadcast::Receiver<lumen_compositor::CapturedFrame>,
    /// Broadcast channel for encoded frames (one-to-many to WebRTC sessions).
    pub encoded_tx: broadcast::Sender<Arc<lumen_encode::EncodedFrame>>,
    /// Lock-free "force a keyframe" flag; set by the web layer, cleared here.
    pub keyframe_flag: Arc<AtomicBool>,
    /// One-to-one channel carrying `(width, height)` resize requests.
    pub enc_resize_rx: std::sync::mpsc::Receiver<(u32, u32)>,
    /// Lock-free connected-peer count; encoding is skipped while it reads zero.
    pub peer_count: Arc<AtomicUsize>,
    /// Optional watch channel pushing encoder metrics to the web layer.
    pub metrics_tx: Option<tokio::sync::watch::Sender<lumen_web::metrics::EncoderMetrics>>,
    /// Watch channel for codec selection changes (`"h264"` etc.).
    pub codec_rx: tokio::sync::watch::Receiver<String>,
    /// Watch channel for target FPS changes.
    pub fps_rx: tokio::sync::watch::Receiver<f64>,
    /// When true, track the incoming frame's dimensions instead of `config`.
    pub follow_capture_size: bool,
}

/// Spawn the encoder loop on a blocking task.
pub fn spawn_encoder(task: EncoderTask) {
    let EncoderTask {
        config,
        frame_rx,
        encoded_tx,
        keyframe_flag,
        enc_resize_rx,
        peer_count,
        metrics_tx,
        codec_rx,
        fps_rx,
        follow_capture_size,
    } = task;
    tokio::task::spawn_blocking(move || {
        run_encoder_loop(
            config,
            frame_rx,
            encoded_tx,
            keyframe_flag,
            enc_resize_rx,
            peer_count,
            metrics_tx,
            codec_rx,
            fps_rx,
            follow_capture_size,
            &lumen_encode::create_encoder,
        );
    });
}

/// Run the encoder loop to completion.
///
/// This is the body of [`spawn_encoder`], extracted so it can be driven
/// synchronously from tests with an injected encoder factory (`encode_fn`)
/// instead of the real hardware/software backends. It owns the full frame
/// pipeline: resize handling, codec/fps reinitialization, peer-count gating,
/// keyframe servicing, and metric emission.
///
/// The loop terminates when any input channel disconnects:
/// - `enc_resize_rx` disconnects (the std mpsc sender is dropped), or
/// - `frame_rx` closes / lags out permanently (all broadcast senders dropped).
///
/// `codec_rx` / `fps_rx` are the live watch receivers; they are polled for
/// changes each iteration and marked consumed with `borrow_and_update`.
#[allow(clippy::too_many_arguments)]
// These channels/atomics are only ever borrowed inside the loop (send, store,
// load all take &self); by-value keeps ownership semantics clear at the call
// site and avoids cloning Arcs for no reason.
#[allow(clippy::needless_pass_by_value)]
fn run_encoder_loop(
    config: lumen_encode::EncoderConfig,
    mut frame_rx: broadcast::Receiver<lumen_compositor::CapturedFrame>,
    encoded_tx: broadcast::Sender<Arc<lumen_encode::EncodedFrame>>,
    keyframe_flag: Arc<AtomicBool>,
    enc_resize_rx: std::sync::mpsc::Receiver<(u32, u32)>,
    peer_count: Arc<AtomicUsize>,
    metrics_tx: Option<tokio::sync::watch::Sender<lumen_web::metrics::EncoderMetrics>>,
    mut codec_rx: tokio::sync::watch::Receiver<String>,
    mut fps_rx: tokio::sync::watch::Receiver<f64>,
    follow_capture_size: bool,
    encode_fn: &dyn Fn(
        &lumen_encode::EncoderConfig,
    ) -> anyhow::Result<Box<dyn lumen_encode::VideoEncoder>>,
) {
    let encoder_config = config;
    let mut current_config = encoder_config.clone();
    let mut encoder = match encode_fn(&current_config) {
        Ok(e) => e,
        Err(e) => {
            tracing::error!("Encoder init: {e:#}");
            return;
        }
    };
    let mut encoded_count: u64 = 0;
    let mut dropped_count: u64 = 0;
    let mut frame_drops: u64 = 0; // [diag] dimension-mismatch drops
    let mut first_frame_at: Option<std::time::Instant> = None;
    let mut diag_since_first: u64 = 0;
    let mut encoder_width = encoder_config.width;
    let mut encoder_height = encoder_config.height;
    let mut frame_interval = std::time::Duration::from_secs_f64(1.0 / encoder_config.fps);
    // Latency histograms for the metrics stream (B). Allocated once; the watch
    // channel clones share the same Arc, so draining is consistent.
    let encode_hist = Arc::new(lumen_web::metrics::LatencyHistogram::default());
    let capture_hist = Arc::new(lumen_web::metrics::LatencyHistogram::default());
    loop {
        // Check for a pending resize before blocking on the next frame.
        match enc_resize_rx.try_recv() {
            Ok((w, h)) => {
                tracing::info!("Encoder resizing to {w}x{h}");
                match encoder.resize(w, h) {
                    Ok(()) => {
                        encoder_width = w;
                        encoder_height = h;
                    }
                    Err(e) => tracing::error!("Encoder resize failed: {e:#}"),
                }
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
        }

        // Check for codec or FPS changes; reinitialize the encoder if needed.
        let codec_changed = codec_rx.has_changed().unwrap_or(false);
        let fps_changed = fps_rx.has_changed().unwrap_or(false);
        if codec_changed || fps_changed {
            if codec_changed {
                let codec_str = codec_rx.borrow_and_update().clone();
                match codec_str.parse::<lumen_encode::VideoCodec>() {
                    Ok(c) => current_config.codec = c,
                    Err(_) => tracing::warn!("Unknown codec '{}'; ignoring", codec_str),
                }
            }
            if fps_changed {
                current_config.fps = *fps_rx.borrow_and_update();
                frame_interval =
                    std::time::Duration::from_secs_f64(1.0 / current_config.fps.max(1.0));
            }
            tracing::info!(
                codec = %current_config.codec,
                fps = current_config.fps,
                "Encoder settings changed; reinitializing"
            );
            current_config.width = encoder_width;
            current_config.height = encoder_height;
            match encode_fn(&current_config) {
                Ok(e) => encoder = e,
                Err(e) => tracing::error!("Encoder reinit failed: {e:#}"),
            }
            keyframe_flag.store(true, Ordering::Relaxed);

            // Reinitializing the encoder takes tens to hundreds of ms while the
            // compositor keeps producing frames into the broadcast channel. Those
            // queued frames are already stale by the time encoding resumes, and
            // because steady-state production ≈ consumption the backlog would
            // otherwise never drain — pinning capture-to-encode latency high for
            // the rest of the session (observed ~35–104 ms after an fps/codec
            // change vs ~0.5 ms with no reinit). Drop everything queued so the
            // encoder snaps back to the freshest frame instead of replaying the
            // past. Bounded so a pathological sender can't spin here forever.
            let mut drained: u64 = 0;
            while drained < 64 {
                match frame_rx.try_recv() {
                    Ok(_) => drained += 1,
                    Err(broadcast::error::TryRecvError::Empty) => break,
                    Err(broadcast::error::TryRecvError::Lagged(n)) => {
                        dropped_count += n;
                        drained = drained.saturating_add(n);
                    }
                    Err(broadcast::error::TryRecvError::Closed) => break,
                }
            }
            if drained > 0 {
                tracing::debug!(drained, "Dropped stale frames queued during encoder reinit");
            }
        }

        let frame = match frame_rx.blocking_recv() {
            Ok(f) => {
                if first_frame_at.is_none() {
                    first_frame_at = Some(std::time::Instant::now());
                }
                f
            }
            Err(broadcast::error::RecvError::Lagged(n)) => {
                dropped_count += n;
                continue;
            }
            Err(_) => break,
        };
        // [diag] frames keep arriving but the encoder produced nothing.
        if encoded_count == 0 {
            if let Some(t0) = first_frame_at {
                if t0.elapsed() > std::time::Duration::from_secs(3)
                    && diag_since_first.is_multiple_of(15)
                {
                    diag_since_first += 1;
                    tracing::warn!(
                        got = format!("{}x{}", frame.width, frame.height),
                        want = format!("{}x{}", encoder_width, encoder_height),
                        secs = t0.elapsed().as_secs(),
                        "[diag] frames arriving but encoder produced 0 frames"
                    );
                }
            }
        }
        // Warn when a frame arrives with abnormally high capture-to-encode latency.
        // This indicates the compositor or encoder pipeline is stalling — on a
        // discrete GPU this is often caused by GPU fence contention on the DMA-BUF.
        let capture_latency = frame.captured_at.elapsed();
        capture_hist.record(u64::try_from(capture_latency.as_micros()).unwrap_or(u64::MAX));
        if capture_latency > frame_interval * 2 {
            tracing::warn!(
                    ms = capture_latency.as_millis(),
                    "Frame arrived at encoder with high latency — possible GPU fence stall or compositor backpressure"
                );
        }
        // Skip encoding when nobody is watching.
        if peer_count.load(Ordering::Relaxed) == 0 {
            continue;
        }
        // Skip frames from the old resolution that arrived after a resize.
        if frame.width != encoder_width || frame.height != encoder_height {
            if follow_capture_size {
                match encoder.resize(frame.width, frame.height) {
                    Ok(()) => {
                        encoder_width = frame.width;
                        encoder_height = frame.height;
                        keyframe_flag.store(true, Ordering::Relaxed);
                    }
                    Err(err) => {
                        tracing::error!("Could not encode new display size: {err:#}");
                        continue;
                    }
                }
            } else {
                if frame_drops.is_multiple_of(30) {
                    tracing::warn!(
                        got = format!("{}x{}", frame.width, frame.height),
                        want = format!("{}x{}", encoder_width, encoder_height),
                        total = frame_drops,
                        "[diag] encoder dropping frames: size mismatch"
                    );
                }
                frame_drops += 1;
                continue;
            }
        }
        // Service any pending keyframe request before encoding.
        if keyframe_flag.swap(false, Ordering::Relaxed) {
            encoder.request_keyframe();
        }
        // Trace: offset from the frame's capture instant to encoder start
        // (covers the broadcast hop + any scheduling delay). `trace_seq == 0`
        // means tracing is off; both calls are then cheap no-ops.
        let encode_start = std::time::Instant::now();
        let trace_seq = frame.trace_seq;
        let traced = trace_seq != 0;
        if traced {
            let trace_offset_us =
                u64::try_from(encode_start.duration_since(frame.captured_at).as_micros())
                    .unwrap_or(u64::MAX);
            lumen_compositor::trace::registry()
                .record_encode_start(frame.trace_seq, trace_offset_us);
        }
        match encoder.encode(frame) {
            Ok(Some(ef)) => {
                // Durations are saturating-capped at u64::MAX rather than
                // truncating; realistic values are far below the cap anyway.
                let encode_time_us =
                    u64::try_from(encode_start.elapsed().as_micros()).unwrap_or(u64::MAX);
                encode_hist.record(encode_time_us);
                if traced {
                    lumen_compositor::trace::registry().record_encode(
                        trace_seq,
                        encode_time_us,
                        ef.data.len(),
                        ef.is_keyframe,
                    );
                }
                encoded_count += 1;
                if let Some(ref tx) = metrics_tx {
                    let now_ms = u64::try_from(
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis(),
                    )
                    .unwrap_or(u64::MAX);
                    let _ = tx.send(lumen_web::metrics::EncoderMetrics {
                        timestamp_ms: now_ms,
                        frames_encoded: encoded_count,
                        encode_time_us,
                        capture_latency_us: u64::try_from(capture_latency.as_micros())
                            .unwrap_or(u64::MAX),
                        frame_size_bytes: ef.data.len(),
                        keyframe: ef.is_keyframe,
                        dropped_frames: dropped_count,
                        width: encoder_width,
                        height: encoder_height,
                        // Percentiles are drained and filled in by the web
                        // layer's 1 Hz metrics ticker; this producer only owns
                        // the accumulators.
                        encode_p50_us: 0,
                        capture_p50_us: 0,
                        capture_p95_us: 0,
                        encode_hist: Some(encode_hist.clone()),
                        capture_hist: Some(capture_hist.clone()),
                    });
                }
                let _ = encoded_tx.send(Arc::new(ef));
            }
            Ok(None) => {}
            Err(e) => tracing::warn!("Encode error: {e:#}"),
        }
    }
}

/// Spawn a task that watches for FPS changes and forwards them to the compositor.
///
/// When the FPS watch channel changes, sends a `SetTargetFps` input event to
/// the compositor via its calloop input sender.
pub fn spawn_fps_bridge(
    mut fps_rx: tokio::sync::watch::Receiver<f64>,
    compositor_input_tx: lumen_compositor::InputSender,
) {
    tokio::spawn(async move {
        loop {
            if fps_rx.changed().await.is_err() {
                break;
            }
            let fps = *fps_rx.borrow_and_update();
            compositor_input_tx.send(lumen_compositor::InputEvent::SetTargetFps(fps));
        }
    });
}

/// Spawn a task that keeps the capabilities watch channel up to date.
///
/// Watches `codec_rx` and `fps_rx` for changes and updates the
/// `capabilities_tx` whenever either changes.
pub fn spawn_capabilities_updater(
    mut codec_rx: tokio::sync::watch::Receiver<String>,
    mut fps_rx: tokio::sync::watch::Receiver<f64>,
    capabilities_tx: tokio::sync::watch::Sender<lumen_web::ServerCapabilities>,
) {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                result = codec_rx.changed() => {
                    if result.is_err() { break; }
                }
                result = fps_rx.changed() => {
                    if result.is_err() { break; }
                }
            }
            let codec = codec_rx.borrow().clone();
            let fps = *fps_rx.borrow();
            capabilities_tx.send_modify(|caps| {
                caps.current_codec = codec;
                caps.fps = fps;
            });
        }
    });
}

/// Spawn the gamepad manager on a blocking task.
///
/// Runs in `spawn_blocking` because uinput file descriptor writes are
/// synchronous.  A channel bridges the async world to the blocking loop.
///
/// FF (force-feedback) events are polled at ~60 Hz; when an application
/// plays a rumble effect the resulting `HapticCommand` is forwarded to
/// `haptic_tx` so it can be relayed back to the browser.
pub fn spawn_gamepad_manager(
    gamepad_rx: tokio::sync::mpsc::Receiver<lumen_gamepad::GamepadEvent>,
    haptic_tx: tokio::sync::mpsc::Sender<(u8, lumen_gamepad::HapticCommand)>,
) {
    let mut rx = gamepad_rx;
    tokio::task::spawn_blocking(move || {
        let handle = tokio::runtime::Handle::current();
        let poll_interval = std::time::Duration::from_millis(16);
        let mut manager = lumen_gamepad::GamepadManager::new();
        loop {
            // Block for up to 16 ms waiting for the next gamepad input event.
            // The timeout ensures we poll FF events regularly even when the
            // browser isn't actively pressing buttons.
            let recv = handle.block_on(tokio::time::timeout(poll_interval, rx.recv()));

            match recv {
                // A gamepad input event arrived within the timeout.
                Ok(Some(ev)) => manager.handle_event(ev),
                // Channel closed — exit.
                Ok(None) => {
                    tracing::debug!("Gamepad manager: channel closed, exiting");
                    break;
                }
                // Timeout elapsed with no input — just fall through to FF poll.
                Err(_) => {}
            }

            // Poll force-feedback events from all connected virtual devices.
            for (index, cmd) in manager.poll_haptic_commands() {
                if haptic_tx.blocking_send((index, cmd)).is_err() {
                    tracing::debug!("Gamepad haptic channel closed");
                }
            }
        }
    });
}

/// Spawn the haptic fan-out task.
///
/// Receives `(gamepad_index, HapticCommand)` from the gamepad manager,
/// serialises each command as a JSON data channel message, and broadcasts it
/// to all active WebRTC sessions.
pub fn spawn_haptic_fanout(
    mut haptic_rx: tokio::sync::mpsc::Receiver<(u8, lumen_gamepad::HapticCommand)>,
    session_manager: Arc<lumen_webrtc::SessionManager>,
) {
    tokio::spawn(async move {
        while let Some((index, cmd)) = haptic_rx.recv().await {
            let json = format!(
                r#"{{"type":"haptic","index":{index},"strong_magnitude":{:.6},"weak_magnitude":{:.6},"duration_ms":{}}}"#,
                cmd.strong_magnitude,
                cmd.weak_magnitude,
                cmd.duration_ms,
            ).into_bytes();
            tracing::debug!(
                index,
                strong_magnitude = cmd.strong_magnitude,
                weak_magnitude = cmd.weak_magnitude,
                duration_ms = cmd.duration_ms,
                "haptic -> browser"
            );
            session_manager.broadcast_control_message(json).await;
        }
    });
}

/// Spawn the child process launch task (for `--launch` / `--desktop`).
///
/// Waits for the compositor socket to be ready, then starts the child.
/// When the child exits it sends on `shutdown_tx` to stop the web server.
///
/// Returns the `shutdown_tx` sender when no launch command is configured, so
/// the caller must keep the returned value alive to prevent an early shutdown.
pub fn spawn_launch_task(
    effective_launch: Option<(String, &'static [(&'static str, &'static str)])>,
    socket_name_rx: std::sync::mpsc::Receiver<String>,
    shutdown_tx: tokio::sync::oneshot::Sender<()>,
    child_ref: crate::launch::ChildRef,
    on_spawned: Option<Box<dyn Fn(u32) + Send>>,
) -> Option<tokio::sync::oneshot::Sender<()>> {
    if let Some((launch_cmd, preset_env)) = effective_launch {
        tokio::task::spawn_blocking(move || {
            let socket_name = match socket_name_rx.recv() {
                Ok(s) => s,
                Err(_) => {
                    tracing::error!("launch: compositor exited before socket was ready");
                    let _ = shutdown_tx.send(());
                    return;
                }
            };
            let runtime_dir =
                std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
            tracing::info!(cmd = %launch_cmd, wayland_display = %socket_name, "Launching client");
            let mut cmd = std::process::Command::new("/bin/sh");
            cmd.args(["-c", &launch_cmd])
                .env("WAYLAND_DISPLAY", &socket_name)
                .env("XDG_RUNTIME_DIR", &runtime_dir)
                .env_remove("DISPLAY")
                .stdin(std::process::Stdio::null());
            // Strip all LUMEN_ vars so secrets don't leak into the child process.
            for (key, _) in std::env::vars() {
                if key.starts_with("LUMEN_") {
                    cmd.env_remove(&key);
                }
            }
            for (key, val) in preset_env {
                cmd.env(key, val);
            }
            // Spawn in its own session so the whole desktop can be signalled
            // (and reaped) on any exit path.  See the `launch` module docs.
            let child = match crate::launch::spawn_session(&mut cmd) {
                Ok(c) => c,
                Err(e) => {
                    tracing::error!(cmd = %launch_cmd, %e, "Failed to launch client");
                    let _ = shutdown_tx.send(());
                    return;
                }
            };
            let session_id = child.id();
            child_ref.set(child);
            if let Some(cb) = on_spawned {
                cb(session_id);
            }
            tracing::info!(pid = session_id, "launch: desktop session started");
            // Poll through the shared handle: the shutdown paths may reap the
            // child first, in which case we simply observe that and proceed.
            match child_ref.wait() {
                Some(s) => {
                    tracing::info!(cmd = %launch_cmd, status = %s, "Launched client exited; shutting down");
                }
                None => {
                    tracing::info!(cmd = %launch_cmd, "Launched client already reaped; shutting down");
                }
            }
            let _ = shutdown_tx.send(());
        });
        // shutdown_tx was moved into the task; no keep-alive needed
        None
    } else {
        // No launch command — keep the sender alive so the server runs forever.
        Some(shutdown_tx)
    }
}

// ── Async fan-out tasks ───────────────────────────────────────────────────────

/// Spawn the input forwarding task.
///
/// Routes `InputEvent`s from the web layer to either the compositor (keyboard,
/// mouse) or the gamepad manager (gamepad events).
pub fn spawn_input_forwarder(
    mut input_rx: tokio::sync::mpsc::Receiver<lumen_compositor::InputEvent>,
    compositor_input_tx: lumen_compositor::InputSender,
    gamepad_tx: tokio::sync::mpsc::Sender<lumen_gamepad::GamepadEvent>,
) {
    tokio::spawn(async move {
        while let Some(ev) = input_rx.recv().await {
            match ev {
                lumen_compositor::InputEvent::ClipboardWrite { text } => {
                    compositor_input_tx.clipboard_write(text);
                }
                lumen_compositor::InputEvent::GamepadConnected {
                    index,
                    name,
                    mapping,
                    buttons,
                    axes,
                } => {
                    tracing::debug!(
                        "Routing GamepadConnected: index={index} name={name:?} mapping={mapping:?}"
                    );
                    let gp_buttons = buttons.map(|bs| {
                        bs.into_iter()
                            .map(|b| {
                                b.map(|b| lumen_gamepad::ButtonMapping {
                                    btn_code: b.btn_code,
                                    trigger_abs_code: b.trigger_abs_code,
                                })
                            })
                            .collect()
                    });
                    let gp_axes = axes.map(|ax| {
                        ax.into_iter()
                            .map(|a| {
                                a.map(|a| lumen_gamepad::AxisMapping {
                                    abs_code: a.abs_code,
                                })
                            })
                            .collect()
                    });
                    if gamepad_tx
                        .send(lumen_gamepad::GamepadEvent::Connected {
                            index,
                            name,
                            mapping,
                            buttons: gp_buttons,
                            axes: gp_axes,
                        })
                        .await
                        .is_err()
                    {
                        tracing::warn!("Gamepad manager channel closed; dropping GamepadConnected for index={index}");
                    }
                }
                lumen_compositor::InputEvent::GamepadDisconnected { index } => {
                    tracing::debug!("Routing GamepadDisconnected: index={index}");
                    let _ = gamepad_tx
                        .send(lumen_gamepad::GamepadEvent::Disconnected { index })
                        .await;
                }
                lumen_compositor::InputEvent::GamepadButton {
                    index,
                    button,
                    value,
                    pressed,
                } => {
                    let _ = gamepad_tx
                        .send(lumen_gamepad::GamepadEvent::Button {
                            index,
                            button,
                            value,
                            pressed,
                        })
                        .await;
                }
                lumen_compositor::InputEvent::GamepadAxis { index, axis, value } => {
                    let _ = gamepad_tx
                        .send(lumen_gamepad::GamepadEvent::Axis { index, axis, value })
                        .await;
                }
                other => {
                    compositor_input_tx.send(other);
                }
            }
        }
    });
}

/// Spawn the resize coordinator task.
///
/// Receives `(width, height)` from the web layer, fans the command out to the
/// compositor and the encoder, then triggers a keyframe at the new size.
pub fn spawn_resize_coordinator(
    mut resize_rx: tokio::sync::mpsc::Receiver<(u32, u32)>,
    compositor_input_tx: lumen_compositor::InputSender,
    keyframe_flag: Arc<AtomicBool>,
    enc_resize_tx: std::sync::mpsc::Sender<(u32, u32)>,
) {
    tokio::spawn(async move {
        while let Some((w, h)) = resize_rx.recv().await {
            tracing::info!("Resize requested: {w}x{h}");
            compositor_input_tx.resize(w, h);
            let _ = enc_resize_tx.send((w, h));
            keyframe_flag.store(true, Ordering::Relaxed);
        }
    });
}

/// Spawn the audio fan-out task.
///
/// Distributes each `OpusPacket` to all active WebRTC sessions.
pub fn spawn_audio_fanout(
    mut audio_rx: tokio::sync::mpsc::Receiver<lumen_audio::OpusPacket>,
    session_manager: Arc<lumen_webrtc::SessionManager>,
) {
    tokio::spawn(async move {
        loop {
            let packet = match audio_rx.recv().await {
                Some(p) => p,
                None => break,
            };
            let sessions = session_manager.all_sessions().await;
            for session in sessions {
                session.push_audio(&packet).await;
            }
        }
    });
}

/// Spawn the video fan-out task.
///
/// Distributes each encoded H.264 frame to all active WebRTC sessions.
pub fn spawn_video_fanout(
    encoded_tx: &broadcast::Sender<Arc<lumen_encode::EncodedFrame>>,
    session_manager: Arc<lumen_webrtc::SessionManager>,
    keyframe_flag: Arc<AtomicBool>,
) {
    let mut encoded_rx = encoded_tx.subscribe();
    tokio::spawn(async move {
        let mut last_fanout_at: Option<tokio::time::Instant> = None;
        loop {
            let frame = tokio::select! {
                f = encoded_rx.recv() => match f {
                    Ok(f) => f,
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!("Video fan-out lagged {n}");
                        continue;
                    }
                    Err(_) => break,
                },
                _ = tokio::time::sleep(std::time::Duration::from_secs(3)) => {
                    // [diag] no encoded frame for 3s while a session exists.
                    if let Some(t) = last_fanout_at {
                        if !session_manager.all_sessions().await.is_empty() {
                            tracing::warn!(
                                secs = t.elapsed().as_secs(),
                                "[diag] video fanout: no encoded frames for 3s with active session"
                            );
                        }
                    }
                    continue;
                },
            };
            last_fanout_at = Some(tokio::time::Instant::now());
            let sessions = session_manager.all_sessions().await;
            let mut dropped = false;
            for session in sessions {
                if !session.push_video(&frame).await {
                    dropped = true;
                }
            }
            if dropped {
                // Transport backpressure (WS queue full, delta dropped): force a
                // keyframe so the peer can resync from the next IDR promptly.
                tracing::debug!("Video push dropped (backpressure); forcing keyframe");
                keyframe_flag.store(true, Ordering::Relaxed);
            }
            // Yield to the tokio scheduler so each drive task gets a chance to
            // flush the frame we just pushed into str0m before the next frame
            // arrives.  Without this the fan-out loop can immediately receive
            // and push the next frame before any drive task runs, causing two
            // frames to accumulate in str0m's pacer queue and be sent as a
            // burst — producing the 59ms/0ms double-frame pattern visible in
            // push_video interval logs and perceived as a stall by Firefox.
            tokio::task::yield_now().await;
        }
    });
}

/// Spawn the cursor fan-out task.
///
/// Converts each `CursorEvent` to JSON, caches the latest, and broadcasts it
/// to all active WebRTC sessions via the data channel.
///
/// Returns the shared cache so the web server can replay it to new connections.
pub fn spawn_cursor_fanout(
    mut cursor_rx: broadcast::Receiver<lumen_compositor::CursorEvent>,
    session_manager: Arc<lumen_webrtc::SessionManager>,
) -> Arc<tokio::sync::Mutex<Option<Vec<u8>>>> {
    let last_cursor_json: Arc<tokio::sync::Mutex<Option<Vec<u8>>>> =
        Arc::new(tokio::sync::Mutex::new(None));
    let last_cursor_json_clone = last_cursor_json.clone();
    tokio::spawn(async move {
        loop {
            let ev = match cursor_rx.recv().await {
                Ok(e) => e,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            };
            let json = cursor_event_to_json(&ev);
            *last_cursor_json_clone.lock().await = Some(json.clone());
            session_manager.broadcast_control_message(json).await;
        }
    });
    last_cursor_json
}

/// Spawn the clipboard fan-out task.
///
/// Converts each `ClipboardEvent` to JSON, caches the latest, and broadcasts
/// it to all active WebRTC sessions via the data channel.
///
/// Returns the shared cache so the web server can replay it to new connections.
pub fn spawn_clipboard_fanout(
    mut clipboard_rx: broadcast::Receiver<lumen_compositor::ClipboardEvent>,
    session_manager: Arc<lumen_webrtc::SessionManager>,
) -> Arc<tokio::sync::Mutex<Option<Vec<u8>>>> {
    let last_clipboard_json: Arc<tokio::sync::Mutex<Option<Vec<u8>>>> =
        Arc::new(tokio::sync::Mutex::new(None));
    let last_clipboard_json_clone = last_clipboard_json.clone();
    tokio::spawn(async move {
        loop {
            let ev = match clipboard_rx.recv().await {
                Ok(e) => e,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            };
            let json_opt = clipboard_event_to_json(&ev);
            *last_clipboard_json_clone.lock().await = json_opt.clone();
            if let Some(json) = json_opt {
                session_manager.broadcast_control_message(json).await;
            }
        }
    });
    last_clipboard_json
}

/// Spawn the system monitor task.
///
/// Samples `/proc/stat` and `/proc/meminfo` every second and publishes the
/// results into a `watch` channel.  The signaling layer reads from the
/// corresponding receiver when a browser has the performance overlay open.
///
/// Returns a `watch::Receiver` for the latest `SystemMetrics` snapshot, or
/// `None` if `/proc/stat` is not available (non-Linux platforms).
pub fn spawn_system_monitor(
) -> Option<tokio::sync::watch::Receiver<lumen_web::metrics::SystemMetrics>> {
    // Pre-check: if /proc/stat doesn't exist (non-Linux), skip.
    if !std::path::Path::new("/proc/stat").exists() {
        return None;
    }

    let (tx, rx) = tokio::sync::watch::channel(lumen_web::metrics::SystemMetrics::default());

    tokio::spawn(async move {
        // Previous /proc/stat CPU totals for delta calculation.
        let mut prev_idle: u64 = 0;
        let mut prev_total: u64 = 0;
        let mut first = true;

        let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            interval.tick().await;

            let cpu_pct = read_cpu_usage(&mut prev_idle, &mut prev_total, first);
            first = false;

            let (mem_used, mem_total) = read_mem_info();

            let _ = tx.send(lumen_web::metrics::SystemMetrics {
                cpu_usage_pct: cpu_pct,
                mem_used_mb: mem_used,
                mem_total_mb: mem_total,
            });
        }
    });

    Some(rx)
}

/// Parse `/proc/stat` and return the all-core CPU utilization percentage since
/// the previous call.  Returns `None` on the first call (no delta yet) or on
/// parse error.
fn read_cpu_usage(prev_idle: &mut u64, prev_total: &mut u64, first: bool) -> Option<f32> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let line = stat.lines().find(|l| l.starts_with("cpu "))?;
    let nums: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|s| s.parse().ok())
        .collect();
    if nums.len() < 4 {
        return None;
    }
    // Fields: user, nice, system, idle, iowait, irq, softirq, steal, ...
    let idle = nums[3] + nums.get(4).copied().unwrap_or(0);
    let total: u64 = nums.iter().sum();

    let d_total = total.saturating_sub(*prev_total);
    let d_idle = idle.saturating_sub(*prev_idle);

    *prev_total = total;
    *prev_idle = idle;

    if first || d_total == 0 {
        return None;
    }

    let busy = d_total.saturating_sub(d_idle);
    Some((busy as f32 / d_total as f32) * 100.0)
}

/// Parse `/proc/meminfo` and return `(used_mb, total_mb)`, both `None` on
/// parse error.  "Used" is defined as `MemTotal - MemAvailable`.
fn read_mem_info() -> (Option<u32>, Option<u32>) {
    let info = match std::fs::read_to_string("/proc/meminfo") {
        Ok(s) => s,
        Err(_) => return (None, None),
    };
    let mut total_kb: Option<u64> = None;
    let mut avail_kb: Option<u64> = None;
    for line in info.lines() {
        if line.starts_with("MemTotal:") {
            total_kb = line.split_whitespace().nth(1).and_then(|v| v.parse().ok());
        } else if line.starts_with("MemAvailable:") {
            avail_kb = line.split_whitespace().nth(1).and_then(|v| v.parse().ok());
        }
        if total_kb.is_some() && avail_kb.is_some() {
            break;
        }
    }
    match (total_kb, avail_kb) {
        (Some(t), Some(a)) => {
            let used = t.saturating_sub(a);
            // MB values are far below u32::MAX on any real machine; saturate
            // rather than truncate so a bogus /proc value can't wrap.
            (
                Some(u32::try_from(used / 1024).unwrap_or(u32::MAX)),
                Some(u32::try_from(t / 1024).unwrap_or(u32::MAX)),
            )
        }
        _ => (None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use lumen_compositor::{ClipboardEvent, CursorEvent};

    #[test]
    fn cursor_default_encodes_kind() {
        let json = cursor_event_to_json(&CursorEvent::Default);
        let s = String::from_utf8(json).unwrap();
        assert!(s.contains(r#""kind":"default""#));
        assert!(s.contains(r#""type":"cursor_update""#));
    }

    #[test]
    fn cursor_named_includes_css_value() {
        let json = cursor_event_to_json(&CursorEvent::Named("pointer".into()));
        let s = String::from_utf8(json).unwrap();
        assert!(s.contains(r#""kind":"named""#));
        assert!(s.contains(r#""css":"pointer""#));
    }

    #[test]
    fn cursor_hidden_encodes_kind() {
        let json = cursor_event_to_json(&CursorEvent::Hidden);
        let s = String::from_utf8(json).unwrap();
        assert!(s.contains(r#""kind":"hidden""#));
    }

    #[test]
    fn cursor_image_base64_encodes_rgba() {
        // 1x1 red pixel: RGBA = FF 00 00 FF
        let rgba = Bytes::from_static(&[0xFF, 0x00, 0x00, 0xFF]);
        let ev = CursorEvent::Image {
            width: 1,
            height: 1,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba,
        };
        let json = cursor_event_to_json(&ev);
        let s = String::from_utf8(json).unwrap();
        assert!(s.contains(r#""kind":"image""#));
        assert!(s.contains(r#""w":1"#));
        assert!(s.contains(r#""h":1"#));
        // base64 of FF 00 00 FF is "/wAA/w==".
        assert!(s.contains(r#""data":"/wAA/w==""#));
    }

    #[test]
    fn clipboard_text_encodes_json_string() {
        let json = clipboard_event_to_json(&ClipboardEvent::Text("hello".into())).unwrap();
        let s = String::from_utf8(json).unwrap();
        assert!(s.contains(r#""type":"clipboard_update""#));
        assert!(s.contains(r#""text":"hello""#));
    }

    #[test]
    fn clipboard_text_escapes_special_characters() {
        // Quotes and backslashes must be JSON-escaped, not emitted raw.
        let json = clipboard_event_to_json(&ClipboardEvent::Text("a\"b\\c".into())).unwrap();
        let s = String::from_utf8(json).unwrap();
        assert!(s.contains(r#"\""#));
        assert!(s.contains(r"\\"));
    }

    #[test]
    fn clipboard_cleared_returns_none() {
        assert!(clipboard_event_to_json(&ClipboardEvent::Cleared).is_none());
    }

    #[test]
    fn cursor_named_escapes_special_characters() {
        // Regression: a cursor name containing quotes/backslashes must not
        // produce malformed JSON (raw interpolation used to break this).
        let json = cursor_event_to_json(&CursorEvent::Named("weird\"name\\x".into()));
        let s = String::from_utf8(json).unwrap();
        // Must still be valid JSON that round-trips.
        let parsed: serde_json::Value = serde_json::from_str(&s).expect("valid json");
        assert_eq!(parsed["kind"], "named");
        assert_eq!(parsed["css"], "weird\"name\\x");
    }

    #[test]
    fn all_cursor_variants_produce_valid_json() {
        // Every CursorEvent variant must serialise to parseable JSON — this is
        // the data-channel schema contract the browser relies on.
        let cases = vec![
            CursorEvent::Default,
            CursorEvent::Named("pointer".into()),
            CursorEvent::Named("resize\"weird\\".into()),
            CursorEvent::Hidden,
            CursorEvent::Image {
                width: 2,
                height: 2,
                hotspot_x: 1,
                hotspot_y: 1,
                rgba: Bytes::from_static(&[0; 16]),
            },
        ];
        for ev in cases {
            let json = cursor_event_to_json(&ev);
            let s = String::from_utf8(json.clone()).expect("utf8");
            let parsed: serde_json::Value = serde_json::from_str(&s)
                .unwrap_or_else(|e| panic!("invalid json for {ev:?}: {e}\n{s}"));
            assert_eq!(parsed["type"], "cursor_update");
        }
    }

    #[test]
    fn clipboard_text_round_trips_through_json() {
        // The browser does JSON.parse on the whole message; ensure unicode and
        // control characters survive a serialize→parse round-trip.
        let text = "héllo\n\t\"world\"🎮";
        let json = clipboard_event_to_json(&ClipboardEvent::Text(text.into())).unwrap();
        let s = String::from_utf8(json).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&s).expect("valid json");
        assert_eq!(parsed["text"], text);
    }
}

#[cfg(test)]
mod encoder_loop_tests {
    use super::*;
    use anyhow::{bail, Result};
    use bytes::Bytes;
    use lumen_compositor::CapturedFrame;
    use lumen_encode::{EncodedFrame, EncoderConfig, VideoCodec, VideoEncoder};
    use std::path::PathBuf;
    use std::sync::Mutex;

    // ── FakeEncoder ────────────────────────────────────────────────────────

    /// A test double for [`VideoEncoder`].
    ///
    /// Records every trait call into a shared [`EncoderRecorder`] and emits a
    /// synthetic Annex-B H.264 frame on each `encode()` so downstream
    /// consumers see a well-formed bitstream shape. Failure modes can be
    /// injected via `fail_resize` / `fail_encode` to exercise error paths.
    #[derive(Default)]
    struct FakeEncoder {
        width: u32,
        height: u32,
        keyframe_requested: bool,
        recorder: Arc<EncoderRecorder>,
        fail_resize: bool,
        fail_encode: bool,
        /// Artificial per-encode delay, used to make broadcast-lag tests
        /// deterministic (a slow encoder lets the frame queue overflow).
        slow_encode_ms: u64,
    }

    impl FakeEncoder {
        fn new(width: u32, height: u32, recorder: Arc<EncoderRecorder>) -> Self {
            Self {
                width,
                height,
                recorder,
                ..Default::default()
            }
        }

        fn with_failures(mut self, fail_resize: bool, fail_encode: bool) -> Self {
            self.fail_resize = fail_resize;
            self.fail_encode = fail_encode;
            self
        }

        fn slow(mut self, ms: u64) -> Self {
            self.slow_encode_ms = ms;
            self
        }
    }

    impl VideoEncoder for FakeEncoder {
        fn encode(&mut self, frame: CapturedFrame) -> Result<Option<EncodedFrame>> {
            if self.fail_encode {
                bail!("injected encode failure");
            }
            if self.slow_encode_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(self.slow_encode_ms));
            }
            self.recorder.record(RecorderEvent::Encode);
            // Synthetic Annex-B NAL unit: 4-byte start code + IDR nal_header
            // (type 5) + pts payload. Enough structure for the packetizer to
            // find exactly one NAL unit.
            let mut data = Vec::with_capacity(20);
            data.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            data.push(0x65);
            data.extend_from_slice(&frame.pts_ms.to_be_bytes());
            data.extend_from_slice(b"FAKE");
            let is_keyframe = self.keyframe_requested;
            self.keyframe_requested = false;
            Ok(Some(EncodedFrame {
                data: Bytes::from(data),
                pts_ms: frame.pts_ms,
                is_keyframe,
                codec: VideoCodec::H264,
                captured_at: frame.captured_at,
                trace_seq: frame.trace_seq,
            }))
        }

        fn request_keyframe(&mut self) {
            self.recorder.record(RecorderEvent::KeyframeRequest);
            self.keyframe_requested = true;
        }

        fn update_bitrate(&mut self, kbps: u32) {
            self.recorder.record(RecorderEvent::BitrateUpdate(kbps));
        }

        fn resize(&mut self, width: u32, height: u32) -> Result<()> {
            if self.fail_resize {
                bail!("injected resize failure");
            }
            self.recorder.record(RecorderEvent::Resize(width, height));
            self.width = width;
            self.height = height;
            Ok(())
        }
    }

    // ── Recorder ───────────────────────────────────────────────────────────

    /// Events recorded by [`FakeEncoder`] instances, in call order.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum RecorderEvent {
        Encode,
        KeyframeRequest,
        Resize(u32, u32),
        BitrateUpdate(u32),
    }

    /// Shared, lock-protected event log for all fake encoders created by a
    /// test's factory. Cloned into every [`FakeEncoder`] the factory builds.
    #[derive(Default)]
    struct EncoderRecorder {
        events: Mutex<Vec<RecorderEvent>>,
    }

    impl EncoderRecorder {
        fn record(&self, ev: RecorderEvent) {
            self.events.lock().unwrap().push(ev);
        }

        fn snapshot(&self) -> Vec<RecorderEvent> {
            self.events.lock().unwrap().clone()
        }

        #[allow(clippy::needless_pass_by_value)]
        fn count_of(&self, ev: RecorderEvent) -> usize {
            self.snapshot().iter().filter(|e| **e == ev).count()
        }
    }

    // ── Harness ────────────────────────────────────────────────────────────

    fn frame(w: u32, h: u32, pts: u64) -> CapturedFrame {
        CapturedFrame {
            rgba_buffer: Some(Bytes::from(vec![0u8; (w as usize) * (h as usize) * 4])),
            dmabuf: None,
            drm_modifier: 0,
            width: w,
            height: h,
            pts_ms: pts,
            captured_at: std::time::Instant::now(),
            trace_seq: 0,
        }
    }

    fn config_64x64() -> EncoderConfig {
        EncoderConfig {
            width: 64,
            height: 64,
            fps: 30.0,
            bitrate_kbps: 512,
            max_bitrate_kbps: 1024,
            render_node: Some(PathBuf::from("")),
            codec: VideoCodec::H264,
            ..Default::default()
        }
    }

    /// Test-side handle set for a running [`run_encoder_loop`] instance.
    ///
    /// All channels are created in [`spawn_fake_loop`]; the test drives the
    /// loop exclusively through these handles. The loop thread terminates
    /// when `stop()` drops the frame-broadcast sender and the resize sender
    /// (both are the loop's termination signals), or earlier if the test
    /// drops this struct.
    struct LoopRunner {
        join: Option<std::thread::JoinHandle<()>>,
        /// Persistent subscription to the encoded broadcast, created at spawn
        /// time (before any frame is sent) so frames emitted between
        /// `send_frame` and `recv_encoded` are not missed. Wrapped in a mutex
        /// because `broadcast::Receiver` is neither `Clone` nor movable into a
        /// worker thread while the runner keeps it; only one test drives a
        /// given runner at a time, so contention is irrelevant.
        encoded_rx: std::sync::Mutex<Option<broadcast::Receiver<Arc<EncodedFrame>>>>,
        /// Optional metrics watcher, present when `with_metrics` was used.
        metrics_rx: Option<tokio::sync::watch::Receiver<lumen_web::metrics::EncoderMetrics>>,
        keyframe_flag: Arc<AtomicBool>,
        peer_count: Arc<AtomicUsize>,
        codec_tx: tokio::sync::watch::Sender<String>,
        fps_tx: tokio::sync::watch::Sender<f64>,
        /// Drop to terminate the loop (closes the frame broadcast).
        frame_tx: Option<broadcast::Sender<CapturedFrame>>,
        /// Drop to terminate the loop (closes the resize channel).
        resize_tx: Option<std::sync::mpsc::Sender<(u32, u32)>>,
    }

    impl LoopRunner {
        /// Send a capture frame into the loop. No-op after `stop()`.
        fn send_frame(&self, f: CapturedFrame) {
            if let Some(tx) = &self.frame_tx {
                let _ = tx.send(f);
            }
        }

        /// Request an encoder resize through the loop's control channel.
        fn request_resize(&self, w: u32, h: u32) {
            if let Some(tx) = &self.resize_tx {
                let _ = tx.send((w, h));
            }
        }

        /// Push a codec selection change (e.g. `"h265"`, `"av1"`).
        fn set_codec(&self, codec: &str) {
            let _ = self.codec_tx.send(codec.to_string());
        }

        /// Push a target-FPS change.
        fn set_fps(&self, fps: f64) {
            let _ = self.fps_tx.send(fps);
        }

        /// Set the lock-free keyframe flag (as the web layer does).
        fn request_keyframe(&self) {
            self.keyframe_flag.store(true, Ordering::Relaxed);
        }

        /// Set the lock-free peer count.
        fn set_peer_count(&self, n: usize) {
            self.peer_count.store(n, Ordering::Relaxed);
        }

        /// Receive the next encoded frame, blocking up to `timeout`.
        ///
        /// Uses the runner's persistent subscription (created at spawn time,
        /// before any frame is sent) so frames broadcast between `send_frame`
        /// and this call are not missed. The receiver is held behind a mutex
        /// and polled in-place with a deadline; because `broadcast::Receiver`
        /// cannot be moved into a worker thread while the runner retains it,
        /// we drive the timeout loop directly here. Only one test drives a
        /// given runner at a time, so the lock is never contended.
        fn recv_encoded(&mut self, timeout: std::time::Duration) -> Option<Arc<EncodedFrame>> {
            let mut guard = self
                .encoded_rx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let rx = guard.as_mut()?;
            // enable_time is required: these tests run inside a tokio worker
            // thread, and a nested runtime inherits the ambient context with
            // timers disabled unless explicitly enabled.
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .expect("build current-thread runtime");
            runtime.block_on(async {
                let deadline = tokio::time::Instant::now() + timeout;
                loop {
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        return None;
                    }
                    match tokio::time::timeout(remaining, rx.recv()).await {
                        Ok(Ok(f)) => return Some(f),
                        Ok(Err(broadcast::error::RecvError::Closed)) => return None,
                        Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                        Err(_) => return None, // tokio timeout elapsed
                    }
                }
            })
        }

        /// Receive the latest metrics snapshot, if the runner was built with
        /// `with_metrics`.
        fn latest_metrics(&self) -> Option<lumen_web::metrics::EncoderMetrics> {
            self.metrics_rx.as_ref().map(|rx| rx.borrow().clone())
        }

        /// Terminate the loop by dropping both terminating channels, then
        /// join the worker thread. Idempotent.
        fn stop(&mut self) {
            drop(self.frame_tx.take());
            drop(self.resize_tx.take());
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    /// Options for [`spawn_fake_loop`].
    #[derive(Default)]
    struct LoopOpts {
        /// Encoder configuration the loop starts with (default 64x64@30).
        config: Option<EncoderConfig>,
        /// Track incoming frame dimensions instead of `config` (mirror mode).
        follow_capture_size: bool,
        /// Subscribe a metrics watcher so `latest_metrics()` works.
        with_metrics: bool,
        /// Inject resize/encode failures into every fake encoder.
        fail_resize: bool,
        fail_encode: bool,
        /// Artificial per-encode delay (ms) to make lag tests deterministic.
        slow_encode_ms: u64,
    }

    /// Spawn [`run_encoder_loop`] on a worker thread with a fake encoder
    /// factory. Every encoder the loop creates is a [`FakeEncoder`] sharing
    /// one [`EncoderRecorder`]; the factory also counts creations so tests
    /// can assert reinitialization happened.
    fn spawn_fake_loop(
        recorder: Arc<EncoderRecorder>,
        created: Arc<AtomicUsize>,
        opts: LoopOpts,
    ) -> LoopRunner {
        let config = opts.config.unwrap_or_else(config_64x64);
        let follow_capture_size = opts.follow_capture_size;

        // Frame broadcast: the runner holds the sender; the loop subscribes.
        let (frame_tx, frame_rx) = broadcast::channel::<CapturedFrame>(256);
        // Encoded broadcast: the runner owns a persistent receiver created
        // here (before any frame is sent) so recv_encoded never misses a frame
        // that was broadcast between send_frame and recv_encoded.
        let (encoded_tx_for_loop, encoded_rx_persistent) =
            broadcast::channel::<Arc<EncodedFrame>>(256);
        // Resize channel: runner holds the sender, loop gets the receiver.
        let (resize_tx, resize_rx) = std::sync::mpsc::channel::<(u32, u32)>();
        // Watch channels: runner holds senders; loop subscribes receivers.
        let (codec_tx, codec_rx) = tokio::sync::watch::channel("h264".to_string());
        let (fps_tx, fps_rx) = tokio::sync::watch::channel(config.fps);
        // Metrics watch channel (optional).
        let (metrics_tx, metrics_rx) = if opts.with_metrics {
            let (tx, rx) =
                tokio::sync::watch::channel(lumen_web::metrics::EncoderMetrics::default());
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };

        let keyframe_flag = Arc::new(AtomicBool::new(false));
        let peer_count = Arc::new(AtomicUsize::new(1));
        // Keep clones on the runner so tests can toggle these after spawn.
        let keyframe_flag_runner = keyframe_flag.clone();
        let peer_count_runner = peer_count.clone();
        let join = std::thread::spawn(move || {
            run_encoder_loop(
                config,
                frame_rx,
                encoded_tx_for_loop,
                keyframe_flag,
                resize_rx,
                peer_count,
                metrics_tx,
                codec_rx,
                fps_rx,
                follow_capture_size,
                &|cfg: &EncoderConfig| -> Result<Box<dyn VideoEncoder>> {
                    created.fetch_add(1, Ordering::Relaxed);
                    Ok(Box::new(
                        FakeEncoder::new(cfg.width, cfg.height, recorder.clone())
                            .with_failures(opts.fail_resize, opts.fail_encode)
                            .slow(opts.slow_encode_ms),
                    ))
                },
            );
        });

        LoopRunner {
            join: Some(join),
            encoded_rx: std::sync::Mutex::new(Some(encoded_rx_persistent)),
            metrics_rx,
            keyframe_flag: keyframe_flag_runner,
            peer_count: peer_count_runner,
            codec_tx,
            fps_tx,
            frame_tx: Some(frame_tx),
            resize_tx: Some(resize_tx),
        }
    }

    // ── Tests ──────────────────────────────────────────────────────────────

    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

    /// Baseline: one frame in → one encoded frame out, with correct pts and
    /// a non-empty Annex-B payload.
    #[test]
    fn encodes_single_frame() {
        let recorder = Arc::new(EncoderRecorder::default());
        let created = Arc::new(AtomicUsize::new(0));
        let mut runner = spawn_fake_loop(recorder.clone(), created.clone(), LoopOpts::default());

        runner.send_frame(frame(64, 64, 42));
        let ef = runner
            .recv_encoded(TIMEOUT)
            .expect("encoded frame within timeout");
        assert_eq!(ef.pts_ms, 42);
        assert!(!ef.data.is_empty());
        // Annex-B start code present.
        assert_eq!(&ef.data[..4], &[0x00, 0x00, 0x00, 0x01]);

        runner.stop();
        assert_eq!(
            created.load(Ordering::Relaxed),
            1,
            "factory called once at startup"
        );
        assert_eq!(recorder.count_of(RecorderEvent::Encode), 1);
    }

    /// peer_count == 0 must skip encoding entirely (frames are consumed but
    /// nothing is emitted), and encoding resumes when a peer appears.
    #[test]
    fn skips_encoding_when_no_peers() {
        let recorder = Arc::new(EncoderRecorder::default());
        let created = Arc::new(AtomicUsize::new(0));
        let mut runner = spawn_fake_loop(recorder.clone(), created.clone(), LoopOpts::default());
        runner.set_peer_count(0);

        runner.send_frame(frame(64, 64, 1));
        // Give the loop time to consume and skip the frame.
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(
            runner
                .recv_encoded(std::time::Duration::from_millis(50))
                .is_none(),
            "no encoded frame expected while peer_count == 0"
        );
        assert_eq!(recorder.count_of(RecorderEvent::Encode), 0);

        // A peer connects; the next frame must be encoded.
        runner.set_peer_count(1);
        runner.send_frame(frame(64, 64, 2));
        let ef = runner
            .recv_encoded(TIMEOUT)
            .expect("encoded frame after peer joins");
        assert_eq!(ef.pts_ms, 2);

        runner.stop();
    }

    /// The keyframe flag is serviced before the next encode: the emitted
    /// frame is marked as a keyframe and the flag is cleared.
    #[test]
    fn keyframe_flag_produces_keyframe_and_clears() {
        let recorder = Arc::new(EncoderRecorder::default());
        let created = Arc::new(AtomicUsize::new(0));
        let mut runner = spawn_fake_loop(recorder.clone(), created.clone(), LoopOpts::default());

        runner.request_keyframe();
        runner.send_frame(frame(64, 64, 7));
        let ef = runner.recv_encoded(TIMEOUT).expect("encoded frame");
        assert!(
            ef.is_keyframe,
            "first frame after keyframe request must be a keyframe"
        );
        assert!(
            !runner.keyframe_flag.load(Ordering::Relaxed),
            "flag cleared after servicing"
        );
        assert_eq!(recorder.count_of(RecorderEvent::KeyframeRequest), 1);

        // Next frame is not a keyframe (flag was consumed).
        runner.send_frame(frame(64, 64, 8));
        let ef2 = runner.recv_encoded(TIMEOUT).expect("second encoded frame");
        assert!(!ef2.is_keyframe);

        runner.stop();
    }

    /// A resize request reaches the encoder and subsequent mismatched frames
    /// are dropped (non-mirror mode).
    #[test]
    fn resize_request_resizes_encoder_and_drops_old_size_frames() {
        let recorder = Arc::new(EncoderRecorder::default());
        let created = Arc::new(AtomicUsize::new(0));
        let mut runner = spawn_fake_loop(recorder.clone(), created.clone(), LoopOpts::default());

        runner.request_resize(128, 96);
        // Wait for the resize to be applied before sending frames.
        let deadline = std::time::Instant::now() + TIMEOUT;
        while recorder.count_of(RecorderEvent::Resize(128, 96)) == 0
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            recorder.count_of(RecorderEvent::Resize(128, 96)) > 0,
            "resize request should reach the encoder"
        );

        // Old-size frame is dropped (size mismatch, non-mirror mode).
        runner.send_frame(frame(64, 64, 1));
        // New-size frame is encoded.
        runner.send_frame(frame(128, 96, 2));
        let ef = runner
            .recv_encoded(TIMEOUT)
            .expect("encoded frame at new size");
        assert_eq!(ef.pts_ms, 2);

        runner.stop();
    }

    /// In mirror mode (follow_capture_size), a frame with new dimensions
    /// resizes the encoder on the fly instead of being dropped.
    #[test]
    fn follow_capture_size_resizes_on_mismatch() {
        let recorder = Arc::new(EncoderRecorder::default());
        let created = Arc::new(AtomicUsize::new(0));
        let mut runner = spawn_fake_loop(
            recorder.clone(),
            created.clone(),
            LoopOpts {
                follow_capture_size: true,
                ..Default::default()
            },
        );

        // Frame arrives at a different size than config (64x64).
        runner.send_frame(frame(320, 240, 5));
        let ef = runner
            .recv_encoded(TIMEOUT)
            .expect("encoded frame after auto-resize");
        assert_eq!(ef.pts_ms, 5);
        assert!(
            recorder.count_of(RecorderEvent::Resize(320, 240)) > 0,
            "encoder should be resized to the captured dimensions"
        );

        runner.stop();
    }

    /// A codec change reinitializes the encoder with the new codec and
    /// forces a keyframe on the next frame.
    #[test]
    fn codec_change_reinits_encoder() {
        let recorder = Arc::new(EncoderRecorder::default());
        let created = Arc::new(AtomicUsize::new(0));
        let mut runner = spawn_fake_loop(recorder.clone(), created.clone(), LoopOpts::default());

        runner.set_codec("av1");
        // Wait for reinit (factory call count increases).
        let deadline = std::time::Instant::now() + TIMEOUT;
        while created.load(Ordering::Relaxed) < 2 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            created.load(Ordering::Relaxed) >= 2,
            "codec change should reinitialize the encoder"
        );
        // Reinit sets the keyframe flag; next frame must be a keyframe.
        runner.send_frame(frame(64, 64, 9));
        let ef = runner
            .recv_encoded(TIMEOUT)
            .expect("encoded frame after codec change");
        assert!(ef.is_keyframe, "reinit forces a keyframe on the next frame");

        runner.stop();
    }

    /// An FPS change also reinitializes the encoder (factory called again).
    #[test]
    fn fps_change_reinits_encoder() {
        let recorder = Arc::new(EncoderRecorder::default());
        let created = Arc::new(AtomicUsize::new(0));
        let mut runner = spawn_fake_loop(recorder.clone(), created.clone(), LoopOpts::default());

        runner.set_fps(60.0);
        let deadline = std::time::Instant::now() + TIMEOUT;
        while created.load(Ordering::Relaxed) < 2 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            created.load(Ordering::Relaxed) >= 2,
            "fps change should reinitialize"
        );

        runner.stop();
    }

    /// Lagged frames are counted in the metrics `dropped_frames` field.
    #[test]
    fn lagged_frames_counted_in_metrics() {
        let recorder = Arc::new(EncoderRecorder::default());
        let created = Arc::new(AtomicUsize::new(0));
        // A slow encoder (5ms per frame) guarantees the 256-slot broadcast
        // queue overflows when we flood it, making lag deterministic.
        let mut runner = spawn_fake_loop(
            recorder.clone(),
            created.clone(),
            LoopOpts {
                with_metrics: true,
                slow_encode_ms: 5,
                ..Default::default()
            },
        );

        // Flood beyond the channel capacity (256). With a 5ms encode the loop
        // consumes ~200 frames/sec, so sending 600 frames back-to-back will
        // overflow the queue and produce Lagged errors.
        for i in 0..600u64 {
            runner.send_frame(frame(64, 64, i));
        }
        // Drain until we see a frame whose metrics report drops, or timeout.
        let mut saw_drops = false;
        let deadline = std::time::Instant::now() + TIMEOUT;
        while std::time::Instant::now() < deadline {
            if let Some(ef) = runner.recv_encoded(std::time::Duration::from_millis(100)) {
                let _ = ef;
                if let Some(m) = runner.latest_metrics() {
                    if m.dropped_frames > 0 {
                        saw_drops = true;
                        break;
                    }
                }
            }
        }
        assert!(saw_drops, "lagged frames should be reported in metrics");

        runner.stop();
    }

    /// Encoder init failure (factory returns Err) terminates the loop
    /// without producing output.
    #[test]
    fn factory_failure_terminates_loop() {
        // This test builds its own channels because it needs a factory that
        // fails on creation (the shared spawn_fake_loop always succeeds).
        let (frame_tx, frame_rx) = broadcast::channel::<CapturedFrame>(16);
        let (encoded_tx, mut encoded_rx) = broadcast::channel::<Arc<EncodedFrame>>(16);
        let (resize_tx, resize_rx) = std::sync::mpsc::channel();
        let (codec_tx, codec_rx) = tokio::sync::watch::channel("h264".to_string());
        let (fps_tx, fps_rx) = tokio::sync::watch::channel(30.0_f64);

        let join = std::thread::spawn(move || {
            run_encoder_loop(
                config_64x64(),
                frame_rx,
                encoded_tx,
                Arc::new(AtomicBool::new(false)),
                resize_rx,
                Arc::new(AtomicUsize::new(1)),
                None,
                codec_rx,
                fps_rx,
                false,
                &|_cfg: &EncoderConfig| -> Result<Box<dyn VideoEncoder>> {
                    bail!("injected factory failure");
                },
            );
        });

        // The loop should exit immediately; sending a frame must not panic.
        let _ = frame_tx.send(frame(64, 64, 1));
        drop(resize_tx);
        drop(codec_tx);
        drop(fps_tx);
        join.join()
            .expect("loop thread should exit cleanly on factory failure");
        assert!(
            encoded_rx.try_recv().is_err(),
            "no encoded frames on factory failure"
        );
    }

    /// The loop exits when the resize channel disconnects (sender dropped).
    #[test]
    fn loop_exits_when_resize_channel_closes() {
        let recorder = Arc::new(EncoderRecorder::default());
        let created = Arc::new(AtomicUsize::new(0));
        let mut runner = spawn_fake_loop(recorder, created, LoopOpts::default());
        // Drop the resize sender only; the loop must terminate even though
        // the frame broadcast is still open.
        drop(runner.resize_tx.take());
        runner.stop();
    }

    /// The loop exits when all frame-broadcast senders are dropped.
    #[test]
    fn loop_exits_when_frame_channel_closes() {
        let recorder = Arc::new(EncoderRecorder::default());
        let created = Arc::new(AtomicUsize::new(0));
        let mut runner = spawn_fake_loop(recorder, created, LoopOpts::default());
        // Keep the resize sender alive but close the frame broadcast.
        drop(runner.frame_tx.take());
        runner.stop();
    }
}

#[cfg(test)]
mod proc_tests {
    use super::*;

    #[test]
    fn read_cpu_usage_first_call_returns_none() {
        let mut idle = 0u64;
        let mut total = 0u64;
        // First call always returns None (baseline).
        assert!(read_cpu_usage(&mut idle, &mut total, true).is_none());
        // Baselines were updated.
        assert!(total > 0);
    }

    #[test]
    fn read_cpu_usage_second_call_returns_percentage() {
        let mut idle = 0u64;
        let mut total = 0u64;
        let _ = read_cpu_usage(&mut idle, &mut total, true);
        // Second call computes a delta; result is a valid percentage.
        if let Some(pct) = read_cpu_usage(&mut idle, &mut total, false) {
            assert!(
                (0.0..=100.0).contains(&pct),
                "cpu usage {} out of range",
                pct
            );
        }
        // If d_total was 0 (no CPU activity between calls), it returns None — also fine.
    }

    #[test]
    fn read_mem_info_returns_valid_values() {
        let (used, total) = read_mem_info();
        // On any Linux system with /proc/meminfo these should be Some.
        if let (Some(u), Some(t)) = (used, total) {
            assert!(u <= t, "used {} > total {}", u, t);
            assert!(t > 0);
        }
    }
}
