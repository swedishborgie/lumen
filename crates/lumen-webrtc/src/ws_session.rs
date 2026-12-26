//! WebSocket media transport — a fallback for WebRTC when ICE/TURN fails.
//!
//! A [`WsSession`] owns one browser connection's outbound message queue. The
//! web layer feeds it encoded frames, Opus packets, and control-plane JSON;
//! the session serializes video/audio with a small binary framing protocol
//! (see [`encode_message`]) and hands the resulting bytes to the stream task,
//! which writes them to the browser's WebSocket.
//!
//! Framing keeps video and audio on a single ordered stream so no decoder or
//! timestamp state has to be synchronized across sockets. Control-plane JSON
//! (cursor updates, clipboard replay) shares the queue but travels as WS text
//! frames, keeping it out of the binary media path entirely. Backpressure is
//! intentionally simple: each session has one bounded queue; when it fills,
//! delta frames are dropped until the next keyframe. Over TCP (WebSocket) a
//! full send buffer means the network cannot keep up, and dropping deltas is
//! strictly better than stalling the whole stream on head-of-line blocking.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use lumen_audio::OpusPacket;
use lumen_encode::EncodedFrame;

use crate::input_tracker::InputTracker;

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
    Video {
        kind: FrameKind,
        pts_ms: u64,
        data: Bytes,
    },
    Audio {
        pts_ms: u64,
        data: Bytes,
    },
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
        FrameKind::AudioOpus => Some(MediaMessage::Audio {
            pts_ms,
            data: payload,
        }),
        FrameKind::VideoKey | FrameKind::VideoDelta => Some(MediaMessage::Video {
            kind,
            pts_ms,
            data: payload,
        }),
    }
}

/// One queued outbound message. Media frames are serialized on push; control
/// JSON stays raw and is sent as a WS text frame so the client can route it
/// through the same path as data-channel messages.
#[derive(Debug)]
pub enum OutMessage {
    /// Pre-framed binary media (see [`encode_message`]).
    Media(Bytes),
    /// Control-plane JSON (cursor, clipboard, haptic). Sent as WS text.
    Control(Bytes),
}

/// Per-session state shared between the web layer (fan-out, input parsing)
/// and the transport task (socket drain).
pub struct WsSession {
    /// Creation time, used by the manager to reap sessions whose media
    /// socket never opened (see `SessionManager::expire_pending`).
    created_at: std::time::Instant,
    /// Bounded outbound queue of framed messages.
    queue: Mutex<VecDeque<OutMessage>>,
    /// Input events received from the browser, with pressed-key bookkeeping.
    tracker: InputTracker,
    /// Set when the browser asks for a keyframe (mirrors str0m's PLI path).
    keyframe_requested: AtomicBool,
    /// Notified whenever new media is queued or input arrives.
    notify: Arc<tokio::sync::Notify>,
}

impl WsSession {
    /// When this session was created (monotonic clock).
    pub fn created_at(&self) -> std::time::Instant {
        self.created_at
    }

    /// Cloneable handle to the internal wake-up notifier. Tasks that need to
    /// `select!` on "session has work" (e.g. the signaling drive loop) clone
    /// this once and await `.notified()` per iteration — every push site in
    /// this module fires it.
    pub fn notify_handle(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.notify)
    }
}

impl WsSession {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            created_at: std::time::Instant::now(),
            queue: Mutex::new(VecDeque::new()),
            tracker: InputTracker::new(),
            keyframe_requested: AtomicBool::new(false),
            notify: Arc::new(tokio::sync::Notify::new()),
        })
    }

    /// Queue one encoded frame. Delta frames are dropped while the queue is
    /// backed up; the next keyframe always goes through so the client can
    /// resync as soon as capacity allows.
    ///
    /// Returns `false` when a delta was dropped (the transport should request
    /// a keyframe from the encoder); `true` when the frame was queued.
    pub fn push_video(&self, frame: &EncodedFrame) -> bool {
        let kind = if frame.is_keyframe {
            FrameKind::VideoKey
        } else {
            FrameKind::VideoDelta
        };
        let msg = encode_message(kind, frame.pts_ms, &frame.data);
        self.enqueue(OutMessage::Media(msg), kind == FrameKind::VideoKey)
    }

    /// Queue a control-plane JSON message (cursor update, clipboard replay,
    /// haptic command). Control messages share the media queue so ordering
    /// against keyframes is preserved, but they are never dropped by the
    /// delta-drop rule: they are small and latency-insensitive compared to
    /// video. They bypass the hard cap only up to a generous bound so a stuck
    /// transport cannot grow memory without limit.
    pub fn push_control_message(&self, data: Vec<u8>) {
        let mut queue = match self.queue.lock() {
            Ok(q) => q,
            // A poisoned lock still holds a usable queue; dropping one control
            // message adds no new failure mode versus panicking.
            Err(poisoned) => poisoned.into_inner(),
        };
        if queue.len() >= MAX_QUEUE_MESSAGES * 4 {
            return;
        }
        queue.push_back(OutMessage::Control(Bytes::from(data)));
        drop(queue);
        self.notify.notify_one();
    }

    /// Queue one Opus packet. Audio is small and latency-critical; it is only
    /// dropped when the queue is completely full.
    pub fn push_audio(&self, packet: &OpusPacket) {
        let msg = encode_message(FrameKind::AudioOpus, packet.pts_samples / 48, &packet.data);
        self.enqueue(OutMessage::Media(msg), false);
    }

    /// Drain queued messages for the transport task.
    pub fn drain_frames(&self) -> Vec<OutMessage> {
        let mut queue = match self.queue.lock() {
            Ok(q) => q,
            // A poisoned lock still holds a usable queue; draining it keeps
            // the stream task alive instead of stalling all media.
            Err(poisoned) => poisoned.into_inner(),
        };
        queue.drain(..).collect()
    }

    /// Parse inbound JSON input events (same schema as the WebRTC data
    /// channel) and track pressed keys for release synthesis on disconnect.
    pub async fn push_input_json(&self, json: &str) {
        self.tracker.push_json(json).await;
        self.notify.notify_one();
    }

    /// Drain input events for forwarding to the compositor.
    pub async fn drain_input_events(&self) -> Vec<lumen_compositor::InputEvent> {
        self.tracker.drain_events().await
    }

    /// Synthetic key-release events for keys still held down (abrupt disconnect).
    pub async fn take_pressed_keys(&self) -> Vec<lumen_compositor::InputEvent> {
        self.tracker.take_pressed_keys().await
    }

    /// Record a keyframe request from the browser. Also wakes any task
    /// waiting on [`Self::wait_for_work`] so the drive loop forwards the
    /// request to the encoder without waiting for its next tick.
    pub fn request_keyframe(&self) {
        self.keyframe_requested.store(true, Ordering::Relaxed);
        self.notify.notify_one();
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
    fn enqueue(&self, msg: OutMessage, is_keyframe: bool) -> bool {
        let mut queue = match self.queue.lock() {
            Ok(q) => q,
            // A poisoned lock still holds a usable queue; enqueuing one more
            // message adds no new failure mode versus panicking.
            Err(poisoned) => poisoned.into_inner(),
        };
        if queue.len() >= MAX_QUEUE_MESSAGES {
            // Queue hard-full: only a keyframe may push anything through, and
            // even then only by evicting the oldest entries. In practice the
            // transport drains far faster than the encoder produces.
            if !is_keyframe {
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
            created_at: std::time::Instant::now(),
            queue: Mutex::new(VecDeque::new()),
            tracker: InputTracker::new(),
            keyframe_requested: AtomicBool::new(false),
            notify: Arc::new(tokio::sync::Notify::new()),
        }
    }
}

#[cfg(any(test, feature = "testing"))]
impl WsSession {
    /// Direct access to the outbound queue for integration tests that need to
    /// stage messages before a transport attaches (e.g. simulating the drive
    /// task's pre-connect replay). Test-only; production code uses the push*
    /// methods.
    pub fn queue_for_test(&self) -> &Mutex<VecDeque<OutMessage>> {
        &self.queue
    }

    /// Await one `notify_one()` from any push site, race-free:
    /// 1. Register the waiter first (`enable`), so a concurrent notify that
    ///    fires before we check is captured by this waiter — never lost.
    /// 2. Then consume any permit already stored by an earlier push.
    ///
    /// This mirrors production `notified().await` semantics and avoids the
    /// classic "poll-then-await" race that makes notify-based tests flaky.
    #[cfg(test)]
    pub(crate) async fn notified_once(&self) {
        let notified = self.notify.notified();
        tokio::pin!(notified);
        // `enable()` registers the waiter and returns false when a permit was
        // already stored (a push fired before registration) — in that case the
        // future is already complete and awaiting it returns immediately.
        // Registering first means a concurrent notify can never be lost.
        if notified.as_mut().enable() {
            notified.await;
        }
    }
}

#[cfg(test)]
// Test code may panic freely — a failed assertion should be loud.
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use lumen_compositor::InputEvent;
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
        let OutMessage::Media(b) = &frames[0] else {
            panic!("expected media")
        };
        match decode_message(b).unwrap() {
            MediaMessage::Video { kind, pts_ms, data } => {
                assert_eq!(kind, FrameKind::VideoKey);
                assert_eq!(pts_ms, 100);
                assert_eq!(data, &Bytes::from(vec![0xAA; 10]));
            }
            other => panic!("expected video key, got {other:?}"),
        }
        let OutMessage::Media(b) = &frames[1] else {
            panic!("expected media")
        };
        assert!(matches!(
            decode_message(b).unwrap(),
            MediaMessage::Video {
                kind: FrameKind::VideoDelta,
                ..
            }
        ));
    }

    #[test]
    fn queue_full_drops_deltas_but_keeps_keyframes() {
        let s = WsSession::new();
        // Fill past capacity with deltas.
        for i in 0..(MAX_QUEUE_MESSAGES as u64 + 10) {
            s.push_video(&frame(false, i, 4));
        }
        // A keyframe must still get through (evicting oldest entries).
        assert!(s.push_video(&frame(true, 999, 4)));
        let frames = s.drain_frames();
        assert!(!frames.is_empty());
        let last = frames.last().unwrap();
        let OutMessage::Media(b) = last else {
            panic!("expected media")
        };
        assert!(matches!(
            decode_message(b).unwrap(),
            MediaMessage::Video {
                kind: FrameKind::VideoKey,
                pts_ms: 999,
                ..
            }
        ));
    }

    #[test]
    fn push_audio_queue_full_is_tolerated() {
        let s = WsSession::new();
        for i in 0..(MAX_QUEUE_MESSAGES as u64 + 1) {
            s.push_video(&frame(false, i, 4));
        }
        // Full queue: audio is dropped silently (enqueue returns false).
        s.push_audio(&opus(960));
        let frames = s.drain_frames();
        assert_eq!(frames.len(), MAX_QUEUE_MESSAGES);
    }

    #[tokio::test]
    async fn input_json_parses_and_tracks_pressed_keys() {
        let s = WsSession::new();
        s.push_input_json(r#"{"type":"keyboard_key","scancode":30,"state":1}"#)
            .await;
        s.push_input_json(r#"{"type":"pointer_motion_relative","dx":2,"dy":-1}"#)
            .await;
        let events = s.drain_input_events().await;
        assert_eq!(events.len(), 2);
        // Key still held → release synthesis on disconnect.
        let releases = s.take_pressed_keys().await;
        assert_eq!(releases.len(), 1);
        match &releases[0] {
            InputEvent::KeyboardKey { scancode, state } => {
                assert_eq!(*scancode, 30);
                assert_eq!(*state, 0);
            }
            other => panic!("expected keyboard release, got {other:?}"),
        }
        // Second call is empty (keys cleared).
        assert!(s.take_pressed_keys().await.is_empty());
    }

    #[tokio::test]
    async fn keyup_removes_from_pressed_set() {
        let s = WsSession::new();
        s.push_input_json(r#"{"type":"keyboard_key","scancode":30,"state":1}"#)
            .await;
        s.push_input_json(r#"{"type":"keyboard_key","scancode":30,"state":0}"#)
            .await;
        assert!(s.take_pressed_keys().await.is_empty());
    }

    #[tokio::test]
    async fn wait_for_work_wakes_on_push() {
        let s = Arc::new(WsSession::default());
        // Notify on a clone-shared session: push from another task.
        let handle = tokio::spawn({
            let s = Arc::clone(&s);
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                s.push_video(&frame(true, 1, 4));
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), s.wait_for_work())
            .await
            .expect("wait_for_work should wake");
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn keyframe_request_wakes_wait_for_work() {
        let s = Arc::new(WsSession::default());
        let handle = tokio::spawn({
            let s = Arc::clone(&s);
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                s.request_keyframe();
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), s.wait_for_work())
            .await
            .expect("request_keyframe should wake wait_for_work");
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
    fn push_video_reports_drop_for_deltas_on_full_queue() {
        let s = WsSession::new();
        // Fill the queue exactly to capacity with deltas (all should queue).
        for i in 0..MAX_QUEUE_MESSAGES {
            assert!(
                s.push_video(&frame(false, i as u64, 4)),
                "delta {i} should queue"
            );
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
        s.push_control_message(b"{}".to_vec());
        let frames = s.drain_frames();
        assert!(frames.iter().any(|f| matches!(
            f,
            OutMessage::Control(b) if **b == *b"{}"
        )));
    }

    // ── Replay-race regression tests ───────────────────────────────────────
    //
    // The signaling drive loop replays the last cursor/clipboard JSON into a
    // freshly created WS session the moment it registers (the WS variant is
    // always `ready`). If the media socket has not opened yet, those messages
    // sit in the queue; the stream task only drains *after* its first wake,
    // and if no push fires between replay and socket-open, the replayed state
    // never reaches the client. These tests pin the invariant that a queued
    // message is visible to a drain started after the fact — i.e. that the
    // queue survives until drained (no silent loss) — so the transport can be
    // fixed to drain-on-claim instead of relying on wake ordering.

    #[tokio::test]
    async fn replayed_control_survives_until_drain_even_without_further_wakes() {
        let s = WsSession::new();
        // Drive-task replay happens before the media socket exists.
        s.push_control_message(b"{\"type\":\"cursor_update\",\"x\":1}".to_vec());
        s.push_control_message(b"{\"type\":\"clipboard_update\",\"text\":\"hi\"}".to_vec());

        // No further pushes, no wakes — the stream task opens later and must
        // still see both replayed messages on its first drain.
        let frames = s.drain_frames();
        assert_eq!(
            frames.len(),
            2,
            "replayed control messages must survive to first drain"
        );
        assert!(frames.iter().any(|f| matches!(
            f,
            OutMessage::Control(msg) if msg.windows(13).any(|w| w == b"cursor_update")
        )));
        assert!(frames.iter().any(|f| matches!(
            f,
            OutMessage::Control(msg) if msg.windows(16).any(|w| w == b"clipboard_update")
        )));
    }

    #[tokio::test]
    async fn notified_once_returns_immediately_when_notification_already_fired() {
        let s = WsSession::default();
        // A push fired before the waiter registered (permit stored).
        s.push_control_message(b"{}".to_vec());
        // The production wake pattern must return immediately, not block.
        tokio::time::timeout(std::time::Duration::from_millis(200), s.notified_once())
            .await
            .expect("notified_once should consume the stored permit without blocking");
    }

    #[tokio::test]
    async fn notified_once_waits_for_concurrent_push() {
        let s = Arc::new(WsSession::default());
        let handle = tokio::spawn({
            let s = Arc::clone(&s);
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                s.push_control_message(b"{}".to_vec());
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), s.notified_once())
            .await
            .expect("notified_once should wake on a concurrent push");
        handle.await.unwrap();
    }
}
