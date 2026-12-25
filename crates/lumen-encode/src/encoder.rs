use std::path::PathBuf;
use std::time::Instant;

use anyhow::Result;
use bytes::Bytes;

use crate::codec::VideoCodec;
use lumen_compositor::CapturedFrame;

/// Configuration for the video encoder.
#[derive(Debug, Clone)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    /// Average/target bitrate in kbps (VBR mode).
    pub bitrate_kbps: u32,
    /// Peak bitrate cap in kbps (VBR mode). Must be ≥ `bitrate_kbps`.
    /// Defaults to `bitrate_kbps * 2`.
    pub max_bitrate_kbps: u32,
    /// Rate-control mode passed to the hardware encoder via FFmpeg's
    /// `rc_mode` option. For interactive low-latency streaming, CBR gives more
    /// predictable per-frame timing than VBR; VBR is the historical default.
    pub rate_control_mode: RateControlMode,
    /// VA-API DRM render node. `None` triggers auto-detection.
    /// Use `Some(PathBuf::from(""))` to force software encoding.
    pub render_node: Option<PathBuf>,
    /// Requested video codec. Hardware encoders support all variants;
    /// the software (x264) encoder only supports `VideoCodec::H264`.
    pub codec: VideoCodec,
    /// CUDA device index for NVENC encoding (e.g. `"0"` for the first GPU).
    ///
    /// Only meaningful when the `nvenc` feature is enabled.  `None` disables
    /// the NVENC probe and falls through to VA-API / x264.  Defaults to `"0"`
    /// so that the first NVIDIA GPU is tried automatically when the feature is
    /// active.
    #[cfg(feature = "nvenc")]
    pub cuda_device: Option<String>,
}

impl Default for EncoderConfig {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps: 30.0,
            bitrate_kbps: 4000,
            max_bitrate_kbps: 8000,
            render_node: None,
            codec: VideoCodec::H264,
            rate_control_mode: RateControlMode::Vbr,
            #[cfg(feature = "nvenc")]
            cuda_device: Some("0".to_string()),
        }
    }
}

/// Hardware rate-control mode for the video encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RateControlMode {
    /// Variable bitrate — historical default; quality-first, less predictable timing.
    #[default]
    Vbr,
    /// Constant bitrate — more predictable per-frame encode timing, preferred
    /// for interactive low-latency streaming.
    Cbr,
}

impl RateControlMode {
    /// The FFmpeg `rc_mode` dictionary value for this mode.
    pub fn as_ffmpeg_str(self) -> &'static str {
        match self {
            RateControlMode::Vbr => "VBR",
            RateControlMode::Cbr => "CBR",
        }
    }
}

/// An encoded video frame (one or more NAL/OBU units in the codec's bitstream format).
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    /// Raw compressed bitstream bytes.
    /// - H.264/H.265: Annex-B byte stream (NAL units with 0x00 0x00 0x00 0x01 start codes).
    /// - VP9/AV1: raw codec bitstream bytes.
    pub data: Bytes,
    /// Presentation timestamp in milliseconds.
    pub pts_ms: u64,
    pub is_keyframe: bool,
    /// The codec used to produce this frame.
    pub codec: VideoCodec,
    /// Wall-clock instant at which the source frame was captured by the compositor.
    ///
    /// Must be passed as the `instant` argument to `writer.write()` in `push_video`
    /// so that str0m's RTCP Sender Reports reflect the true capture time rather than
    /// the (later) encode-output time. Using `Instant::now()` at send time instead
    /// would shift the video NTP↔RTP mapping by the encoder's pipeline latency,
    /// causing the browser to desync audio behind video by that amount.
    pub captured_at: Instant,
    /// Trace sequence number carried from the originating [`CapturedFrame`];
    /// `0` when frame tracing is disabled. Used to correlate the RTP push with
    /// the compositor-side trace record.
    pub trace_seq: u64,
}

/// Abstraction over hardware and software video encoders.
pub trait VideoEncoder: Send {
    /// Encode a captured frame. Returns `None` when the encoder is buffering.
    fn encode(&mut self, frame: CapturedFrame) -> Result<Option<EncodedFrame>>;
    /// Request that the next output frame be an IDR (keyframe).
    fn request_keyframe(&mut self);
    /// Update the average target bitrate at runtime (VBR mode).
    /// The peak cap scales proportionally with the average.
    fn update_bitrate(&mut self, kbps: u32);
    /// Reinitialize the encoder for a new frame size.
    /// Forces a keyframe on the next encode call.
    fn resize(&mut self, width: u32, height: u32) -> Result<()>;
}

/// Probe whether VA-API hardware encoding is available for the given config.
///
/// Returns `true` if a `VaapiEncoder` can be successfully initialised on the
/// render node specified in `config` for the codec in `config.codec`.  Use
/// this before starting the compositor so that the rendering path (GPU DMA-BUF
/// vs CPU RGBA) can be chosen to match the encoder that will actually be used.
pub fn probe_vaapi(config: &EncoderConfig) -> bool {
    if config
        .render_node
        .as_deref()
        .map(|p| !p.as_os_str().is_empty())
        .unwrap_or(false)
    {
        crate::vaapi::VaapiEncoder::new(config).is_ok()
    } else {
        false
    }
}

/// Probe all VA-API codecs that can be successfully initialised on the render
/// node specified in `config`.  Returns a list of supported [`VideoCodec`]
/// variants, always starting with H264 (if available).
///
/// The returned list is used to populate the `/api/config` capabilities.
pub fn probe_supported_vaapi_codecs(config: &EncoderConfig) -> Vec<VideoCodec> {
    if !config
        .render_node
        .as_deref()
        .map(|p| !p.as_os_str().is_empty())
        .unwrap_or(false)
    {
        return vec![];
    }

    let candidates = [
        VideoCodec::H264,
        VideoCodec::H265,
        VideoCodec::Vp9,
        VideoCodec::Av1,
    ];
    candidates
        .iter()
        .filter(|&&codec| {
            let mut probe_cfg = config.clone();
            probe_cfg.codec = codec;
            crate::vaapi::VaapiEncoder::new(&probe_cfg).is_ok()
        })
        .copied()
        .collect()
}

/// Probe whether NVENC hardware encoding is available for the given config.
///
/// Returns `true` if an `NvencEncoder` can be successfully initialised with
/// the CUDA device specified in `config`.  Requires the `nvenc` Cargo feature.
#[cfg(feature = "nvenc")]
pub fn probe_nvenc(config: &EncoderConfig) -> bool {
    config
        .cuda_device
        .as_deref()
        .map(|d| !d.is_empty())
        .unwrap_or(false)
        && crate::nvenc::NvencEncoder::new(config).is_ok()
}

/// Auto-select the best available encoder backend.
///
/// For hardware paths the codec in `config.codec` is attempted first; if
/// unavailable it falls back to H264 (hardware) then x264 (software).
///
/// Probe order (when features are active):
///   1. NVENC  — when `nvenc` feature is enabled and `config.cuda_device` is set.
///   2. VA-API — when `config.render_node` is a non-empty path.
///   3. x264   — always available software fallback (H264 only).
pub fn create_encoder(config: &EncoderConfig) -> Result<Box<dyn VideoEncoder>> {
    create_encoder_with(config, &real_encoder_factory)
}

/// Which hardware/software backend an encoder constructor should build.
#[derive(Clone, Copy)]
pub enum EncoderBackend {
    /// NVENC (only reachable when the `nvenc` feature is enabled).
    #[cfg(feature = "nvenc")]
    Nvenc,
    /// VA-API on the configured render node.
    Vaapi,
    /// x264 software encoder (always available).
    Software,
}

/// A factory that constructs a concrete [`VideoEncoder`] for a given backend
/// and config. Returning `Err` signals "this backend is unavailable", which
/// drives the fallback chain in [`create_encoder_with`].
pub type EncoderFactory<'a> =
    &'a dyn Fn(&EncoderConfig, EncoderBackend) -> Result<Box<dyn VideoEncoder>>;

/// The production factory: delegates to the real hardware/software encoders.
fn real_encoder_factory(
    config: &EncoderConfig,
    backend: EncoderBackend,
) -> Result<Box<dyn VideoEncoder>> {
    match backend {
        #[cfg(feature = "nvenc")]
        EncoderBackend::Nvenc => Ok(Box::new(crate::nvenc::NvencEncoder::new(config)?)),
        EncoderBackend::Vaapi => Ok(Box::new(crate::vaapi::VaapiEncoder::new(config)?)),
        EncoderBackend::Software => Ok(Box::new(crate::software::SoftwareEncoder::new(
            config.width,
            config.height,
            config.fps,
            config.bitrate_kbps,
            config.max_bitrate_kbps,
        )?)),
    }
}

/// Encoder construction with an injectable backend factory.
///
/// This is the testable core of [`create_encoder`]: the fallback decision tree
/// (NVENC → VA-API preferred codec → VA-API H264 → x264) is identical, but the
/// actual encoder constructors are supplied by `factory`, so tests can simulate
/// any combination of backend availability without hardware.
pub fn create_encoder_with(
    config: &EncoderConfig,
    factory: EncoderFactory<'_>,
) -> Result<Box<dyn VideoEncoder>> {
    // NVENC path: only when feature is enabled and a CUDA device is configured.
    #[cfg(feature = "nvenc")]
    if config
        .cuda_device
        .as_deref()
        .map(|d| !d.is_empty())
        .unwrap_or(false)
    {
        match factory(config, EncoderBackend::Nvenc) {
            Ok(enc) => {
                tracing::info!("Using NVENC hardware encoder");
                return Ok(enc);
            }
            Err(e) => {
                tracing::warn!("NVENC encoder unavailable ({}), trying VA-API / x264", e);
            }
        }
    }

    // VA-API path: only attempt if a non-empty render node path is specified.
    if config
        .render_node
        .as_deref()
        .map(|p| !p.as_os_str().is_empty())
        .unwrap_or(false)
    {
        match factory(config, EncoderBackend::Vaapi) {
            Ok(enc) => {
                tracing::info!("Using VA-API hardware encoder ({})", config.codec);
                return Ok(enc);
            }
            Err(e) => {
                tracing::warn!("VA-API encoder unavailable for {} ({})", config.codec, e);
                // If the preferred codec failed and it wasn't H264, retry with H264.
                if config.codec != VideoCodec::H264 {
                    let mut fallback = config.clone();
                    fallback.codec = VideoCodec::H264;
                    match factory(&fallback, EncoderBackend::Vaapi) {
                        Ok(enc) => {
                            tracing::info!("Falling back to VA-API H264 encoder");
                            return Ok(enc);
                        }
                        Err(e2) => {
                            tracing::warn!(
                                "VA-API H264 fallback also unavailable ({}), falling back to x264",
                                e2
                            );
                        }
                    }
                } else {
                    tracing::warn!("Falling back to x264 software encoder");
                }
            }
        }
    }

    tracing::info!("Using software x264 encoder");
    factory(config, EncoderBackend::Software)
}

#[cfg(test)]
// Test code may use unwrap/expect freely — a failed assertion should panic.
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_1080p30_h264() {
        let cfg = EncoderConfig::default();
        assert_eq!(cfg.width, 1920);
        assert_eq!(cfg.height, 1080);
        assert!((cfg.fps - 30.0).abs() < f64::EPSILON);
        assert_eq!(cfg.codec, VideoCodec::H264);
        // Peak defaults to 2× the target bitrate.
        assert_eq!(cfg.max_bitrate_kbps, cfg.bitrate_kbps * 2);
    }

    #[test]
    fn create_encoder_falls_back_to_software() -> Result<()> {
        // An empty render_node path forces the software (x264) path.
        let cfg = EncoderConfig {
            render_node: Some(PathBuf::from("")),
            ..EncoderConfig::default()
        };
        let mut enc = create_encoder(&cfg)?;
        // The software encoder is a SoftwareEncoder; just verify it's usable.
        enc.request_keyframe();
        Ok(())
    }

    // ── Fallback decision-tree tests (injectable factory) ───────────────────

    /// A no-op encoder used as a stand-in for any hardware backend in tests.
    struct FakeEncoder;

    impl VideoEncoder for FakeEncoder {
        fn encode(&mut self, _frame: CapturedFrame) -> Result<Option<EncodedFrame>> {
            Ok(None)
        }
        fn request_keyframe(&mut self) {}
        fn update_bitrate(&mut self, _kbps: u32) {}
        fn resize(&mut self, _width: u32, _height: u32) -> Result<()> {
            Ok(())
        }
    }

    /// Identifies which backend (and codec, for VA-API) the factory was asked
    /// to construct, so tests can assert the exact fallback order.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum BackendCall {
        #[cfg(feature = "nvenc")]
        Nvenc,
        Vaapi(VideoCodec),
        Software,
    }

    fn vaapi_config(codec: VideoCodec) -> EncoderConfig {
        EncoderConfig {
            render_node: Some(PathBuf::from("/dev/dri/renderD128")),
            codec,
            ..EncoderConfig::default()
        }
    }

    /// Build a factory that records every backend call and returns Ok/Err per
    /// the `succeeds` predicate. The predicate receives the backend call so it
    /// can fail selectively (e.g. only VA-API with a non-H264 codec).
    fn recording_factory(
        calls: std::rc::Rc<std::cell::RefCell<Vec<BackendCall>>>,
        succeeds: impl Fn(&BackendCall) -> bool + 'static,
    ) -> impl Fn(&EncoderConfig, EncoderBackend) -> Result<Box<dyn VideoEncoder>> {
        // We can't return a closure that captures `calls` by reference with the
        // right lifetime for `EncoderFactory`, so use an Rc-shared recorder and
        // a concrete fn-like closure. The codec passed to Vaapi is recovered
        // from the config argument at call time.
        move |config: &EncoderConfig, backend: EncoderBackend| -> Result<Box<dyn VideoEncoder>> {
            let call = match backend {
                #[cfg(feature = "nvenc")]
                EncoderBackend::Nvenc => BackendCall::Nvenc,
                EncoderBackend::Vaapi => BackendCall::Vaapi(config.codec),
                EncoderBackend::Software => BackendCall::Software,
            };
            calls.borrow_mut().push(call.clone());
            if succeeds(&call) {
                Ok(Box::new(FakeEncoder))
            } else {
                Err(anyhow::anyhow!("{:?} unavailable", call))
            }
        }
    }

    #[test]
    fn fallback_uses_vaapi_when_available() {
        let cfg = vaapi_config(VideoCodec::H264);
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let factory = recording_factory(calls.clone(), |_| true);

        let enc = create_encoder_with(&cfg, &factory).expect("encoder");
        drop(enc);

        let calls = calls.borrow();
        assert_eq!(calls.as_slice(), &[BackendCall::Vaapi(VideoCodec::H264)]);
    }

    #[test]
    fn fallback_retries_vaapi_with_h264_then_software() {
        // Preferred codec AV1 fails on VA-API; H264 retry also fails; x264 wins.
        let cfg = vaapi_config(VideoCodec::Av1);
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let factory =
            recording_factory(calls.clone(), |call| matches!(call, BackendCall::Software));

        let enc = create_encoder_with(&cfg, &factory).expect("encoder");
        drop(enc);

        let calls = calls.borrow();
        assert_eq!(
            calls.as_slice(),
            &[
                BackendCall::Vaapi(VideoCodec::Av1),
                BackendCall::Vaapi(VideoCodec::H264),
                BackendCall::Software,
            ]
        );
    }

    #[test]
    fn fallback_stops_at_vaapi_h264_when_it_succeeds() {
        // Preferred AV1 fails; H264 retry succeeds → software never tried.
        let cfg = vaapi_config(VideoCodec::Av1);
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let factory = recording_factory(calls.clone(), |call| {
            !matches!(call, BackendCall::Vaapi(VideoCodec::Av1))
        });

        let enc = create_encoder_with(&cfg, &factory).expect("encoder");
        drop(enc);

        let calls = calls.borrow();
        assert_eq!(
            calls.as_slice(),
            &[
                BackendCall::Vaapi(VideoCodec::Av1),
                BackendCall::Vaapi(VideoCodec::H264)
            ]
        );
    }

    #[test]
    fn fallback_skips_vaapi_without_render_node() {
        // Empty render node → straight to software, no VA-API attempt.
        let cfg = EncoderConfig {
            render_node: Some(PathBuf::from("")),
            codec: VideoCodec::Av1,
            ..EncoderConfig::default()
        };
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let factory = recording_factory(calls.clone(), |_| true);

        let enc = create_encoder_with(&cfg, &factory).expect("encoder");
        drop(enc);

        let calls = calls.borrow();
        assert_eq!(calls.as_slice(), &[BackendCall::Software]);
    }
}
