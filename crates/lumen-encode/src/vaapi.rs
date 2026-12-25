//! VA-API hardware H.264 encoder using ffmpeg-sys-next.
//!
//! Pipeline (zero-copy): DMA-BUF (ARGB8888) → DRM_PRIME frame → hwmap → scale_vaapi (NV12) → h264_vaapi
//!
//! Always paired with the GPU compositor path (`--dri-node`).  When no DRI node is
//! provided the compositor uses Pixman and the software x264 encoder is selected
//! instead — there is no mixed-mode where this encoder receives RGBA frames.
// FFI with ffmpeg-sys-next uses many intentional numeric casts.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap
)]

use std::collections::VecDeque;
use std::ffi::CString;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use ffmpeg_sys_next::*;
use libc::c_void;
use lumen_compositor::types::CapturedFrame;

use crate::encoder::{EncodedFrame, VideoEncoder};

// DRM fourcc for ARGB8888 ('A','R','2','4' in little-endian = [B,G,R,A] bytes)
const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");

static NEXT_ENCODER_ID: AtomicU64 = AtomicU64::new(1);

/// Converts a negative ffmpeg error code to a human-readable string.
unsafe fn av_err_string(ret: i32) -> String {
    let mut buf = [0i8; 64];
    av_strerror(ret, buf.as_mut_ptr(), buf.len());
    std::ffi::CStr::from_ptr(buf.as_ptr())
        .to_string_lossy()
        .into_owned()
}

/// Safety wrapper that calls av_frame_free on drop.
struct AvFramePtr(*mut AVFrame);
impl AvFramePtr {
    unsafe fn alloc() -> Result<Self> {
        let p = av_frame_alloc();
        if p.is_null() {
            bail!("av_frame_alloc failed");
        }
        Ok(Self(p))
    }
    fn as_mut(&mut self) -> *mut AVFrame {
        self.0
    }
}
impl Drop for AvFramePtr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                av_frame_free(&mut self.0);
            }
        }
    }
}

/// Safety wrapper that calls av_packet_free on drop.
struct AvPacketPtr(*mut AVPacket);
impl AvPacketPtr {
    unsafe fn alloc() -> Result<Self> {
        let p = av_packet_alloc();
        if p.is_null() {
            bail!("av_packet_alloc failed");
        }
        Ok(Self(p))
    }
    fn as_mut(&mut self) -> *mut AVPacket {
        self.0
    }
}
impl Drop for AvPacketPtr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                av_packet_free(&mut self.0);
            }
        }
    }
}

pub struct VaapiEncoder {
    /// Unique ID for correlating log messages across creation, encode errors, and drop.
    encoder_id: u64,
    codec_ctx: *mut AVCodecContext,
    hw_device_ctx: *mut AVBufferRef, // VAAPI device (derived from DRM when possible)
    hw_frames_ctx: *mut AVBufferRef, // VAAPI NV12 frames pool for the encoder

    // Zero-copy DMA-BUF path
    drm_device_ctx: *mut AVBufferRef, // DRM device context
    drm_frames_ctx: *mut AVBufferRef, // DRM hw_frames_ctx (ARGB8888/BGRA, no pool)
    filter_graph: *mut AVFilterGraph,
    filter_buffersrc: *mut AVFilterContext,
    filter_buffersink: *mut AVFilterContext,
    dmabuf_path_ok: bool,

    /// Frames pushed to the filter graph buffersrc but not yet drained from buffersink.
    ///
    /// Under normal operation this stays at 0 or 1 (one frame in the hwmap pipeline).
    /// If this grows after suspend/resume it indicates the VA-API device is lost and
    /// frames are accumulating in the filter graph, holding GBM buffer references and
    /// causing the observed shmem leak.
    filter_src_depth: i64,

    /// Set by `request_keyframe()`; consumed in `encode_from_dmabuf()` to force
    /// an IDR on the current frame by setting `pict_type = AV_PICTURE_TYPE_I`.
    force_keyframe: bool,
    width: i32,
    height: i32,
    frame_index: i64,
    /// FIFO of capture instants for frames submitted to the encoder.
    ///
    /// Pushed when `avcodec_send_frame` succeeds, popped when
    /// `avcodec_receive_packet` returns a packet. Because `max_b_frames = 0`
    /// and no reordering occurs, the queue is strictly FIFO. This lets
    /// `push_video` pass the original capture `Instant` — not `Instant::now()`
    /// — to `writer.write()`, which is critical for correct RTCP SR timestamps.
    /// FIFO of (capture instant, trace_seq) pairs for in-flight frames.
    pending_captured_at: VecDeque<(Instant, u64)>,

    // Stored for use during resize reinitialization.
    fps: f64,
    bitrate_kbps: u32,
    max_bitrate_kbps: u32,
    rate_control_mode: crate::encoder::RateControlMode,
    codec: crate::codec::VideoCodec,
}

// SAFETY: raw pointers are only accessed from the single encoder task thread.
unsafe impl Send for VaapiEncoder {}

impl VaapiEncoder {
    pub fn new(config: &crate::encoder::EncoderConfig) -> Result<Self> {
        let render_node = config
            .render_node
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/dev/dri/renderD128".to_owned());

        let w = config.width as i32;
        let h = config.height as i32;

        unsafe {
            let device_path =
                CString::new(render_node.as_str()).context("Invalid render node path")?;

            // ----------------------------------------------------------------
            // 1. DRM device (needed for zero-copy DMA-BUF import)
            // ----------------------------------------------------------------
            let mut drm_device_ctx: *mut AVBufferRef = std::ptr::null_mut();
            let ret = av_hwdevice_ctx_create(
                &mut drm_device_ctx,
                AVHWDeviceType::AV_HWDEVICE_TYPE_DRM,
                device_path.as_ptr(),
                std::ptr::null_mut(),
                0,
            );
            if ret < 0 {
                tracing::warn!(
                    "Failed to create DRM device context ({}), DMA-BUF zero-copy unavailable",
                    ret
                );
            }

            // ----------------------------------------------------------------
            // 2. VAAPI device — derived from DRM so they share the same fd,
            //    enabling zero-copy surface import.
            // ----------------------------------------------------------------
            let mut hw_device_ctx: *mut AVBufferRef = std::ptr::null_mut();
            let derived = if !drm_device_ctx.is_null() {
                let ret = av_hwdevice_ctx_create_derived(
                    &mut hw_device_ctx,
                    AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                    drm_device_ctx,
                    0,
                );
                ret >= 0
            } else {
                false
            };

            if !derived {
                // Fall back to a standalone VAAPI device (CPU path still works)
                if !hw_device_ctx.is_null() {
                    av_buffer_unref(&mut hw_device_ctx);
                }
                let ret = av_hwdevice_ctx_create(
                    &mut hw_device_ctx,
                    AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                    device_path.as_ptr(),
                    std::ptr::null_mut(),
                    0,
                );
                if ret < 0 {
                    if !drm_device_ctx.is_null() {
                        av_buffer_unref(&mut drm_device_ctx);
                    }
                    bail!(
                        "av_hwdevice_ctx_create (VAAPI) failed for {}: error {}",
                        render_node,
                        ret
                    );
                }
                if !derived {
                    tracing::debug!("Using standalone VAAPI device (DRM derivation unavailable)");
                }
            } else {
                tracing::debug!("VAAPI device derived from DRM device");
            }

            // ----------------------------------------------------------------
            // 3. Find VA-API encoder for the requested codec
            // ----------------------------------------------------------------
            let vaapi_codec_name = match config.codec {
                crate::codec::VideoCodec::H264 => c"h264_vaapi",
                crate::codec::VideoCodec::H265 => c"hevc_vaapi",
                crate::codec::VideoCodec::Vp9 => c"vp9_vaapi",
                crate::codec::VideoCodec::Av1 => c"av1_vaapi",
            };
            let codec = avcodec_find_encoder_by_name(vaapi_codec_name.as_ptr());
            if codec.is_null() {
                av_buffer_unref(&mut hw_device_ctx);
                if !drm_device_ctx.is_null() {
                    av_buffer_unref(&mut drm_device_ctx);
                }
                bail!(
                    "{} codec not found — is ffmpeg built with VA-API support?",
                    vaapi_codec_name.to_str().unwrap_or("?")
                );
            }

            let codec_ctx = avcodec_alloc_context3(codec);
            if codec_ctx.is_null() {
                av_buffer_unref(&mut hw_device_ctx);
                if !drm_device_ctx.is_null() {
                    av_buffer_unref(&mut drm_device_ctx);
                }
                bail!("avcodec_alloc_context3 failed");
            }

            (*codec_ctx).width = w;
            (*codec_ctx).height = h;
            (*codec_ctx).pix_fmt = AVPixelFormat::AV_PIX_FMT_VAAPI;
            (*codec_ctx).time_base = AVRational { num: 1, den: 1000 };
            (*codec_ctx).framerate = AVRational {
                num: config.fps as i32,
                den: 1,
            };
            (*codec_ctx).gop_size = config.fps as i32;
            (*codec_ctx).max_b_frames = 0;
            (*codec_ctx).bit_rate = (config.bitrate_kbps as i64) * 1000;
            (*codec_ctx).rc_max_rate = (config.max_bitrate_kbps as i64) * 1000;
            (*codec_ctx).hw_device_ctx = av_buffer_ref(hw_device_ctx);

            // ----------------------------------------------------------------
            // 4. Encoder hw_frames_ctx — NV12 VAAPI pool (suitable for all supported codecs)
            // ----------------------------------------------------------------
            let hw_frames_ref = av_hwframe_ctx_alloc(hw_device_ctx);
            if hw_frames_ref.is_null() {
                avcodec_free_context(&mut (codec_ctx as *mut _));
                av_buffer_unref(&mut hw_device_ctx);
                if !drm_device_ctx.is_null() {
                    av_buffer_unref(&mut drm_device_ctx);
                }
                bail!("av_hwframe_ctx_alloc failed");
            }
            {
                let fc = (*hw_frames_ref).data as *mut AVHWFramesContext;
                (*fc).format = AVPixelFormat::AV_PIX_FMT_VAAPI;
                (*fc).sw_format = AVPixelFormat::AV_PIX_FMT_NV12;
                (*fc).width = w;
                (*fc).height = h;
                (*fc).initial_pool_size = 8;
            }
            let ret = av_hwframe_ctx_init(hw_frames_ref);
            if ret < 0 {
                avcodec_free_context(&mut (codec_ctx as *mut _));
                av_buffer_unref(&mut hw_device_ctx);
                if !drm_device_ctx.is_null() {
                    av_buffer_unref(&mut drm_device_ctx);
                }
                bail!("av_hwframe_ctx_init (encoder) failed: {}", ret);
            }
            (*codec_ctx).hw_frames_ctx = av_buffer_ref(hw_frames_ref);
            let hw_frames_ctx = hw_frames_ref;

            // ----------------------------------------------------------------
            // 5. Open the encoder
            // ----------------------------------------------------------------
            (*codec_ctx).flags |= AV_CODEC_FLAG2_LOCAL_HEADER;
            let mut opts: *mut AVDictionary = std::ptr::null_mut();
            // H264 and H265 accept profile/level; VP9 and AV1 do not.
            match config.codec {
                crate::codec::VideoCodec::H264 => {
                    av_dict_set(&mut opts, c"profile".as_ptr(), c"high".as_ptr(), 0);
                    av_dict_set(&mut opts, c"level".as_ptr(), c"4.1".as_ptr(), 0);
                }
                crate::codec::VideoCodec::H265 => {
                    av_dict_set(&mut opts, c"profile".as_ptr(), c"main".as_ptr(), 0);
                }
                crate::codec::VideoCodec::Vp9 | crate::codec::VideoCodec::Av1 => {}
            }
            let rc_mode = CString::new(config.rate_control_mode.as_ffmpeg_str())
                .context("invalid rate-control mode")?;
            av_dict_set(&mut opts, c"rc_mode".as_ptr(), rc_mode.as_ptr(), 0);
            // Limit the encoder's internal async pipeline to 1 frame. The default
            // depth (typically 2–4) causes the encoder to buffer several frames
            // before producing output, which shifts the NTP↔RTP correlation in
            // RTCP Sender Reports and causes the browser to desync audio from
            // video by the pipeline depth (1–3 s at typical frame rates).
            av_dict_set(&mut opts, c"async_depth".as_ptr(), c"1".as_ptr(), 0);
            let ret = avcodec_open2(codec_ctx, codec, &mut opts);
            if !opts.is_null() {
                av_dict_free(&mut opts);
            }
            if ret < 0 {
                av_buffer_unref(&mut hw_device_ctx);
                if !drm_device_ctx.is_null() {
                    av_buffer_unref(&mut drm_device_ctx);
                }
                bail!("avcodec_open2 failed: {}", ret);
            }

            // ----------------------------------------------------------------
            // 6. sws_ctx removed — VaapiEncoder only handles DMA-BUF frames.
            //    RGBA frames go to SoftwareEncoder (x264) via the Pixman path.
            // ----------------------------------------------------------------

            // ----------------------------------------------------------------
            // 7. DRM hw_frames_ctx and filter graph for the DMA-BUF zero-copy path
            // ----------------------------------------------------------------
            let (drm_frames_ctx, filter_graph, filter_buffersrc, filter_buffersink, dmabuf_path_ok) =
                if !drm_device_ctx.is_null() {
                    match init_dmabuf_pipeline(drm_device_ctx, hw_device_ctx, w, h, config.fps) {
                        Ok((dfc, fg, src, sink)) => {
                            tracing::info!("VA-API zero-copy DMA-BUF pipeline ready");
                            (dfc, fg, src, sink, true)
                        }
                        Err(e) => {
                            tracing::warn!(
                                "DMA-BUF pipeline setup failed ({}); GPU frames will error",
                                e
                            );
                            (
                                std::ptr::null_mut(),
                                std::ptr::null_mut(),
                                std::ptr::null_mut(),
                                std::ptr::null_mut(),
                                false,
                            )
                        }
                    }
                } else {
                    (
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        false,
                    )
                };

            let id = NEXT_ENCODER_ID.fetch_add(1, Ordering::Relaxed);
            tracing::info!(
                encoder_id = id,
                codec = %config.codec,
                width = w,
                height = h,
                render_node = %render_node,
                dmabuf_path_ok,
                "VA-API encoder created",
            );

            Ok(Self {
                encoder_id: id,
                codec_ctx,
                hw_device_ctx,
                hw_frames_ctx,
                drm_device_ctx,
                drm_frames_ctx,
                filter_graph,
                filter_buffersrc,
                filter_buffersink,
                dmabuf_path_ok,
                filter_src_depth: 0,
                force_keyframe: false,
                width: w,
                height: h,
                frame_index: 0,
                pending_captured_at: VecDeque::new(),
                fps: config.fps,
                bitrate_kbps: config.bitrate_kbps,
                max_bitrate_kbps: config.max_bitrate_kbps,
                rate_control_mode: config.rate_control_mode,
                codec: config.codec,
            })
        }
    }

    /// Push a DMA-BUF through the filter graph (hwmap → scale_vaapi) to get
    /// a VAAPI NV12 frame, then encode it.  Zero GPU→CPU copies.
    unsafe fn encode_from_dmabuf(&mut self, frame: &CapturedFrame) -> Result<Option<EncodedFrame>> {
        use std::os::unix::io::AsRawFd;

        // Caller contract: `encode()` only routes here when `frame.dmabuf`
        // is Some (see the RGBA bail! in the trait impl).
        #[allow(clippy::expect_used)]
        let dmabuf = frame
            .dmabuf
            .as_ref()
            .expect("called encode_from_dmabuf without dmabuf");
        let fd = dmabuf
            .handles()
            .next()
            .context("DMA-BUF has no handles")?
            .as_raw_fd();
        let stride = dmabuf.strides().next().context("DMA-BUF has no strides")? as isize;
        let offset = dmabuf.offsets().next().context("DMA-BUF has no offsets")? as isize;
        let size = stride as usize * self.height as usize;

        // Build AVDRMFrameDescriptor on the heap; owned by the AVBufferRef below.
        let desc =
            av_mallocz(std::mem::size_of::<AVDRMFrameDescriptor>()) as *mut AVDRMFrameDescriptor;
        if desc.is_null() {
            bail!("av_mallocz for AVDRMFrameDescriptor failed");
        }

        (*desc).nb_objects = 1;
        (*desc).objects[0].fd = fd;
        (*desc).objects[0].size = size;
        (*desc).objects[0].format_modifier = frame.drm_modifier;

        (*desc).nb_layers = 1;
        (*desc).layers[0].format = DRM_FORMAT_ARGB8888;
        (*desc).layers[0].nb_planes = 1;
        (*desc).layers[0].planes[0].object_index = 0;
        (*desc).layers[0].planes[0].offset = offset;
        (*desc).layers[0].planes[0].pitch = stride;

        let mut drm_frame = AvFramePtr::alloc()?;
        let f = drm_frame.as_mut();
        (*f).format = AVPixelFormat::AV_PIX_FMT_DRM_PRIME as i32;
        (*f).width = self.width;
        (*f).height = self.height;
        (*f).pts = frame.pts_ms as i64;
        (*f).hw_frames_ctx = av_buffer_ref(self.drm_frames_ctx);
        (*f).data[0] = desc as *mut u8;
        (*f).buf[0] = av_buffer_create(
            desc as *mut u8,
            std::mem::size_of::<AVDRMFrameDescriptor>(),
            Some(free_drm_desc),
            std::ptr::null_mut(),
            AV_BUFFER_FLAG_READONLY,
        );

        // Hand the DRM_PRIME frame to the filter graph (hwmap + scale_vaapi).
        let ret = av_buffersrc_add_frame_flags(
            self.filter_buffersrc,
            f,
            AV_BUFFERSRC_FLAG_KEEP_REF as i32,
        );
        if ret < 0 {
            tracing::error!(
                encoder_id = self.encoder_id,
                frame_index = self.frame_index,
                ret,
                error = %av_err_string(ret),
                filter_src_depth = self.filter_src_depth,
                "av_buffersrc_add_frame_flags failed",
            );
            bail!(
                "av_buffersrc_add_frame_flags failed: {} ({})",
                ret,
                av_err_string(ret)
            );
        }
        self.filter_src_depth += 1;
        if self.filter_src_depth > 5 {
            tracing::warn!(
                encoder_id = self.encoder_id,
                filter_src_depth = self.filter_src_depth,
                "filter graph input queue depth is growing — VA-API device may be \
                 lost after suspend/resume; GBM buffers are being held by filter graph refs"
            );
        }

        // Receive the resulting VAAPI NV12 frame.
        let mut nv12_frame = AvFramePtr::alloc()?;
        let ret = av_buffersink_get_frame(self.filter_buffersink, nv12_frame.as_mut());
        if ret == AVERROR(EAGAIN) {
            return Ok(None);
        }
        if ret < 0 {
            tracing::error!(
                encoder_id = self.encoder_id,
                frame_index = self.frame_index,
                ret,
                error = %av_err_string(ret),
                filter_src_depth = self.filter_src_depth,
                "av_buffersink_get_frame failed — VA-API device may be lost \
                 (suspend/resume?); frame is stuck in filter graph holding a GBM buffer ref"
            );
            bail!(
                "av_buffersink_get_frame failed: {} ({})",
                ret,
                av_err_string(ret)
            );
        }
        self.filter_src_depth -= 1;

        // Force an IDR if one was requested (e.g. browser sent a PLI/FIR).
        // Must be set on the VAAPI frame going to avcodec_send_frame, not the
        // DRM_PRIME input frame — the filter graph does not propagate pict_type.
        if self.force_keyframe {
            (*nv12_frame.as_mut()).pict_type = AVPictureType::AV_PICTURE_TYPE_I;
            (*nv12_frame.as_mut()).flags |= AV_FRAME_FLAG_KEY;
            self.force_keyframe = false;
        }

        self.send_and_receive(
            &mut nv12_frame,
            frame.pts_ms,
            frame.captured_at,
            frame.trace_seq,
        )
    }

    /// Submit a hardware frame to the encoder and drain one packet.
    unsafe fn send_and_receive(
        &mut self,
        hw_frame: &mut AvFramePtr,
        fallback_pts_ms: u64,
        captured_at: Instant,
        trace_seq: u64,
    ) -> Result<Option<EncodedFrame>> {
        let ret = avcodec_send_frame(self.codec_ctx, hw_frame.as_mut());
        if ret < 0 && ret != AVERROR(EAGAIN) {
            tracing::error!(
                encoder_id = self.encoder_id,
                frame_index = self.frame_index,
                ret,
                error = %av_err_string(ret),
                "avcodec_send_frame failed",
            );
            bail!(
                "avcodec_send_frame failed: {} ({})",
                ret,
                av_err_string(ret)
            );
        }
        // Record capture instant so we can attach it to the output packet,
        // regardless of how many frames the encoder holds internally.
        self.pending_captured_at.push_back((captured_at, trace_seq));

        let mut pkt = AvPacketPtr::alloc()?;
        let ret = avcodec_receive_packet(self.codec_ctx, pkt.as_mut());
        if ret == AVERROR(EAGAIN) || ret == AVERROR_EOF {
            return Ok(None);
        }
        if ret < 0 {
            tracing::error!(
                encoder_id = self.encoder_id,
                frame_index = self.frame_index,
                ret,
                error = %av_err_string(ret),
                "avcodec_receive_packet failed",
            );
            bail!(
                "avcodec_receive_packet failed: {} ({})",
                ret,
                av_err_string(ret)
            );
        }

        let p = &*pkt.as_mut();
        let data = std::slice::from_raw_parts(p.data, p.size as usize);
        let is_keyframe = (p.flags & AV_PKT_FLAG_KEY) != 0;
        let pts_ms = if p.pts != AV_NOPTS_VALUE {
            p.pts as u64
        } else {
            fallback_pts_ms
        };
        // Pop the oldest pending capture instant (FIFO; no B-frames so order is preserved).
        let (frame_captured_at, frame_trace_seq) = self
            .pending_captured_at
            .pop_front()
            .unwrap_or((captured_at, trace_seq));
        self.frame_index += 1;

        Ok(Some(EncodedFrame {
            data: Bytes::copy_from_slice(data),
            pts_ms,
            is_keyframe,
            codec: self.codec,
            captured_at: frame_captured_at,
            trace_seq: frame_trace_seq,
        }))
    }
}

impl Drop for VaapiEncoder {
    fn drop(&mut self) {
        if self.filter_src_depth > 0 {
            tracing::warn!(
                encoder_id = self.encoder_id,
                filter_src_depth = self.filter_src_depth,
                frames_encoded = self.frame_index,
                "VA-API encoder dropped with frames still held in filter graph — \
                 this indicates frames were added to buffersrc but never drained from \
                 buffersink (VA-API device lost after suspend/resume?)"
            );
        } else {
            tracing::info!(
                encoder_id = self.encoder_id,
                frames_encoded = self.frame_index,
                "VA-API encoder dropped cleanly",
            );
        }
        unsafe {
            if !self.filter_graph.is_null() {
                avfilter_graph_free(&mut self.filter_graph);
            }
            if !self.codec_ctx.is_null() {
                avcodec_free_context(&mut (self.codec_ctx as *mut _));
            }
            if !self.hw_frames_ctx.is_null() {
                av_buffer_unref(&mut self.hw_frames_ctx);
            }
            if !self.drm_frames_ctx.is_null() {
                av_buffer_unref(&mut self.drm_frames_ctx);
            }
            if !self.hw_device_ctx.is_null() {
                av_buffer_unref(&mut self.hw_device_ctx);
            }
            if !self.drm_device_ctx.is_null() {
                av_buffer_unref(&mut self.drm_device_ctx);
            }
        }
    }
}

impl VideoEncoder for VaapiEncoder {
    fn encode(&mut self, frame: CapturedFrame) -> Result<Option<EncodedFrame>> {
        unsafe {
            if frame.dmabuf.is_some() {
                if !self.dmabuf_path_ok {
                    bail!("VA-API DMA-BUF pipeline not available; cannot encode GPU frame");
                }
                self.encode_from_dmabuf(&frame)
            } else {
                // This encoder is only selected when --dri-node is provided, which
                // also enables GPU rendering.  Receiving an RGBA frame here means the
                // compositor fell back to Pixman despite a DRI node being set — an
                // unexpected state.  The software x264 encoder handles RGBA frames.
                bail!("VaapiEncoder received an RGBA frame; use the software encoder for CPU rendering");
            }
        }
    }

    fn request_keyframe(&mut self) {
        self.force_keyframe = true;
    }

    fn update_bitrate(&mut self, kbps: u32) {
        // Keep the same avg/peak ratio as the original config.
        let ratio = self.max_bitrate_kbps as f64 / self.bitrate_kbps.max(1) as f64;
        self.bitrate_kbps = kbps;
        self.max_bitrate_kbps = ((kbps as f64 * ratio).round() as u32).max(kbps);
        unsafe {
            (*self.codec_ctx).bit_rate = (kbps as i64) * 1000;
            (*self.codec_ctx).rc_max_rate = (self.max_bitrate_kbps as i64) * 1000;
        }
    }

    fn resize(&mut self, width: u32, height: u32) -> anyhow::Result<()> {
        if width as i32 == self.width && height as i32 == self.height {
            return Ok(());
        }
        let w = width as i32;
        let h = height as i32;

        unsafe {
            // --- Free resolution-dependent resources ---
            if !self.filter_graph.is_null() {
                avfilter_graph_free(&mut self.filter_graph);
                self.filter_graph = std::ptr::null_mut();
                self.filter_buffersrc = std::ptr::null_mut();
                self.filter_buffersink = std::ptr::null_mut();
            }
            if !self.drm_frames_ctx.is_null() {
                av_buffer_unref(&mut self.drm_frames_ctx);
            }
            if !self.codec_ctx.is_null() {
                avcodec_free_context(&mut (self.codec_ctx as *mut _));
                self.codec_ctx = std::ptr::null_mut();
            }
            if !self.hw_frames_ctx.is_null() {
                av_buffer_unref(&mut self.hw_frames_ctx);
                self.hw_frames_ctx = std::ptr::null_mut();
            }

            // --- Rebuild codec context ---
            let vaapi_codec_name = match self.codec {
                crate::codec::VideoCodec::H264 => c"h264_vaapi",
                crate::codec::VideoCodec::H265 => c"hevc_vaapi",
                crate::codec::VideoCodec::Vp9 => c"vp9_vaapi",
                crate::codec::VideoCodec::Av1 => c"av1_vaapi",
            };
            let codec = avcodec_find_encoder_by_name(vaapi_codec_name.as_ptr());
            if codec.is_null() {
                anyhow::bail!(
                    "{} codec not found during resize",
                    vaapi_codec_name.to_str().unwrap_or("?")
                );
            }
            let codec_ctx = avcodec_alloc_context3(codec);
            if codec_ctx.is_null() {
                anyhow::bail!("avcodec_alloc_context3 failed during resize");
            }

            (*codec_ctx).width = w;
            (*codec_ctx).height = h;
            (*codec_ctx).pix_fmt = AVPixelFormat::AV_PIX_FMT_VAAPI;
            (*codec_ctx).time_base = AVRational { num: 1, den: 1000 };
            (*codec_ctx).framerate = AVRational {
                num: self.fps as i32,
                den: 1,
            };
            (*codec_ctx).gop_size = self.fps as i32;
            (*codec_ctx).max_b_frames = 0;
            (*codec_ctx).bit_rate = (self.bitrate_kbps as i64) * 1000;
            (*codec_ctx).rc_max_rate = (self.max_bitrate_kbps as i64) * 1000;
            (*codec_ctx).hw_device_ctx = av_buffer_ref(self.hw_device_ctx);

            // --- Rebuild hw_frames_ctx (NV12 VAAPI pool) ---
            let hw_frames_ref = av_hwframe_ctx_alloc(self.hw_device_ctx);
            if hw_frames_ref.is_null() {
                avcodec_free_context(&mut (codec_ctx as *mut _));
                anyhow::bail!("av_hwframe_ctx_alloc failed during resize");
            }
            {
                let fc = (*hw_frames_ref).data as *mut AVHWFramesContext;
                (*fc).format = AVPixelFormat::AV_PIX_FMT_VAAPI;
                (*fc).sw_format = AVPixelFormat::AV_PIX_FMT_NV12;
                (*fc).width = w;
                (*fc).height = h;
                (*fc).initial_pool_size = 8;
            }
            let ret = av_hwframe_ctx_init(hw_frames_ref);
            if ret < 0 {
                avcodec_free_context(&mut (codec_ctx as *mut _));
                anyhow::bail!("av_hwframe_ctx_init failed during resize: {}", ret);
            }
            (*codec_ctx).hw_frames_ctx = av_buffer_ref(hw_frames_ref);

            (*codec_ctx).flags |= AV_CODEC_FLAG2_LOCAL_HEADER;
            let mut opts: *mut AVDictionary = std::ptr::null_mut();
            match self.codec {
                crate::codec::VideoCodec::H264 => {
                    av_dict_set(&mut opts, c"profile".as_ptr(), c"high".as_ptr(), 0);
                    av_dict_set(&mut opts, c"level".as_ptr(), c"4.1".as_ptr(), 0);
                }
                crate::codec::VideoCodec::H265 => {
                    av_dict_set(&mut opts, c"profile".as_ptr(), c"main".as_ptr(), 0);
                }
                crate::codec::VideoCodec::Vp9 | crate::codec::VideoCodec::Av1 => {}
            }
            let rc_mode = CString::new(self.rate_control_mode.as_ffmpeg_str())
                .context("invalid rate-control mode")?;
            av_dict_set(&mut opts, c"rc_mode".as_ptr(), rc_mode.as_ptr(), 0);
            av_dict_set(&mut opts, c"async_depth".as_ptr(), c"1".as_ptr(), 0);
            let ret = avcodec_open2(codec_ctx, codec, &mut opts);
            if !opts.is_null() {
                av_dict_free(&mut opts);
            }
            if ret < 0 {
                avcodec_free_context(&mut (codec_ctx as *mut _));
                anyhow::bail!("avcodec_open2 failed during resize: {}", ret);
            }

            self.codec_ctx = codec_ctx;
            self.hw_frames_ctx = hw_frames_ref;

            // --- Rebuild DMA-BUF filter pipeline ---
            if !self.drm_device_ctx.is_null() {
                match init_dmabuf_pipeline(self.drm_device_ctx, self.hw_device_ctx, w, h, self.fps)
                {
                    Ok((dfc, fg, src, sink)) => {
                        self.drm_frames_ctx = dfc;
                        self.filter_graph = fg;
                        self.filter_buffersrc = src;
                        self.filter_buffersink = sink;
                        self.dmabuf_path_ok = true;
                    }
                    Err(e) => {
                        tracing::warn!("DMA-BUF pipeline rebuild failed after resize ({})", e);
                        self.dmabuf_path_ok = false;
                    }
                }
            }

            self.width = w;
            self.height = h;
            self.frame_index = 0;
            self.pending_captured_at.clear();
            self.force_keyframe = true; // ensure the first frame after resize is an IDR
        }

        tracing::info!("VA-API encoder resized to {}x{}", width, height);
        Ok(())
    }
}

/// Free callback for the AVBufferRef wrapping an AVDRMFrameDescriptor.
unsafe extern "C" fn free_drm_desc(_opaque: *mut c_void, data: *mut u8) {
    av_free(data as *mut c_void);
}

/// Build the DRM hw_frames_ctx and the filter graph:
///   buffer (DRM_PRIME / BGRA)  →  hwmap (→ VAAPI)  →  scale_vaapi (NV12)  →  buffersink
///
/// Returns `(drm_frames_ctx, filter_graph, buffersrc_ctx, buffersink_ctx)`.
unsafe fn init_dmabuf_pipeline(
    drm_device_ctx: *mut AVBufferRef,
    vaapi_device_ctx: *mut AVBufferRef,
    w: i32,
    h: i32,
    fps: f64,
) -> Result<(
    *mut AVBufferRef,
    *mut AVFilterGraph,
    *mut AVFilterContext,
    *mut AVFilterContext,
)> {
    // DRM hw_frames_ctx: no pool (pool_size=0), format metadata only.
    // Incoming frames supply their own AVDRMFrameDescriptor via data[0]/buf[0].
    let drm_frames_ref = av_hwframe_ctx_alloc(drm_device_ctx);
    if drm_frames_ref.is_null() {
        bail!("av_hwframe_ctx_alloc (DRM) failed");
    }
    {
        let fc = (*drm_frames_ref).data as *mut AVHWFramesContext;
        (*fc).format = AVPixelFormat::AV_PIX_FMT_DRM_PRIME;
        (*fc).sw_format = AVPixelFormat::AV_PIX_FMT_BGRA; // ARGB8888 = [B,G,R,A] in memory
        (*fc).width = w;
        (*fc).height = h;
        (*fc).initial_pool_size = 0;
    }
    let ret = av_hwframe_ctx_init(drm_frames_ref);
    if ret < 0 {
        av_buffer_unref(&mut (drm_frames_ref as *mut _));
        bail!("av_hwframe_ctx_init (DRM) failed: {}", ret);
    }

    // Allocate filter graph.
    let graph = avfilter_graph_alloc();
    if graph.is_null() {
        av_buffer_unref(&mut (drm_frames_ref as *mut _));
        bail!("avfilter_graph_alloc failed");
    }

    // buffer source.  Allocate the filter first, supply every parameter
    // (including the DRM hw_frames_ctx), and only then run its init.
    //
    // FFmpeg 8 validates in init_video() — which runs at filter-creation time —
    // that a hardware pix_fmt has a non-NULL hw_frames_ctx, so
    // av_buffersrc_parameters_set() must be called *before* init, not after.
    // This is the ordering the ffmpeg CLI uses and it also works on FFmpeg 6/7.
    let src_ctx = avfilter_graph_alloc_filter(
        graph,
        avfilter_get_by_name(c"buffer".as_ptr()),
        c"in".as_ptr(),
    );
    if src_ctx.is_null() {
        avfilter_graph_free(&mut (graph as *mut _));
        av_buffer_unref(&mut (drm_frames_ref as *mut _));
        bail!("avfilter_graph_alloc_filter (buffer) failed");
    }

    let params = av_buffersrc_parameters_alloc();
    if params.is_null() {
        avfilter_graph_free(&mut (graph as *mut _));
        av_buffer_unref(&mut (drm_frames_ref as *mut _));
        bail!("av_buffersrc_parameters_alloc failed");
    }
    (*params).format = AVPixelFormat::AV_PIX_FMT_DRM_PRIME as i32;
    (*params).width = w;
    (*params).height = h;
    (*params).time_base = AVRational { num: 1, den: 1000 };
    (*params).frame_rate = AVRational {
        num: fps as i32,
        den: 1,
    };
    (*params).hw_frames_ctx = av_buffer_ref(drm_frames_ref);
    let ret = av_buffersrc_parameters_set(src_ctx, params);
    av_free(params as *mut c_void);
    if ret < 0 {
        avfilter_graph_free(&mut (graph as *mut _));
        av_buffer_unref(&mut (drm_frames_ref as *mut _));
        bail!("av_buffersrc_parameters_set (buffer) failed: {}", ret);
    }

    let ret = avfilter_init_dict(src_ctx, std::ptr::null_mut());
    if ret < 0 {
        avfilter_graph_free(&mut (graph as *mut _));
        av_buffer_unref(&mut (drm_frames_ref as *mut _));
        bail!("avfilter_init_dict (buffer) failed: {}", ret);
    }

    // hwmap: DRM_PRIME → VAAPI.  hw_device_ctx tells it the target device.
    let mut hwmap_ctx: *mut AVFilterContext = std::ptr::null_mut();
    let ret = avfilter_graph_create_filter(
        &mut hwmap_ctx,
        avfilter_get_by_name(c"hwmap".as_ptr()),
        c"hwmap".as_ptr(),
        c"mode=read".as_ptr(),
        std::ptr::null_mut(),
        graph,
    );
    if ret < 0 {
        avfilter_graph_free(&mut (graph as *mut _));
        av_buffer_unref(&mut (drm_frames_ref as *mut _));
        bail!("avfilter_graph_create_filter (hwmap) failed: {}", ret);
    }
    (*hwmap_ctx).hw_device_ctx = av_buffer_ref(vaapi_device_ctx);

    // scale_vaapi: VAAPI BGRA → VAAPI NV12 via VA-API VPP (GPU, no CPU copies).
    let mut scale_ctx: *mut AVFilterContext = std::ptr::null_mut();
    let ret = avfilter_graph_create_filter(
        &mut scale_ctx,
        avfilter_get_by_name(c"scale_vaapi".as_ptr()),
        c"scale".as_ptr(),
        c"format=nv12".as_ptr(),
        std::ptr::null_mut(),
        graph,
    );
    if ret < 0 {
        avfilter_graph_free(&mut (graph as *mut _));
        av_buffer_unref(&mut (drm_frames_ref as *mut _));
        bail!("avfilter_graph_create_filter (scale_vaapi) failed: {}", ret);
    }
    (*scale_ctx).hw_device_ctx = av_buffer_ref(vaapi_device_ctx);

    // buffersink: receives the VAAPI NV12 frames for the encoder.
    let mut sink_ctx: *mut AVFilterContext = std::ptr::null_mut();
    let ret = avfilter_graph_create_filter(
        &mut sink_ctx,
        avfilter_get_by_name(c"buffersink".as_ptr()),
        c"out".as_ptr(),
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        graph,
    );
    if ret < 0 {
        avfilter_graph_free(&mut (graph as *mut _));
        av_buffer_unref(&mut (drm_frames_ref as *mut _));
        bail!("avfilter_graph_create_filter (buffersink) failed: {}", ret);
    }

    // Link: src → hwmap → scale → sink
    let ret = avfilter_link(src_ctx, 0, hwmap_ctx, 0);
    if ret < 0 {
        avfilter_graph_free(&mut (graph as *mut _));
        av_buffer_unref(&mut (drm_frames_ref as *mut _));
        bail!("avfilter_link src→hwmap failed: {}", ret);
    }
    let ret = avfilter_link(hwmap_ctx, 0, scale_ctx, 0);
    if ret < 0 {
        avfilter_graph_free(&mut (graph as *mut _));
        av_buffer_unref(&mut (drm_frames_ref as *mut _));
        bail!("avfilter_link hwmap→scale failed: {}", ret);
    }
    let ret = avfilter_link(scale_ctx, 0, sink_ctx, 0);
    if ret < 0 {
        avfilter_graph_free(&mut (graph as *mut _));
        av_buffer_unref(&mut (drm_frames_ref as *mut _));
        bail!("avfilter_link scale→sink failed: {}", ret);
    }

    let ret = avfilter_graph_config(graph, std::ptr::null_mut());
    if ret < 0 {
        avfilter_graph_free(&mut (graph as *mut _));
        av_buffer_unref(&mut (drm_frames_ref as *mut _));
        bail!("avfilter_graph_config failed: {}", ret);
    }

    Ok((drm_frames_ref, graph, src_ctx, sink_ctx))
}
