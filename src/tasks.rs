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
            format!(r#"{{"type":"cursor_update","kind":"named","css":"{css}"}}"#).into_bytes()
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
        config: encoder_config,
        frame_rx,
        encoded_tx,
        keyframe_flag,
        enc_resize_rx,
        peer_count,
        metrics_tx,
        mut codec_rx,
        mut fps_rx,
        follow_capture_size,
    } = task;
    tokio::task::spawn_blocking(move || {
        let mut current_config = encoder_config.clone();
        let mut encoder = match lumen_encode::create_encoder(&current_config) {
            Ok(e) => e,
            Err(e) => {
                tracing::error!("Encoder init: {e:#}");
                return;
            }
        };
        let mut frame_rx = frame_rx;
        let mut encoded_count: u64 = 0;
        let mut dropped_count: u64 = 0;
        let mut frame_drops: u64 = 0; // [diag] dimension-mismatch drops
        let mut first_frame_at: Option<std::time::Instant> = None;
        let mut diag_since_first: u64 = 0;
        let mut encoder_width = encoder_config.width;
        let mut encoder_height = encoder_config.height;
        let mut frame_interval = std::time::Duration::from_secs_f64(1.0 / encoder_config.fps);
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
                match lumen_encode::create_encoder(&current_config) {
                    Ok(e) => encoder = e,
                    Err(e) => tracing::error!("Encoder reinit failed: {e:#}"),
                }
                keyframe_flag.store(true, Ordering::Relaxed);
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
            let encode_start = std::time::Instant::now();
            match encoder.encode(frame) {
                Ok(Some(ef)) => {
                    // Durations are saturating-capped at u64::MAX rather than
                    // truncating; realistic values are far below the cap anyway.
                    let encode_time_us =
                        u64::try_from(encode_start.elapsed().as_micros()).unwrap_or(u64::MAX);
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
                        });
                    }
                    let _ = encoded_tx.send(Arc::new(ef));
                }
                Ok(None) => {}
                Err(e) => tracing::warn!("Encode error: {e:#}"),
            }
        }
    });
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
            session_manager.broadcast_dc_message(json).await;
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
                let mut s = session.lock().await;
                if let Err(e) = s.push_audio(&packet) {
                    tracing::debug!("Audio push error: {e:#}");
                }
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
            for session in sessions {
                let mut s = session.lock().await;
                if let Err(e) = s.push_video(&frame) {
                    tracing::warn!("Video push error: {e:#}"); // [diag] was debug
                }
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
            session_manager.broadcast_dc_message(json).await;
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
                session_manager.broadcast_dc_message(json).await;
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
