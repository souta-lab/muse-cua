//! cu-broker: resident computer-use broker for Wayland/sway.
//! See DESIGN.md in the repository root for the architecture.

mod proto;
mod sway;
mod wl;

use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::BufWriter;
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use wl::{Engine, EngineCmd, KeymapModel, KeyStroke, PointerOp};

// ---------- config ----------

#[derive(Deserialize, Default)]
struct Config {
    #[serde(default)]
    broker: BrokerCfg,
    #[serde(default)]
    capture: CaptureCfg,
}

#[derive(Deserialize)]
struct BrokerCfg {
    #[serde(default = "def_bind")]
    bind: String,
    #[serde(default = "def_port")]
    port: u16,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    token_file: Option<String>,
    #[serde(default)]
    journal: Option<String>,
}
impl Default for BrokerCfg {
    fn default() -> Self {
        BrokerCfg { bind: def_bind(), port: def_port(), token: None, token_file: None, journal: None }
    }
}
fn def_bind() -> String { "127.0.0.1".into() }
fn def_port() -> u16 { 8779 }

#[derive(Deserialize)]
struct CaptureCfg {
    #[serde(default = "def_quality")]
    jpeg_quality: u8,
    #[serde(default = "def_fresh")]
    fresh_ms: u64,
}
impl Default for CaptureCfg {
    fn default() -> Self { CaptureCfg { jpeg_quality: def_quality(), fresh_ms: def_fresh() } }
}
fn def_quality() -> u8 { 82 }
fn def_fresh() -> u64 { 120 }

fn expand_home(p: &str) -> String {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Ok(h) = std::env::var("HOME") {
            return format!("{h}/{rest}");
        }
    }
    p.to_string()
}

// ---------- journal ----------

struct Journal {
    file: Mutex<Option<BufWriter<std::fs::File>>>,
}

impl Journal {
    fn open(path: &str) -> Journal {
        let path = expand_home(path);
        if let Some(parent) = std::path::Path::new(&path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let f = std::fs::OpenOptions::new().create(true).append(true).open(&path);
        Journal {
            file: Mutex::new(f.ok().map(|f| BufWriter::new(f))),
        }
    }
    fn log(&self, v: &Value) {
        use std::io::Write;
        if let Ok(mut g) = self.file.lock() {
            if let Some(w) = g.as_mut() {
                let _ = writeln!(w, "{v}");
                let _ = w.flush();
            }
        }
    }
}

fn now_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

// ---------- output gates (leases + turn serialization) ----------

struct GateState {
    lease: Option<(String, Instant)>,
    turn: Option<String>,
}

struct OutputGate {
    m: Mutex<GateState>,
    cv: Condvar,
}

struct TurnGuard {
    gate: Arc<OutputGate>,
    client: String,
}
impl Drop for TurnGuard {
    fn drop(&mut self) {
        let mut st = self.gate.m.lock().unwrap();
        if st.turn.as_deref() == Some(self.client.as_str()) {
            st.turn = None;
        }
        self.gate.cv.notify_all();
    }
}

struct Gates {
    map: Mutex<HashMap<String, Arc<OutputGate>>>,
}

impl Gates {
    fn new() -> Gates {
        Gates { map: Mutex::new(HashMap::new()) }
    }
    fn gate(&self, output: &str) -> Arc<OutputGate> {
        let mut m = self.map.lock().unwrap();
        m.entry(output.to_string())
            .or_insert_with(|| Arc::new(OutputGate {
                m: Mutex::new(GateState { lease: None, turn: None }),
                cv: Condvar::new(),
            }))
            .clone()
    }
    /// Wait for the output's turn: no live lease by another client and no
    /// other op in flight. Errors with LEASE_TIMEOUT after wait_ms.
    fn acquire_turn(&self, output: &str, client: &str, wait_ms: u64) -> Result<TurnGuard, (String, String)> {
        let gate = self.gate(output);
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        let mut st = gate.m.lock().unwrap();
        loop {
            // expire lease
            if let Some((_, exp)) = &st.lease {
                if Instant::now() >= *exp {
                    st.lease = None;
                }
            }
            let lease_ok = match &st.lease {
                None => true,
                Some((owner, _)) => owner == client,
            };
            if lease_ok && st.turn.is_none() {
                st.turn = Some(client.to_string());
                return Ok(TurnGuard { gate: gate.clone(), client: client.to_string() });
            }
            if Instant::now() >= deadline {
                let holder = st
                    .lease
                    .as_ref()
                    .map(|(o, _)| o.clone())
                    .or_else(|| st.turn.clone())
                    .unwrap_or_else(|| "?".into());
                return Err(("LEASE_TIMEOUT".into(), format!("output {output} held by {holder}")));
            }
            let remain = deadline.saturating_duration_since(Instant::now());
            let (s2, _) = gate.cv.wait_timeout(st, remain.min(Duration::from_millis(100))).unwrap();
            st = s2;
        }
    }
    fn set_lease(&self, output: &str, client: &str, ttl_ms: u64) {
        let gate = self.gate(output);
        let mut st = gate.m.lock().unwrap();
        st.lease = Some((client.to_string(), Instant::now() + Duration::from_millis(ttl_ms)));
        gate.cv.notify_all();
    }
    fn clear_lease(&self, output: &str, client: &str) -> bool {
        let gate = self.gate(output);
        let mut st = gate.m.lock().unwrap();
        let owned = matches!(&st.lease, Some((o, _)) if o == client);
        if owned {
            st.lease = None;
            gate.cv.notify_all();
        }
        owned
    }
    fn leases_snapshot(&self) -> Vec<Value> {
        let m = self.map.lock().unwrap();
        let mut out = Vec::new();
        for (name, g) in m.iter() {
            let st = g.m.lock().unwrap();
            if let Some((owner, exp)) = &st.lease {
                if Instant::now() < *exp {
                    out.push(json!({
                        "output": name,
                        "client": owner,
                        "expires_in_ms": exp.saturating_duration_since(Instant::now()).as_millis(),
                    }));
                }
            }
        }
        out
    }
}

// ---------- app context ----------

struct Ctx {
    engine_tx: Sender<EngineCmd>,
    model: Arc<KeymapModel>,
    gates: Gates,
    journal: Journal,
    token: Option<String>,
    fresh: Duration,
    /// Serializes all input ops (pointer + keyboard) end to end: focus
    /// validation/establishment and the actual event injection must be
    /// atomic, because sway seat focus is global — a focus change for one
    /// output between another op's validation and injection would deliver
    /// its events to the wrong window. Screenshots do not take this lock.
    input_lock: Mutex<()>,
}

fn engine_call<T>(
    ctx: &Ctx,
    build: impl FnOnce(Sender<T>) -> EngineCmd,
) -> Result<T, (String, String)> {
    let (tx, rx) = channel::<T>();
    ctx.engine_tx
        .send(build(tx))
        .map_err(|_| ("ENGINE_GONE".to_string(), "wayland engine thread exited".to_string()))?;
    rx.recv_timeout(Duration::from_secs(15))
        .map_err(|_| ("ENGINE_TIMEOUT".to_string(), "wayland engine did not answer".to_string()))
}

// ---------- key composition ----------

fn stroke_events(ks: &KeyStroke) -> Vec<(u32, bool)> {
    let mut v = Vec::new();
    for m in &ks.mods {
        v.push((*m, true));
    }
    v.push((ks.keycode, true));
    v.push((ks.keycode, false));
    for m in ks.mods.iter().rev() {
        v.push((*m, false));
    }
    v
}

fn type_events(model: &KeymapModel, text: &str) -> Result<Vec<(u32, bool)>, (String, String)> {
    let mut v = Vec::new();
    for ch in text.chars() {
        match ch {
            '\n' | '\r' => {
                let ks = model
                    .by_keysym
                    .get(&0xff0d)
                    .ok_or(("UNMAPPABLE_CHAR".into(), "Return not in keymap".to_string()))?;
                v.extend(stroke_events(ks));
            }
            '\t' => {
                let ks = model
                    .by_keysym
                    .get(&0xff09)
                    .ok_or(("UNMAPPABLE_CHAR".into(), "Tab not in keymap".to_string()))?;
                v.extend(stroke_events(ks));
            }
            _ => {
                let ks = model.by_char.get(&ch).ok_or((
                    "UNMAPPABLE_CHAR".into(),
                    format!("character {ch:?} is not in the host keymap"),
                ))?;
                v.extend(stroke_events(ks));
            }
        }
    }
    Ok(v)
}

fn key_events(model: &KeymapModel, chord: &str) -> Result<Vec<(u32, bool)>, (String, String)> {
    use xkbcommon::xkb;
    let parts: Vec<&str> = chord.split('+').collect();
    if parts.is_empty() {
        return Err(("BAD_KEY".into(), "empty chord".into()));
    }
    let (main, mods) = parts.split_last().unwrap();
    let main = main.trim();
    let mut events: Vec<(u32, bool)> = Vec::new();
    let mut pressed_mods: Vec<u32> = Vec::new();
    for m in mods {
        let name = match m.trim().to_ascii_lowercase().as_str() {
            "ctrl" | "control" => "ctrl",
            "shift" => "shift",
            "alt" | "meta" => "alt",
            "super" | "win" | "cmd" => "super",
            "level3" | "altgr" => "level3",
            other => {
                return Err(("BAD_KEY".into(), format!("unknown modifier {other}")));
            }
        };
        let kc = model
            .mod_keycode
            .get(name)
            .ok_or(("BAD_KEY".into(), format!("modifier {name} not in keymap")))?;
        events.push((*kc, true));
        pressed_mods.push(*kc);
    }
    // main key: alias -> keysym name -> keysym; or single char
    let aliases: &[(&str, &str)] = &[
        ("enter", "Return"),
        ("return", "Return"),
        ("esc", "Escape"),
        ("escape", "Escape"),
        ("tab", "Tab"),
        ("space", "space"),
        ("backspace", "BackSpace"),
        ("del", "Delete"),
        ("delete", "Delete"),
        ("up", "Up"),
        ("down", "Down"),
        ("left", "Left"),
        ("right", "Right"),
        ("home", "Home"),
        ("end", "End"),
        ("pageup", "Prior"),
        ("pagedown", "Next"),
        ("pgup", "Prior"),
        ("pgdn", "Next"),
    ];
    let stroke: KeyStroke = if main.chars().count() == 1 && !main.chars().next().unwrap().is_ascii_control() {
        let ch = main.chars().next().unwrap();
        model
            .by_char
            .get(&ch)
            .cloned()
            .ok_or(("BAD_KEY".into(), format!("key {main:?} not in keymap")))?
    } else {
        let lower = main.to_ascii_lowercase();
        let sym_name = aliases
            .iter()
            .find(|(a, _)| *a == lower)
            .map(|(_, s)| *s)
            .unwrap_or(main);
        let sym = xkb::keysym_from_name(sym_name, xkb::KEYSYM_CASE_INSENSITIVE);
        if sym.raw() == 0 || sym.raw() == xkb::Keysym::NoSymbol.raw() {
            return Err(("BAD_KEY".into(), format!("unknown keysym name {main:?}")));
        }
        model
            .by_keysym
            .get(&sym.raw())
            .cloned()
            .ok_or(("BAD_KEY".into(), format!("keysym {sym_name} has no keycode in keymap")))?
    };
    events.extend(stroke_events(&stroke));
    for kc in pressed_mods.iter().rev() {
        events.push((*kc, false));
    }
    Ok(events)
}

// ---------- op dispatch ----------

fn err_resp(id: &Value, code: &str, msg: &str) -> Value {
    json!({"id": id, "ok": false, "error": {"code": code, "message": msg}})
}

fn get_output(_ctx: &Ctx, name: &str) -> Result<sway::OutputInfo, (String, String)> {
    let outs = sway::outputs().map_err(|e| ("SWAY_ERROR".to_string(), e))?;
    outs.into_iter()
        .find(|o| o.name == name && o.active)
        .ok_or_else(|| ("OUTPUT_NOT_FOUND".to_string(), format!("no active output named {name}")))
}

fn focused_win_json(output: &str) -> Result<(sway::WinInfo, Value), (String, String)> {
    let tree = sway::get_tree().map_err(|e| ("SWAY_ERROR".to_string(), e))?;
    let win = sway::focused_window_on_output(&tree, output).ok_or((
        "NOT_FOCUSED".to_string(),
        format!("no focused window on output {output}; pass focus:true to focus it first"),
    ))?;
    Ok((win.clone(), json!({"app_id": win.app_id, "name": win.name, "id": win.id})))
}

fn dispatch(ctx: &Ctx, client: &str, req: &Value) -> (Value, Vec<u8>) {
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let op = req.get("op").and_then(|v| v.as_str()).unwrap_or("");
    let t0 = Instant::now();
    let (resp, bin) = dispatch_inner(ctx, client, req, &id, op);
    let latency = t0.elapsed().as_millis();
    ctx.journal.log(&json!({
        "ts_ms": now_ms(),
        "client": client,
        "op": op,
        "output": req.get("output").and_then(|v| v.as_str()),
        "ok": resp.get("ok").cloned().unwrap_or(Value::Null),
        "latency_ms": latency,
        "error": resp.get("error").cloned().unwrap_or(Value::Null),
        "target": resp.get("result").and_then(|r| r.get("window")).cloned().unwrap_or(Value::Null),
    }));
    (resp, bin)
}

fn dispatch_inner(ctx: &Ctx, client: &str, req: &Value, id: &Value, op: &str) -> (Value, Vec<u8>) {
    match op {
        "ping" => (json!({"id": id, "ok": true, "result": {"pong": true, "broker": "cu-broker"}}), vec![]),
        "status" => {
            let outs = engine_call(ctx, |tx| EngineCmd::ListOutputs { reply: tx })
                .unwrap_or_default();
            let sway_outs = sway::outputs().unwrap_or_default();
            let mut list = Vec::new();
            for o in &sway_outs {
                let wl_info = outs.iter().find(|w| w.name == o.name);
                list.push(json!({
                    "name": o.name,
                    "x": o.x, "y": o.y, "width": o.width, "height": o.height,
                    "scale": o.scale, "focused": o.focused, "active": o.active,
                    "wayland": wl_info.map(|w| json!({
                        "logical_w": w.logical_w, "logical_h": w.logical_h,
                        "phys_w": w.phys_w, "phys_h": w.phys_h,
                        "frame_age_ms": w.frame_age_ms,
                    })),
                }));
            }
            (
                json!({"id": id, "ok": true, "result": {
                    "broker": "cu-broker",
                    "version": env!("CARGO_PKG_VERSION"),
                    "outputs": list,
                    "leases": ctx.gates.leases_snapshot(),
                }}),
                vec![],
            )
        }
        "acquire" | "release" => {
            let Some(name) = req.get("output").and_then(|v| v.as_str()) else {
                return (err_resp(id, "BAD_REQUEST", "output is required"), vec![]);
            };
            if let Err((c, m)) = get_output(ctx, name) {
                return (err_resp(id, &c, &m), vec![]);
            }
            let wait_ms = req.get("wait_ms").and_then(|v| v.as_u64()).unwrap_or(5000);
            match op {
                "acquire" => {
                    let ttl = req.get("ttl_ms").and_then(|v| v.as_u64()).unwrap_or(60000);
                    match ctx.gates.acquire_turn(name, client, wait_ms) {
                        Ok(_turn) => {
                            ctx.gates.set_lease(name, client, ttl);
                            (json!({"id": id, "ok": true, "result": {"output": name, "lease_ms": ttl}}), vec![])
                        }
                        Err((c, m)) => (err_resp(id, &c, &m), vec![]),
                    }
                }
                _ => {
                    let cleared = ctx.gates.clear_lease(name, client);
                    (json!({"id": id, "ok": true, "result": {"output": name, "released": cleared}}), vec![])
                }
            }
        }
        "screenshot" | "click" | "move" | "button" | "scroll" | "key" | "type" => {
            dispatch_output_op(ctx, client, req, id, op)
        }
        _ => (err_resp(id, "UNKNOWN_OP", &format!("unknown op {op:?}")), vec![]),
    }
}

fn dispatch_output_op(ctx: &Ctx, client: &str, req: &Value, id: &Value, op: &str) -> (Value, Vec<u8>) {
    let Some(name) = req.get("output").and_then(|v| v.as_str()) else {
        return (err_resp(id, "BAD_REQUEST", "output is required"), vec![]);
    };
    let out = match get_output(ctx, name) {
        Ok(o) => o,
        Err((c, m)) => return (err_resp(id, &c, &m), vec![]),
    };
    let wait_ms = req.get("wait_ms").and_then(|v| v.as_u64()).unwrap_or(5000);
    let _turn = match ctx.gates.acquire_turn(name, client, wait_ms) {
        Ok(g) => g,
        Err((c, m)) => return (err_resp(id, &c, &m), vec![]),
    };
    // Input ops hold the global input lock for the whole validate+inject
    // sequence (see Ctx::input_lock). Screenshots are read-only and skip it.
    let _input_guard;
    if op != "screenshot" {
        _input_guard = Some(ctx.input_lock.lock().unwrap());
    } else {
        _input_guard = None;
    }

    if op == "screenshot" {
        return match engine_call(ctx, |tx| EngineCmd::Capture {
            output: name.to_string(),
            fresh_within: ctx.fresh,
            reply: tx,
        }) {
            Ok(Ok(f)) => (
                json!({"id": id, "ok": true, "result": {
                    "output": name, "format": "jpeg",
                    "width": f.width, "height": f.height,
                    "frame_age_ms": f.captured_at.elapsed().as_millis(),
                }}),
                f.jpeg,
            ),
            Ok(Err(e)) => (err_resp(id, "CAPTURE_FAILED", &e), vec![]),
            Err((c, m)) => (err_resp(id, &c, &m), vec![]),
        };
    }

    if op == "key" || op == "type" {
        // focus handling: verify (or establish) focus on the target output
        if req.get("focus").and_then(|v| v.as_bool()).unwrap_or(false) {
            let _ = sway::run_command(&format!("focus output {name}"));
        }
        let (_, win_json) = match focused_win_json(name) {
            Ok(w) => w,
            Err((c, m)) => return (err_resp(id, &c, &m), vec![]),
        };
        let events = if op == "key" {
            let Some(chord) = req.get("key").and_then(|v| v.as_str()) else {
                return (err_resp(id, "BAD_REQUEST", "key is required"), vec![]);
            };
            match key_events(&ctx.model, chord) {
                Ok(e) => e,
                Err((c, m)) => return (err_resp(id, &c, &m), vec![]),
            }
        } else {
            let Some(text) = req.get("text").and_then(|v| v.as_str()) else {
                return (err_resp(id, "BAD_REQUEST", "text is required"), vec![]);
            };
            match type_events(&ctx.model, text) {
                Ok(e) => e,
                Err((c, m)) => return (err_resp(id, &c, &m), vec![]),
            }
        };
        let n = events.len();
        return match engine_call(ctx, |tx| EngineCmd::Keys { events, reply: tx }) {
            Ok(Ok(())) => (
                json!({"id": id, "ok": true, "result": {"output": name, "window": win_json, "events": n}}),
                vec![],
            ),
            Ok(Err(e)) => (err_resp(id, "INPUT_FAILED", &e), vec![]),
            Err((c, m)) => (err_resp(id, &c, &m), vec![]),
        };
    }

    // pointer ops: validate output-local coords against the sway rect
    let fx = req.get("x").and_then(|v| v.as_f64());
    let fy = req.get("y").and_then(|v| v.as_f64());
    let (Some(x), Some(y)) = (fx, fy) else {
        return (err_resp(id, "BAD_REQUEST", "x and y are required"), vec![]);
    };
    if x < 0.0 || y < 0.0 || x >= out.width as f64 || y >= out.height as f64 {
        return (
            err_resp(id, "BAD_COORDS", &format!("({x},{y}) outside {name} {}x{}", out.width, out.height)),
            vec![],
        );
    }
    // resolve the window under the point (layout coords) for the ack
    let tree = sway::get_tree().unwrap_or(Value::Null);
    let wins = sway::windows_on_output(&tree, name);
    let target = sway::window_at(&wins, out.x + x as i64, out.y + y as i64)
        .map(|w| json!({"app_id": w.app_id, "name": w.name, "id": w.id}));
    let button = match req.get("button").and_then(|v| v.as_str()).unwrap_or("left") {
        "left" => wl::BTN_LEFT,
        "right" => wl::BTN_RIGHT,
        "middle" => wl::BTN_MIDDLE,
        other => return (err_resp(id, "BAD_REQUEST", &format!("unknown button {other}")), vec![]),
    };
    let pop = match op {
        "move" => PointerOp::Move { x, y },
        "click" => PointerOp::Click {
            x,
            y,
            button,
            double: req.get("double").and_then(|v| v.as_bool()).unwrap_or(false),
        },
        "button" => PointerOp::Button {
            x,
            y,
            button,
            down: req.get("down").and_then(|v| v.as_bool()).unwrap_or(true),
        },
        "scroll" => PointerOp::Scroll {
            x,
            y,
            dx: req.get("dx").and_then(|v| v.as_f64()).unwrap_or(0.0),
            dy: req.get("dy").and_then(|v| v.as_f64()).unwrap_or(0.0),
        },
        _ => unreachable!(),
    };
    match engine_call(ctx, |tx| EngineCmd::Pointer { output: name.to_string(), op: pop, reply: tx }) {
        Ok(Ok(())) => (
            json!({"id": id, "ok": true, "result": {"output": name, "x": x, "y": y, "window": target}}),
            vec![],
        ),
        Ok(Err(e)) => (err_resp(id, "INPUT_FAILED", &e), vec![]),
        Err((c, m)) => (err_resp(id, &c, &m), vec![]),
    }
}

// ---------- connection handling ----------

fn handle_conn(mut stream: TcpStream, ctx: Arc<Ctx>) {
    let _ = stream.set_nodelay(true);
    let mut client = format!("anon-{}", stream.peer_addr().map(|a| a.to_string()).unwrap_or_default());
    // auth phase
    if ctx.token.is_some() {
        let first = match proto::read_frame(&mut stream) {
            Ok(Some(f)) => f,
            _ => return,
        };
        let token_ok = first.json.get("op").and_then(|v| v.as_str()) == Some("auth")
            && first.json.get("token").and_then(|v| v.as_str()) == ctx.token.as_deref();
        if let Some(c) = first.json.get("client").and_then(|v| v.as_str()) {
            client = c.to_string();
        }
        let id = first.json.get("id").cloned().unwrap_or(Value::Null);
        if !token_ok {
            let _ = proto::write_frame(&mut stream, &err_resp(&id, "AUTH_FAILED", "first frame must be auth with a valid token"), &[]);
            ctx.journal.log(&json!({"ts_ms": now_ms(), "client": client, "op": "auth", "ok": false}));
            return;
        }
        let _ = proto::write_frame(&mut stream, &json!({"id": id, "ok": true, "result": {"client": client}}), &[]);
    }
    loop {
        let frame = match proto::read_frame(&mut stream) {
            Ok(Some(f)) => f,
            _ => break,
        };
        if frame.json.get("op").and_then(|v| v.as_str()) == Some("auth") {
            if let Some(c) = frame.json.get("client").and_then(|v| v.as_str()) {
                client = c.to_string();
            }
            let id = frame.json.get("id").cloned().unwrap_or(Value::Null);
            let _ = proto::write_frame(&mut stream, &json!({"id": id, "ok": true, "result": {"client": client}}), &[]);
            continue;
        }
        let (resp, bin) = dispatch(&ctx, &client, &frame.json);
        if proto::write_frame(&mut stream, &resp, &bin).is_err() {
            break;
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cfg_path = args
        .windows(2)
        .find(|w| w[0] == "--config")
        .map(|w| expand_home(&w[1]))
        .unwrap_or_else(|| expand_home("~/.config/muse-cua/broker.toml"));
    let cfg_text = std::fs::read_to_string(&cfg_path).unwrap_or_default();
    let cfg: Config = if cfg_text.is_empty() {
        Config::default()
    } else {
        toml::from_str(&cfg_text).unwrap_or_else(|e| {
            eprintln!("cu-broker: bad config {cfg_path}: {e}");
            std::process::exit(2);
        })
    };
    let token = match (&cfg.broker.token_file, &cfg.broker.token) {
        (Some(f), _) => {
            let p = expand_home(f);
            Some(std::fs::read_to_string(&p).map(|s| s.trim().to_string()).unwrap_or_else(|e| {
                eprintln!("cu-broker: cannot read token_file {p}: {e}");
                std::process::exit(2);
            }))
        }
        (None, t) => t.clone(),
    };
    if token.is_none() {
        eprintln!("cu-broker: WARNING: no token configured; anyone who can reach the port can drive the desktop");
    }
    let journal_path = cfg
        .broker
        .journal
        .clone()
        .unwrap_or_else(|| "~/.local/state/muse-cua/journal.jsonl".into());
    let journal = Journal::open(&journal_path);

    // wayland engine thread
    let (engine_tx, engine_rx) = channel::<EngineCmd>();
    let (init_tx, init_rx) = channel::<Result<KeymapModel, String>>();
    let quality = cfg.capture.jpeg_quality;
    std::thread::spawn(move || match Engine::new(quality) {
        Ok((engine, model)) => {
            let _ = init_tx.send(Ok(model));
            engine.run(engine_rx);
        }
        Err(e) => {
            let _ = init_tx.send(Err(e));
        }
    });
    let model = match init_rx.recv_timeout(Duration::from_secs(20)) {
        Ok(Ok(m)) => Arc::new(m),
        Ok(Err(e)) => {
            eprintln!("cu-broker: wayland engine init failed: {e}");
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("cu-broker: wayland engine init timeout: {e}");
            std::process::exit(1);
        }
    };

    let ctx = Arc::new(Ctx {
        engine_tx,
        model,
        gates: Gates::new(),
        journal,
        token,
        fresh: Duration::from_millis(cfg.capture.fresh_ms),
        input_lock: Mutex::new(()),
    });
    let addr = format!("{}:{}", cfg.broker.bind, cfg.broker.port);
    let listener = TcpListener::bind(&addr).unwrap_or_else(|e| {
        eprintln!("cu-broker: bind {addr}: {e}");
        std::process::exit(1);
    });
    eprintln!("cu-broker listening on {addr}");
    ctx.journal.log(&json!({"ts_ms": now_ms(), "op": "broker_start", "addr": addr}));
    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                let c = ctx.clone();
                std::thread::spawn(move || handle_conn(s, c));
            }
            Err(_) => continue,
        }
    }
}
