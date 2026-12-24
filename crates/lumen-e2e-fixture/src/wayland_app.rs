//! Minimal Wayland client: creates a surface, renders the grid, and reacts to
//! pointer/keyboard events by redrawing with a highlight + banner.

use std::io::{Error, ErrorKind, Result as IoResult};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_callback::WlCallback;
use wayland_client::protocol::wl_compositor::{self, WlCompositor};
use wayland_client::protocol::wl_data_device::{self, WlDataDevice};
use wayland_client::protocol::wl_data_device_manager::WlDataDeviceManager;
use wayland_client::protocol::wl_data_offer::WlDataOffer;
use wayland_client::protocol::wl_data_source::{self, WlDataSource};
use wayland_client::protocol::wl_keyboard::{self, WlKeyboard};
use wayland_client::protocol::wl_output::WlOutput;
use wayland_client::protocol::wl_pointer::{self, WlPointer};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, Capability, WlSeat};
use wayland_client::protocol::wl_shm::{self, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::wl_surface::{self, WlSurface};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::xdg::shell::client::xdg_surface::{Event as XdgSurfaceEvent, XdgSurface};
use wayland_protocols::xdg::shell::client::xdg_toplevel::XdgToplevel;
use wayland_protocols::xdg::shell::client::xdg_wm_base::{Event as WmBaseEvent, XdgWmBase};

use crate::events::{EventLog, EventRecord};
use crate::renderer;

/// Convert a Wayland surface coordinate (f64) to u32 safely.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn fx(v: f64) -> u32 {
    if v < 0.0 {
        0
    } else if v > f64::from(u32::MAX) {
        u32::MAX
    } else {
        v as u32
    }
}

/// Shared render state (guarded by mutex, accessed from dispatch callbacks).
struct RenderState {
    highlighted: Option<usize>,
    banner: String,
    dirty: bool,
    event_count: u64,
}

/// Main application state.
struct App {
    shared: Arc<Mutex<RenderState>>,
    wm_base: Option<XdgWmBase>,
    surface: Option<WlSurface>,
    xdg_surface: Option<XdgSurface>,
    #[allow(dead_code)]
    toplevel: Option<XdgToplevel>,
    pointer: Option<WlPointer>,
    keyboard: Option<WlKeyboard>,
    /// Clipboard data device, bound from the seat when available. Used to
    /// advertise clipboard content on key press (see `set_clipboard`).
    data_device: Option<WlDataDevice>,
    /// Data-device manager, needed to create `wl_data_source` objects.
    data_device_manager: Option<WlDataDeviceManager>,
    /// Queue handle, stashed so dispatch callbacks can create proxies.
    qh_ref: Option<QueueHandle<App>>,
    /// Text advertised as clipboard content when a key is pressed.
    clipboard_text: String,
    shm_pool: Option<WlShmPool>,
    /// Append-only JSONL back channel for e2e tests.
    event_log: EventLog,
    /// Number of buffers committed (for debug logging).
    commit_count: u32,
    /// Backing memfd for the shm pool (kept alive while pool exists).
    shm_fd: Option<OwnedFd>,
    /// (buffer, unused placeholder) — pixel data lives in the mmap'd region.
    frame: Option<(WlBuffer, Vec<u32>)>,
    /// Raw pointer to mmap'd shm buffer (valid while shm_fd is alive).
    frame_ptr: Option<*mut u8>,
    /// Length of mapped region in u32 units.
    frame_len: usize,
    width: u32,
    height: u32,
    configured: bool,
    last_commit: Instant,
    /// When true, render a continuous animation (sweeping marker) instead of the
    /// input grid — used for frame-arrival jitter measurement.
    timer_mode: bool,
    /// When timer mode began; drives the sweeping-marker animation.
    timer_start: Instant,
}

impl App {
    fn new(width: u32, height: u32, events_path: &std::path::Path) -> Self {
        Self {
            shared: Arc::new(Mutex::new(RenderState {
                highlighted: None,
                banner: String::new(),
                dirty: true,
                event_count: 0,
            })),
            wm_base: None,
            surface: None,
            xdg_surface: None,
            toplevel: None,
            pointer: None,
            keyboard: None,
            data_device: None,
            data_device_manager: None,
            qh_ref: None,
            clipboard_text: "lumen-e2e-clipboard".to_string(),
            shm_pool: None,
            commit_count: 0,
            event_log: EventLog::create(events_path).unwrap_or_else(|e| {
                eprintln!(
                    "warning: cannot create event log at {}: {e}",
                    events_path.display()
                );
                // Fall back to a temp path so the fixture still runs.
                EventLog::create(
                    &std::env::temp_dir().join("lumen-e2e-fixture-events-fallback.jsonl"),
                )
                .expect("fallback event log")
            }),
            shm_fd: None,
            frame: None,
            frame_ptr: None,
            frame_len: 0,
            width,
            height,
            configured: false,
            last_commit: Instant::now(),
            timer_mode: false,
            timer_start: Instant::now(),
        }
    }

    fn mark_dirty(&self, highlighted: Option<usize>, banner: String) {
        let mut st = self.shared.lock().unwrap();
        st.highlighted = highlighted;
        st.banner = banner;
        st.dirty = true;
        st.event_count += 1;
    }

    /// Advertise `self.clipboard_text` as the clipboard selection, using the
    /// serial from a real input event (required by `wl_data_device.set_selection`).
    ///
    /// The compositor's `SelectionHandler::new_selection` picks this up and
    /// reads the text back through the data source, broadcasting a
    /// `clipboard_update` to connected WebRTC peers. No-op when no data device
    /// or manager is bound.
    fn set_clipboard(&mut self, serial: u32) {
        let (Some(dd), Some(manager), Some(qh)) = (
            self.data_device.clone(),
            self.data_device_manager.clone(),
            self.qh_ref.clone(),
        ) else {
            return;
        };
        // Each set_selection consumes the source, so build a fresh one carrying
        // the text to serve. The `wl_data_source` Send handler writes it out.
        let source = manager.create_data_source(&qh, self.clipboard_text.clone());
        source.offer("text/plain;charset=utf-8".to_string());
        source.offer("text/plain".to_string());
        dd.set_selection(Some(&source), serial);
    }

    /// Create or recreate the shm buffer for the current width/height.
    fn ensure_frame(&mut self, qh: &QueueHandle<App>) -> IoResult<()> {
        let Some(pool) = self.shm_pool.as_ref() else {
            return Err(Error::other("no shm pool"));
        };
        let size_bytes = (self.width as usize) * (self.height as usize) * 4;
        // mmap the memfd so we can write pixel data directly into the buffer
        // that wl_shm will read. Without this, the buffer stays zeroed/black.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size_bytes,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                std::os::fd::AsRawFd::as_raw_fd(self.shm_fd.as_ref().unwrap()),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(Error::last_os_error());
        }
        let pixels: &mut [u32] =
            unsafe { std::slice::from_raw_parts_mut(ptr as *mut u32, size_bytes / 4) };
        // Clear to black initially.
        for px in pixels.iter_mut() {
            *px = 0xFF00_0000;
        }
        let buffer = pool.create_buffer(
            0,
            self.width as i32,
            self.height as i32,
            (self.width * 4) as i32,
            wl_shm::Format::Argb8888,
            qh,
            (),
        );
        // Store the raw pointer + len; we'll unmap on drop or re-create.
        // Safety: the memfd stays alive as long as self.shm_fd exists, and
        // the mapping is only valid while shm_fd lives. We never resize after
        // this point within a single run().
        self.frame_ptr = Some(ptr as *mut u8);
        self.frame_len = size_bytes / 4;
        self.frame = Some((buffer, Vec::new()));
        Ok(())
    }

    /// Render one animation frame and commit. Used in timer mode to keep a
    /// continuous stream of frames flowing for jitter measurement: a white square
    /// sweeps left→right across a black background, wrapping every ~2 seconds.
    /// The motion is simple flat content that H.264 encodes cheaply.
    fn render_timer_frame(&mut self) {
        let Some((buffer, _)) = self.frame.as_mut() else {
            return;
        };
        let Some(ptr) = self.frame_ptr else {
            return;
        };
        // SAFETY: ptr points to a live MAP_SHARED mapping of the memfd backing
        // this buffer, for exactly frame_len u32s.
        let pixels: &mut [u32] =
            unsafe { std::slice::from_raw_parts_mut(ptr as *mut u32, self.frame_len) };
        let Some(surface) = self.surface.as_ref() else {
            return;
        };

        for px in pixels.iter_mut() {
            *px = 0xFF00_0000;
        }
        // Sweeping marker: position wraps every 2s across the frame width.
        #[allow(clippy::cast_possible_truncation)]
        let elapsed_ms = u32::try_from(self.timer_start.elapsed().as_millis()).unwrap_or(u32::MAX);
        let x = (elapsed_ms % 2_000) * self.width / 2_000;
        const MARKER: u32 = 96;
        for dy in 0..MARKER {
            let y = self.height / 2 - MARKER / 2 + dy;
            if y >= self.height {
                break;
            }
            for dx in 0..MARKER {
                let px = x.saturating_add(dx);
                if px >= self.width {
                    break;
                }
                let idx = (y as usize) * (self.width as usize) + (px as usize);
                if idx < pixels.len() {
                    pixels[idx] = 0xFFFF_FFFF;
                }
            }
        }

        surface.attach(Some(buffer), 0, 0);
        surface.damage_buffer(0, 0, self.width as i32, self.height as i32);
        surface.commit();
        self.last_commit = Instant::now();
        if self.commit_count == 0 {
            eprintln!(
                "[fixture] TIMER FIRST COMMIT: {}x{}",
                self.width, self.height
            );
        }
        self.commit_count += 1;
    }

    /// Render one frame if dirty and commit.
    fn render_if_dirty(&mut self) {
        let dirty = self.shared.lock().unwrap().dirty;
        if !dirty {
            return;
        }
        // Throttle to ~30fps, but never skip the very first frame — without an
        // initial buffer the surface has no geometry and pointer hit-testing
        // (surface_under_at) will miss it.
        if self.commit_count > 0 && self.last_commit.elapsed() < Duration::from_millis(33) {
            return;
        }

        let (highlighted, banner) = {
            let st = self.shared.lock().unwrap();
            (st.highlighted, st.banner.clone())
        };

        let Some((buffer, _)) = self.frame.as_mut() else {
            return;
        };
        let Some(ptr) = self.frame_ptr else {
            return;
        };
        // SAFETY: ptr points to a live MAP_SHARED mapping of the memfd backing
        // this buffer, for exactly frame_len u32s. draw_frame writes within bounds.
        let pixels: &mut [u32] =
            unsafe { std::slice::from_raw_parts_mut(ptr as *mut u32, self.frame_len) };
        let Some(surface) = self.surface.as_ref() else {
            return;
        };

        renderer::draw_frame(pixels, self.width, self.height, highlighted, &banner);

        surface.attach(Some(buffer), 0, 0);
        surface.damage_buffer(0, 0, self.width as i32, self.height as i32);
        surface.commit();
        self.last_commit = Instant::now();
        if self.commit_count == 0 {
            eprintln!(
                "[fixture] FIRST COMMIT: {}x{} highlighted={:?} banner={:?}",
                self.width,
                self.height,
                highlighted,
                &banner[..banner.len().min(20)]
            );
        }
        self.commit_count += 1;

        self.shared.lock().unwrap().dirty = false;
    }
}

// ── Dispatch implementations ───────────────────────────────────────────────

impl Dispatch<WlRegistry, GlobalListContents> for App {
    fn event(
        _state: &mut Self,
        _registry: &WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
    }
}

impl Dispatch<XdgWmBase, ()> for App {
    fn event(
        _state: &mut Self,
        wm: &XdgWmBase,
        event: WmBaseEvent,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
        if let WmBaseEvent::Ping { serial } = event {
            wm.pong(serial);
        }
    }
}

impl Dispatch<XdgSurface, ()> for App {
    fn event(
        state: &mut Self,
        _surface: &XdgSurface,
        event: XdgSurfaceEvent,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
        if let XdgSurfaceEvent::Configure { serial } = event {
            eprintln!("[fixture] XDG_SURFACE CONFIGURE serial={serial}");
            state.configured = true;
            if let Some(xs) = state.xdg_surface.as_ref() {
                xs.ack_configure(serial);
            }
            state.mark_dirty(None, "configured".into());
        }
    }
}

impl Dispatch<XdgToplevel, ()> for App {
    fn event(
        _state: &mut Self,
        _toplevel: &XdgToplevel,
        _event: wayland_protocols::xdg::shell::client::xdg_toplevel::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
    }
}

impl Dispatch<WlSeat, ()> for App {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<App>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities } = event {
            let WEnum::Value(caps) = capabilities else {
                return;
            };
            eprintln!("[fixture] SEAT CAPABILITIES: {caps:?}");
            if caps.contains(Capability::Pointer) && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(qh, ()));
            }
            if caps.contains(Capability::Keyboard) && state.keyboard.is_none() {
                let kb = seat.get_keyboard(qh, ());
                state.keyboard = Some(kb);
            }
        }
    }
}

impl Dispatch<WlPointer, ()> for App {
    fn event(
        state: &mut Self,
        _pointer: &WlPointer,
        event: wl_pointer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface_x,
                surface_y,
                ..
            } => {
                eprintln!("[fixture] POINTER ENTER at ({surface_x:.0},{surface_y:.0})");
                let cell =
                    renderer::cell_at(fx(surface_x), fx(surface_y), state.width, state.height);
                state
                    .event_log
                    .log(&EventRecord::enter(surface_x, surface_y));
                state.mark_dirty(cell, format!("enter({surface_x:.0},{surface_y:.0})"));
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                let cell =
                    renderer::cell_at(fx(surface_x), fx(surface_y), state.width, state.height);
                state
                    .event_log
                    .log(&EventRecord::motion(surface_x, surface_y));
                state.mark_dirty(cell, format!("motion({surface_x:.0},{surface_y:.0})"));
            }
            wl_pointer::Event::Button {
                button,
                state: btn_state,
                ..
            } => {
                let cell =
                    renderer::cell_at(state.width / 2, state.height / 2, state.width, state.height);
                let pressed = matches!(btn_state, WEnum::Value(wl_pointer::ButtonState::Pressed));
                state.event_log.log(&EventRecord::button(button, pressed));
                let action = if pressed { "press" } else { "release" };
                state.mark_dirty(cell, format!("btn{button}{action}"));
            }
            wl_pointer::Event::Leave { .. } => {
                state.event_log.log(&EventRecord::leave());
            }
            other => {
                eprintln!("[fixture] POINTER event: {other:?}");
            }
        }
    }
}

impl Dispatch<WlKeyboard, ()> for App {
    fn event(
        state: &mut Self,
        _keyboard: &WlKeyboard,
        event: wl_keyboard::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
        // Log ALL keyboard events including raw discriminant.
        if let wl_keyboard::Event::Key {
            key,
            state: key_state,
            serial,
            ..
        } = event
        {
            let pressed = matches!(key_state, WEnum::Value(wl_keyboard::KeyState::Pressed));
            state.event_log.log(&EventRecord::key(key, pressed));
            let action = if pressed { "down" } else { "up" };
            state.mark_dirty(Some(0), format!("key{key}{action}"));
            // On key press, advertise the fixture clipboard text so e2e tests
            // can verify the clipboard round-trip (Wayland data device → lumen
            // broadcast → data channel). Harmless for other tests, which ignore
            // clipboard_update messages.
            if pressed {
                state.set_clipboard(serial);
            }
        }
    }
}

impl Dispatch<WlDataDeviceManager, ()> for App {
    fn event(
        _state: &mut Self,
        _mgr: &WlDataDeviceManager,
        _event: wayland_client::protocol::wl_data_device_manager::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
    }
}

impl Dispatch<WlDataDevice, ()> for App {
    fn event(
        state: &mut Self,
        _device: &WlDataDevice,
        event: wl_data_device::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
        // The fixture is only a clipboard *source*; we never receive offers or
        // selections from other clients in the e2e setup, so these events are
        // logged but otherwise ignored.
        match event {
            wl_data_device::Event::DataOffer { .. } => {
                eprintln!("[fixture] DATA_DEVICE data_offer (ignored)");
            }
            wl_data_device::Event::Selection { .. } => {
                eprintln!("[fixture] DATA_DEVICE selection changed");
            }
            other => {
                eprintln!("[fixture] DATA_DEVICE event: {other:?}");
            }
        }
        let _ = state;
    }
}

impl Dispatch<WlDataSource, String> for App {
    fn event(
        _state: &mut Self,
        _source: &WlDataSource,
        event: wl_data_source::Event,
        text: &String,
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
        // `Send` is the compositor asking us to serve the clipboard content:
        // write the advertised text into the provided pipe fd, then close it.
        if let wl_data_source::Event::Send { mime_type, fd } = event {
            use std::io::Write;
            let mut file = std::fs::File::from(fd);
            if let Err(e) = file.write_all(text.as_bytes()) {
                eprintln!("[fixture] clipboard write failed for {mime_type}: {e}");
            }
            // Dropping `file` closes the fd, signalling end-of-data to the reader.
        }
    }
}

impl Dispatch<WlDataOffer, ()> for App {
    fn event(
        _state: &mut Self,
        _offer: &WlDataOffer,
        event: wayland_client::protocol::wl_data_offer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
        eprintln!("[fixture] DATA_OFFER event: {event:?}");
    }
}

impl Dispatch<WlShm, ()> for App {
    fn event(
        _state: &mut Self,
        _shm: &WlShm,
        _event: wl_shm::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
    }
}

impl Dispatch<WlCompositor, ()> for App {
    fn event(
        _state: &mut Self,
        _c: &WlCompositor,
        _event: wl_compositor::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
    }
}

impl Dispatch<WlOutput, ()> for App {
    fn event(
        _state: &mut Self,
        _o: &WlOutput,
        _event: wayland_client::protocol::wl_output::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
    }
}

impl Dispatch<WlSurface, ()> for App {
    fn event(
        state: &mut Self,
        _surface: &WlSurface,
        _event: wl_surface::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
        // Redraw is driven by the main loop polling `render_if_dirty`.
        let _ = state;
    }
}

impl Dispatch<WlCallback, ()> for App {
    fn event(
        _state: &mut Self,
        _cb: &WlCallback,
        _event: wayland_client::protocol::wl_callback::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
    }
}

impl Dispatch<WlBuffer, ()> for App {
    fn event(
        _state: &mut Self,
        _b: &WlBuffer,
        _event: wayland_client::protocol::wl_buffer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
    }
}

impl Dispatch<wayland_client::protocol::wl_shm_pool::WlShmPool, ()> for App {
    fn event(
        _state: &mut Self,
        _p: &wayland_client::protocol::wl_shm_pool::WlShmPool,
        _event: wayland_client::protocol::wl_shm_pool::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
    }
}

/// Create an anonymous shared-memory file descriptor of `size` bytes.
fn memfd(size: usize) -> IoResult<OwnedFd> {
    let name = std::ffi::CString::new("lumen-e2e-fixture").unwrap();
    // SAFETY: memfd_create is a simple syscall; flags are valid constants.
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: fd is valid and owned by us now.
    use std::os::fd::FromRawFd;
    let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
    // Set size (ftruncate on memfd).
    let ret = unsafe { libc::ftruncate(std::os::fd::AsRawFd::as_raw_fd(&owned), size as i64) };
    if ret < 0 {
        return Err(Error::last_os_error());
    }
    Ok(owned)
}

/// Run the fixture until the connection drops or the safety timeout elapses.
pub fn run(
    width: u32,
    height: u32,
    events_path: &std::path::Path,
    timer_mode: bool,
) -> IoResult<()> {
    let conn = Connection::connect_to_env().map_err(|e| Error::other(e.to_string()))?;
    let (globals, mut queue) =
        registry_queue_init::<App>(&conn).map_err(|e| Error::other(e.to_string()))?;
    let qh = queue.handle();

    let mut app = App::new(width, height, events_path);
    app.timer_mode = timer_mode;
    if timer_mode {
        app.timer_start = Instant::now();
    }

    // Bind required globals.
    let compositor: WlCompositor = globals
        .bind(&qh, 4..=6, ())
        .map_err(|e| Error::other(e.to_string()))?;
    let shm: WlShm = globals
        .bind(&qh, 1..=1, ())
        .map_err(|e| Error::other(e.to_string()))?;
    let seat: WlSeat = globals
        .bind(&qh, 5..=9, ())
        .map_err(|e| Error::other(e.to_string()))?;
    app.wm_base = Some(
        globals
            .bind(&qh, 2..=5, ())
            .map_err(|e| Error::other(e.to_string()))?,
    );

    // Bind the data-device manager and create a data device for clipboard.
    // Stash the queue handle so dispatch callbacks can create data sources.
    app.qh_ref = Some(qh.clone());
    let manager: Result<WlDataDeviceManager, _> = globals.bind(&qh, 3..=3, ());
    match manager {
        Ok(manager) => {
            app.data_device_manager = Some(manager.clone());
            app.data_device = Some(manager.get_data_device(&seat, &qh, ()));
        }
        Err(e) => {
            eprintln!("[fixture] wl_data_device_manager unavailable — clipboard disabled: {e}");
        }
    }

    // Create shm pool with a memfd.
    let size = (width as usize) * (height as usize) * 4;
    let fd = memfd(size)?;
    app.shm_fd = Some(fd.try_clone()?);
    let fd_borrow: BorrowedFd<'_> = app.shm_fd.as_ref().unwrap().as_fd();
    app.shm_pool =
        Some(shm.create_pool(fd_borrow, i32::try_from(size).unwrap_or(i32::MAX), &qh, ()));

    // Create surface and xdg shell.
    let surface = compositor.create_surface(&qh, ());
    app.surface = Some(surface.clone());

    let wm_base = app.wm_base.as_ref().unwrap().clone();
    let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
    app.xdg_surface = Some(xdg_surface.clone());
    let toplevel = xdg_surface.get_toplevel(&qh, ());
    toplevel.set_title("lumen-e2e-fixture".into());
    toplevel.set_app_id("lumen-e2e-fixture".into());
    app.toplevel = Some(toplevel);

    // Initial commit + roundtrip to get configure.
    surface.commit();
    queue
        .roundtrip(&mut app)
        .map_err(|e| Error::other(e.to_string()))?;

    // Wait for configure (with timeout).
    let configure_deadline = Instant::now() + Duration::from_secs(5);
    while !app.configured && Instant::now() < configure_deadline {
        queue
            .blocking_dispatch(&mut app)
            .map_err(|e| Error::other(e.to_string()))?;
        if app.frame.is_none() && app.shm_pool.is_some() {
            let _ = app.ensure_frame(&qh);
        }
    }

    if !app.configured {
        return Err(Error::new(ErrorKind::TimedOut, "surface never configured"));
    }

    // Ensure frame buffer exists.
    if app.frame.is_none() {
        app.ensure_frame(&qh)?;
    }

    // Main loop: dispatch events + render until timeout or disconnect.
    // The safety cap defaults to 300s but can be overridden via the
    // LUMEN_E2E_FIXTURE_TIMEOUT_SECS environment variable (0 = no cap).
    let start = Instant::now();
    let timeout_secs: u64 = std::env::var("LUMEN_E2E_FIXTURE_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300);
    if app.timer_mode {
        // Timer mode: poll the Wayland fd with a short timeout so we wake up
        // regularly to render a fresh animation frame, even with no input events.
        // This gives a continuous stream of frames for jitter measurement.
        let mut timer_tick = Instant::now();
        let tick_interval = Duration::from_millis(33); // ~30 fps
        loop {
            if timeout_secs > 0 && start.elapsed().as_secs() >= timeout_secs {
                break;
            }
            // Render a fresh animation frame on each tick, then flush so the
            // commit is actually sent to the compositor (commit() alone only
            // queues it; without a flush the server never sees the new buffer).
            if timer_tick.elapsed() >= tick_interval {
                app.render_timer_frame();
                let _ = queue.flush();
                timer_tick = Instant::now();
            }
            // Poll the Wayland fd with a short timeout; dispatch any events.
            let fd = queue.as_fd();
            use std::os::fd::AsRawFd;
            let mut pfd = libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: pfd is a valid stack-allocated pollfd; timeout is 5ms.
            let ret = unsafe { libc::poll(&mut pfd, 1, 5) };
            if ret < 0 {
                eprintln!("[fixture] poll error");
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            if ret > 0 {
                // Flush pending writes, then dispatch incoming events.
                let _ = queue.flush();
                if let Err(e) = queue.blocking_dispatch(&mut app) {
                    eprintln!("[fixture] dispatch error: {e}");
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
        return Ok(());
    }

    loop {
        if timeout_secs > 0 && start.elapsed().as_secs() >= timeout_secs {
            break;
        }
        // Render BEFORE dispatching so the initial frame is committed even if
        // no events ever arrive (blocking_dispatch would otherwise block forever
        // before we got a chance to draw).
        app.render_if_dirty();
        match queue.blocking_dispatch(&mut app) {
            Ok(n) => {
                if n == 0 {
                    // No events dispatched and blocking_read returned immediately —
                    // likely the connection is dead. Sleep to avoid busy-looping.
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            Err(e) => {
                eprintln!("[fixture] dispatch error: {e}");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fx_clamps_negative_to_zero() {
        assert_eq!(fx(-1.0), 0);
        assert_eq!(fx(-1000.5), 0);
    }

    #[test]
    fn fx_truncates_toward_zero() {
        assert_eq!(fx(10.9), 10);
        assert_eq!(fx(0.99), 0);
    }

    #[test]
    fn fx_clamps_oversized_to_u32_max() {
        assert_eq!(fx(f64::from(u32::MAX) + 1.0), u32::MAX);
        assert_eq!(fx(1e20), u32::MAX);
    }

    #[test]
    fn fx_passes_through_valid_range() {
        assert_eq!(fx(0.0), 0);
        assert_eq!(fx(f64::from(u32::MAX)), u32::MAX);
        assert_eq!(fx(1920.0), 1920);
    }
}
