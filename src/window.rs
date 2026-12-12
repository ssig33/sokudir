//! The Wayland side: one window drawn into shared memory, keyboard, pointer, input method and
//! clipboard.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

use kbvm::lookup::LookupTable;
use kbvm::{Components, GroupIndex, Keycode, ModifierMask, xkb};
use wayland_client::backend::ObjectId;
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer::{self, WlBuffer},
    wl_callback::{self, WlCallback},
    wl_compositor::WlCompositor,
    wl_data_device::{self, WlDataDevice},
    wl_data_device_manager::WlDataDeviceManager,
    wl_data_offer::{self, WlDataOffer},
    wl_data_source::{self, WlDataSource},
    wl_keyboard::{self, WlKeyboard},
    wl_pointer::{self, WlPointer},
    wl_registry::WlRegistry,
    wl_seat::{self, WlSeat},
    wl_shm::{self, WlShm},
    wl_shm_pool::WlShmPool,
    wl_surface::{self, WlSurface},
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1::{Shape, WpCursorShapeDeviceV1},
    wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::wp::text_input::zv3::client::{
    zwp_text_input_manager_v3::ZwpTextInputManagerV3,
    zwp_text_input_v3::{self, ContentHint, ContentPurpose, ZwpTextInputV3},
};
use wayland_protocols::wp::viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
    zxdg_toplevel_decoration_v1::{Mode as Decoration, ZxdgToplevelDecorationV1},
};
use wayland_protocols::xdg::shell::client::{
    xdg_surface::{self, XdgSurface},
    xdg_toplevel::{self, XdgToplevel},
    xdg_wm_base::{self, XdgWmBase},
};

use crate::app::{App, Clip, Key, Mode, Prompt, Request};
use crate::bus::{Msg, Rx, Tx};
use crate::loc::Loc;
use crate::perf;
use crate::text::Text;
use crate::ui::{self, Metrics, Theme};

/// How long a key press may wait for the directory it opened, so that the next frame and the
/// next key already see it.
const PATIENCE: Duration = Duration::from_millis(8);
const ROWS_PER_NOTCH: i32 = 3;

const URI_LIST: &str = "text/uri-list";
const GNOME_FILES: &str = "x-special/gnome-copied-files";
const PLAIN: &str = "text/plain;charset=utf-8";

pub struct Window {
    pub app: App,
    text: Text,
    theme: &'static Theme,
    font_size: f32,
    tx: Tx,
    qh: QueueHandle<Window>,

    surface: WlSurface,
    shm: WlShm,
    viewport: Option<WpViewport>,
    toplevel: XdgToplevel,
    title: String,
    /// Logical size, and scale in 120ths.
    size: (i32, i32),
    scale: u32,
    metrics: Option<Metrics>,
    configured: bool,
    dirty: bool,
    frame_pending: bool,
    buffers: Vec<Buffer>,
    shown: Vec<(i32, i32, u64)>,
    quit: bool,

    keyboard: Option<WlKeyboard>,
    keymap: Option<LookupTable>,
    mods: Components,
    keys: Vec<Key>,
    repeat_rate: (u32, u32),
    repeating: Option<(u32, Instant)>,
    serial: u32,

    pointer: (f64, f64),
    wheel: f64,
    wheel_notches: i32,
    last_click: Option<(Instant, usize)>,
    cursor_shapes: Option<WpCursorShapeManagerV1>,
    mouse: Option<(WlPointer, Option<WpCursorShapeDeviceV1>)>,

    text_input: Option<ZwpTextInputV3>,
    ime_here: bool,
    ime_on: bool,
    ime_next: ImeNext,
    caret: ui::Caret,

    data_manager: Option<WlDataDeviceManager>,
    data_device: Option<WlDataDevice>,
    source: Option<WlDataSource>,
    offers: HashMap<ObjectId, Vec<String>>,
    selection: Option<WlDataOffer>,
}

/// What the input method sent since its last `done`.
#[derive(Default)]
struct ImeNext {
    preedit: String,
    commit: String,
    delete: (usize, usize),
}

struct Buffer {
    wl: WlBuffer,
    px: *mut u32,
    len: usize,
    size: (i32, i32),
    busy: bool,
    strips: Vec<(i32, i32, u64)>,
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.wl.destroy();
        unsafe { libc::munmap(self.px.cast(), self.len * 4) };
    }
}

pub struct Display {
    conn: Connection,
    globals: GlobalList,
    queue: EventQueue<Window>,
}

impl Display {
    pub fn connect() -> Result<Display, String> {
        let conn = Connection::connect_to_env().map_err(|e| format!("cannot connect to a Wayland compositor: {e}"))?;
        let (globals, queue) = registry_queue_init(&conn).map_err(|e| e.to_string())?;
        Ok(Display { conn, globals, queue })
    }
}

impl Window {
    /// Shows the window and runs until it is closed. Returns the app, whose jobs may go on.
    pub fn run(
        display: Display,
        app: App,
        text: Text,
        theme: &'static Theme,
        font_size: f32,
        tx: Tx,
        rx: Rx,
    ) -> Result<App, String> {
        let Display { conn, globals, mut queue } = display;
        let qh = queue.handle();
        let need = |name: &str, e: wayland_client::globals::BindError| format!("the compositor lacks {name}: {e}");
        let compositor: WlCompositor = globals.bind(&qh, 4..=6, ()).map_err(|e| need("wl_compositor", e))?;
        let shm: WlShm = globals.bind(&qh, 1..=1, ()).map_err(|e| need("wl_shm", e))?;
        let shell: XdgWmBase = globals.bind(&qh, 1..=6, ()).map_err(|e| need("xdg_wm_base", e))?;
        let seat: Option<WlSeat> = globals.bind(&qh, 5..=9, ()).ok();
        let data_manager: Option<WlDataDeviceManager> = globals.bind(&qh, 3..=3, ()).ok();
        let text_inputs: Option<ZwpTextInputManagerV3> = globals.bind(&qh, 1..=1, ()).ok();
        let viewporter: Option<WpViewporter> = globals.bind(&qh, 1..=1, ()).ok();
        let fractional: Option<WpFractionalScaleManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
        let cursor_shapes: Option<WpCursorShapeManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
        let decorations: Option<ZxdgDecorationManagerV1> = globals.bind(&qh, 1..=1, ()).ok();

        let surface = compositor.create_surface(&qh, ());
        let viewport = match (&viewporter, &fractional) {
            (Some(v), Some(f)) => {
                f.get_fractional_scale(&surface, &qh, ());
                Some(v.get_viewport(&surface, &qh, ()))
            }
            _ => None,
        };
        let xdg_surface = shell.get_xdg_surface(&surface, &qh, ());
        let toplevel = xdg_surface.get_toplevel(&qh, ());
        toplevel.set_app_id("sokudir".into());
        if let Some(d) = &decorations {
            d.get_toplevel_decoration(&toplevel, &qh, ()).set_mode(Decoration::ServerSide);
        }
        surface.commit();

        let mut win = Window {
            app,
            text,
            theme,
            font_size,
            tx,
            data_device: seat.as_ref().zip(data_manager.as_ref()).map(|(s, m)| m.get_data_device(s, &qh, ())),
            text_input: seat.as_ref().zip(text_inputs.as_ref()).map(|(s, m)| m.get_text_input(s, &qh, ())),
            qh,
            surface,
            shm,
            viewport,
            toplevel,
            title: String::new(),
            size: (1000, 680),
            scale: 120,
            metrics: None,
            configured: false,
            dirty: true,
            frame_pending: false,
            buffers: vec![],
            shown: vec![],
            quit: false,
            keyboard: None,
            keymap: None,
            mods: Components::default(),
            keys: vec![],
            repeat_rate: (25, 600),
            repeating: None,
            serial: 0,
            pointer: (0.0, 0.0),
            wheel: 0.0,
            wheel_notches: 0,
            last_click: None,
            cursor_shapes,
            mouse: None,
            ime_here: false,
            ime_on: false,
            ime_next: ImeNext::default(),
            caret: None,
            data_manager,
            source: None,
            offers: HashMap::new(),
            selection: None,
        };
        win.main_loop(&conn, &mut queue, &rx)?;
        win.toplevel.destroy();
        xdg_surface.destroy();
        win.surface.destroy();
        let _ = conn.flush();
        Ok(win.app)
    }

    fn main_loop(&mut self, conn: &Connection, queue: &mut EventQueue<Window>, rx: &Rx) -> Result<(), String> {
        let lost = |e: &dyn std::fmt::Display| format!("lost the Wayland connection: {e}");
        loop {
            queue.dispatch_pending(self).map_err(|e| lost(&e))?;
            self.repeat();
            for key in std::mem::take(&mut self.keys) {
                self.app.key(key);
                self.wait_for_listing(rx);
                self.requests();
                self.dirty = true;
            }
            for msg in rx.drain() {
                self.app.handle(msg);
                self.dirty = true;
            }
            if self.app.deadline().is_some_and(|d| d <= Instant::now()) {
                self.app.tick();
                self.dirty = true;
            }
            self.dirty |= !self.app.jobs.is_empty();
            self.requests();
            if self.quit {
                return Ok(());
            }
            self.wait_for_listing(rx);
            self.draw();
            self.update_ime();
            conn.flush().map_err(|e| lost(&e))?;

            let Some(guard) = queue.prepare_read() else { continue };
            let next = [self.app.deadline(), self.repeating.map(|r| r.1)].into_iter().flatten().min();
            let timeout = next.map_or(-1, |t| {
                let left = t.saturating_duration_since(Instant::now());
                left.as_micros().div_ceil(1000) as i32
            });
            let poll = |fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            let mut fds = [poll(guard.connection_fd().as_raw_fd()), poll(rx.fd()), poll(self.app.inotify_fd())];
            unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as u64, timeout) };
            if fds[0].revents != 0 {
                match guard.read() {
                    Ok(_) => {}
                    Err(wayland_client::backend::WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    }
                    Err(e) => return Err(lost(&e)),
                }
            } else {
                drop(guard);
            }
            if fds[2].revents != 0 {
                self.app.inotify_ready();
            }
        }
    }

    /// Gives a directory that is being opened a moment to arrive.
    fn wait_for_listing(&mut self, rx: &Rx) {
        let until = self.app.load_started() + PATIENCE;
        while self.app.loading {
            let left = until.saturating_duration_since(Instant::now());
            match rx.wait(left) {
                Ok(msg) => self.app.handle(msg),
                Err(_) => return,
            }
            self.dirty = true;
        }
    }

    fn requests(&mut self) {
        for r in std::mem::take(&mut self.app.requests) {
            match r {
                Request::Quit => self.quit = true,
                Request::OfferClip => self.offer_clip(),
                Request::ReadClipboard => self.read_clipboard(),
            }
        }
    }

    // ---- drawing ----

    fn draw(&mut self) {
        if !self.dirty || !self.configured || self.frame_pending {
            return;
        }
        let span = perf::span("frame");
        let scale = self.scale as f32 / 120.0;
        let px = |v: i32| ((v * self.scale as i32 + 60) / 120).max(1);
        let (width, height) = (px(self.size.0), px(self.size.1));
        let metrics = match self.metrics {
            Some(m) if (m.width, m.height) == (width, height) => m,
            _ => {
                self.text.set_size(self.font_size * scale);
                let m = Metrics::new(width, height, scale, &mut self.text);
                self.metrics = Some(m);
                self.app.rows = m.rows();
                self.app.scroll();
                m
            }
        };
        self.app.want_meta();
        let title = crate::text::printable(self.app.loc.display().as_bytes());
        if title != self.title {
            self.toplevel.set_title(title.clone());
            self.title = title;
        }
        let (strips, caret) = ui::compose(&self.app, self.theme, &metrics, &mut self.text);
        self.caret = caret;
        let wanted: Vec<_> = strips.iter().map(|s| (s.y, s.h, s.digest())).collect();
        self.buffers.retain(|b| b.busy || b.size == (width, height));
        if wanted == self.shown {
            self.dirty = false;
            return;
        }
        let free = self.buffers.iter().position(|b| !b.busy && b.size == (width, height));
        let i = match free {
            Some(i) => i,
            // The compositor gives one back soon.
            None if self.buffers.len() >= 4 => return,
            None => match self.new_buffer(width, height) {
                Ok(b) => {
                    self.buffers.push(b);
                    self.buffers.len() - 1
                }
                Err(e) => {
                    eprintln!("sokudir: cannot allocate a buffer: {e}");
                    return;
                }
            },
        };
        let buffer = &mut self.buffers[i];
        let pixels = unsafe { std::slice::from_raw_parts_mut(buffer.px, buffer.len) };
        for (n, strip) in strips.iter().enumerate() {
            if buffer.strips.get(n) != Some(&wanted[n]) {
                let from = (strip.y * width) as usize;
                let part = &mut pixels[from..from + (strip.h * width) as usize];
                ui::paint(strip, part, width, metrics.row, &mut self.text);
            }
            if self.shown.get(n) != Some(&wanted[n]) {
                self.surface.damage_buffer(0, strip.y, width, strip.h);
            }
        }
        buffer.strips.clone_from(&wanted);
        buffer.busy = true;
        self.shown = wanted;
        self.surface.attach(Some(&buffer.wl), 0, 0);
        match &self.viewport {
            Some(v) => v.set_destination(self.size.0, self.size.1),
            None => self.surface.set_buffer_scale(self.scale as i32 / 120),
        }
        self.surface.frame(&self.qh, ());
        self.surface.commit();
        self.frame_pending = true;
        self.dirty = false;
        drop(span);
        perf::first_frame(self.app.complete);
    }

    fn new_buffer(&self, width: i32, height: i32) -> std::io::Result<Buffer> {
        let len = (width * height) as usize;
        let bytes = len * 4;
        unsafe {
            let fd = libc::memfd_create(c"sokudir".as_ptr(), libc::MFD_CLOEXEC);
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let fd = OwnedFd::from_raw_fd(fd);
            if libc::ftruncate(fd.as_raw_fd(), bytes as i64) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let access = libc::PROT_READ | libc::PROT_WRITE;
            let px = libc::mmap(std::ptr::null_mut(), bytes, access, libc::MAP_SHARED, fd.as_raw_fd(), 0);
            if px == libc::MAP_FAILED {
                return Err(std::io::Error::last_os_error());
            }
            let pool = self.shm.create_pool(fd.as_fd(), bytes as i32, &self.qh, ());
            let wl = pool.create_buffer(0, width, height, width * 4, wl_shm::Format::Xrgb8888, &self.qh, ());
            pool.destroy();
            Ok(Buffer { wl, px: px.cast(), len, size: (width, height), busy: false, strips: vec![] })
        }
    }

    // ---- keyboard ----

    fn press(&mut self, code: u32) {
        let Some(key) = self.translate(code) else { return };
        self.keys.push(key);
        let (rate, delay) = self.repeat_rate;
        let repeats = self.keymap.as_ref().is_some_and(|k| k.repeats(Keycode::from_evdev(code)));
        if rate > 0 && repeats {
            self.repeating = Some((code, Instant::now() + Duration::from_millis(delay as u64)));
        }
    }

    fn repeat(&mut self) {
        let Some((code, at)) = self.repeating else { return };
        let now = Instant::now();
        // While a frame is on its way, more repeats would only pile up.
        if at > now || self.frame_pending && self.dirty {
            return;
        }
        if let Some(key) = self.translate(code) {
            self.keys.push(key);
        }
        self.repeating = Some((code, now + Duration::from_micros(1_000_000 / self.repeat_rate.0 as u64)));
    }

    fn translate(&self, code: u32) -> Option<Key> {
        let mods = self.mods.mods;
        if mods.contains(ModifierMask::MOD1) || mods.contains(ModifierMask::MOD4) {
            return None;
        }
        let ctrl = mods.contains(ModifierMask::CONTROL);
        let plain = ModifierMask(mods.0 & !ModifierMask::CONTROL.0);
        let sym = self.keymap.as_ref()?.lookup(self.mods.group, plain, Keycode::from_evdev(code)).into_iter().next()?;
        // X11 keysym numbers, the keypad ones second.
        Some(match sym.keysym().0 {
            0xff0d | 0xff8d => Key::Enter,
            0xff1b => Key::Esc,
            0xff09 | 0xfe20 => Key::Tab,
            0xff08 => Key::Backspace,
            0xffff | 0xff9f => Key::Delete,
            0xff50 | 0xff95 => Key::Home,
            0xff51 | 0xff96 => Key::Left,
            0xff52 | 0xff97 => Key::Up,
            0xff53 | 0xff98 => Key::Right,
            0xff54 | 0xff99 => Key::Down,
            0xff55 | 0xff9a => Key::PageUp,
            0xff56 | 0xff9b => Key::PageDown,
            0xff57 | 0xff9c => Key::End,
            0xffbe => Key::F1,
            _ => match sym.char().filter(|c| !c.is_control())? {
                '[' if ctrl => Key::Esc,
                c if ctrl => Key::Ctrl(c.to_ascii_lowercase()),
                c => Key::Char(c),
            },
        })
    }

    // ---- input method ----

    /// The input method is on only while there is a line to type into, so that it never eats
    /// the keys of normal mode.
    fn update_ime(&mut self) {
        let Some(input) = &self.text_input else { return };
        let secret = matches!(self.app.mode, Mode::Prompt(Prompt::Password(..), _));
        let typing = self.ime_here && self.app.typing() && !secret;
        if typing != self.ime_on {
            self.ime_on = typing;
            if typing {
                input.enable();
                input.set_content_type(ContentHint::None, ContentPurpose::Normal);
            } else {
                input.disable();
                self.ime_next = ImeNext::default();
            }
            self.set_ime_caret();
            self.text_input.as_ref().unwrap().commit();
        }
    }

    fn set_ime_caret(&self) {
        if let (Some(input), Some((x, y, h))) = (&self.text_input, self.caret) {
            let logical = |v: i32| v * 120 / self.scale as i32;
            input.set_cursor_rectangle(logical(x), logical(y), 1, logical(h));
        }
    }

    fn ime_done(&mut self) {
        let next = std::mem::take(&mut self.ime_next);
        if !self.ime_on {
            return;
        }
        if next.delete != (0, 0)
            && let Some(line) = self.app.line()
        {
            line.delete_around(next.delete.0, next.delete.1);
            self.app.edited();
        }
        if !next.commit.is_empty() {
            self.app.insert(&next.commit);
        }
        if let Some(line) = self.app.line() {
            line.preedit = next.preedit;
        }
        self.dirty = true;
    }

    // ---- clipboard ----

    fn offer_clip(&mut self) {
        let (Some(manager), Some(device)) = (&self.data_manager, &self.data_device) else { return };
        let source = manager.create_data_source(&self.qh, ());
        let types: &[&str] = match self.app.clip {
            Some(Clip::Files { .. }) => &[GNOME_FILES, URI_LIST, PLAIN, "UTF8_STRING"],
            _ => &[PLAIN, "UTF8_STRING", "text/plain"],
        };
        types.iter().for_each(|t| source.offer((*t).into()));
        device.set_selection(Some(&source), self.serial);
        if let Some(old) = self.source.replace(source) {
            old.destroy();
        }
    }

    fn send_clip(&self, kind: &str, fd: OwnedFd) {
        let text = match &self.app.clip {
            None => String::new(),
            Some(Clip::Text(t)) => t.clone(),
            Some(Clip::Files { locs, cut }) => {
                let lines = |f: fn(&Loc) -> String| locs.iter().map(f).collect::<Vec<_>>();
                match kind {
                    GNOME_FILES => format!("{}\n{}", if *cut { "cut" } else { "copy" }, lines(Loc::uri).join("\n")),
                    URI_LIST => lines(Loc::uri).join("\r\n") + "\r\n",
                    _ => lines(Loc::display).join("\n"),
                }
            }
        };
        std::thread::spawn(move || File::from(fd).write_all(text.as_bytes()));
    }

    fn read_clipboard(&mut self) {
        let types = self.selection.as_ref().and_then(|o| self.offers.get(&o.id()));
        let kind = types.and_then(|t| [GNOME_FILES, URI_LIST].into_iter().find(|k| t.iter().any(|t| t == k)));
        let (Some(offer), Some(kind)) = (&self.selection, kind) else {
            return self.app.handle(Msg::Pasted(String::new()));
        };
        let Ok((mut reader, writer)) = std::io::pipe() else { return };
        offer.receive(kind.into(), writer.as_fd());
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let mut data = vec![];
            let _ = reader.read_to_end(&mut data);
            tx.send(Msg::Pasted(String::from_utf8_lossy(&data).into_owned()));
        });
    }

    // ---- pointer ----

    fn row_under_pointer(&self) -> Option<usize> {
        let y = self.pointer.1 * self.scale as f64 / 120.0;
        let row = self.metrics.as_ref()?.row_at(y)? + self.app.top;
        (row < self.app.view.len()).then_some(row)
    }

    fn click(&mut self, button: u32) {
        self.dirty = true;
        // Button numbers from linux/input-event-codes.h: left, back, forward, side, extra.
        match button {
            0x110 => {}
            0x116 | 0x113 => return self.app.key(Key::Ctrl('o')),
            0x115 | 0x114 => return self.app.key(Key::Ctrl('i')),
            _ => return,
        }
        let Some(row) = self.row_under_pointer() else { return };
        let now = Instant::now();
        let double = self.last_click.is_some_and(|(t, r)| r == row && now - t < Duration::from_millis(400));
        self.last_click = (!double).then_some((now, row));
        let mods = self.mods.mods;
        let (shift, ctrl) = (mods.contains(ModifierMask::SHIFT), mods.contains(ModifierMask::CONTROL));
        self.app.click(row, double, shift, ctrl);
    }

    fn scroll_frame(&mut self) {
        let rows = if self.wheel_notches != 0 {
            self.wheel = 0.0;
            let rows = self.wheel_notches * ROWS_PER_NOTCH / 120;
            self.wheel_notches -= rows * 120 / ROWS_PER_NOTCH;
            rows
        } else {
            let row = self.metrics.as_ref().map_or(20.0, |m| m.row as f64) * 120.0 / self.scale as f64;
            let rows = (self.wheel / row).trunc();
            self.wheel -= rows * row;
            rows as i32
        };
        if rows != 0 {
            self.app.wheel(rows as isize);
            self.dirty = true;
        }
    }
}

// ---- events ----

impl Dispatch<WlRegistry, GlobalListContents> for Window {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

macro_rules! events {
    ($interface:ty, |$win:ident, $proxy:ident, $event:ident, $qh:ident| $body:block) => {
        impl Dispatch<$interface, ()> for Window {
            fn event(
                $win: &mut Self,
                $proxy: &$interface,
                $event: <$interface as Proxy>::Event,
                _: &(),
                _: &Connection,
                $qh: &QueueHandle<Self>,
            ) $body
        }
    };
}

delegate_noop!(Window: WlCompositor);
delegate_noop!(Window: ignore WlShm);
delegate_noop!(Window: WlShmPool);
delegate_noop!(Window: WlDataDeviceManager);
delegate_noop!(Window: WpViewporter);
delegate_noop!(Window: WpViewport);
delegate_noop!(Window: WpFractionalScaleManagerV1);
delegate_noop!(Window: WpCursorShapeManagerV1);
delegate_noop!(Window: WpCursorShapeDeviceV1);
delegate_noop!(Window: ZwpTextInputManagerV3);
delegate_noop!(Window: ZxdgDecorationManagerV1);
delegate_noop!(Window: ignore ZxdgToplevelDecorationV1);

events!(XdgWmBase, |_win, shell, event, _qh| {
    if let xdg_wm_base::Event::Ping { serial } = event {
        shell.pong(serial);
    }
});

events!(XdgSurface, |win, surface, event, _qh| {
    if let xdg_surface::Event::Configure { serial } = event {
        surface.ack_configure(serial);
        win.configured = true;
        win.dirty = true;
    }
});

events!(XdgToplevel, |win, _toplevel, event, _qh| {
    match event {
        xdg_toplevel::Event::Configure { width, height, .. } if width > 0 && height > 0 => win.size = (width, height),
        xdg_toplevel::Event::Close => win.quit = true,
        _ => {}
    }
});

events!(WlSurface, |win, _surface, event, _qh| {
    if let (wl_surface::Event::PreferredBufferScale { factor }, None) = (event, &win.viewport) {
        win.scale = factor as u32 * 120;
        win.metrics = None;
        win.dirty = true;
    }
});

events!(WpFractionalScaleV1, |win, _scale, event, _qh| {
    if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
        win.scale = scale;
        win.metrics = None;
        win.dirty = true;
    }
});

events!(WlCallback, |win, _callback, event, _qh| {
    if let wl_callback::Event::Done { .. } = event {
        win.frame_pending = false;
    }
});

events!(WlBuffer, |win, buffer, event, _qh| {
    if let wl_buffer::Event::Release = event {
        win.buffers.iter_mut().filter(|b| b.wl == *buffer).for_each(|b| b.busy = false);
    }
});

events!(WlSeat, |win, seat, event, qh| {
    // Keyboards and pointers come and go.
    if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(c) } = event {
        if !c.contains(wl_seat::Capability::Keyboard) {
            win.repeating = None;
            if let Some(k) = win.keyboard.take() {
                k.release();
            }
        } else if win.keyboard.is_none() {
            win.keyboard = Some(seat.get_keyboard(qh, ()));
        }
        if !c.contains(wl_seat::Capability::Pointer) {
            if let Some((pointer, shape)) = win.mouse.take() {
                shape.inspect(WpCursorShapeDeviceV1::destroy);
                pointer.release();
            }
        } else if win.mouse.is_none() {
            let pointer = seat.get_pointer(qh, ());
            let shape = win.cursor_shapes.as_ref().map(|m| m.get_pointer(&pointer, qh, ()));
            win.mouse = Some((pointer, shape));
        }
    }
});

events!(WlKeyboard, |win, _keyboard, event, _qh| {
    use wl_keyboard::{Event, KeyState, KeymapFormat};
    match event {
        Event::Keymap { format: WEnum::Value(KeymapFormat::XkbV1), fd, size } => {
            let _span = perf::span("keymap");
            let mut data = vec![0; size as usize];
            let read = std::os::unix::fs::FileExt::read_exact_at(&File::from(fd), &mut data, 0);
            while data.last() == Some(&0) {
                data.pop();
            }
            let mut builder = xkb::Context::builder();
            builder.enable_default_includes(false);
            builder.enable_environment(false);
            match read.is_ok().then(|| builder.build().keymap_from_bytes(Vec::new(), None, &data)) {
                Some(Ok(map)) => win.keymap = Some(map.to_builder().build_lookup_table()),
                _ => eprintln!("sokudir: cannot read the keymap"),
            }
        }
        Event::Modifiers { mods_depressed, mods_latched, mods_locked, group, .. } => {
            win.mods.mods_pressed = ModifierMask(mods_depressed);
            win.mods.mods_latched = ModifierMask(mods_latched);
            win.mods.mods_locked = ModifierMask(mods_locked);
            win.mods.group_locked = GroupIndex(group);
            win.mods.update_effective();
        }
        Event::Key { serial, key, state, .. } => {
            win.serial = serial;
            match state {
                WEnum::Value(KeyState::Pressed) => win.press(key),
                _ if win.repeating.is_some_and(|r| r.0 == key) => win.repeating = None,
                _ => {}
            }
        }
        Event::RepeatInfo { rate, delay } => win.repeat_rate = (rate.max(0) as u32, delay.max(0) as u32),
        Event::Leave { .. } => win.repeating = None,
        _ => {}
    }
});

events!(WlPointer, |win, _pointer, event, _qh| {
    use wl_pointer::{Axis, ButtonState, Event};
    match event {
        Event::Enter { serial, surface_x, surface_y, .. } => {
            win.pointer = (surface_x, surface_y);
            if let Some((_, Some(c))) = &win.mouse {
                c.set_shape(serial, Shape::Default);
            }
        }
        Event::Motion { surface_x, surface_y, .. } => win.pointer = (surface_x, surface_y),
        Event::Button { button, state: WEnum::Value(ButtonState::Pressed), serial, .. } => {
            win.serial = serial;
            win.click(button);
        }
        Event::Axis { axis: WEnum::Value(Axis::VerticalScroll), value, .. } => win.wheel += value,
        Event::AxisDiscrete { axis: WEnum::Value(Axis::VerticalScroll), discrete } => {
            win.wheel_notches += discrete * 120;
        }
        Event::AxisValue120 { axis: WEnum::Value(Axis::VerticalScroll), value120 } => win.wheel_notches += value120,
        Event::AxisStop { .. } => win.wheel = 0.0,
        Event::Frame => win.scroll_frame(),
        _ => {}
    }
});

events!(ZwpTextInputV3, |win, _input, event, _qh| {
    use zwp_text_input_v3::Event;
    match event {
        Event::Enter { .. } => win.ime_here = true,
        Event::Leave { .. } => {
            win.ime_here = false;
            if let Some(line) = win.app.line() {
                line.preedit.clear();
            }
            win.dirty = true;
        }
        Event::PreeditString { text, .. } => win.ime_next.preedit = text.unwrap_or_default(),
        Event::CommitString { text } => win.ime_next.commit = text.unwrap_or_default(),
        Event::DeleteSurroundingText { before_length, after_length } => {
            win.ime_next.delete = (before_length as usize, after_length as usize);
        }
        Event::Done { .. } => win.ime_done(),
        _ => {}
    }
});

impl Dispatch<WlDataDevice, ()> for Window {
    fn event(
        win: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::DataOffer { id } => {
                win.offers.insert(id.id(), vec![]);
            }
            wl_data_device::Event::Selection { id } => {
                if let Some(old) = std::mem::replace(&mut win.selection, id) {
                    win.offers.remove(&old.id());
                    old.destroy();
                }
            }
            wl_data_device::Event::Enter { id: Some(offer), .. } => {
                win.offers.remove(&offer.id());
                offer.destroy();
            }
            _ => {}
        }
    }

    event_created_child!(Window, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ()),
    ]);
}

events!(WlDataOffer, |win, offer, event, _qh| {
    if let wl_data_offer::Event::Offer { mime_type } = event {
        win.offers.entry(offer.id()).or_default().push(mime_type);
    }
});

events!(WlDataSource, |win, source, event, _qh| {
    match event {
        wl_data_source::Event::Send { mime_type, fd } => win.send_clip(&mime_type, fd),
        wl_data_source::Event::Cancelled if win.source.as_ref() == Some(source) => {
            // Someone else has the clipboard now.
            win.app.clip = None;
            win.source = None;
            source.destroy();
        }
        _ => {}
    }
});
