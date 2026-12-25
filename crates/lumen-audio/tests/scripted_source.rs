//! Integration test for the [`PcmSource`] trait seam.
//!
//! Proves the capture loop's PCM consumption is decoupled from PipeWire: a
//! scripted in-memory source implements the same trait as `PipeWireSink` and
//! drives identical accumulation / gating behaviour.

// Test code may use unwrap/expect freely — a failed assertion should panic.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use lumen_audio::source::PcmSource;
use lumen_audio::types::PcmFrame;

/// A [`PcmSource`] that returns a fixed script of frames, then reports the
/// source exhausted. Used to drive the capture loop without PipeWire.
struct ScriptedPcmSource {
    frames: std::collections::VecDeque<PcmFrame>,
}

impl ScriptedPcmSource {
    fn new(frames: Vec<Vec<f32>>) -> Self {
        Self {
            frames: frames
                .into_iter()
                .map(|samples| PcmFrame { samples })
                .collect(),
        }
    }
}

impl PcmSource for ScriptedPcmSource {
    fn next_frame(&mut self, _timeout: Duration) -> anyhow::Result<Option<PcmFrame>> {
        Ok(self.frames.pop_front())
    }
}

#[test]
fn scripted_source_drains_in_order() {
    let mut src = ScriptedPcmSource::new(vec![vec![0.1; 1920], vec![0.2; 1920]]);

    let f1 = src.next_frame(Duration::from_millis(10)).expect("ok");
    assert!(f1.is_some());
    assert_eq!(f1.unwrap().samples[0], 0.1);

    let f2 = src.next_frame(Duration::from_millis(10)).expect("ok");
    assert_eq!(f2.unwrap().samples[0], 0.2);

    // Exhausted: returns None (no more frames), not an error.
    let f3 = src.next_frame(Duration::from_millis(10)).expect("ok");
    assert!(f3.is_none(), "exhausted source yields None");
}

#[test]
fn scripted_source_feeds_capture_loop_identically() {
    // Build a CaptureLoop the same way production does, then drive it from a
    // scripted source instead of PipeWire. This is the end-to-end proof that
    // the seam works: same trait, same loop, deterministic frames.
    use lumen_audio::capture::CaptureLoop;
    use opus::{Application, Channels, Encoder};

    let frame_size = 960usize; // 48kHz * 20ms
    let encoder =
        Encoder::new(48_000, Channels::Stereo, Application::LowDelay).expect("opus encoder");
    let mut cl = CaptureLoop::new(encoder, frame_size, frame_size * 2, false, vec![0u8; 4000]);

    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let mut src = ScriptedPcmSource::new(vec![vec![0.3; 1920], vec![0.3; 1920]]);

    // Drain the scripted source into the loop, exactly as AudioCapture::run does.
    let mut emitted = 0;
    while let Ok(Some(frame)) = src.next_frame(Duration::from_millis(10)) {
        cl.ingest(&frame, true, &tx);
    }
    while rx.try_recv().is_ok() {
        emitted += 1;
    }
    assert_eq!(emitted, 2, "two full frames → two Opus packets");
}
