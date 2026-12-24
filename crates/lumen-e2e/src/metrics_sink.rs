//! Metrics sink: reassembles received H.264 Annex-B frames and Opus audio,
//! tracks frame counts / keyframes, and optionally decodes video to raw
//! frames via an external ffmpeg process for pixel-level assertions.

use std::io::{Read as _, Write};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// Environment variable that enables screenshot dumps: when set to a directory
/// path, every decoded frame is also written there as a PNG (via ImageMagick
/// `convert`). Useful for debugging e2e runs visually.
const SCREENSHOT_DIR_ENV: &str = "LUMEN_E2E_SCREENSHOTS";

/// H.264 Annex-B start code (4-byte).
const START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

/// Short start code (3-byte) sometimes produced by encoders.
const SHORT_START_CODE: [u8; 3] = [0x00, 0x00, 0x01];

/// State for a single decoded video stream.
#[derive(Default)]
struct VideoReassembler {
    /// Bytes of the current access unit being accumulated.
    buffer: Vec<u8>,
    /// Whether the current access unit contains a keyframe (IDR/non-IDR slice
    /// with nal_ref_idc > 0 is approximated by NAL type).
    has_keyframe: bool,
}

/// Decodes/reassembles media received from a lumen session.
#[derive(Default)]
pub struct MetricsSink {
    video: VideoReassembler,
    audio: AudioAccumulator,
    frames_received: AtomicU64,
    keyframes_received: AtomicU64,
    bytes_received: AtomicU64,
    /// Optional ffmpeg subprocess writing raw H.264 in → rawvideo out.
    decoder: Option<Mutex<Decoder>>,
    width: u32,
    height: u32,
}

struct Decoder {
    child: Child,
    stdin: Option<ChildStdin>,
    /// Receives complete decoded YUV420p frames from the reader thread.
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
}

#[derive(Default)]
struct AudioAccumulator {
    /// Total Opus payload bytes received.
    payload_bytes: u64,
    /// Number of Opus packets received.
    packets: u64,
    /// Largest single packet seen (sanity check).
    max_packet: usize,
}

impl MetricsSink {
    /// Create a sink without video decoding (counters only).
    #[must_use]
    pub fn new() -> Self {
        Self {
            video: VideoReassembler::default(),
            audio: AudioAccumulator::default(),
            frames_received: AtomicU64::new(0),
            keyframes_received: AtomicU64::new(0),
            bytes_received: AtomicU64::new(0),
            decoder: None,
            width: 0,
            height: 0,
        }
    }

    /// Create a sink that spawns `ffmpeg` to decode H.264 into raw frames.
    ///
    /// `width`/`height` are the expected stream dimensions; ffmpeg is invoked
    /// with `-f h264 -i pipe:0 -f rawvideo -pix_fmt yuv420p pipe:1`.
    pub fn with_decoder(width: u32, height: u32) -> anyhow::Result<Self> {
        let mut child = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                // Low-latency decoding. Without these, ffmpeg buffers hundreds of
                // ms of input before emitting frames (measured: ~500-950 ms of
                // added staleness in e2e latency runs). `-probesize`/`-analyzeduration`
                // shrink the initial probe window, `low_delay` disables decoder
                // frame reordering, and `-fps_mode passthrough` avoids duplicate/drop
                // filtering that would add latency.
                "-probesize",
                "32",
                "-analyzeduration",
                "0",
                "-flags",
                "low_delay",
                "-thread_queue_size",
                "8",
                "-f",
                "h264",
                "-i",
                "pipe:0",
                "-fps_mode",
                "passthrough",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "yuv420p",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| anyhow::anyhow!("failed to spawn ffmpeg decoder: {e}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("ffmpeg stdin missing"))?;
        let stdout = child.stdout.take();

        // Reader thread: accumulates rawvideo output into full frames and
        // pushes them onto a channel so callers can drain without blocking.
        // When screenshots are enabled, every frame is also written as a PNG.
        let frame_size = (width as usize) * (height as usize) * 3 / 2;
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        if let Some(mut out) = stdout {
            let shot_dir = std::env::var(SCREENSHOT_DIR_ENV)
                .ok()
                .filter(|s| !s.is_empty())
                .map(std::path::PathBuf::from);
            if let Some(dir) = &shot_dir {
                let _ = std::fs::create_dir_all(dir);
            }
            std::thread::spawn(move || {
                let mut acc: Vec<u8> = Vec::with_capacity(frame_size * 4);
                let mut chunk = vec![0u8; 64 * 1024];
                let mut seq: u64 = 0;
                loop {
                    match out.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            acc.extend_from_slice(&chunk[..n]);
                            while acc.len() >= frame_size {
                                let frame: Vec<u8> = acc.drain(..frame_size).collect();
                                if let Some(dir) = &shot_dir {
                                    write_screenshot(dir, seq, &frame, width, height);
                                }
                                seq += 1;
                                if tx.send(frame).is_err() {
                                    return;
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
            });
        }

        Ok(Self {
            video: VideoReassembler::default(),
            audio: AudioAccumulator::default(),
            frames_received: AtomicU64::new(0),
            keyframes_received: AtomicU64::new(0),
            bytes_received: AtomicU64::new(0),
            decoder: Some(Mutex::new(Decoder {
                child,
                stdin: Some(stdin),
                rx,
            })),
            width,
            height,
        })
    }

    /// Try to read one decoded YUV420p frame from the ffmpeg decoder.
    ///
    /// Returns `None` when no complete frame is available yet (non-blocking).
    /// Use in a loop with `drive()` to drain decoded frames as they arrive.
    pub fn try_read_decoded_frame(&mut self) -> Option<Vec<u8>> {
        let dec = self.decoder.as_ref()?.lock().ok()?;
        dec.rx.try_recv().ok()
    }

    /// Feed one depacketized H.264 frame (Annex-B) from RTP.
    pub fn push_video_frame(&mut self, frame: &[u8]) {
        self.bytes_received
            .fetch_add(frame.len() as u64, Ordering::Relaxed);
        self.frames_received.fetch_add(1, Ordering::Relaxed);

        let is_keyframe = contains_keyframe_nal(frame);
        if is_keyframe {
            self.keyframes_received.fetch_add(1, Ordering::Relaxed);
        }

        // Accumulate into the current access unit; flush on the next frame
        // start code or when the buffer grows past a sane limit.
        if !self.video.buffer.is_empty() && starts_with_start_code(frame) {
            self.flush_access_unit();
        }
        self.video.buffer.extend_from_slice(frame);
        if is_keyframe {
            self.video.has_keyframe = true;
        }
        // Cap buffer to avoid unbounded growth on corrupted streams.
        const MAX_BUFFER: usize = 8 * 1024 * 1024;
        if self.video.buffer.len() > MAX_BUFFER {
            self.flush_access_unit();
        }

        if let Some(decoder) = &self.decoder {
            if let Ok(mut dec) = decoder.lock() {
                if let Some(stdin) = dec.stdin.as_mut() {
                    let _ = stdin.write_all(frame);
                }
            }
        }
    }

    /// Feed one Opus packet payload.
    pub fn push_audio_packet(&mut self, payload: &[u8]) {
        self.audio.packets += 1;
        self.audio.payload_bytes += payload.len() as u64;
        self.audio.max_packet = self.audio.max_packet.max(payload.len());
        self.bytes_received
            .fetch_add(payload.len() as u64, Ordering::Relaxed);
    }

    fn flush_access_unit(&mut self) {
        if self.video.buffer.is_empty() {
            return;
        }
        // Feed the completed access unit to the decoder. The ffmpeg process
        // decodes asynchronously; write errors (broken pipe on exit) are ignored.
        if let Some(decoder) = &self.decoder {
            if let Ok(mut dec) = decoder.lock() {
                if let Some(stdin) = dec.stdin.as_mut() {
                    let _ = stdin.write_all(&self.video.buffer);
                }
            }
        }
        self.video.buffer.clear();
        self.video.has_keyframe = false;
    }

    /// Total video frames received (counted per RTP frame, not access unit).
    #[must_use]
    pub fn frames_received(&self) -> u64 {
        self.frames_received.load(Ordering::Relaxed)
    }

    /// Number of frames flagged as keyframes.
    #[must_use]
    pub fn keyframes_received(&self) -> u64 {
        self.keyframes_received.load(Ordering::Relaxed)
    }

    /// Total media bytes received (video + audio payloads).
    #[must_use]
    pub fn bytes_received(&self) -> u64 {
        self.bytes_received.load(Ordering::Relaxed)
    }

    /// Number of Opus packets received.
    #[must_use]
    pub fn audio_packets(&self) -> u64 {
        self.audio.packets
    }

    /// Total Opus payload bytes received.
    #[must_use]
    pub fn audio_bytes(&self) -> u64 {
        self.audio.payload_bytes
    }

    /// Largest Opus packet received (sanity bound).
    #[must_use]
    pub fn max_audio_packet(&self) -> usize {
        self.audio.max_packet
    }

    /// Expected stream width.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Expected stream height.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Whether a decoder subprocess is attached.
    #[must_use]
    pub fn has_decoder(&self) -> bool {
        self.decoder.is_some()
    }

    /// Number of decoded frames buffered in the reader channel (diagnostics).
    #[must_use]
    pub fn decoded_frames_available(&self) -> usize {
        match &self.decoder {
            Some(d) => d.lock().map(|dec| dec.rx.try_iter().count()).unwrap_or(0),
            None => 0,
        }
    }
}

impl Drop for MetricsSink {
    fn drop(&mut self) {
        if let Some(decoder) = &self.decoder {
            if let Ok(mut dec) = decoder.lock() {
                // Drop stdin so ffmpeg sees EOF, flushes, and exits; ignore errors.
                dec.stdin = None;
                let _ = dec.child.wait();
            }
        }
    }
}

/// Write one decoded YUV420p frame as a PNG using ffmpeg.
///
/// Best-effort: failures are logged to stderr and do not abort the test.
fn write_screenshot(dir: &std::path::Path, seq: u64, frame: &[u8], width: u32, height: u32) {
    let path = dir.join(format!("frame-{seq:05}.png"));
    let out = std::process::Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "yuv420p",
            "-s",
            &format!("{width}x{height}"),
            "-i",
            "pipe:0",
            "-frames:v",
            "1",
            "-update",
            "1",
            path.to_string_lossy().as_ref(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match out {
        Ok(mut child) => {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(frame);
            }
            let _ = child.wait();
        }
        Err(e) => eprintln!("screenshot: failed to spawn ffmpeg: {e}"),
    }
}

/// Returns true when the Annex-B buffer contains an IDR (NAL type 5) or SPS
/// (NAL type 7) NAL unit, i.e. it can start a decode.
fn contains_keyframe_nal(frame: &[u8]) -> bool {
    let mut i = 0;
    while i < frame.len() {
        // Find next start code.
        if starts_with_start_code(&frame[i..]) {
            let nal_type = frame[i + 4] & 0x1f;
            if nal_type == 5 || nal_type == 7 || nal_type == 8 {
                return true;
            }
            i += 4;
        } else if starts_with_short_start_code(&frame[i..]) {
            let nal_type = frame[i + 3] & 0x1f;
            if nal_type == 5 || nal_type == 7 || nal_type == 8 {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

/// True when `buf` begins with a 4-byte Annex-B start code.
fn starts_with_start_code(buf: &[u8]) -> bool {
    buf.len() >= 4 && buf[..4] == START_CODE
}

/// True when `buf` begins with a 3-byte Annex-B start code.
fn starts_with_short_start_code(buf: &[u8]) -> bool {
    buf.len() >= 3 && buf[..3] == SHORT_START_CODE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_idr_nal() {
        // 4-byte start code + NAL type 5 (IDR).
        let frame = [0x00, 0x00, 0x00, 0x01, 0x65, 0xaa, 0xbb];
        assert!(contains_keyframe_nal(&frame));
    }

    #[test]
    fn detects_sps_nal() {
        let frame = [0x00, 0x00, 0x00, 0x01, 0x67, 0xaa];
        assert!(contains_keyframe_nal(&frame));
    }

    #[test]
    fn non_keyframe_slice() {
        // NAL type 1 (non-IDR slice).
        let frame = [0x00, 0x00, 0x00, 0x01, 0x41, 0xaa];
        assert!(!contains_keyframe_nal(&frame));
    }

    #[test]
    fn short_start_code_detected() {
        let frame = [0x00, 0x00, 0x01, 0x65, 0xaa];
        assert!(contains_keyframe_nal(&frame));
    }

    #[test]
    fn counters_update() {
        let mut sink = MetricsSink::new();
        sink.push_video_frame(&[0x00, 0x00, 0x00, 0x01, 0x65, 0x01]);
        sink.push_video_frame(&[0x00, 0x00, 0x00, 0x01, 0x41, 0x02]);
        assert_eq!(sink.frames_received(), 2);
        assert_eq!(sink.keyframes_received(), 1);
        sink.push_audio_packet(&[0x01, 0x02, 0x03]);
        assert_eq!(sink.audio_packets(), 1);
        assert_eq!(sink.audio_bytes(), 3);
        assert_eq!(sink.max_audio_packet(), 3);
    }
}
