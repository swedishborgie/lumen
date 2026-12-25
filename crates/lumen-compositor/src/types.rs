use bytes::Bytes;
use smithay::backend::allocator::dmabuf::Dmabuf;
use std::path::PathBuf;
use std::sync::{atomic::AtomicUsize, Arc};
use std::time::Instant;
use tokio::sync::oneshot;

/// Configuration for the Wayland compositor.
#[derive(Debug)]
pub struct CompositorConfig {
    /// Output width in pixels.
    pub width: u32,
    /// Output height in pixels.
    pub height: u32,
    /// Fractional scaling factor (1.0 = no scaling).
    pub scale: f64,
    /// Target capture frame rate.
    pub target_fps: f64,
    /// DRM render node path (e.g. `/dev/dri/renderD128`).
    /// `None` falls back to the software (Pixman) renderer.
    pub render_node: Option<PathBuf>,
    /// Wayland socket name of a nested inner compositor (e.g. `"wayland-inner"`).
    /// When set, a clipboard bridge task connects to that socket using
    /// `zwlr_data_control_manager_v1` to sync clipboard bidirectionally.
    pub inner_display: Option<String>,
    /// Active peer count. When `Some` and the count is zero, frame rendering is
    /// skipped so the compositor idles instead of rendering into the void.
    /// `None` means always render (default, backward-compatible).
    pub peer_count: Option<Arc<AtomicUsize>>,
    /// Optional channel to receive the Wayland socket name once the compositor
    /// has created it. Sent exactly once, immediately after the socket is bound.
    /// Use this to trigger actions (e.g. launching a client) that require the
    /// socket to exist before they start.
    pub socket_name_tx: Option<std::sync::mpsc::SyncSender<String>>,
    /// When `Some`, the compositor will send on this channel if all
    /// compositor-bound clients (nested compositors like kwin) disconnect,
    /// after a grace period. Used by `--exit-on-compositor-loss`.
    pub fatal_client_shutdown_tx: Option<oneshot::Sender<()>>,
    /// Name of the Wayland socket to bind. `None` lets smithay pick the next
    /// free `wayland-N`. Set a name derived from lumen's PID (e.g.
    /// `wayland-lumen-1234`) so a restarted lumen never reuses the socket name
    /// a stale client from a previous instance still has in its
    /// `WAYLAND_DISPLAY` — such a client would otherwise silently reattach and
    /// cancel the fatal-exit grace timer.
    pub socket_name: Option<String>,
    /// PID of the `--launch`/`--desktop` child process, shared with the
    /// owning binary (`0` until the child is spawned). When non-zero, only
    /// Wayland clients that are descendants of this process count toward the
    /// fatal-exit tracker, so clients from unrelated (e.g. leaked, zombie)
    /// sessions can neither trigger nor cancel the fatal exit.
    ///
    /// The owning binary shares this same `Arc` with its launch task, which
    /// stores the child's PID in it once the desktop session is spawned.
    pub launch_pid: Arc<std::sync::atomic::AtomicU32>,
}

impl Default for CompositorConfig {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            scale: 1.0,
            target_fps: 30.0,
            render_node: None,
            inner_display: None,
            peer_count: None,
            socket_name_tx: None,
            fatal_client_shutdown_tx: None,
            socket_name: None,
            launch_pid: Arc::new(std::sync::atomic::AtomicU32::new(0)),
        }
    }
}

/// A single captured frame from the compositor.
///
/// Either `rgba_buffer` (CPU path) or `dmabuf` (GPU zero-copy) will be set.
#[derive(Clone)]
pub struct CapturedFrame {
    /// Raw RGBA8888 pixel data (software/CPU path).
    pub rgba_buffer: Option<Bytes>,
    /// DMA-BUF handle for zero-copy GPU→VA-API path.
    pub dmabuf: Option<Dmabuf>,
    /// DRM format modifier for the DMA-BUF (valid when `dmabuf` is `Some`).
    pub drm_modifier: u64,
    pub width: u32,
    pub height: u32,
    /// Presentation timestamp in milliseconds (from compositor monotonic clock).
    pub pts_ms: u64,
    /// Wall-clock instant at which this frame was captured.
    ///
    /// Carried through the encoding pipeline so that `push_video` can pass the
    /// true capture time — not `Instant::now()` — to `writer.write()`. str0m
    /// embeds this in RTCP Sender Reports to establish the NTP↔RTP mapping used
    /// by the browser for A/V synchronisation. If the encode pipeline introduces
    /// latency (e.g. VA-API async buffering), using `Instant::now()` at send time
    /// instead of capture time shifts the video RTCP SR forward by the encode
    /// latency, causing the browser to delay audio by that amount.
    pub captured_at: Instant,
    /// Sequence number of this frame's entry in the process-wide frame-trace
    /// ring (`LUMEN_PROFILE=1`). `0` when tracing is disabled; downstream
    /// stages use it to correlate per-hop timings. See [`crate::trace`].
    pub trace_seq: u64,
}

/// A clipboard update event emitted by the compositor when the Wayland selection changes.
#[derive(Debug, Clone)]
pub enum ClipboardEvent {
    /// The clipboard now contains the given text.
    Text(String),
    /// The clipboard was cleared (no active selection).
    Cleared,
}

/// A cursor update event emitted by the compositor whenever the pointer image changes.
#[derive(Debug, Clone)]
pub enum CursorEvent {
    /// The compositor default cursor should be shown (CSS "default").
    Default,
    /// A named cursor shape; the inner string is a standard CSS cursor value
    /// (e.g. `"pointer"`, `"text"`, `"crosshair"`).
    Named(String),
    /// The cursor should be hidden.
    Hidden,
    /// A custom cursor image from a Wayland client surface.
    Image {
        width: u32,
        height: u32,
        hotspot_x: i32,
        hotspot_y: i32,
        /// Raw RGBA8888 pixel data, row-major.
        rgba: Bytes,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compositor_config_defaults() {
        let cfg = CompositorConfig::default();
        assert_eq!(cfg.width, 1920);
        assert_eq!(cfg.height, 1080);
        assert!((cfg.scale - 1.0).abs() < f64::EPSILON);
        assert!((cfg.target_fps - 30.0).abs() < f64::EPSILON);
        assert!(cfg.render_node.is_none());
        assert!(cfg.inner_display.is_none());
        assert!(cfg.peer_count.is_none());
        assert!(cfg.socket_name.is_none());
        // launch_pid starts at 0 until the desktop child is spawned.
        assert_eq!(cfg.launch_pid.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    #[test]
    fn captured_frame_cpu_path_has_rgba_no_dmabuf() {
        let frame = CapturedFrame {
            rgba_buffer: Some(Bytes::from(vec![0u8; 4])),
            dmabuf: None,
            drm_modifier: 0,
            width: 1,
            height: 1,
            pts_ms: 42,
            captured_at: std::time::Instant::now(),
            trace_seq: 0,
        };
        assert!(frame.rgba_buffer.is_some());
        assert!(frame.dmabuf.is_none());
        assert_eq!(frame.pts_ms, 42);
    }

    #[test]
    fn clipboard_event_variants() {
        // Both variants construct and carry their payload.
        let t = ClipboardEvent::Text("hi".into());
        let c = ClipboardEvent::Cleared;
        assert!(matches!(t, ClipboardEvent::Text(_)));
        assert!(matches!(c, ClipboardEvent::Cleared));
    }

    #[test]
    fn cursor_event_variants() {
        assert!(matches!(CursorEvent::Default, CursorEvent::Default));
        assert!(matches!(CursorEvent::Hidden, CursorEvent::Hidden));
        assert!(matches!(
            CursorEvent::Named("pointer".into()),
            CursorEvent::Named(_)
        ));
    }
}
