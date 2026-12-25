use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use bytes::Bytes;
use opus::{Application, Channels, Encoder};
use tokio::sync::mpsc;

use crate::pw_sink::PipeWireSink;
use crate::source::PcmSource;
use crate::types::{AudioConfig, OpusPacket, PcmFrame};

/// PipeWire audio capture + Opus encoder.
///
/// Call [`AudioCapture::run`] from a dedicated OS thread or
/// `tokio::task::spawn_blocking`. Encoded packets are delivered via the
/// channel returned from [`AudioCapture::new`].
pub struct AudioCapture {
    config: AudioConfig,
    packet_tx: mpsc::Sender<OpusPacket>,
    stop_flag: Arc<AtomicBool>,
    bitrate: Arc<AtomicI32>,
    peer_count: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

/// A cloneable handle allowing dynamic bitrate updates from any thread.
#[derive(Clone)]
pub struct BitrateHandle(Arc<AtomicI32>);

impl BitrateHandle {
    pub fn set(&self, bps: i32) {
        self.0.store(bps, Ordering::Relaxed);
    }
}

impl AudioCapture {
    /// Create a new `AudioCapture`.
    ///
    /// Returns `(capture, packet_rx)`. Feed `packet_rx` into the WebRTC
    /// session. Call [`AudioCapture::run`] on a blocking thread.
    pub fn new(config: AudioConfig) -> Result<(Self, mpsc::Receiver<OpusPacket>)> {
        let (packet_tx, packet_rx) = mpsc::channel(4);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let bitrate = Arc::new(AtomicI32::new(config.bitrate_bps));
        let peer_count = config.peer_count.clone();
        Ok((
            Self {
                config,
                packet_tx,
                stop_flag,
                bitrate,
                peer_count,
            },
            packet_rx,
        ))
    }

    /// Returns a handle for updating the encoder bitrate at runtime.
    pub fn bitrate_handle(&self) -> BitrateHandle {
        BitrateHandle(self.bitrate.clone())
    }

    /// Signal the capture loop to stop cleanly.
    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::Relaxed);
    }

    /// Blocking capture + encode loop.
    ///
    /// The PipeWire virtual sink is created lazily when the first peer connects
    /// and destroyed when the last peer disconnects.  This ensures the sink is
    /// never registered in the PipeWire graph during system startup (before
    /// WirePlumber and kwin_wayland have fully initialised), avoiding a race
    /// condition that caused KDE to fail to start intermittently.
    pub fn run(&mut self) -> Result<()> {
        let sample_rate = self.config.sample_rate;
        let channels = self.config.channels;
        let frame_ms = self.config.frame_duration_ms;

        tracing::info!(
            sample_rate,
            channels,
            bitrate_bps = self.config.bitrate_bps,
            frame_ms,
            "AudioCapture starting (PipeWire virtual sink, lazy)"
        );

        // ── Opus encoder ──────────────────────────────────────────────────
        let opus_channels = match channels {
            1 => Channels::Mono,
            _ => Channels::Stereo,
        };
        let mut encoder = Encoder::new(sample_rate, opus_channels, Application::LowDelay)
            .context("Failed to create Opus encoder")?;

        encoder
            .set_bitrate(opus::Bitrate::Bits(self.config.bitrate_bps))
            .context("Failed to set Opus bitrate")?;
        encoder
            .set_vbr(self.config.use_vbr)
            .context("Failed to configure Opus VBR")?;

        // Number of samples per channel per Opus frame.
        let frame_size = (sample_rate as u64 * frame_ms as u64 / 1000) as usize;
        let frame_samples = frame_size * channels as usize; // interleaved

        let mut output_buf = vec![0u8; 4000]; // max Opus packet size

        // The capture loop state, extracted so it can be unit-tested with an
        // injected PCM source (see `CaptureLoop`).
        let mut capture_loop = CaptureLoop::new(
            encoder,
            frame_size,
            frame_samples,
            self.config.use_silence_gate,
            std::mem::take(&mut output_buf),
        );

        // The PipeWire sink is created on demand (0→1 peer transition) and
        // destroyed on last disconnect (1→0 transition).
        let mut sink: Option<PipeWireSink> = None;
        let mut prev_peer_count: usize = 0;

        tracing::info!(frame_size, "AudioCapture loop started");

        loop {
            if self.stop_flag.load(Ordering::Relaxed) {
                tracing::info!("AudioCapture stop requested");
                break;
            }

            // Dynamic bitrate update.
            let current_bitrate = self.bitrate.load(Ordering::Relaxed);
            capture_loop.apply_bitrate(current_bitrate);

            let current_peers = self
                .peer_count
                .as_ref()
                .map_or(1, |c| c.load(Ordering::Relaxed));

            // ── Lazy sink lifecycle ───────────────────────────────────────
            if prev_peer_count == 0 && current_peers > 0 {
                tracing::info!("First peer connected — creating PipeWire virtual sink");
                match PipeWireSink::create(sample_rate, channels) {
                    Ok(s) => {
                        s.activate();
                        sink = Some(s);
                    }
                    Err(e) => {
                        tracing::error!("Failed to create PipeWire virtual sink: {e:#}");
                    }
                }
            } else if prev_peer_count > 0 && current_peers == 0 {
                tracing::info!("Last peer disconnected — destroying PipeWire virtual sink");
                drop(sink.take()); // PipeWireSink::drop() restores default sink
                capture_loop.reset_buffer();
            }
            prev_peer_count = current_peers;

            // ── Receive PCM from the source and drive the loop ────────────
            if sink.is_none() {
                std::thread::sleep(std::time::Duration::from_millis(50));
                continue;
            }

            let disconnected = {
                // The `sink.is_none()` guard above guarantees this is Some.
                #[allow(clippy::expect_used)]
                let s = sink.as_mut().expect("sink checked above");
                match s.next_frame(std::time::Duration::from_millis(50)) {
                    Ok(Some(frame)) => {
                        capture_loop.ingest(&frame, current_peers > 0, &self.packet_tx);
                        false
                    }
                    Ok(None) => false, // timeout, keep polling
                    Err(e) => {
                        tracing::warn!("PCM source disconnected: {e:#}");
                        true
                    }
                }
            };
            if disconnected {
                sink = None;
            }
        }

        tracing::info!("AudioCapture stopped");
        Ok(())
    }
}

/// The PCM-accumulation / Opus-encode state machine, decoupled from any
/// particular PCM source so it can be unit-tested with scripted frames.
///
/// Owns the accumulation buffer, pts counter, silence gate, and idle tracking.
/// [`CaptureLoop::ingest`] feeds one PCM frame in and emits zero or more
/// [`OpusPacket`]s through the provided sender.
pub struct CaptureLoop {
    encoder: Encoder,
    /// Samples per channel per Opus frame.
    frame_size: usize,
    /// Interleaved samples per Opus frame (`frame_size * channels`).
    frame_samples: usize,
    use_silence_gate: bool,
    pcm_buf: Vec<f32>,
    output_buf: Vec<u8>,
    pts: u64,
    last_bitrate: i32,
    audio_idle: bool,
}

impl CaptureLoop {
    /// Build a capture loop around an already-configured Opus encoder.
    pub fn new(
        encoder: Encoder,
        frame_size: usize,
        frame_samples: usize,
        use_silence_gate: bool,
        output_buf: Vec<u8>,
    ) -> Self {
        Self {
            encoder,
            frame_size,
            frame_samples,
            use_silence_gate,
            pcm_buf: Vec::with_capacity(frame_samples * 2),
            output_buf,
            pts: 0,
            last_bitrate: 0,
            audio_idle: false,
        }
    }

    /// Apply a bitrate change if it differs from the last applied value.
    pub fn apply_bitrate(&mut self, bps: i32) {
        if bps != self.last_bitrate && self.encoder.set_bitrate(opus::Bitrate::Bits(bps)).is_ok() {
            tracing::debug!("Opus bitrate updated to {bps} bps");
            self.last_bitrate = bps;
        }
    }

    /// Drop any buffered PCM (used when the sink is torn down).
    pub fn reset_buffer(&mut self) {
        self.pcm_buf.clear();
    }

    /// Ingest one PCM frame, encoding and emitting all complete Opus frames.
    ///
    /// When `has_peers` is false, frames are consumed (advancing pts) but not
    /// encoded — mirroring the production idle behaviour. Silent frames are
    /// skipped when the silence gate is enabled.
    pub fn ingest(
        &mut self,
        frame: &PcmFrame,
        has_peers: bool,
        packet_tx: &mpsc::Sender<OpusPacket>,
    ) {
        self.pcm_buf.extend_from_slice(&frame.samples);

        while self.pcm_buf.len() >= self.frame_samples {
            let this_frame: Vec<f32> = self.pcm_buf.drain(..self.frame_samples).collect();

            // Silence gate: skip encoding all-zero frames.
            if self.use_silence_gate && this_frame.iter().all(|&s| s == 0.0) {
                self.pts += self.frame_size as u64;
                continue;
            }

            if !has_peers {
                if !self.audio_idle {
                    tracing::debug!("AudioCapture idle: no peers, skipping Opus encode");
                    self.audio_idle = true;
                }
                self.pts += self.frame_size as u64;
                continue;
            }
            if self.audio_idle {
                tracing::debug!("AudioCapture resuming: peer connected");
                self.audio_idle = false;
            }

            // Encode to Opus (F32LE → Opus).
            let encoded_len = match self.encoder.encode_float(&this_frame, &mut self.output_buf) {
                Ok(n) => n,
                Err(e) => {
                    tracing::error!("Opus encode failed: {e}");
                    continue;
                }
            };

            let packet = OpusPacket {
                data: Bytes::copy_from_slice(&self.output_buf[..encoded_len]),
                pts_samples: self.pts,
            };
            self.pts += self.frame_size as u64;

            if packet_tx.try_send(packet).is_err() {
                tracing::trace!("AudioCapture: packet dropped (receiver lagging)");
            }
        }
    }
}

#[cfg(test)]
// Test code may use unwrap/expect freely — a failed assertion should panic.
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn make_encoder(sample_rate: u32, channels: u8, bitrate: i32) -> Encoder {
        let opus_channels = match channels {
            1 => Channels::Mono,
            _ => Channels::Stereo,
        };
        let mut encoder =
            Encoder::new(sample_rate, opus_channels, Application::LowDelay).expect("opus encoder");
        encoder
            .set_bitrate(opus::Bitrate::Bits(bitrate))
            .expect("set bitrate");
        encoder.set_vbr(false).expect("set vbr");
        encoder
    }

    /// 48 kHz stereo, 20 ms frames → 960 samples/channel → 1920 interleaved.
    fn loop_48k_stereo() -> CaptureLoop {
        let frame_size = 48_000 * 20 / 1000; // 960
        CaptureLoop::new(
            make_encoder(48_000, 2, 128_000),
            frame_size,
            frame_size * 2,
            false,
            vec![0u8; 4000],
        )
    }

    #[test]
    fn partial_frame_is_buffered_not_emitted() {
        let mut cl = loop_48k_stereo();
        let (tx, mut rx) = mpsc::channel(4);

        // Feed fewer samples than one full frame.
        cl.ingest(
            &PcmFrame {
                samples: vec![0.1; 500],
            },
            true,
            &tx,
        );
        assert!(
            rx.try_recv().is_err(),
            "partial frame must not emit a packet"
        );
    }

    #[test]
    fn full_frame_emits_one_packet_with_correct_pts() {
        let mut cl = loop_48k_stereo();
        let (tx, mut rx) = mpsc::channel(4);

        // 1920 interleaved samples = exactly one frame.
        cl.ingest(
            &PcmFrame {
                samples: vec![0.1; 1920],
            },
            true,
            &tx,
        );
        let pkt = rx.try_recv().expect("one packet");
        assert_eq!(pkt.pts_samples, 0, "first frame pts is 0");
        assert!(!pkt.data.is_empty());

        // Second frame advances pts by frame_size (960).
        cl.ingest(
            &PcmFrame {
                samples: vec![0.1; 1920],
            },
            true,
            &tx,
        );
        let pkt2 = rx.try_recv().expect("second packet");
        assert_eq!(pkt2.pts_samples, 960);
    }

    #[test]
    fn two_frames_from_one_ingest() {
        let mut cl = loop_48k_stereo();
        let (tx, mut rx) = mpsc::channel(8);

        // 3840 samples = two full frames in one ingest.
        cl.ingest(
            &PcmFrame {
                samples: vec![0.1; 3840],
            },
            true,
            &tx,
        );
        let p1 = rx.try_recv().expect("first");
        let p2 = rx.try_recv().expect("second");
        assert_eq!(p1.pts_samples, 0);
        assert_eq!(p2.pts_samples, 960);
        assert!(rx.try_recv().is_err(), "no third packet");
    }

    #[test]
    fn no_peers_consumes_frames_without_encoding() {
        let mut cl = loop_48k_stereo();
        let (tx, mut rx) = mpsc::channel(4);

        // has_peers == false: frame is consumed, pts advances, nothing emitted.
        cl.ingest(
            &PcmFrame {
                samples: vec![0.1; 1920],
            },
            false,
            &tx,
        );
        assert!(rx.try_recv().is_err(), "no packet while idle");

        // Peer arrives; next frame encodes and resumes at the advanced pts.
        cl.ingest(
            &PcmFrame {
                samples: vec![0.1; 1920],
            },
            true,
            &tx,
        );
        let pkt = rx.try_recv().expect("packet after peer joins");
        assert_eq!(pkt.pts_samples, 960, "pts advanced during idle frames");
    }

    #[test]
    fn silence_gate_skips_all_zero_frames() {
        let frame_size = 960;
        let mut cl = CaptureLoop::new(
            make_encoder(48_000, 2, 128_000),
            frame_size,
            frame_size * 2,
            true, // silence gate ON
            vec![0u8; 4000],
        );
        let (tx, mut rx) = mpsc::channel(4);

        // All-zero frame is skipped.
        cl.ingest(
            &PcmFrame {
                samples: vec![0.0; 1920],
            },
            true,
            &tx,
        );
        assert!(rx.try_recv().is_err(), "silent frame must be skipped");

        // Non-zero frame encodes; pts still advanced past the silent frame.
        cl.ingest(
            &PcmFrame {
                samples: vec![0.5; 1920],
            },
            true,
            &tx,
        );
        let pkt = rx.try_recv().expect("packet for non-silent frame");
        assert_eq!(pkt.pts_samples, 960);
    }

    #[test]
    fn reset_buffer_discards_partial_frame() {
        let mut cl = loop_48k_stereo();
        let (tx, mut rx) = mpsc::channel(4);

        cl.ingest(
            &PcmFrame {
                samples: vec![0.1; 1000],
            },
            true,
            &tx,
        );
        assert!(rx.try_recv().is_err());
        cl.reset_buffer();
        // After reset, a fresh full frame starts cleanly at pts 0.
        cl.ingest(
            &PcmFrame {
                samples: vec![0.1; 1920],
            },
            true,
            &tx,
        );
        let pkt = rx.try_recv().expect("packet after reset");
        assert_eq!(pkt.pts_samples, 0);
    }

    #[test]
    fn bitrate_update_is_applied_once() {
        let mut cl = loop_48k_stereo();
        // First call applies; second identical call is a no-op (no panic).
        cl.apply_bitrate(64_000);
        cl.apply_bitrate(64_000);
        cl.apply_bitrate(96_000);
        // No assertion needed beyond "does not panic"; the encoder accepted it.
    }
}
