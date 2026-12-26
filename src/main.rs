use std::sync::{atomic::AtomicBool, Arc};

use anyhow::Result;
use clap::Parser;
use tokio::sync::{broadcast, Mutex};

use lumen::cli;
use lumen::hardware;
use lumen::hyprland;
use lumen::launch;
use lumen::logging;
use lumen::tasks;
use lumen::turn;

use launch::{kill_session, ChildRef};

type ReplayMessage = Arc<Mutex<Option<Vec<u8>>>>;

struct DesktopSource {
    frames: broadcast::Receiver<lumen_compositor::CapturedFrame>,
    nested_input: Option<lumen_compositor::InputSender>,
    cursor: ReplayMessage,
    clipboard: ReplayMessage,
    spaces: Option<tokio::sync::mpsc::Sender<lumen_web::WorkspaceRequest>>,
}

#[tokio::main]
async fn main() -> Result<()> {
    // Rustls requires an explicit CryptoProvider when multiple backends (ring,
    // aws-lc-rs) are present in the dependency tree.  Install ring as the default
    // before any TLS code runs.
    #[allow(deprecated)]
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("Failed to install rustls ring CryptoProvider");

    let args = cli::Args::parse();
    let desktop_access = args.desktop_access()?;
    let mirror = args.output.is_some();
    logging::init(&args)?;

    // Start the frame-trace drainer when LUMEN_PROFILE=1. Inert otherwise:
    // `start_drainer` returns immediately and the registry never allocates.
    lumen_compositor::trace::registry().start_drainer();

    tracing::info!(?args.bind_addr, "Starting lumen");

    let auth = cli::build_auth_config(&args)?;

    // ── TURN + ICE ────────────────────────────────────────────────────────────
    // `turn_setup._server` must remain bound for the lifetime of main() to keep
    // the embedded TURN server running.
    let turn_setup = turn::setup(&args).await?;

    // ── Session manager ───────────────────────────────────────────────────────
    // Created early so peer_count can be passed to the compositor and audio.
    let session_manager = lumen_webrtc::SessionManager::new(lumen_webrtc::SessionConfig {
        turn: turn_setup.client_config,
        bind_addr: if args.ssh { "127.0.0.1:0" } else { "0.0.0.0:0" }.parse()?,
        extra_candidate_ips: args
            .extra_candidate_ips
            .split(',')
            .filter_map(|s| s.trim().parse().ok())
            .collect(),
    });
    let peer_count = session_manager.peer_count();

    // ── GPU detection ─────────────────────────────────────────────────────────
    let effective_dri_node = if mirror {
        None
    } else {
        hardware::detect_and_probe_gpu(&args)
    };

    // ── Codec capabilities ────────────────────────────────────────────────────
    // Probe which VA-API codecs are available at startup.
    let probe_config = lumen_encode::EncoderConfig {
        width: args.width,
        height: args.height,
        fps: args.fps,
        bitrate_kbps: args.video_bitrate_kbps,
        max_bitrate_kbps: args.max_bitrate_kbps.unwrap_or(args.video_bitrate_kbps * 2),
        render_node: effective_dri_node.clone(),
        ..Default::default()
    };
    let supported_codecs: Vec<String> = if effective_dri_node.is_some() {
        lumen_encode::probe_supported_vaapi_codecs(&probe_config)
            .iter()
            .map(std::string::ToString::to_string)
            .collect()
    } else {
        vec!["h264".to_string()]
    };
    tracing::info!("Supported codecs: {:?}", supported_codecs);
    let initial_capabilities = lumen_web::ServerCapabilities {
        supported_codecs: supported_codecs.clone(),
        current_codec: "h264".to_string(),
        fps: args.fps,
    };

    // ── Shutdown signal ───────────────────────────────────────────────────────
    // Three independent shutdown triggers: (1) the --launch child process
    // exits, (2) the compositor detects all nested compositor clients have
    // been lost, and (3) a SIGTERM/SIGINT (systemd stop, Ctrl-C).  We race
    // them via tokio::select! and forward the winner to a combined channel
    // that the web server listens on.  Trigger (3) exists so a systemd stop
    // runs our normal shutdown path — including tearing down the launch
    // session — instead of the default SIGTERM kill that would leak the
    // whole desktop.
    let (launch_shutdown_tx, launch_shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let (fatal_shutdown_tx, fatal_shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let (combined_shutdown_tx, combined_shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler");
        let ctrl_c = tokio::signal::ctrl_c();
        tokio::select! {
            _ = launch_shutdown_rx => {},
            _ = fatal_shutdown_rx => {},
            _ = sigterm.recv() => {
                tracing::info!("SIGTERM received; shutting down");
            }
            _ = ctrl_c => {
                tracing::info!("Ctrl-C received; shutting down");
            }
        }
        let _ = combined_shutdown_tx.send(());
    });

    // ── Compositor ────────────────────────────────────────────────────────────
    // Set up a channel so the compositor can notify us when its Wayland socket
    // is ready — used by the --launch task below.
    let (socket_name_tx, socket_name_rx) = std::sync::mpsc::sync_channel::<String>(1);

    let inner_display = if args.inner_display.is_empty() {
        None
    } else {
        Some(args.inner_display.clone())
    };

    // The launch child's PID, shared with the compositor's fatal-exit tracker
    // (so only its descendants count) and with the shutdown paths (so they
    // can signal the whole desktop session).
    let launch_pid = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let launch_pid_for_compositor = launch_pid.clone();

    // A PID-suffixed socket name means a restarted lumen never reuses the
    // socket name a stale client from a previous instance still has in its
    // WAYLAND_DISPLAY — such a client would otherwise silently reattach.
    let socket_name = format!("wayland-lumen-{}", std::process::id());

    // ── Encoder ───────────────────────────────────────────────────────────────
    let mut encoder_config = lumen_encode::EncoderConfig {
        width: args.width,
        height: args.height,
        fps: args.fps,
        bitrate_kbps: args.video_bitrate_kbps,
        max_bitrate_kbps: args.max_bitrate_kbps.unwrap_or(args.video_bitrate_kbps * 2),
        rate_control_mode: args.rate_control_mode.into(),
        render_node: effective_dri_node.clone(),
        #[cfg(feature = "nvenc")]
        cuda_device: if mirror {
            None
        } else {
            hardware::resolve_cuda_device(&args)
        },
        ..Default::default()
    };

    // ── Channels ──────────────────────────────────────────────────────────────
    // Broadcast channel distributes encoded frames to all active WebRTC sessions.
    let (encoded_tx, _) = broadcast::channel::<Arc<lumen_encode::EncodedFrame>>(8);
    // Shared keyframe request flag: set by a drive task, polled by the encoder.
    let keyframe_flag = Arc::new(AtomicBool::new(false));
    // Web server → resize coordinator (async).
    let (resize_tx, resize_rx) = tokio::sync::mpsc::channel::<(u32, u32)>(4);
    // Resize coordinator → encoder task (std channel, non-blocking try_recv).
    let (enc_resize_tx, enc_resize_rx) = std::sync::mpsc::channel::<(u32, u32)>();
    // Drive tasks drop events into this channel; a dedicated task drains them
    // into the compositor's input sender.
    let (input_tx, input_rx) = tokio::sync::mpsc::channel::<lumen_compositor::InputEvent>(256);
    // Gamepad events from the browser are forwarded to the gamepad manager which
    // creates and drives virtual uinput devices.
    let (gamepad_tx, gamepad_rx) = tokio::sync::mpsc::channel::<lumen_gamepad::GamepadEvent>(64);
    // Haptic commands from the gamepad manager are broadcast back to browsers.
    let (haptic_tx, haptic_rx) =
        tokio::sync::mpsc::channel::<(u8, lumen_gamepad::HapticCommand)>(64);
    // Encoder metrics watch channel: encoder writes latest metrics, signaling layer reads.
    let (encoder_metrics_tx, encoder_metrics_rx) =
        tokio::sync::watch::channel(lumen_web::metrics::EncoderMetrics::default());
    // Codec + FPS watch channels: web layer writes, encoder task and compositor read.
    let (codec_tx, codec_rx) = tokio::sync::watch::channel::<String>("h264".to_string());
    let codec_tx = Arc::new(codec_tx);
    let (fps_tx, fps_rx) = tokio::sync::watch::channel::<f64>(args.fps);
    let fps_tx = Arc::new(fps_tx);
    // Capabilities watch: updated by capabilities_updater task, read by config_handler.
    let (capabilities_tx, capabilities_rx) = tokio::sync::watch::channel(initial_capabilities);

    // Shared handle to the launch child.  The launch task populates it once
    // the desktop session is up; the exit paths (main's normal exit, the
    // web-server failure path, and the compositor thread's crash path) use it
    // to reap the session leader so no zombies survive our own exit.
    let launch_child = ChildRef::default();

    // ── Spawn tasks ───────────────────────────────────────────────────────────
    let mut fatal_shutdown_tx = Some(fatal_shutdown_tx);
    let _shutdown_keep_alive;
    let desktop = if let Some(output) = args.output.clone() {
        // The mirror never creates a desktop process or changes monitor geometry.
        _shutdown_keep_alive = Some(launch_shutdown_tx);
        let source = hyprland::Source::start(
            output,
            input_rx,
            peer_count.clone(),
            fps_rx.clone(),
            keyframe_flag.clone(),
            fatal_shutdown_tx
                .take()
                .ok_or_else(|| anyhow::anyhow!("missing desktop shutdown sender"))?,
        )
        .await?;
        (encoder_config.width, encoder_config.height) = source.size;
        // Keep the resize sender alive for the encoder; browser requests do not resize a real monitor.
        tokio::spawn(async move {
            let _keep_encoder_open = enc_resize_tx;
            let mut resize_rx = resize_rx;
            while resize_rx.recv().await.is_some() {}
        });
        let cursor = Some(tasks::cursor_event_to_json(
            &lumen_compositor::CursorEvent::Hidden,
        ));
        DesktopSource {
            frames: source.frames,
            nested_input: None,
            cursor: Arc::new(Mutex::new(cursor)),
            clipboard: Arc::default(),
            spaces: source.spaces,
        }
    } else {
        let compositor = lumen_compositor::Compositor::new(lumen_compositor::CompositorConfig {
            width: args.width,
            height: args.height,
            target_fps: args.fps,
            render_node: effective_dri_node,
            inner_display,
            peer_count: Some(peer_count.clone()),
            socket_name_tx: Some(socket_name_tx),
            fatal_client_shutdown_tx: if args.effective_exit_on_compositor_loss() {
                fatal_shutdown_tx.take()
            } else {
                None
            },
            socket_name: Some(socket_name),
            launch_pid: launch_pid_for_compositor,
            ..Default::default()
        })?;
        let frame_rx = compositor.frame_receiver();
        let cursor_rx = compositor.cursor_receiver();
        let clipboard_rx = compositor.clipboard_receiver();
        let compositor_input_tx = compositor.input_sender();
        let (audio_capture, audio_rx) = lumen_audio::AudioCapture::new(lumen_audio::AudioConfig {
            bitrate_bps: args.audio_bitrate_bps,
            peer_count: Some(peer_count.clone()),
            ..Default::default()
        })?;
        tasks::spawn_compositor(compositor, launch_pid.clone());
        tasks::spawn_audio(audio_capture);
        tasks::spawn_fps_bridge(fps_rx.clone(), compositor_input_tx.clone());
        tasks::spawn_gamepad_manager(gamepad_rx, haptic_tx);
        let launch_pid_for_task = launch_pid.clone();
        // With --no-launch-filter the child PID is never stored, so the
        // compositor's ancestry check (launch_pid == 0) stays disabled and
        // any Wayland client may connect.
        let launch_cb: Option<Box<dyn Fn(u32) + Send>> = if args.no_launch_filter {
            None
        } else {
            Some(Box::new(move |pid: u32| {
                launch_pid_for_task.store(pid, std::sync::atomic::Ordering::Relaxed);
            }))
        };
        let shutdown_keep_alive = tasks::spawn_launch_task(
            args.effective_launch(),
            socket_name_rx,
            launch_shutdown_tx,
            launch_child.clone(),
            launch_cb,
        );
        tasks::spawn_input_forwarder(input_rx, compositor_input_tx.clone(), gamepad_tx);
        tasks::spawn_haptic_fanout(haptic_rx, session_manager.clone());
        tasks::spawn_resize_coordinator(
            resize_rx,
            compositor_input_tx.clone(),
            keyframe_flag.clone(),
            enc_resize_tx,
        );
        tasks::spawn_audio_fanout(audio_rx, session_manager.clone());
        _shutdown_keep_alive = shutdown_keep_alive;
        DesktopSource {
            frames: frame_rx,
            nested_input: Some(compositor_input_tx),
            cursor: tasks::spawn_cursor_fanout(cursor_rx, session_manager.clone()),
            clipboard: tasks::spawn_clipboard_fanout(clipboard_rx, session_manager.clone()),
            spaces: None,
        }
    };
    tasks::spawn_encoder(tasks::EncoderTask {
        config: encoder_config,
        frame_rx: desktop.frames,
        encoded_tx: encoded_tx.clone(),
        keyframe_flag: keyframe_flag.clone(),
        enc_resize_rx,
        peer_count,
        metrics_tx: Some(encoder_metrics_tx),
        codec_rx: codec_rx.clone(),
        fps_rx: fps_rx.clone(),
        follow_capture_size: mirror,
    });
    tasks::spawn_capabilities_updater(codec_rx, fps_rx, capabilities_tx);
    tasks::spawn_video_fanout(&encoded_tx, session_manager.clone(), keyframe_flag.clone());
    let system_metrics_rx = tasks::spawn_system_monitor();

    // ── Web server ────────────────────────────────────────────────────────────
    anyhow::ensure!(
        args.tls_cert.is_some() == args.tls_key.is_some(),
        "--tls-cert and --tls-key must be provided together; supply both or neither"
    );

    lumen_web::WebServer::new(lumen_web::WebServerConfig {
        bind_addr: args.bind_addr,
        session_manager,
        input_tx,
        keyframe_flag,
        last_cursor_json: desktop.cursor,
        last_clipboard_json: desktop.clipboard,
        resize_tx,
        auth,
        api_token: args.auth_api_token,
        ice_servers: turn_setup.ice_servers,
        ice_relay_only: args.ssh,
        ws_default: args.ws_default,
        desktop_access,
        spaces: desktop.spaces,
        hostname: args.hostname,
        shutdown_signal: Some(combined_shutdown_rx),
        encoder_metrics_rx: Some(encoder_metrics_rx),
        system_metrics_rx,
        tls_cert: args.tls_cert,
        tls_key: args.tls_key,
        capabilities_rx,
        codec_tx,
        fps_tx,
    })
    .run()
    .await
    .map_err(|e| {
        tracing::error!("Web server error: {e:#}");
        e
    })
    .inspect_err(|_e| {
        // A web-server failure is fatal: the browser endpoint is what makes
        // the machine reachable, and the compositor is a plain std::thread
        // that would otherwise outlive main() and leave a live-but-dead
        // process that systemd's Restart= never sees.  Tear down the desktop
        // session first, then exit non-zero (skipping the Result unwinding)
        // so the unit restarts.
        let pid = launch_pid.load(std::sync::atomic::Ordering::Relaxed);
        kill_session(if pid != 0 { Some(pid) } else { None });
        std::process::exit(1);
    })?;

    // The web server has shut down (either via graceful shutdown signal or
    // by returning normally).  Stop the compositor, which closes the broadcast
    // channels and causes the encoder to exit.  Tear down the whole launch
    // session (KDE moves it into user.slice, so systemd will never reap it —
    // a leaked kwin_wayland_wrapper would respawn a kwin that reattaches to
    // the next lumen instance).  Then force-exit the process to clean up
    // threads that don't have explicit stop signals (audio capture).
    tracing::info!("Web server stopped; shutting down");
    if let Some(compositor_input) = desktop.nested_input {
        compositor_input.stop();
    }
    let pid = launch_pid.load(std::sync::atomic::Ordering::Relaxed);
    kill_session(if pid != 0 { Some(pid) } else { None });
    std::process::exit(0);
}
