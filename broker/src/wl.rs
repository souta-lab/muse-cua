//! Wayland engine: the only part of the broker that talks to the compositor.
//! Runs on its own thread; all Wayland objects live here. Other threads send
//! EngineCmd over a channel and get results back over oneshot channels.
//!
//! Responsibilities: output discovery (wl_output + xdg-output), continuous
//! on-demand screencopy capture per output, one virtual pointer per output,
//! one virtual keyboard with an xkbcommon-driven keymap model.

use std::collections::HashMap;
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::wl_keyboard::KeyState as KbState;
use wayland_client::protocol::wl_output::WlOutput;
use wayland_client::protocol::wl_pointer::{Axis, ButtonState};
use wayland_client::protocol::wl_registry;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::protocol::wl_shm::WlShm;
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1;
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::ZxdgOutputV1;
use wayland_protocols_wlr::screencopy::v1::client::zwlr_screencopy_frame_v1::{
    self, ZwlrScreencopyFrameV1,
};
use wayland_protocols_wlr::screencopy::v1::client::zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;

/// Client bindings for virtual-keyboard-unstable-v1, generated at build time
/// from the vendored protocol XML (the wayland-protocols crate does not ship
/// this protocol).
pub mod virtual_keyboard_unstable_v1 {
    use wayland_client;
    use wayland_client::protocol::*;

    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/virtual-keyboard-unstable-v1.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_client_code!("protocols/virtual-keyboard-unstable-v1.xml");
}
use virtual_keyboard_unstable_v1::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use virtual_keyboard_unstable_v1::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;

pub const BTN_LEFT: u32 = 0x110;
pub const BTN_RIGHT: u32 = 0x111;
pub const BTN_MIDDLE: u32 = 0x112;

#[derive(Clone, Debug)]
pub struct FrameData {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub captured_at: Instant,
}

#[derive(Clone, Debug)]
pub struct WlOutputInfo {
    pub name: String,
    pub logical_x: i32,
    pub logical_y: i32,
    pub logical_w: i32,
    pub logical_h: i32,
    pub phys_w: i32,
    pub phys_h: i32,
    pub scale: i32,
    pub frame_age_ms: Option<u128>,
}

struct Capture {
    frame_obj: ZwlrScreencopyFrameV1,
    format: wayland_client::protocol::wl_shm::Format,
    width: u32,
    height: u32,
    stride: u32,
    file: Option<std::fs::File>,
    done: Option<Result<(), String>>,
}

pub struct OutputState {
    pub wl_output: WlOutput,
    pub xdg: Option<ZxdgOutputV1>,
    pub name: String,
    pub pending_name: String,
    pub logical_x: i32,
    pub logical_y: i32,
    pub logical_w: i32,
    pub logical_h: i32,
    pub pending_lx: i32,
    pub pending_ly: i32,
    pub pending_lw: i32,
    pub pending_lh: i32,
    pub phys_w: i32,
    pub phys_h: i32,
    pub scale: i32,
    pub pointer: Option<ZwlrVirtualPointerV1>,
    pub frame: Option<FrameData>,
    pub capture: Option<Capture>,
}

impl OutputState {
    fn new(wl_output: WlOutput) -> Self {
        OutputState {
            wl_output,
            xdg: None,
            name: String::new(),
            pending_name: String::new(),
            logical_x: 0,
            logical_y: 0,
            logical_w: 0,
            logical_h: 0,
            pending_lx: 0,
            pending_ly: 0,
            pending_lw: 0,
            pending_lh: 0,
            phys_w: 0,
            phys_h: 0,
            scale: 1,
            pointer: None,
            frame: None,
            capture: None,
        }
    }
    pub fn info(&self) -> WlOutputInfo {
        WlOutputInfo {
            name: self.name.clone(),
            logical_x: self.logical_x,
            logical_y: self.logical_y,
            logical_w: self.logical_w,
            logical_h: self.logical_h,
            phys_w: self.phys_w,
            phys_h: self.phys_h,
            scale: self.scale,
            frame_age_ms: self.frame.as_ref().map(|f| f.captured_at.elapsed().as_millis()),
        }
    }
}

pub struct State {
    pub outputs: Vec<OutputState>,
    pub shm: Option<WlShm>,
    pub seat: Option<WlSeat>,
    pub screencopy: Option<ZwlrScreencopyManagerV1>,
    pub vp_manager: Option<ZwlrVirtualPointerManagerV1>,
    pub vp_manager_version: u32,
    pub xdg_manager: Option<ZxdgOutputManagerV1>,
    pub keyboard: Option<ZwpVirtualKeyboardV1>,
    pub start: Instant,
}

impl State {
    fn output_mut_by_proxy(&mut self, proxy_id: &wayland_client::backend::ObjectId) -> Option<&mut OutputState> {
        self.outputs.iter_mut().find(|o| &o.wl_output.id() == proxy_id)
    }
    pub fn output_by_name(&mut self, name: &str) -> Option<&mut OutputState> {
        self.outputs.iter_mut().find(|o| o.name == name)
    }
    fn now_ms(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }
}

// ---- Dispatch impls ----

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &WlOutput,
        event: wayland_client::protocol::wl_output::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use wayland_client::protocol::wl_output::Event;
        let id = proxy.id();
        if let Some(o) = state.output_mut_by_proxy(&id) {
            match event {
                Event::Mode { flags, width, height, .. } => {
                    if let wayland_client::WEnum::Value(f) = flags {
                        if f.contains(wayland_client::protocol::wl_output::Mode::Current) {
                            o.phys_w = width;
                            o.phys_h = height;
                        }
                    }
                }
                Event::Scale { factor } => o.scale = factor,
                Event::Name { name } => {
                    if o.name.is_empty() {
                        o.name = name;
                    }
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<ZxdgOutputV1, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &ZxdgOutputV1,
        event: wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::Event;
        // find the output whose xdg object this is
        let idx = state
            .outputs
            .iter()
            .position(|o| o.xdg.as_ref().map(|x| x.id()) == Some(proxy.id()));
        let Some(idx) = idx else { return };
        let o = &mut state.outputs[idx];
        match event {
            Event::Name { name } => o.pending_name = name,
            Event::LogicalPosition { x, y } => {
                o.pending_lx = x;
                o.pending_ly = y;
            }
            Event::LogicalSize { width, height } => {
                o.pending_lw = width;
                o.pending_lh = height;
            }
            Event::Done => {
                if !o.pending_name.is_empty() {
                    o.name = o.pending_name.clone();
                }
                o.logical_x = o.pending_lx;
                o.logical_y = o.pending_ly;
                o.logical_w = o.pending_lw;
                o.logical_h = o.pending_lh;
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use zwlr_screencopy_frame_v1::Event;
        for o in state.outputs.iter_mut() {
            let is_this = o
                .capture
                .as_ref()
                .map(|c| c.frame_obj.id() == proxy.id())
                .unwrap_or(false);
            if !is_this {
                continue;
            }
            let cap = o.capture.as_mut().unwrap();
            match event {
                Event::Buffer { format, width, height, stride } => {
                    cap.format = match format {
                        wayland_client::WEnum::Value(f) => f,
                        wayland_client::WEnum::Unknown(_) => {
                            wayland_client::protocol::wl_shm::Format::Argb8888
                        }
                    };
                    cap.width = width;
                    cap.height = height;
                    cap.stride = stride;
                }
                Event::Ready { .. } => cap.done = Some(Ok(())),
                Event::Failed => cap.done = Some(Err("screencopy failed".into())),
                _ => {}
            }
        }
    }
}

delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: ignore WlShmPool);
delegate_noop!(State: ignore wayland_client::protocol::wl_buffer::WlBuffer);
delegate_noop!(State: ignore ZwlrScreencopyManagerV1);
delegate_noop!(State: ignore ZwlrVirtualPointerManagerV1);
delegate_noop!(State: ignore ZwlrVirtualPointerV1);
delegate_noop!(State: ignore ZwpVirtualKeyboardManagerV1);
delegate_noop!(State: ignore ZwpVirtualKeyboardV1);
delegate_noop!(State: ignore ZxdgOutputManagerV1);

// ---- Keymap model (shared with the dispatch layer) ----

#[derive(Clone, Debug)]
pub struct KeyStroke {
    pub keycode: u32,
    pub mods: Vec<u32>, // modifier keycodes that must be held for this stroke
}

#[derive(Clone, Debug, Default)]
pub struct KeymapModel {
    pub by_keysym: HashMap<u32, KeyStroke>,
    pub by_char: HashMap<char, KeyStroke>,
    pub mod_keycode: HashMap<String, u32>,
}

fn mods_for_level(
    keymap: &xkbcommon::xkb::Keymap,
    keycode: xkbcommon::xkb::Keycode,
    level: u32,
    singles: &[u32],
) -> Option<Vec<u32>> {
    use xkbcommon::xkb;
    // subsets in increasing size order
    let mut subsets: Vec<Vec<u32>> = vec![vec![]];
    for &m in singles {
        subsets.push(vec![m]);
    }
    for i in 0..singles.len() {
        for j in (i + 1)..singles.len() {
            subsets.push(vec![singles[i], singles[j]]);
        }
    }
    if singles.len() >= 3 {
        subsets.push(singles.to_vec());
    }
    for combo in subsets {
        let mut st = xkb::State::new(keymap);
        for &kc in &combo {
            st.update_key(xkb::Keycode::from(kc), xkb::KeyDirection::Down);
        }
        if st.key_get_level(keycode, 0) == level {
            return Some(combo);
        }
    }
    None
}

fn build_keymap_model(keymap: &xkbcommon::xkb::Keymap) -> KeymapModel {
    use xkbcommon::xkb;
    let mut model = KeymapModel::default();
    let min = keymap.min_keycode().raw();
    let max = keymap.max_keycode().raw();
    // modifier keycodes by level-0 keysym name
    let mod_names: &[(&str, &str)] = &[
        ("Shift_L", "shift"),
        ("Shift_R", "shift"),
        ("Control_L", "ctrl"),
        ("Control_R", "ctrl"),
        ("Alt_L", "alt"),
        ("Alt_R", "alt"),
        ("Super_L", "super"),
        ("Super_R", "super"),
        ("ISO_Level3_Shift", "level3"),
        ("ISO_Level5_Shift", "level5"),
        ("Caps_Lock", "caps"),
    ];
    for kc in min..=max {
        let code = xkb::Keycode::from(kc);
        let syms = keymap.key_get_syms_by_level(code, 0, 0);
        {
            for sym in syms {
                for (want, name) in mod_names {
                    if sym.raw() == xkb::keysym_from_name(want, xkb::KEYSYM_NO_FLAGS).raw() {
                        model.mod_keycode.entry(name.to_string()).or_insert(kc);
                    }
                }
            }
        }
    }
    let mut singles: Vec<u32> = Vec::new();
    for n in ["shift", "level3", "level5", "caps"] {
        if let Some(&kc) = model.mod_keycode.get(n) {
            if !singles.contains(&kc) {
                singles.push(kc);
            }
        }
    }
    for kc in min..=max {
        let code = xkb::Keycode::from(kc);
        let levels = keymap.num_levels_for_key(code, 0);
        for level in 0..levels {
            let syms = keymap.key_get_syms_by_level(code, 0, level);
            if syms.is_empty() {
                continue;
            }
            for sym in syms {
                let raw = sym.raw();
                if raw == 0 {
                    continue;
                }
                if !model.by_keysym.contains_key(&raw) {
                    if let Some(mods) = mods_for_level(keymap, code, level, &singles) {
                        model.by_keysym.insert(
                            raw,
                            KeyStroke { keycode: kc, mods: mods.clone() },
                        );
                        let cp = xkb::keysym_to_utf32(*sym);
                        if cp >= 0x20 {
                            if let Some(ch) = char::from_u32(cp) {
                                model
                                    .by_char
                                    .entry(ch)
                                    .or_insert(KeyStroke { keycode: kc, mods });
                            }
                        }
                    }
                }
            }
        }
    }
    model
}

// ---- Engine ----

pub enum PointerOp {
    Move { x: f64, y: f64 },
    Click { x: f64, y: f64, button: u32, double: bool },
    Button { x: f64, y: f64, button: u32, down: bool },
    Scroll { x: f64, y: f64, dx: f64, dy: f64 },
}

pub enum EngineCmd {
    ListOutputs { reply: Sender<Vec<WlOutputInfo>> },
    Capture { output: String, fresh_within: Duration, reply: Sender<Result<FrameData, String>> },
    Pointer { output: String, op: PointerOp, reply: Sender<Result<(), String>> },
    Keys { events: Vec<(u32, bool)>, reply: Sender<Result<(), String>> },
}

pub struct Engine {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    kb_state: Option<xkbcommon::xkb::State>,
    last_mods: (u32, u32, u32, u32),
    jpeg_quality: u8,
    cap_counter: u64,
}

fn discover_display() -> Option<String> {
    let rt = std::env::var("XDG_RUNTIME_DIR")
        .unwrap_or_else(|_| format!("/run/user/{}", unsafe { libc::getuid() }));
    let mut names: Vec<String> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&rt) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with("wayland-") && !n.ends_with(".lock") {
                names.push(n);
            }
        }
    }
    names.sort();
    names.into_iter().next()
}

impl Engine {
    pub fn new(jpeg_quality: u8) -> Result<(Engine, KeymapModel), String> {
        if std::env::var_os("WAYLAND_DISPLAY").is_none() {
            if let Some(d) = discover_display() {
                std::env::set_var("WAYLAND_DISPLAY", &d);
            }
        }
        let conn = Connection::connect_to_env().map_err(|e| format!("wayland connect: {e}"))?;
        let (globals, mut queue) =
            registry_queue_init::<State>(&conn).map_err(|e| format!("registry init: {e}"))?;
        let qh = queue.handle();
        let mut state = State {
            outputs: Vec::new(),
            shm: None,
            seat: None,
            screencopy: None,
            vp_manager: None,
            vp_manager_version: 0,
            xdg_manager: None,
            keyboard: None,
            start: Instant::now(),
        };
        state.shm = globals.bind::<WlShm, _, _>(&qh, 1..=1, ()).ok();
        state.seat = globals.bind::<WlSeat, _, _>(&qh, 1..=1, ()).ok();
        state.screencopy = globals
            .bind::<ZwlrScreencopyManagerV1, _, _>(&qh, 1..=1, ())
            .ok();
        match globals.bind::<ZwlrVirtualPointerManagerV1, _, _>(&qh, 1..=2, ()) {
            Ok(m) => {
                state.vp_manager_version = m.version();
                state.vp_manager = Some(m);
            }
            Err(_) => {
                state.vp_manager = globals
                    .bind::<ZwlrVirtualPointerManagerV1, _, _>(&qh, 1..=1, ())
                    .ok();
                state.vp_manager_version = 1;
            }
        }
        state.xdg_manager = globals
            .bind::<ZxdgOutputManagerV1, _, _>(&qh, 1..=1, ())
            .ok();
        // Own registry for output hotplug (binds wl_output as announced).
        let display = conn.display();
        let _registry = display.get_registry(&qh, ());
        queue.roundtrip(&mut state).map_err(|e| format!("roundtrip: {e}"))?;
        queue.roundtrip(&mut state).map_err(|e| format!("roundtrip: {e}"))?;

        // Virtual keyboard + keymap model.
        let mut model = KeymapModel::default();
        let mut kb_state = None;
        let mut keymap_keepalive: Option<std::fs::File> = None;
        if let (Some(seat), Ok(vk_mgr)) = (
            state.seat.clone(),
            globals.bind::<ZwpVirtualKeyboardManagerV1, _, _>(&qh, 1..=1, ()),
        ) {
            use xkbcommon::xkb;
            let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
            if let Some(keymap) = xkb::Keymap::new_from_names(
                &ctx,
                "",
                "",
                "",
                "",
                None,
                xkb::KEYMAP_COMPILE_NO_FLAGS,
            ) {
                let text = keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
                let kb = vk_mgr.create_virtual_keyboard(&seat, &qh, ());
                let fd = unsafe { libc::memfd_create(c"cu-kb".as_ptr(), libc::MFD_CLOEXEC) };
                if fd >= 0 {
                    let mut f = unsafe { std::fs::File::from_raw_fd(fd) };
                    let _ = f.write_all(text.as_bytes());
                    let _ = f.flush();
                    let size = text.len() as u32;
                    kb.keymap(
                        wayland_client::protocol::wl_keyboard::KeymapFormat::XkbV1,
                        f.as_fd(),
                        size,
                    );
                    // The fd must stay open until the keymap request has been
                    // flushed by the roundtrip below.
                    keymap_keepalive = Some(f);
                    model = build_keymap_model(&keymap);
                    kb_state = Some(xkb::State::new(&keymap));
                    state.keyboard = Some(kb);
                }
            }
        }
        queue.roundtrip(&mut state).map_err(|e| format!("roundtrip: {e}"))?;
        let engine = Engine {
            conn,
            queue,
            state,
            kb_state,
            last_mods: (0, 0, 0, 0),
            jpeg_quality,
            cap_counter: 0,
        };
        Ok((engine, model))
    }

    fn pump_until(&mut self, timeout: Duration, cond: &dyn Fn(&State) -> bool) -> Result<bool, String> {
        let deadline = Instant::now() + timeout;
        loop {
            let _ = self.conn.flush();
            if cond(&self.state) {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            match self.queue.prepare_read() {
                Some(guard) => {
                    let fd = guard.connection_fd();
                    let remain = deadline
                        .saturating_duration_since(Instant::now())
                        .as_millis()
                        .min(100) as i32;
                    let mut pfd = libc::pollfd {
                        fd: std::os::fd::AsRawFd::as_raw_fd(&fd),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let r = unsafe { libc::poll(&mut pfd, 1, remain.max(1)) };
                    if r > 0 {
                        let _ = guard.read();
                    }
                }
                None => {}
            }
            self.queue
                .dispatch_pending(&mut self.state)
                .map_err(|e| format!("dispatch: {e}"))?;
        }
    }

    fn do_capture(&mut self, output: &str, fresh_within: Duration) -> Result<FrameData, String> {
        {
            let o = self
                .state
                .output_by_name(output)
                .ok_or_else(|| format!("OUTPUT_NOT_FOUND: {output}"))?;
            if let Some(f) = &o.frame {
                if f.captured_at.elapsed() <= fresh_within {
                    return Ok(f.clone());
                }
            }
        }
        let mgr = self
            .state
            .screencopy
            .clone()
            .ok_or("screencopy manager unavailable")?;
        let qh = self.queue.handle();
        let wl_out = self.state.output_by_name(output).unwrap().wl_output.clone();
        let frame_obj = mgr.capture_output(0, &wl_out, &qh, ());
        {
            let o = self.state.output_by_name(output).unwrap();
            o.capture = Some(Capture {
                frame_obj: frame_obj.clone(),
                format: wayland_client::protocol::wl_shm::Format::Argb8888,
                width: 0,
                height: 0,
                stride: 0,
                file: None,
                done: None,
            });
        }
        // wait for the buffer event
        let got_buffer = self.pump_until(Duration::from_millis(1500), &|st: &State| {
            st.outputs
                .iter()
                .find(|o| o.name == output)
                .and_then(|o| o.capture.as_ref())
                .map(|c| c.width > 0)
                .unwrap_or(false)
        })?;
        if !got_buffer {
            if let Some(o) = self.state.output_by_name(output) {
                if let Some(c) = o.capture.take() {
                    c.frame_obj.destroy();
                }
            }
            return Err("screencopy: no buffer event (timeout)".into());
        }
        // create shm buffer and copy
        let shm = self.state.shm.clone().ok_or("wl_shm unavailable")?;
        let (format, width, height, stride) = {
            let o = self.state.output_by_name(output).unwrap();
            let c = o.capture.as_ref().unwrap();
            (c.format, c.width, c.height, c.stride)
        };
        let size = (stride as usize) * (height as usize);
        let rt = std::env::var("XDG_RUNTIME_DIR")
            .unwrap_or_else(|_| format!("/run/user/{}", unsafe { libc::getuid() }));
        self.cap_counter += 1;
        let path = format!("{rt}/cu-broker-cap-{}-{}.buf", std::process::id(), self.cap_counter);
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .map_err(|e| format!("capture file: {e}"))?;
        file.set_len(size as u64).map_err(|e| format!("capture set_len: {e}"))?;
        let read_handle = file.try_clone().map_err(|e| format!("capture clone: {e}"))?;
        let pool: WlShmPool = shm.create_pool(file.as_fd(), size as i32, &qh, ());
        let buffer = pool.create_buffer(0, width as i32, height as i32, stride as i32, format, &qh, ());
        frame_obj.copy(&buffer);
        let done = self.pump_until(Duration::from_millis(2500), &|st: &State| {
            st.outputs
                .iter()
                .find(|o| o.name == output)
                .and_then(|o| o.capture.as_ref())
                .map(|c| c.done.is_some())
                .unwrap_or(false)
        })?;
        let mut result = Ok(());
        if let Some(o) = self.state.output_by_name(output) {
            if let Some(c) = o.capture.take() {
                if let Some(Err(e)) = c.done {
                    result = Err(e);
                } else if !done {
                    result = Err("screencopy: ready timeout".into());
                }
                c.frame_obj.destroy();
            }
        }
        buffer.destroy();
        pool.destroy();
        result?;
        // read pixels and encode
        use std::os::unix::fs::FileExt;
        let mut raw = vec![0u8; size];
        read_handle
            .read_exact_at(&mut raw, 0)
            .map_err(|e| format!("capture read: {e}"))?;
        let _ = std::fs::remove_file(&path);
        let mut rgb = vec![0u8; (width as usize) * (height as usize) * 3];
        let bpp = 4usize;
        // wl_shm 8888 formats are little-endian words: a/r/g/b order in the
        // word means B,G,R,A byte order in memory; the b/g/r-swapped family
        // (abgr/xbgr) is R,G,B,A in memory.
        let swap_rb = matches!(
            format,
            wayland_client::protocol::wl_shm::Format::Abgr8888
                | wayland_client::protocol::wl_shm::Format::Xbgr8888
        );
        for y in 0..height as usize {
            let row = y * stride as usize;
            for x in 0..width as usize {
                let src = row + x * bpp;
                let dst = (y * width as usize + x) * 3;
                if swap_rb {
                    rgb[dst] = raw[src];
                    rgb[dst + 1] = raw[src + 1];
                    rgb[dst + 2] = raw[src + 2];
                } else {
                    rgb[dst] = raw[src + 2];
                    rgb[dst + 1] = raw[src + 1];
                    rgb[dst + 2] = raw[src];
                }
            }
        }
        let mut jpeg: Vec<u8> = Vec::new();
        {
            let mut enc = jpeg_encoder::Encoder::new(&mut jpeg, self.jpeg_quality);
            enc.encode(&rgb, width as u16, height as u16, jpeg_encoder::ColorType::Rgb)
                .map_err(|e| format!("jpeg encode: {e}"))?;
        }
        let frame = FrameData {
            jpeg,
            width,
            height,
            captured_at: Instant::now(),
        };
        if let Some(o) = self.state.output_by_name(output) {
            o.frame = Some(frame.clone());
        }
        Ok(frame)
    }

    fn ensure_pointer(
        &mut self,
        output: &str,
    ) -> Result<(ZwlrVirtualPointerV1, (u32, u32)), String> {
        let idx = self
            .state
            .outputs
            .iter()
            .position(|o| o.name == output)
            .ok_or_else(|| format!("OUTPUT_NOT_FOUND: {output}"))?;
        if self.state.outputs[idx].pointer.is_none() {
            let mgr = self.state.vp_manager.clone().ok_or("virtual pointer manager unavailable")?;
            let seat = self.state.seat.clone().ok_or("no seat")?;
            let out = self.state.outputs[idx].wl_output.clone();
            let qh = self.queue.handle();
            let ptr = if self.state.vp_manager_version >= 2 {
                mgr.create_virtual_pointer_with_output(Some(&seat), Some(&out), &qh, ())
            } else {
                mgr.create_virtual_pointer(Some(&seat), &qh, ())
            };
            self.state.outputs[idx].pointer = Some(ptr);
        }
        let o = &self.state.outputs[idx];
        // wlr motion_absolute takes uint coordinates inside a client-declared
        // extent; for an output-bound pointer the extent is the output's
        // logical size (fall back to the physical mode size).
        let ew = if o.logical_w > 0 { o.logical_w } else { o.phys_w };
        let eh = if o.logical_h > 0 { o.logical_h } else { o.phys_h };
        Ok((
            o.pointer.clone().unwrap(),
            (ew.max(1) as u32, eh.max(1) as u32),
        ))
    }

    fn do_pointer(&mut self, output: &str, op: &PointerOp) -> Result<(), String> {
        let (ptr, (ew, eh)) = self.ensure_pointer(output)?;
        let t = self.state.now_ms();
        let clamp = |v: f64, max: u32| -> u32 {
            v.round().clamp(0.0, max.saturating_sub(1) as f64) as u32
        };
        match op {
            PointerOp::Move { x, y } => {
                ptr.motion_absolute(t, clamp(*x, ew), clamp(*y, eh), ew, eh);
            }
            PointerOp::Click { x, y, button, double } => {
                ptr.motion_absolute(t, clamp(*x, ew), clamp(*y, eh), ew, eh);
                let reps = if *double { 2 } else { 1 };
                for i in 0..reps {
                    ptr.button(t + i * 2, *button, ButtonState::Pressed);
                    ptr.frame();
                    ptr.button(t + i * 2 + 1, *button, ButtonState::Released);
                    ptr.frame();
                }
            }
            PointerOp::Button { x, y, button, down } => {
                ptr.motion_absolute(t, clamp(*x, ew), clamp(*y, eh), ew, eh);
                ptr.button(t, *button, if *down { ButtonState::Pressed } else { ButtonState::Released });
            }
            PointerOp::Scroll { x, y, dx, dy } => {
                ptr.motion_absolute(t, clamp(*x, ew), clamp(*y, eh), ew, eh);
                if *dy != 0.0 {
                    ptr.axis(t, Axis::VerticalScroll, (*dy).into());
                }
                if *dx != 0.0 {
                    ptr.axis(t, Axis::HorizontalScroll, (*dx).into());
                }
            }
        }
        ptr.frame();
        self.queue
            .roundtrip(&mut self.state)
            .map_err(|e| format!("pointer roundtrip: {e}"))?;
        Ok(())
    }

    fn do_keys(&mut self, events: &[(u32, bool)]) -> Result<(), String> {
        use xkbcommon::xkb;
        let kb = self.state.keyboard.clone().ok_or("virtual keyboard unavailable")?;
        let kb_state = self.kb_state.as_mut().ok_or("no xkb state")?;
        for (code, down) in events {
            let t = self.state.now_ms();
            // The virtual-keyboard protocol takes evdev keycodes; the keymap
            // model (and xkb keymap text) uses xkb keycodes = evdev + 8.
            // Sending xkb codes unshifted makes the compositor deliver the
            // key 8 positions higher (verified empirically on sway/wlroots).
            kb.key(
                t,
                code.saturating_sub(8),
                if *down { KbState::Pressed } else { KbState::Released },
            );
            kb_state.update_key(
                xkb::Keycode::from(*code),
                if *down { xkb::KeyDirection::Down } else { xkb::KeyDirection::Up },
            );
            let cur = (
                kb_state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
                kb_state.serialize_mods(xkb::STATE_MODS_LATCHED),
                kb_state.serialize_mods(xkb::STATE_MODS_LOCKED),
                kb_state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE),
            );
            if cur != self.last_mods {
                kb.modifiers(cur.0, cur.1, cur.2, cur.3);
                self.last_mods = cur;
            }
        }
        self.queue
            .roundtrip(&mut self.state)
            .map_err(|e| format!("keyboard roundtrip: {e}"))?;
        Ok(())
    }

    pub fn run(mut self, rx: Receiver<EngineCmd>) {
        loop {
            // opportunistic event drain (output hotplug, stray events)
            let _ = self.conn.flush();
            if let Some(guard) = self.queue.prepare_read() {
                let fd = guard.connection_fd();
                let mut pfd = libc::pollfd {
                    fd: std::os::fd::AsRawFd::as_raw_fd(&fd),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let r = unsafe { libc::poll(&mut pfd, 1, 0) };
                if r > 0 {
                    let _ = guard.read();
                }
            }
            let _ = self.queue.dispatch_pending(&mut self.state);
            match rx.recv_timeout(Duration::from_millis(5)) {
                Ok(EngineCmd::ListOutputs { reply }) => {
                    let infos: Vec<WlOutputInfo> =
                        self.state.outputs.iter().map(|o| o.info()).collect();
                    let _ = reply.send(infos);
                }
                Ok(EngineCmd::Capture { output, fresh_within, reply }) => {
                    let _ = reply.send(self.do_capture(&output, fresh_within));
                }
                Ok(EngineCmd::Pointer { output, op, reply }) => {
                    let _ = reply.send(self.do_pointer(&output, &op));
                }
                Ok(EngineCmd::Keys { events, reply }) => {
                    let _ = reply.send(self.do_keys(&events));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    }
}

// Registry dispatch for output hotplug (userdata ()).
impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            if interface == "wl_output" {
                let out = proxy.bind::<WlOutput, _, _>(name, version.min(4), qh, ());
                let mut os = OutputState::new(out.clone());
                if let Some(mgr) = state.xdg_manager.clone() {
                    let xdg = mgr.get_xdg_output(&out, qh, ());
                    os.xdg = Some(xdg);
                }
                state.outputs.push(os);
            }
        }
    }
}

use std::os::fd::FromRawFd;
