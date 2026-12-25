//! Attach to an existing Wayland output without starting a compositor.
//!
//! Capture (wlr-screencopy) and input injection (virtual keyboard/pointer) are
//! generic Wayland client work. Workspace switching is the only part that needs
//! a specific compositor: it talks to Hyprland's IPC socket, and is enabled
//! automatically when `HYPRLAND_INSTANCE_SIGNATURE` is present in the session.
mod input;
mod spaces;

use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use lumen_compositor::{CapturedFrame, InputEvent};
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_seat, wl_shm, wl_shm_pool};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1 as frame, zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};

pub struct Source {
    pub size: (u32, u32),
    pub frames: broadcast::Receiver<CapturedFrame>,
    pub spaces: Option<mpsc::Sender<lumen_web::WorkspaceRequest>>,
}

impl Source {
    pub async fn start(
        output: String,
        mut input: mpsc::Receiver<InputEvent>,
        peers: Arc<AtomicUsize>,
        fps: watch::Receiver<f64>,
        keyframe: Arc<AtomicBool>,
        fatal: oneshot::Sender<()>,
    ) -> Result<Self> {
        let desktop = match spaces::Desktop::from_env() {
            Ok(desktop) => Some(desktop),
            Err(err) => {
                tracing::warn!("Spaces picker unavailable: {err:#}");
                None
            }
        };
        let (space_tx, mut space_rx) = mpsc::channel(2);
        let space_tx = desktop.is_some().then_some(space_tx);
        let (frames_tx, frames) = broadcast::channel(4);
        let (startup_tx, startup_rx) = oneshot::channel();
        std::thread::Builder::new()
            .name("desktop-capture".into())
            .spawn(move || {
                let startup = (|| {
                    let (mut capture, mut queue) = Capture::open(&output)?;
                    capture.probe(&mut queue)?;
                    Ok::<_, anyhow::Error>((capture, queue))
                })();
                let (mut capture, mut queue) = match startup {
                    Ok(value) => value,
                    Err(err) => {
                        let _ = startup_tx.send(Err(err));
                        return;
                    }
                };
                if startup_tx.send(Ok(capture.size)).is_err() {
                    return;
                }
                let controls = desktop.map(|desktop| Controls {
                    desktop,
                    requests: &mut space_rx,
                    output,
                    keyframe,
                });
                if let Err(err) =
                    capture.run(&mut queue, &frames_tx, &mut input, &peers, &fps, controls)
                {
                    tracing::error!("capture stopped: {err:#}");
                }
                let _ = fatal.send(());
            })?;
        Ok(Self {
            size: tokio::time::timeout(Duration::from_secs(5), startup_rx)
                .await
                .context("desktop session did not finish capture setup")?
                .context("capture thread exited")??,
            frames,
            spaces: space_tx,
        })
    }
}

struct Controls<'a> {
    desktop: spaces::Desktop,
    requests: &'a mut mpsc::Receiver<lumen_web::WorkspaceRequest>,
    output: String,
    keyframe: Arc<AtomicBool>,
}

impl Controls<'_> {
    fn select(
        &mut self,
        id: i32,
        capture: &mut Capture,
        queue: &mut EventQueue<Capture>,
        time: u32,
    ) -> Result<lumen_web::WorkspaceList> {
        let target = self.desktop.output_for_space(id)?;
        // Prepare the new source first. If opening it fails, keep streaming from the old one.
        let replacement = if target == self.output {
            None
        } else {
            let (mut candidate, mut candidate_queue) = Capture::open(&target)?;
            candidate.probe(&mut candidate_queue)?;
            Some((candidate, candidate_queue))
        };
        if let Some(seat) = capture.seat_input.as_mut() {
            seat.release_all(time);
        }
        queue.flush()?;
        let state = self.desktop.reveal(id, &target)?;
        if let Some((candidate, candidate_queue)) = replacement {
            *capture = candidate;
            *queue = candidate_queue;
            self.output = target;
        }
        self.keyframe.store(true, Ordering::Relaxed);
        Ok(state)
    }
}

type Format = (wl_shm::Format, u32, u32, u32);

struct Buffer {
    format: Format,
    file: File,
    proxy: wl_buffer::WlBuffer,
    bytes: Vec<u8>,
}

impl Buffer {
    fn new(format: Format, shm: &wl_shm::WlShm, qh: &QueueHandle<Capture>) -> Result<Self> {
        let (pixel, width, height, stride) = format;
        ensure!(
            matches!(
                pixel,
                wl_shm::Format::Xrgb8888
                    | wl_shm::Format::Argb8888
                    | wl_shm::Format::Xbgr8888
                    | wl_shm::Format::Abgr8888
            ),
            "unsupported SDR capture format {pixel:?}"
        );
        ensure!(
            width > 0
                && height > 0
                && width <= 8192
                && height <= 8192
                && width % 2 == 0
                && height % 2 == 0,
            "unsupported monitor size {width}x{height}"
        );
        ensure!(
            (width * 4..=8192 * 4).contains(&stride),
            "invalid Wayland buffer stride"
        );
        let len = stride * height;
        let file = tempfile::tempfile().context("allocate Wayland capture buffer")?;
        file.set_len(u64::from(len))?;
        let pool = shm.create_pool(file.as_fd(), i32::try_from(len)?, qh, ());
        let proxy = pool.create_buffer(
            0,
            i32::try_from(width)?,
            i32::try_from(height)?,
            i32::try_from(stride)?,
            pixel,
            qh,
            (),
        );
        pool.destroy();
        Ok(Self {
            format,
            file,
            proxy,
            bytes: vec![0; len as usize],
        })
    }

    fn pixels(&mut self, inverted: bool) -> Result<Vec<u8>> {
        self.file.read_exact_at(&mut self.bytes, 0)?;
        let (format, width, height, stride) = self.format;
        let row_bytes = width as usize * 4;
        let mut packed = Vec::with_capacity(row_bytes * height as usize);
        for y in 0..height {
            let start = ((if inverted { height - 1 - y } else { y }) * stride) as usize;
            // In little-endian SHM, both XRGB8888 and ARGB8888 are in the BGRA
            // byte order consumed by Lumen's x264 conversion (alpha is ignored).
            packed.extend_from_slice(&self.bytes[start..start + row_bytes]);
        }
        if matches!(format, wl_shm::Format::Xbgr8888 | wl_shm::Format::Abgr8888) {
            for pixel in packed.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        Ok(packed)
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.proxy.destroy();
    }
}

#[derive(Default)]
struct Capture {
    output_names: Vec<(u32, wl_output::WlOutput, String)>,
    output: Option<(u32, wl_output::WlOutput)>,
    lost_output: bool,
    manager: Option<ZwlrScreencopyManagerV1>,
    shm: Option<wl_shm::WlShm>,
    seat_input: Option<input::Seat>,
    request: Option<(frame::ZwlrScreencopyFrameV1, Instant)>,
    format: Option<Format>,
    buffer: Option<Buffer>,
    inverted: bool,
    complete: Option<Result<()>>,
    size: (u32, u32),
}

impl Capture {
    fn open(name: &str) -> Result<(Self, EventQueue<Self>)> {
        let connection = Connection::connect_to_env()
            .context("run Lumen from inside the active desktop session")?;
        let (globals, mut queue) = registry_queue_init::<Self>(&connection)?;
        let qh = queue.handle();
        let mut capture = Self {
            manager: Some(
                globals
                    .bind(&qh, 3..=3, ())
                    .context("wlr-screencopy v3 is unavailable (the compositor may be too old)")?,
            ),
            shm: Some(globals.bind(&qh, 1..=1, ())?),
            ..Default::default()
        };
        globals.contents().with_list(|list| {
            capture.output_names.extend(
                list.iter()
                    .filter(|g| g.interface == "wl_output" && g.version >= 4)
                    .map(|g| {
                        (
                            g.name,
                            globals.registry().bind(g.name, 4, &qh, ()),
                            String::new(),
                        )
                    }),
            );
        });
        queue.roundtrip(&mut capture)?;
        let available = capture
            .output_names
            .iter()
            .map(|(_, _, name)| name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        capture.output = capture
            .output_names
            .iter()
            .find(|(_, _, output)| output == name)
            .map(|(id, output, _)| (*id, output.clone()));
        let (_, output) = capture.output.as_ref().with_context(|| {
            format!("monitor {name:?} not found; available outputs: {available}")
        })?;
        let seat = globals.bind::<wl_seat::WlSeat, _, _>(&qh, 1..=1, ())?;
        capture.seat_input = Some(input::Seat::attach(&globals, &qh, &seat, output)?);
        Ok((capture, queue))
    }

    fn request(&mut self, qh: &QueueHandle<Self>) -> Result<()> {
        self.format = None;
        self.inverted = false;
        let output = &self.output.as_ref().context("no selected monitor")?.1;
        let proxy = self
            .manager
            .as_ref()
            .context("missing capture manager")?
            .capture_output(1, output, qh, ());
        self.request = Some((proxy, Instant::now()));
        Ok(())
    }

    fn probe(&mut self, queue: &mut EventQueue<Self>) -> Result<()> {
        self.request(&queue.handle())?;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            self.pump(queue)?;
            if let Some(complete) = self.complete.take() {
                return complete;
            }
            ensure!(
                Instant::now() < deadline,
                "monitor did not provide a frame; check that it is awake and in SDR mode"
            );
        }
    }

    fn pump(&mut self, queue: &mut EventQueue<Self>) -> Result<()> {
        queue.dispatch_pending(self)?;
        queue.flush()?;
        if let Some(read) = queue.prepare_read() {
            // Bound input latency while waiting for the next Wayland event.
            let mut fds = [PollFd::new(&*queue, PollFlags::IN)];
            match poll(
                &mut fds,
                Some(&Timespec {
                    tv_sec: 0,
                    tv_nsec: 8_000_000,
                }),
            ) {
                Ok(n) if n > 0 => {
                    read.read()?;
                }
                Ok(_) | Err(Errno::INTR) => {}
                Err(err) => return Err(err.into()),
            }
        }
        queue.dispatch_pending(self)?;
        ensure!(!self.lost_output, "selected monitor was disconnected");
        Ok(())
    }

    fn run(
        &mut self,
        queue: &mut EventQueue<Self>,
        frames: &broadcast::Sender<CapturedFrame>,
        input: &mut mpsc::Receiver<InputEvent>,
        peers: &AtomicUsize,
        fps: &watch::Receiver<f64>,
        mut controls: Option<Controls<'_>>,
    ) -> Result<()> {
        let start = Instant::now();
        let mut next_frame = start;
        loop {
            self.pump(queue)?;
            let now = Instant::now();
            let pts_ms = u64::try_from(start.elapsed().as_millis())?;
            // Wayland input timestamps are milliseconds modulo 2^32.
            let input_time = u32::try_from(pts_ms & u64::from(u32::MAX))?;
            let active = peers.load(Ordering::Relaxed) != 0;
            if let Some(controls) = controls.as_mut() {
                if let Ok(request) = controls.requests.try_recv() {
                    if active && !request.reply.is_closed() {
                        let response = match request.select {
                            Some(id) => {
                                let result = controls.select(id, self, queue, input_time);
                                for _ in 0..input.max_capacity() {
                                    if input.try_recv().is_err() {
                                        break;
                                    }
                                }
                                next_frame = Instant::now();
                                result
                            }
                            None => controls.desktop.snapshot(&controls.output),
                        };
                        let _ = request.reply.send(response.map_err(|err| err.to_string()));
                    }
                }
            }
            if let Some(seat) = self.seat_input.as_mut() {
                if !active {
                    seat.release_all(input_time);
                }
                for _ in 0..128 {
                    match input.try_recv() {
                        Ok(event) if active => seat.apply(event, self.size, input_time),
                        Ok(_) => {}
                        Err(mpsc::error::TryRecvError::Empty) => break,
                        Err(mpsc::error::TryRecvError::Disconnected) => {
                            seat.release_all(input_time);
                            queue.flush()?;
                            return Ok(());
                        }
                    }
                }
            }
            if let Some(result) = self.complete.take() {
                result?;
                if active {
                    let pixels = self
                        .buffer
                        .as_mut()
                        .context("capture returned no SHM buffer")?
                        .pixels(self.inverted)?;
                    let _ = frames.send(CapturedFrame {
                        rgba_buffer: Some(pixels.into()),
                        dmabuf: None,
                        drm_modifier: 0,
                        width: self.size.0,
                        height: self.size.1,
                        pts_ms,
                        captured_at: now,
                        trace_seq: 0,
                    });
                }
            }
            if let Some((_, at)) = &self.request {
                if at.elapsed() > Duration::from_secs(3) {
                    bail!("the compositor stopped delivering frames");
                }
            } else if active && now >= next_frame {
                self.request(&queue.handle())?;
                next_frame = now + Duration::from_secs_f64(1.0 / (*fps.borrow()).clamp(1.0, 60.0));
            }
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Capture {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::GlobalRemove { name } = event {
            state.lost_output |= state.output.as_ref().is_some_and(|(id, _)| *id == name);
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for Capture {
    fn event(
        state: &mut Self,
        output: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event {
            if let Some(entry) = state
                .output_names
                .iter_mut()
                .find(|(_, proxy, _)| proxy.id() == output.id())
            {
                entry.2 = name;
            }
        }
    }
}

impl Dispatch<frame::ZwlrScreencopyFrameV1, ()> for Capture {
    fn event(
        state: &mut Self,
        frame: &frame::ZwlrScreencopyFrameV1,
        event: frame::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let complete = match event {
            frame::Event::Buffer {
                format: WEnum::Value(pixel),
                width,
                height,
                stride,
            } => {
                state.format = Some((pixel, width, height, stride));
                return;
            }
            frame::Event::BufferDone => {
                let copy = (|| {
                    let format = state
                        .format
                        .context("compositor did not advertise an SDR SHM format")?;
                    if state.buffer.as_ref().is_none_or(|b| b.format != format) {
                        state.buffer = Some(Buffer::new(
                            format,
                            state.shm.as_ref().context("missing wl_shm")?,
                            qh,
                        )?);
                    }
                    frame.copy(
                        &state
                            .buffer
                            .as_ref()
                            .context("missing capture buffer")?
                            .proxy,
                    );
                    state.size = (format.1, format.2);
                    Ok(())
                })();
                if copy.is_ok() {
                    return;
                }
                copy
            }
            frame::Event::Flags {
                flags: WEnum::Value(flags),
            } => {
                state.inverted = flags.contains(frame::Flags::YInvert);
                return;
            }
            frame::Event::Ready { .. } => Ok(()),
            frame::Event::Failed => Err(anyhow::anyhow!(
                "screencopy was refused; the session may be locked or the monitor asleep"
            )),
            _ => return,
        };
        frame.destroy();
        state.request = None;
        state.complete = Some(complete);
    }
}

delegate_noop!(Capture: ignore wl_buffer::WlBuffer);
delegate_noop!(Capture: ignore wl_shm::WlShm);
delegate_noop!(Capture: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Capture: ignore wl_seat::WlSeat);
delegate_noop!(Capture: ignore ZwlrScreencopyManagerV1);
