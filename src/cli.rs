use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;

/// Log output destination.
#[derive(Clone, Debug)]
pub enum LogOutput {
    Stderr,
    Journald,
    File(PathBuf),
}

impl std::str::FromStr for LogOutput {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "stderr" => Ok(Self::Stderr),
            "journald" => Ok(Self::Journald),
            s if s.starts_with("file:") => Ok(Self::File(PathBuf::from(&s[5..]))),
            _ => Err(format!(
                "unknown log output {s:?}; expected 'stderr', 'journald', or 'file:/path/to/log'"
            )),
        }
    }
}

///
/// Authentication mode for the web server.
#[derive(clap::ValueEnum, Clone, Debug, Default)]
pub enum AuthMode {
    None,
    #[default]
    Basic,
    Bearer,
    Oauth2,
}

/// CLI mirror of `lumen_encode::RateControlMode` (the encoder crate does not
/// depend on clap, so the mapping lives here).
#[derive(clap::ValueEnum, Clone, Copy, Debug, Default)]
pub enum RateControlModeCli {
    /// Variable bitrate — quality-first, less predictable per-frame timing.
    #[default]
    Vbr,
    /// Constant bitrate — more predictable encode timing for low-latency streaming.
    Cbr,
}

impl From<RateControlModeCli> for lumen_encode::RateControlMode {
    fn from(mode: RateControlModeCli) -> Self {
        match mode {
            RateControlModeCli::Vbr => lumen_encode::RateControlMode::Vbr,
            RateControlModeCli::Cbr => lumen_encode::RateControlMode::Cbr,
        }
    }
}

/// Named desktop environment preset.
///
/// Each preset provides a default launch command and the environment variables
/// required by that desktop.  `LUMEN_LAUNCH` overrides the launch command but
/// the preset's env vars are still applied to the child process.
#[derive(clap::ValueEnum, Clone, Debug)]
pub enum DesktopPreset {
    /// labwc — a lightweight wlroots-based Wayland compositor.
    Labwc,
    /// KDE Plasma — starts `kwin_wayland` as a nested compositor on a dedicated
    /// socket (`kwin-wayland`), waits for it to be ready, then launches
    /// `plasmashell` pointed at that socket.  This ensures all KDE apps connect
    /// to kwin's socket rather than directly to the lumen compositor socket.
    /// KDE packages must be installed separately; they are not a lumen dependency.
    Kde,
}

impl DesktopPreset {
    /// Default shell command to launch for this preset (passed to `/bin/sh -c`).
    pub fn default_launch_cmd(&self) -> &'static str {
        match self {
            Self::Labwc => "labwc",
            // Start kwin_wayland with a known socket name so that we can
            // reliably redirect WAYLAND_DISPLAY to it before launching
            // plasmashell.  Using `startplasma-wayland` directly is unreliable
            // in nested mode because it does not guarantee that WAYLAND_DISPLAY
            // is updated to kwin's new socket before child apps are launched,
            // causing them to connect to the outer (lumen) compositor instead.
            Self::Kde => r#"dbus-run-session startplasma-wayland"#,
        }
    }

    /// Environment variables to inject into the child process.
    pub fn env_vars(&self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Labwc => &[],
            Self::Kde => &[
                ("QT_QPA_PLATFORM", "wayland"),
                ("XDG_CURRENT_DESKTOP", "KDE"),
                ("XDG_SESSION_TYPE", "wayland"),
                ("KDE_SESSION_VERSION", "6"),
                ("XDG_MENU_PREFIX", "plasma-"),
                ("PLASMA_SKIP_SPLASH", "1"),
                ("KDE_FULL_SESSION", "true"),
                ("DESKTOP_SESSION", "plasma"),
            ],
        }
    }
}

/// Parse a boolean env-var value, accepting `1`/`0` as well as `true`/`false`.
/// clap's built-in bool parser only accepts the literal words, which breaks
/// the `-e LUMEN_WS_DEFAULT=0` override documented for container deployments.
fn parse_bool_env(s: &str) -> Result<bool, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        other => Err(format!("expected true/false/1/0, got '{other}'")),
    }
}

fn default_hostname() -> String {
    hostname::get()
        .ok()
        .and_then(|h| h.into_string().ok())
        .unwrap_or_else(|| "localhost".to_string())
}

#[derive(Parser, Debug)]
#[command(name = "lumen", about = "Wayland WebRTC streaming compositor", version = env!("LUMEN_VERSION"))]
pub struct Args {
    /// Log output destination. Accepted values: `stderr` (default), `journald`,
    /// or `file:/absolute/path/to/lumen.log`.
    #[arg(long, env = "LUMEN_LOG_OUTPUT", default_value = "stderr")]
    pub log_output: LogOutput,

    /// Syslog identifier to use when logging to journald. Defaults to the binary name.
    /// Set to the systemd unit instance name (e.g. `lumen@alice`) so that
    /// `journalctl -u lumen@alice` collects the right logs.
    #[arg(long, env = "LUMEN_SYSLOG_IDENTIFIER")]
    pub syslog_identifier: Option<String>,

    #[arg(long, env = "LUMEN_BIND", default_value = "0.0.0.0:8080")]
    pub bind_addr: SocketAddr,

    /// Hostname shown in the browser tab title and PWA app name
    /// (default: OS hostname).
    #[arg(long, env = "LUMEN_HOSTNAME", default_value_t = default_hostname())]
    pub hostname: String,
    #[arg(long, env = "LUMEN_WIDTH", default_value_t = 1920)]
    pub width: u32,
    #[arg(long, env = "LUMEN_HEIGHT", default_value_t = 1080)]
    pub height: u32,
    #[arg(long, env = "LUMEN_FPS", default_value_t = 30.0)]
    pub fps: f64,
    #[arg(long, env = "LUMEN_VIDEO_BITRATE_KBPS", default_value_t = 4000)]
    pub video_bitrate_kbps: u32,
    /// Peak bitrate cap in kbps for VBR encoding. Defaults to 2× `--video-bitrate-kbps`.
    #[arg(long, env = "LUMEN_MAX_BITRATE_KBPS")]
    pub max_bitrate_kbps: Option<u32>,
    /// Hardware rate-control mode. `cbr` gives more predictable per-frame encode
    /// timing for interactive low-latency streaming; `vbr` is quality-first.
    #[arg(long, env = "LUMEN_RATE_CONTROL_MODE", value_enum, default_value_t = RateControlModeCli::Vbr)]
    pub rate_control_mode: RateControlModeCli,
    #[arg(long, env = "LUMEN_AUDIO_BITRATE_BPS", default_value_t = 128_000)]
    pub audio_bitrate_bps: i32,
    #[arg(long, env = "LUMEN_DRI_NODE")]
    pub dri_node: Option<PathBuf>,
    /// CUDA device index for NVENC hardware encoding. Only used when lumen is
    /// compiled with the `nvenc` feature. Defaults to `"0"` (first NVIDIA GPU).
    /// Set to an empty string to disable NVENC and fall back to VA-API / x264.
    #[cfg(feature = "nvenc")]
    #[arg(long, env = "LUMEN_CUDA_DEVICE")]
    pub cuda_device: Option<String>,
    /// Wayland socket name of a nested inner compositor whose clipboard should be bridged
    /// (e.g. `wayland-inner`). Defaults to `auto`, which scans `$XDG_RUNTIME_DIR` for a
    /// compositor advertising `zwlr_data_control_manager_v1`. Set to an empty string to
    /// disable clipboard bridging entirely.
    #[arg(long, env = "LUMEN_INNER_DISPLAY", default_value = "auto")]
    pub inner_display: String,
    #[arg(
        long,
        env = "LUMEN_ICE_SERVERS",
        default_value = "stun:stun.l.google.com:19302"
    )]
    pub ice_servers: String,

    // ── Transport selection ───────────────────────────────────────────────
    /// Make the WebSocket fallback transport the default and disable WebRTC
    /// entirely. The server advertises `websocket`-only in `/api/config`,
    /// rejects SDP offers, and skips TURN setup. Useful when ICE/TURN cannot
    /// succeed (locked-down networks) or for latency-insensitive deployments.
    /// Enabled by default in the container images; set `LUMEN_WS_DEFAULT=false`
    /// (or `0`) there to re-enable WebRTC with the embedded TURN server.
    #[arg(long, env = "LUMEN_WS_DEFAULT", value_parser = parse_bool_env)]
    pub ws_default: bool,
    /// Comma-separated extra local IPs to advertise as ICE host candidates
    /// (e.g. a tailnet address), in addition to the auto-detected LAN IP.
    #[arg(long, env = "LUMEN_EXTRA_CANDIDATE_IPS", default_value_t = String::new())]
    pub extra_candidate_ips: String,

    // ── TURN server ───────────────────────────────────────────────────────────
    /// Use only TURN/TCP through SSH forwarding. Keeps relay traffic on the remote host.
    #[arg(long, env = "LUMEN_SSH")]
    pub ssh: bool,
    /// Local SSH-forwarded TURN port seen by the browser. Defaults to --turn-port.
    #[arg(long, env = "LUMEN_SSH_TURN_PORT", requires = "ssh", value_parser = clap::value_parser!(u16).range(1..))]
    pub ssh_turn_port: Option<u16>,
    /// Enable a TCP TURN listener alongside UDP. Implied by --ssh.
    #[arg(long, env = "LUMEN_TURN_TCP")]
    pub turn_tcp: bool,
    /// TURN listener bind IP. Defaults to 127.0.0.1 with --ssh, otherwise 0.0.0.0.
    #[arg(long, env = "LUMEN_TURN_BIND_IP")]
    pub turn_bind_ip: Option<std::net::IpAddr>,
    /// Embedded TURN port, UDP and optionally TCP. Set to 0 to disable.
    #[arg(long, env = "LUMEN_TURN_PORT", default_value_t = 3478)]
    pub turn_port: u16,
    /// External/public IP of this machine, used as the TURN relay address.
    /// With --ssh, defaults to loopback. Otherwise auto-detects the outbound IP.
    /// Falls back to 127.0.0.1 (localhost-only) if detection fails.
    #[arg(long, env = "LUMEN_TURN_EXTERNAL_IP")]
    pub turn_external_ip: Option<std::net::IpAddr>,
    /// TURN username. When not set, a random credential is generated at startup.
    #[arg(long, env = "LUMEN_TURN_USERNAME")]
    pub turn_username: Option<String>,
    /// TURN password. When not set, a random credential is generated at startup.
    #[arg(long, env = "LUMEN_TURN_PASSWORD", hide_env_values = true)]
    pub turn_password: Option<String>,
    /// Lowest UDP port in the TURN relay range.
    #[arg(long, env = "LUMEN_TURN_MIN_PORT", default_value_t = 50000)]
    pub turn_min_port: u16,
    /// Highest UDP port in the TURN relay range.
    #[arg(long, env = "LUMEN_TURN_MAX_PORT", default_value_t = 50010)]
    pub turn_max_port: u16,

    // ── Authentication ────────────────────────────────────────────────────────
    /// Authentication mode: none (default), basic (PAM), bearer (preshared token), or oauth2 (OIDC).
    #[arg(long, env = "LUMEN_AUTH", default_value = "basic")]
    pub auth: AuthMode,

    /// [bearer] Preshared token for bearer-token authentication.
    /// Every request must include `Authorization: Bearer <token>` with this value.
    /// Intended for use behind a reverse proxy that injects the header.
    #[arg(long, env = "LUMEN_AUTH_BEARER_TOKEN", hide_env_values = true)]
    pub auth_bearer_token: Option<String>,
    /// Optional preshared API bearer token accepted *in addition to* the
    /// configured primary auth method (any of `none`/`basic`/`bearer`/`oauth2`).
    /// A request carrying `Authorization: Bearer <token>` matching this value is
    /// admitted without going through the primary auth. Useful for programmatic
    /// API access and automated clients.
    #[arg(long, env = "LUMEN_AUTH_API_TOKEN", hide_env_values = true)]
    pub auth_api_token: Option<String>,

    /// [oauth2] OIDC issuer URL.  The discovery document is fetched from
    /// `{issuer_url}/.well-known/openid-configuration`.
    #[arg(long, env = "LUMEN_AUTH_OAUTH2_ISSUER_URL")]
    pub auth_oauth2_issuer_url: Option<String>,

    /// [oauth2] OAuth2 client ID.
    #[arg(long, env = "LUMEN_AUTH_OAUTH2_CLIENT_ID")]
    pub auth_oauth2_client_id: Option<String>,

    /// [oauth2] OAuth2 client secret.
    #[arg(long, env = "LUMEN_AUTH_OAUTH2_CLIENT_SECRET", hide_env_values = true)]
    pub auth_oauth2_client_secret: Option<String>,

    /// [oauth2] Full redirect URI registered with the provider,
    /// e.g. `http://localhost:8080/auth/callback`.
    #[arg(long, env = "LUMEN_AUTH_OAUTH2_REDIRECT_URI")]
    pub auth_oauth2_redirect_uri: Option<String>,

    /// [oauth2] Expected `sub` claim in the validated ID token; access is
    /// denied if it does not match.
    #[arg(long, env = "LUMEN_AUTH_OAUTH2_SUBJECT")]
    pub auth_oauth2_subject: Option<String>,

    // ── Launch ────────────────────────────────────────────────────────────────
    /// Share a named monitor of the running session instead of creating a desktop.
    /// Experimental: H.264 video and US keyboard/mouse only. Workspace switching
    /// is enabled when the session exposes Hyprland IPC (HYPRLAND_INSTANCE_SIGNATURE).
    #[arg(long, alias = "hyprland-output", conflicts_with_all = ["desktop", "launch"])]
    pub output: Option<String>,

    /// Browser origin allowed to control the live desktop, e.g. https://desktop.example.net.
    /// Required for mirroring unless using the default SSH loopback origin.
    #[arg(long, env = "LUMEN_BROWSER_ORIGIN")]
    pub browser_origin: Option<lumen_web::BrowserOrigin>,

    /// Named desktop environment preset to launch.  Accepted values: `labwc`
    /// (default when set via the service unit), `kde`.  Each preset provides a
    /// default launch command and the environment variables required by that
    /// desktop.  `--launch` / `LUMEN_LAUNCH` overrides the launch command but
    /// the preset's env vars are still applied.
    #[arg(long, env = "LUMEN_DESKTOP")]
    pub desktop: Option<DesktopPreset>,

    /// Shell command to launch as a Wayland client once the compositor socket
    /// is ready.  Passed to `/bin/sh -c`, so arguments and shell syntax are
    /// supported (e.g. `--launch "labwc"` or `--launch "weston --backend=wayland"`).
    /// The child receives `WAYLAND_DISPLAY` and `XDG_RUNTIME_DIR`; `DISPLAY` is
    /// unset so it connects via Wayland rather than X11.
    /// When `--desktop` is also set, this overrides only the launch command;
    /// the preset's required environment variables are still applied.
    #[arg(long, env = "LUMEN_LAUNCH")]
    pub launch: Option<String>,

    /// Exit lumen if the nested compositor (kwin, labwc, etc.) crashes and all
    /// compositor clients disconnect.  A 5-second grace period allows a new
    /// compositor to connect before lumen exits.  Enabled by default when
    /// `--desktop` or `--launch` is set; disable with `false`.
    #[arg(long, env = "LUMEN_EXIT_ON_COMPOSITOR_LOSS")]
    pub exit_on_compositor_loss: Option<bool>,

    /// Disable launch-subtree filtering so any Wayland client can connect,
    /// regardless of whether it is a descendant of the launched process.
    /// Intended for e2e testing where clients are started via `podman exec`
    /// and therefore live outside the launch tree.  Has no effect when no
    /// launch command is configured (filtering is already disabled then).
    #[arg(long, env = "LUMEN_NO_LAUNCH_FILTER")]
    pub no_launch_filter: bool,

    // ── TLS ───────────────────────────────────────────────────────────────────
    /// Path to a PEM-encoded TLS certificate chain. When both `--tls-cert` and
    /// `--tls-key` are provided the server binds an HTTPS endpoint instead of
    /// plain HTTP. Both arguments must be supplied together.
    #[arg(long, env = "LUMEN_TLS_CERT")]
    pub tls_cert: Option<PathBuf>,

    /// Path to a PEM-encoded TLS private key. Must be provided together with
    /// `--tls-cert`.
    #[arg(long, env = "LUMEN_TLS_KEY")]
    pub tls_key: Option<PathBuf>,
}

impl Args {
    pub fn desktop_access(&self) -> Result<Option<lumen_web::DesktopAccess>> {
        if self.output.is_none() {
            return Ok(None);
        }
        anyhow::ensure!(
            !matches!(self.auth, AuthMode::None),
            "--output requires web authentication"
        );
        anyhow::ensure!(
            self.fps.is_finite() && (1.0..=60.0).contains(&self.fps),
            "--output supports 1–60 FPS"
        );
        if self.ssh {
            let loopback = std::net::Ipv4Addr::LOCALHOST.into();
            anyhow::ensure!(
                self.bind_addr.ip() == loopback
                    && self.turn_bind_ip.unwrap_or(loopback) == loopback
                    && self.turn_external_ip.unwrap_or(loopback) == loopback
                    && self.extra_candidate_ips.trim().is_empty(),
                "--output with --ssh requires --bind-addr 127.0.0.1:<port> and loopback TURN"
            );
        }
        if let Some(origin) = &self.browser_origin {
            let tls = self.tls_cert.is_some() && self.tls_key.is_some();
            anyhow::ensure!(
                (origin.is_https() && (tls || self.bind_addr.ip().is_loopback()))
                    || (!tls && self.bind_addr.ip().is_loopback() && origin.is_loopback()),
                "live desktop access requires HTTPS (native TLS or a proxy to a loopback listener); HTTP is for local loopback only"
            );
            Ok(Some(lumen_web::DesktopAccess::Origin(origin.clone())))
        } else if self.ssh {
            Ok(Some(lumen_web::DesktopAccess::SshLoopback))
        } else {
            anyhow::bail!("--output requires --browser-origin when not using --ssh")
        }
    }

    /// Resolve the effective launch command and preset env vars from `--desktop`
    /// and `--launch` flags.  Returns `None` when neither is set.
    pub fn effective_launch(&self) -> Option<(String, &'static [(&'static str, &'static str)])> {
        match (&self.desktop, &self.launch) {
            (Some(preset), Some(cmd)) => Some((cmd.clone(), preset.env_vars())),
            (Some(preset), None) => {
                Some((preset.default_launch_cmd().to_string(), preset.env_vars()))
            }
            (None, Some(cmd)) => Some((cmd.clone(), &[])),
            (None, None) => None,
        }
    }

    /// Resolve whether `--exit-on-compositor-loss` is enabled.
    ///
    /// Defaults to `true` when `--desktop` or `--launch` is set (nested
    /// compositor mode), and `false` otherwise.
    pub fn effective_exit_on_compositor_loss(&self) -> bool {
        match self.exit_on_compositor_loss {
            Some(val) => val,
            None => self.effective_launch().is_some(), // true when launching a nested compositor
        }
    }
}

/// Construct [`lumen_web::AuthConfig`] from parsed CLI arguments.
///
/// Validates that all required OAuth2 flags are present when `--auth oauth2`
/// is selected and returns a descriptive error otherwise.
pub fn build_auth_config(args: &Args) -> Result<lumen_web::AuthConfig> {
    match args.auth {
        AuthMode::None => Ok(lumen_web::AuthConfig::None),
        AuthMode::Basic => Ok(lumen_web::AuthConfig::Basic),
        AuthMode::Bearer => {
            let token = args
                .auth_bearer_token
                .clone()
                .ok_or_else(|| anyhow::anyhow!(
                    "--auth-bearer-token / LUMEN_AUTH_BEARER_TOKEN is required when --auth bearer is set"
                ))?;
            Ok(lumen_web::AuthConfig::Bearer { token })
        }
        AuthMode::Oauth2 => {
            fn require<T: Clone>(val: &Option<T>, flag: &str) -> Result<T> {
                val.clone()
                    .ok_or_else(|| anyhow::anyhow!("{flag} is required when --auth oauth2 is set"))
            }
            Ok(lumen_web::AuthConfig::OAuth2 {
                issuer_url: require(
                    &args.auth_oauth2_issuer_url,
                    "--auth-oauth2-issuer-url / LUMEN_AUTH_OAUTH2_ISSUER_URL",
                )?,
                client_id: require(
                    &args.auth_oauth2_client_id,
                    "--auth-oauth2-client-id / LUMEN_AUTH_OAUTH2_CLIENT_ID",
                )?,
                client_secret: require(
                    &args.auth_oauth2_client_secret,
                    "--auth-oauth2-client-secret / LUMEN_AUTH_OAUTH2_CLIENT_SECRET",
                )?,
                redirect_uri: require(
                    &args.auth_oauth2_redirect_uri,
                    "--auth-oauth2-redirect-uri / LUMEN_AUTH_OAUTH2_REDIRECT_URI",
                )?,
                expected_subject: require(
                    &args.auth_oauth2_subject,
                    "--auth-oauth2-subject / LUMEN_AUTH_OAUTH2_SUBJECT",
                )?,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_output_parses_known_values() {
        assert!(matches!(
            "stderr".parse::<LogOutput>().unwrap(),
            LogOutput::Stderr
        ));
        assert!(matches!(
            "journald".parse::<LogOutput>().unwrap(),
            LogOutput::Journald
        ));
        match "file:/var/log/lumen.log".parse::<LogOutput>().unwrap() {
            LogOutput::File(p) => assert_eq!(p, PathBuf::from("/var/log/lumen.log")),
            other => panic!("expected File, got {other:?}"),
        }
    }

    #[test]
    fn log_output_rejects_unknown_values() {
        let err = "syslog".parse::<LogOutput>().unwrap_err();
        assert!(err.contains("unknown log output"));
        // Empty file: path is empty but still accepted as a File variant.
        assert!(
            matches!("file:".parse::<LogOutput>().unwrap(), LogOutput::File(p) if p.as_os_str().is_empty())
        );
    }

    #[test]
    fn desktop_preset_launch_commands() {
        assert_eq!(DesktopPreset::Labwc.default_launch_cmd(), "labwc");
        assert_eq!(
            DesktopPreset::Kde.default_launch_cmd(),
            "dbus-run-session startplasma-wayland"
        );
    }

    #[test]
    fn desktop_preset_env_vars() {
        // labwc needs no special env.
        assert!(DesktopPreset::Labwc.env_vars().is_empty());
        // KDE injects the standard Plasma session vars.
        let kde = DesktopPreset::Kde.env_vars();
        assert!(kde.contains(&("QT_QPA_PLATFORM", "wayland")));
        assert!(kde.contains(&("XDG_CURRENT_DESKTOP", "KDE")));
        assert!(kde.contains(&("KDE_FULL_SESSION", "true")));
    }

    #[test]
    fn mirror_uses_standard_https_without_ssh() -> Result<()> {
        let base = ["lumen", "--output", "DP-1"];
        let origin = ["--browser-origin", "https://desktop.example.net"];
        let args = |extra: &[&str]| Args::try_parse_from([&base[..], extra].concat());
        assert!(args(&[])?.desktop_access().is_err());
        assert!(args(&["--launch", "labwc"]).is_err());
        assert!(args(&origin)?.desktop_access().is_err());
        let native = [
            &origin[..],
            &["--tls-cert", "cert.pem", "--tls-key", "key.pem"],
        ]
        .concat();
        assert!(matches!(
            args(&native)?.desktop_access()?,
            Some(lumen_web::DesktopAccess::Origin(_))
        ));
        let proxied = [&origin[..], &["--bind-addr", "127.0.0.1:8080"]].concat();
        assert!(args(&proxied)?.desktop_access()?.is_some());
        assert!(args(&[&proxied[..], &["--auth", "none"]].concat())?
            .desktop_access()
            .is_err());
        assert!(args(&[
            "--browser-origin",
            "http://desktop.example.net",
            "--bind-addr",
            "127.0.0.1:8080"
        ])?
        .desktop_access()
        .is_err());
        assert!(Args::try_parse_from(["lumen", "--auth", "none"])?
            .desktop_access()?
            .is_none());
        Ok(())
    }

    #[test]
    fn ssh_mirror_still_requires_authenticated_loopback() -> Result<()> {
        let base = ["lumen", "--output", "DP-1", "--ssh"];
        for rejected in [
            &[][..],
            &["--bind-addr", "127.0.0.1:8080", "--auth", "none"],
            &["--bind-addr", "127.0.0.1:8080", "--turn-bind-ip", "0.0.0.0"],
        ] {
            let args = Args::try_parse_from([&base[..], rejected].concat())?;
            assert!(args.desktop_access().is_err());
        }
        let args = Args::try_parse_from([&base[..], &["--bind-addr", "127.0.0.1:8080"]].concat())?;
        assert!(matches!(
            args.desktop_access()?,
            Some(lumen_web::DesktopAccess::SshLoopback)
        ));
        Ok(())
    }

    #[test]
    fn effective_launch_resolves_preset_and_override() {
        // Neither flag set → no launch.
        let args = Args::try_parse_from(["lumen"]).unwrap();
        assert!(args.effective_launch().is_none());

        // Preset only → preset's default command + its env vars.
        let args = Args::try_parse_from(["lumen", "--desktop", "labwc"]).unwrap();
        let (cmd, env) = args.effective_launch().expect("preset launch");
        assert_eq!(cmd, "labwc");
        assert!(env.is_empty());

        // Preset + explicit --launch → override command, preset env still applied.
        let args =
            Args::try_parse_from(["lumen", "--desktop", "kde", "--launch", "custom-session"])
                .unwrap();
        let (cmd, env) = args.effective_launch().expect("preset+override launch");
        assert_eq!(cmd, "custom-session");
        assert!(env.contains(&("KDE_FULL_SESSION", "true")));

        // --launch only → explicit command, no preset env.
        let args = Args::try_parse_from(["lumen", "--launch", "sway"]).unwrap();
        let (cmd, env) = args.effective_launch().expect("launch-only");
        assert_eq!(cmd, "sway");
        assert!(env.is_empty());
    }

    #[test]
    fn effective_exit_on_compositor_loss_defaults_to_launch_mode() {
        // No launch → defaults to false (streaming an existing session).
        let args = Args::try_parse_from(["lumen"]).unwrap();
        assert!(!args.effective_exit_on_compositor_loss());

        // Launching a nested compositor → defaults to true.
        let args = Args::try_parse_from(["lumen", "--launch", "labwc"]).unwrap();
        assert!(args.effective_exit_on_compositor_loss());

        // Explicit flag wins over the default in both directions.
        let args = Args::try_parse_from([
            "lumen",
            "--launch",
            "labwc",
            "--exit-on-compositor-loss",
            "false",
        ])
        .unwrap();
        assert!(!args.effective_exit_on_compositor_loss());
    }

    #[test]
    fn build_auth_config_maps_each_mode() -> Result<()> {
        // none / basic need no extra flags.
        assert!(matches!(
            build_auth_config(&Args::try_parse_from(["lumen", "--auth", "none"])?)?,
            lumen_web::AuthConfig::None
        ));
        assert!(matches!(
            build_auth_config(&Args::try_parse_from(["lumen", "--auth", "basic"])?)?,
            lumen_web::AuthConfig::Basic
        ));

        // bearer requires a token.
        let missing = Args::try_parse_from(["lumen", "--auth", "bearer"])?;
        assert!(build_auth_config(&missing).is_err());
        let with_token =
            Args::try_parse_from(["lumen", "--auth", "bearer", "--auth-bearer-token", "sekret"])?;
        assert!(matches!(
            build_auth_config(&with_token)?,
            lumen_web::AuthConfig::Bearer { token } if token == "sekret"
        ));
        Ok(())
    }

    #[test]
    fn build_auth_config_oauth2_requires_all_flags() -> Result<()> {
        // Missing every flag → error naming the first required one.
        let missing = Args::try_parse_from(["lumen", "--auth", "oauth2"])?;
        let err = build_auth_config(&missing)
            .err()
            .map(|e| e.to_string())
            .expect("oauth2 without flags must fail");
        assert!(err.contains("issuer-url"), "unexpected error: {err}");

        // Fully populated → all fields carried through.
        let full = Args::try_parse_from([
            "lumen",
            "--auth",
            "oauth2",
            "--auth-oauth2-issuer-url",
            "https://id.example.net",
            "--auth-oauth2-client-id",
            "client123",
            "--auth-oauth2-client-secret",
            "shhh",
            "--auth-oauth2-redirect-uri",
            "https://desktop.example.net/auth/callback",
            "--auth-oauth2-subject",
            "user-42",
        ])?;
        match build_auth_config(&full)? {
            lumen_web::AuthConfig::OAuth2 {
                issuer_url,
                client_id,
                expected_subject,
                ..
            } => {
                assert_eq!(issuer_url, "https://id.example.net");
                assert_eq!(client_id, "client123");
                assert_eq!(expected_subject, "user-42");
            }
            _ => panic!("expected OAuth2 config"),
        }

        // Partially populated → error naming the next missing flag.
        let partial = Args::try_parse_from([
            "lumen",
            "--auth",
            "oauth2",
            "--auth-oauth2-issuer-url",
            "https://id.example.net",
        ])?;
        let err = build_auth_config(&partial)
            .err()
            .map(|e| e.to_string())
            .expect("oauth2 with only issuer-url must fail");
        assert!(err.contains("client-id"), "unexpected error: {err}");
        Ok(())
    }
}
