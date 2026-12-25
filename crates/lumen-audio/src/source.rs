//! PCM source abstraction for the audio capture loop.
//!
//! The production PCM source is a [`PipeWireSink`](crate::pw_sink::PipeWireSink),
//! but tying the encode loop to that concrete type makes it untestable without
//! a running PipeWire graph. This module defines a minimal [`PcmSource`] trait
//! that the capture loop depends on instead, so tests can inject scripted PCM
//! frames and exercise accumulation, silence gating, peer-count skipping, and
//! pts arithmetic deterministically.

use std::time::Duration;

use crate::pw_sink::PipeWireSink;
use crate::types::PcmFrame;

/// A source of raw PCM audio frames consumed by the capture loop.
///
/// Implementations block (up to a timeout) waiting for the next frame and
/// return `None` when the underlying source is exhausted or disconnected. The
/// capture loop treats `None` as "no audio right now" and keeps polling until
/// it is told to stop.
pub trait PcmSource {
    /// Return the next PCM frame, waiting at most `timeout`.
    ///
    /// Returns `Ok(Some(frame))` when a frame arrives, `Ok(None)` on timeout
    /// (no audio), and `Err(_)` when the source is permanently disconnected.
    fn next_frame(&mut self, timeout: Duration) -> anyhow::Result<Option<PcmFrame>>;
}

impl PcmSource for PipeWireSink {
    fn next_frame(&mut self, timeout: Duration) -> anyhow::Result<Option<PcmFrame>> {
        use std::sync::mpsc::RecvTimeoutError;
        match self.pcm_rx.recv_timeout(timeout) {
            Ok(frame) => Ok(Some(frame)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => {
                anyhow::bail!("PipeWire PCM channel disconnected")
            }
        }
    }
}
