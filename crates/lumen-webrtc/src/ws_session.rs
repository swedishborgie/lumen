//! WebSocket media transport — a fallback for WebRTC when ICE/TURN fails.
//!
//! A [`WsSession`] owns one browser connection's outbound media queue. The
//! web layer feeds it encoded frames and Opus packets; the session serializes
//! them with a small binary framing protocol (see [`encode_message`]) and
//! hands the resulting bytes to a writer supplied by the transport owner.
//!
//! Framing keeps video and audio on a single ordered stream so no decoder or
//! timestamp state has to be synchronized across sockets. Backpressure is
//! intentionally simple: each session has one bounded queue; when it fills,
//! delta frames are dropped until the next keyframe. Over TCP (WebSocket) a
//! full send buffer means the network cannot keep up, and dropping deltas is
//! strictly better than stalling the whole stream on head-of-line blocking.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use lumen_audio::OpusPacket;
use lumen_compositor::InputEvent;
use lumen_encode::EncodedFrame;

/// Maximum number of outbound messages buffered for one session.
/// At ~100 KB/keyframe this caps memory at a few MB even on slow links.
pub const MAX_QUEUE_MESSAGES: usize = 64;

/// Binary frame kinds on the media WebSocket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameKind {
    /// Keyframe: decoder can resync from this frame alone.
    VideoKey = 1,
    /// Delta frame: depends on a previous keyframe.
    VideoDelta = 2,
    /// One complete Opus packet (typically 20 ms).
    AudioOpus = 3,
}

impl FrameKind {
    /// Parse a wire byte; unknown kinds are rejected by [`decode_message`].
    fn from_byte(b: u8) -> Option<Self> {
        match b {
            1 => Some(Self::VideoKey),
            2 => Some(Self::VideoDelta),
            3 => Some(Self::AudioOpus),
            _ => None,
        }
    }
}

/// Encode one media message into the wire format:
/// `[kind: u8][pts_ms: u32 BE][payload]`.
///
/// `pts_ms` is truncated to 32 bits; streams wrap after ~49.7 days, which is
/// fine for a desktop session and keeps headers tiny.
pub fn encode_message(kind: FrameKind, pts_ms: u64, payload: &[u8]) -> Bytes {
    let mut buf = BytesMut::with_capacity(1 + 4 + payload.len());
    buf.put_u8(kind as u8);
    // Truncation is intentional: pts wraps to 32 bits (~49.7 days of stream).
    #[allow(clippy::cast_possible_truncation)]
    let pts = pts_ms as u32;
    buf.put_u32(pts);
    buf.put_slice(payload);
    buf.freeze()
}

/// A message decoded from the wire format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaMessage {
    Video { kind: FrameKind, pts_ms: u64, data: Bytes },
    Audio { pts_ms: u64, data: Bytes },
}

/// Decode one wire message. Returns `None` for truncated or unknown-kind
/// frames so a corrupt or hostile peer cannot crash the fan-out loop.
pub fn decode_message(bytes: &[u8]) -> Option<MediaMessage> {
    if bytes.len() < 5 {
        return None;
    }
    let kind = FrameKind::from_byte(bytes[0])?;
    let mut cur = &bytes[1..];
    let pts_ms = u64::from(cur.get_u32());
    // `get_u32` advanced `cur` by 4; what remains is the payload.
    let payload = Bytes::copy_from_slice(cur);
    match kind {
        FrameKind::AudioOpus => Some(MediaMessage::Audio { pts_ms, data: payload }),
        FrameKind::VideoKey | FrameKind::VideoDelta => {
            Some(MediaMessage::Video { kind, pts_ms, data: payload })
        }
    }
}

/// Sink abstraction so the session can be tested without a live socket.
///
/// Implementations forward bytes to the browser; `Err` means the connection
/// is gone and the session should be torn down.
pub trait WsSink: Send + Sync {
    /// Queue-or-send one already-framed message. Must not block indefinitely;
    /// a stalled sink simply stops being polled by the drive loop.
    fn send(&self, frame: Bytes) -> Result<(), String>;
}

/// Per-session state shared between the web layer (fan-out, input parsing)
/// and the transport task (socket drain).
pub struct WsSession {
    /// Bounded outbound queue of framed messages.
    queue: Mutex<VecDeque<Bytes>>,
    /// Set when the queue was full at least once since last check; the web
    /// layer uses it to know a keyframe is pending delivery.
    dropped_deltas: AtomicBool,
    /// Input events received from the browser, drained by the input pump.
    input_events: Mutex<Vec<InputEvent>>,
    /// Scancodes currently held down, for key-release synthesis on disconnect.
    pressed_keys: Mutex<std::collections::HashSet<u32>>,
    /// Set when the browser asks for a keyframe (mirrors str0m's PLI path).
    keyframe_requested: AtomicBool,
    /// Notified whenever new media is queued or input arrives.
    notify: tokio::sync::Notify,
}

impl WsSession {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            queue: Mutex::new(VecDeque::new()),
            dropped_deltas: AtomicBool::new(false),
            input_events: Mutex::new(Vec::new()),
            pressed_keys: Mutex::new(std::collections::HashSet::new()),
            keyframe_requested: AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
        })
    }

    /// Queue one encoded frame. Delta frames are dropped while the queue is
    /// backed up; the next keyframe always goes through so the client can
    /// resync as soon as capacity allows.
    ///
    /// Returns `false` when a delta was dropped (caller should force a
    /// keyframe); `true` when the frame was queued.
    pub fn push_video(&self, frame: &EncodedFrame) -> bool {
        let kind = if frame.is_keyframe {
            FrameKind::VideoKey
        } else {
            FrameKind::VideoDelta
        };
        let msg = encode_message(kind, frame.pts_ms, &frame.data);
        self.enqueue(msg, kind == FrameKind::VideoKey)
    }

    /// Queue a control-plane JSON message (cursor update, clipboard replay,
    /// haptic command). Control messages share the media queue so ordering
    /// against keyframes is preserved, but they are never dropped: they are
    /// small and latency-insensitive compared to video.
    pub fn push_control_message(&self, data: Bytes) {
        let mut queue = match self.queue.lock() {
            Ok(q) => q,
            Err(poisoned) => poisoned.into_inner(),
        };
        // Control messages bypass the hard cap only up to a generous bound so
        // a stuck transport cannot grow memory without limit.
        if queue.len() >= MAX_QUEUE_MESSAGES * 4 {
            return;
        }
        queue.push_back(data);
        drop(queue);
        self.notify.notify_one();
    }

    /// Queue one Opus packet. Audio is small and latency-critical; it is only
    /// dropped when the queue is completely full.
    pub fn push_audio(&self, packet: &OpusPacket) {
        let msg = encode_message(FrameKind::AudioOpus, packet.pts_samples / 48, &packet.data);
        let mut queue = match self.queue.lock() {
            Ok(q) => q,
            Err(poisoned) => poisoned.into_inner(),
        };
        if queue.len() >= MAX_QUEUE_MESSAGES {
            self.dropped_deltas.store(true, Ordering::Relaxed);
            return;
        }
        queue.push_back(msg);
        drop(queue);
        self.notify.notify_one();
    }

    /// Drain framed messages for the transport task.
    pub fn drain_frames(&self) -> Vec<Bytes> {
        let mut queue = match self.queue.lock() {
            Ok(q) => q,
            Err(poisoned) => poisoned.into_inner(),
        };
        queue.drain(..).collect()
    }

    /// True when delta frames were dropped because the queue was full. The
    /// caller should force a keyframe and clear via [`take_dropped`].
    pub fn take_dropped(&self) -> bool {
        self.dropped_deltas.swap(false, Ordering::Relaxed)
    }

    /// Parse inbound JSON input events (same schema as the WebRTC data
    /// channel) and track pressed keys for release synthesis.
    pub fn push_input_json(&self, json: &str) {
        match serde_json::from_str::<InputEvent>(json) {
            Ok(ev) => {
                if let InputEvent::KeyboardKey { scancode, state } = ev {
                    let mut keys = match self.pressed_keys.lock() {
                        Ok(k) => k,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    if state == 1 {
                        keys.insert(scancode);
                    } else {
                        keys.remove(&scancode);
                    }
                }
                if let Ok(mut events) = self.input_events.lock() {
                    events.push(ev);
                }
            }
            Err(e) => tracing::warn!("WS input parse error: {e}"),
        }
        self.notify.notify_one();
    }

    /// Drain input events for forwarding to the compositor.
    pub fn drain_input_events(&self) -> Vec<InputEvent> {
        match self.input_events.lock() {
            Ok(mut events) => std::mem::take(&mut events),
            Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
        }
    }

    /// Synthetic key-release events for keys still held down (abrupt disconnect).
    pub fn take_pressed_keys(&self) -> Vec<InputEvent> {
        match self.pressed_keys.lock() {
            Ok(mut keys) => std::mem::take(&mut *keys)
                .into_iter()
                .map(|scancode| InputEvent::KeyboardKey { scancode, state: 0 })
                .collect(),
            Err(_poisoned) => Vec::new(),
        }
    }

    /// Record a keyframe request from the browser.
    pub fn request_keyframe(&self) {
        self.keyframe_requested.store(true, Ordering::Relaxed);
    }

    /// Consume the keyframe-request flag.
    pub fn take_keyframe_request(&self) -> bool {
        self.keyframe_requested.swap(false, Ordering::Relaxed)
    }

    /// Wake any task waiting on [`Self::wait_for_work`].
    pub fn wake(&self) {
        self.notify.notify_one();
    }

    /// Wait until work is available (new media, input, or socket activity).
    pub async fn wait_for_work(&self) {
        self.notify.notified().await;
    }

    /// Enqueue a framed message with drop-policy. Keyframes bypass the delta
    /// drop rule but still respect the hard queue cap.
    fn enqueue(&self, msg: Bytes, is_keyframe: bool) -> bool {
        let mut queue = match self.queue.lock() {
            Ok(q) => q,
            Err(poisoned) => poisoned.into_inner(),
        };
        if queue.len() >= MAX_QUEUE_MESSAGES {
            // Queue hard-full: only a keyframe may push anything through, and
            // even then only by evicting the oldest entries. In practice the
            // transport drains far faster than the encoder produces.
            if !is_keyframe {
                self.dropped_deltas.store(true, Ordering::Relaxed);
                return false;
            }
            while queue.len() >= MAX_QUEUE_MESSAGES {
                queue.pop_front();
            }
        }
        queue.push_back(msg);
        drop(queue);
        self.notify.notify_one();
        true
    }
}

impl Default for WsSession {
    fn default() -> Self {
        // `new` returns Arc; construct fields directly for Default.
        Self {
            queue: Mutex::new(VecDeque::new()),
            dropped_deltas: AtomicBool::new(false),
            input_events: Mutex::new(Vec::new()),
            pressed_keys: Mutex::new(std::collections::HashSet::new()),
            keyframe_requested: AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
        }
    }
}

/// Sink that logs and drops — used when no transport task is attached yet.
pub struct NullSink;

impl WsSink for NullSink {
    fn send(&self, _frame: Bytes) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(test)]
// Test code may panic freely — a failed assertion should be loud.
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use lumen_encode::VideoCodec;
    use std::time::Instant;

    fn frame(keyframe: bool, pts_ms: u64, size: usize) -> EncodedFrame {
        EncodedFrame {
            data: Bytes::from(vec![0xAA; size]),
            pts_ms,
            is_keyframe: keyframe,
            codec: VideoCodec::H264,
            captured_at: Instant::now(),
            trace_seq: 0,
        }
    }

    fn opus(pts_samples: u64) -> OpusPacket {
        OpusPacket {
            data: Bytes::from(vec![1, 2, 3]),
            pts_samples,
        }
    }

    #[test]
    fn encode_decode_roundtrip_video_key() {
        let msg = encode_message(FrameKind::VideoKey, 12345, &[9, 8, 7]);
        match decode_message(&msg).unwrap() {
            MediaMessage::Video { kind, pts_ms, data } => {
                assert_eq!(kind, FrameKind::VideoKey);
                assert_eq!(pts_ms, 12345);
                assert_eq!(&data[..], &[9, 8, 7]);
            }
            other => panic!("expected video, got {other:?}"),
        }
    }

    #[test]
    fn encode_decode_roundtrip_audio() {
        let msg = encode_message(FrameKind::AudioOpus, 48_000, &[4, 5]);
        match decode_message(&msg).unwrap() {
            MediaMessage::Audio { pts_ms, data } => {
                assert_eq!(pts_ms, 48_000);
                assert_eq!(&data[..], &[4, 5]);
            }
            other => panic!("expected audio, got {other:?}"),
        }
    }

    #[test]
    fn pts_truncates_to_u32() {
        let big = u64::from(u32::MAX) + 7; // wraps to 6
        let msg = encode_message(FrameKind::VideoDelta, big, &[1]);
        match decode_message(&msg).unwrap() {
            MediaMessage::Video { pts_ms, .. } => assert_eq!(pts_ms, 6),
            other => panic!("expected video, got {other:?}"),
        }
    }

    #[test]
    fn decode_rejects_truncated_and_unknown() {
        assert!(decode_message(&[]).is_none());
        assert!(decode_message(&[1, 0, 0]).is_none()); // header only
        assert!(decode_message(&[99, 0, 0, 0, 0]).is_none()); // unknown kind
    }

    #[test]
    fn push_video_sets_key_and_delta_kinds() {
        let s = WsSession::new();
        s.push_video(&frame(true, 100, 10));
        s.push_video(&frame(false, 116, 10));
        let frames = s.drain_frames();
        assert_eq!(frames.len(), 2);
        assert_eq!(decode_message(&frames[0]).unwrap(), MediaMessage::Video {
            kind: FrameKind::VideoKey,
            pts_ms: 100,
            data: Bytes::from(vec![0xAA; 10]),
        });
        assert!(matches!(
            decode_message(&frames[1]).unwrap(),
            MediaMessage::Video { kind: FrameKind::VideoDelta, .. }
        ));
    }

    #[test]
    fn queue_full_drops_deltas_but_keeps_keyframes() {
        let s = WsSession::new();
        // Fill past capacity with deltas.
        for i in 0..(MAX_QUEUE_MESSAGES as u64 + 10) {
            s.push_video(&frame(false, i, 4));
        }
        assert!(s.take_dropped(), "deltas should be marked dropped");
        // A keyframe must still get through.
        s.push_video(&frame(true, 999, 4));
        let frames = s.drain_frames();
        assert!(!frames.is_empty());
        assert!(matches!(
            decode_message(frames.last().unwrap()).unwrap(),
            MediaMessage::Video { kind: FrameKind::VideoKey, pts_ms: 999, .. }
        ));
    }

    #[test]
    fn push_audio_queue_full_marks_dropped() {
        let s = WsSession::new();
        for i in 0..(MAX_QUEUE_MESSAGES as u64 + 1) {
            s.push_video(&frame(false, i, 4));
        }
        s.push_audio(&opus(960));
        assert!(s.take_dropped());
    }

    #[test]
    fn input_json_parses_and_tracks_pressed_keys() {
        let s = WsSession::new();
        s.push_input_json(r#"{"type":"keyboard_key","scancode":30,"state":1}"#);
        s.push_input_json(r#"{"type":"pointer_motion_relative","dx":2,"dy":-1}"#);
        let events = s.drain_input_events();
        assert_eq!(events.len(), 2);
        // Key still held → release synthesis on disconnect.
        let releases = s.take_pressed_keys();
        assert_eq!(releases.len(), 1);
        match &releases[0] {
            InputEvent::KeyboardKey { scancode, state } => {
                assert_eq!(*scancode, 30);
                assert_eq!(*state, 0);
            }
            other => panic!("expected keyboard release, got {other:?}"),
        }
        // Second call is empty (keys cleared).
        assert!(s.take_pressed_keys().is_empty());
    }

    #[test]
    fn keyup_removes_from_pressed_set() {
        let s = WsSession::new();
        s.push_input_json(r#"{"type":"keyboard_key","scancode":30,"state":1}"#);
        s.push_input_json(r#"{"type":"keyboard_key","scancode":30,"state":0}"#);
        assert!(s.take_pressed_keys().is_empty());
    }

    #[tokio::test]
    async fn wait_for_work_wakes_on_push() {
        let s = WsSession::new();
        let s2 = Arc::new(WsSession::default());
        // Notify on a clone-shared session: push from another task.
        let handle = tokio::spawn({
            let s = Arc::clone(&s2);
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                s.push_video(&frame(true, 1, 4));
            }
        });
        let _ = &s; // silence unused for the direct instance
        tokio::time::timeout(std::time::Duration::from_secs(1), s2.wait_for_work())
            .await
            .expect("wait_for_work should wake");
        handle.await.unwrap();
    }

    #[test]
    fn keyframe_request_flag_roundtrips() {
        let s = WsSession::new();
        assert!(!s.take_keyframe_request());
        s.request_keyframe();
        assert!(s.take_keyframe_request());
        assert!(!s.take_keyframe_request());
    }

    #[test]
    fn null_sink_accepts_everything() {
        let sink = NullSink;
        assert!(sink.send(Bytes::from_static(b"x")).is_ok());
    }

    #[test]
    fn push_video_reports_drop_for_deltas_on_full_queue() {
        let s = WsSession::new();
        // Fill the queue exactly to capacity with deltas (all should queue).
        for i in 0..MAX_QUEUE_MESSAGES {
            assert!(s.push_video(&frame(false, i as u64, 4)), "delta {i} should queue");
        }
        // Queue is now full; the next delta must be reported as dropped.
        assert!(!s.push_video(&frame(false, 999, 4)));
        // ...but a keyframe still gets through (evicting oldest entries).
        assert!(s.push_video(&frame(true, 1000, 4)));
    }

    #[test]
    fn control_messages_bypass_delta_drop_but_stay_bounded() {
        let s = WsSession::new();
        for i in 0..(MAX_QUEUE_MESSAGES as u64 + 5) {
            s.push_video(&frame(false, i, 4));
        }
        // Media deltas are being dropped now; control messages still enqueue.
        s.push_control_message(Bytes::from_static(b"{}"));
        let frames = s.drain_frames();
        assert!(frames.iter().any(|f| **f == *b"{}"));
    }
}
