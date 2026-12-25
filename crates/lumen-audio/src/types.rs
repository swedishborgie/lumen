use bytes::Bytes;
use std::sync::{atomic::AtomicUsize, Arc};

/// A single frame of raw PCM audio delivered by a [`PcmSource`](crate::source::PcmSource).
///
/// Samples are interleaved F32LE at the sample rate and channel count
/// configured in [`AudioConfig`].
#[derive(Debug, Clone)]
pub struct PcmFrame {
    /// Interleaved F32LE samples.
    pub samples: Vec<f32>,
}

/// Configuration for the PipeWire audio capture and Opus encoder.
#[derive(Debug, Clone)]
pub struct AudioConfig {
    /// Sample rate in Hz (default: 48000).
    pub sample_rate: u32,
    /// Number of channels (1 = mono, 2 = stereo).
    pub channels: u8,
    /// Opus target bitrate in bits/second (default: 128 000).
    pub bitrate_bps: i32,
    /// Opus frame duration in milliseconds (default: 20).
    pub frame_duration_ms: u32,
    /// Use Opus variable bitrate mode.
    pub use_vbr: bool,
    /// Skip encoding silent frames (all-zero PCM detection).
    pub use_silence_gate: bool,
    /// Active peer count. When `Some` and the count is zero, Opus encoding is
    /// skipped (PCM is still consumed from PipeWire to keep the stream current).
    /// `None` means always encode (default, backward-compatible).
    pub peer_count: Option<Arc<AtomicUsize>>,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            channels: 2,
            bitrate_bps: 128_000,
            frame_duration_ms: 20,
            use_vbr: false,
            use_silence_gate: false,
            peer_count: None,
        }
    }
}

/// A single Opus-encoded audio packet ready for RTP packetization.
#[derive(Debug, Clone)]
pub struct OpusPacket {
    /// Raw Opus packet bytes.
    pub data: Bytes,
    /// Presentation timestamp in samples (at the configured sample rate).
    pub pts_samples: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_config_defaults() {
        let cfg = AudioConfig::default();
        assert_eq!(cfg.sample_rate, 48_000);
        assert_eq!(cfg.channels, 2);
        assert_eq!(cfg.bitrate_bps, 128_000);
        assert_eq!(cfg.frame_duration_ms, 20);
        assert!(!cfg.use_vbr);
        assert!(!cfg.use_silence_gate);
        assert!(cfg.peer_count.is_none());
    }

    #[test]
    fn opus_packet_holds_bytes_and_pts() {
        let pkt = OpusPacket {
            data: Bytes::from_static(&[1, 2, 3]),
            pts_samples: 960,
        };
        assert_eq!(pkt.data.len(), 3);
        assert_eq!(pkt.pts_samples, 960);
    }
}
