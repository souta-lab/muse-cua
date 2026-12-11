//! Minimal sway IPC client (i3-ipc wire format over the session socket).
//! One short-lived connection per request: stateless and always current.

use serde_json::Value;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;

const MAGIC: &[u8; 6] = b"i3-ipc";
const GET_OUTPUTS: u32 = 3;
const GET_TREE: u32 = 4;
const RUN_COMMAND: u32 = 0;

pub fn sock_path() -> Option<String> {
    if let Ok(s) = std::env::var("SWAYSOCK") {
        if !s.is_empty() {
            return Some(s);
        }
    }
    let rt = std::env::var("XDG_RUNTIME_DIR")
        .unwrap_or_else(|_| format!("/run/user/{}", unsafe { libc::getuid() }));
    let mut best: Option<String> = None;
    if let Ok(rd) = std::fs::read_dir(&rt) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with("sway-ipc.") && name.ends_with(".sock") {
                best = Some(format!("{rt}/{name}"));
                break;
            }
        }
    }
    best
}

fn request(msg_type: u32, payload: &str) -> Result<Value, String> {
    let path = sock_path().ok_or("SWAYSOCK not found")?;
    let mut s = UnixStream::connect(&path).map_err(|e| format!("sway connect: {e}"))?;
    let mut hdr = Vec::with_capacity(14);
    hdr.extend_from_slice(MAGIC);
    hdr.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    hdr.extend_from_slice(&msg_type.to_le_bytes());
    s.write_all(&hdr).and_then(|_| s.write_all(payload.as_bytes()))
        .map_err(|e| format!("sway write: {e}"))?;
    let mut h = [0u8; 14];
    s.read_exact(&mut h).map_err(|e| format!("sway read hdr: {e}"))?;
    if &h[0..6] != MAGIC {
        return Err("sway ipc: bad magic".into());
    }
    let len = u32::from_le_bytes(h[6..10].try_into().unwrap()) as usize;
    let mut buf = vec![0u8; len];
    s.read_exact(&mut buf).map_err(|e| format!("sway read body: {e}"))?;
    serde_json::from_slice(&buf).map_err(|e| format!("sway json: {e}"))
}

pub fn get_outputs() -> Result<Value, String> {
    request(GET_OUTPUTS, "")
}

pub fn get_tree() -> Result<Value, String> {
    request(GET_TREE, "")
}

pub fn run_command(cmd: &str) -> Result<Value, String> {
    request(RUN_COMMAND, cmd)
}

#[derive(Debug, Clone)]
pub struct OutputInfo {
    pub name: String,
    pub x: i64,
    pub y: i64,
    pub width: i64,
    pub height: i64,
    pub scale: f64,
    pub focused: bool,
    pub active: bool,
}

pub fn outputs() -> Result<Vec<OutputInfo>, String> {
    let v = get_outputs()?;
    let mut out = Vec::new();
    if let Some(arr) = v.as_array() {
        for o in arr {
            let rect = &o["rect"];
            out.push(OutputInfo {
                name: o["name"].as_str().unwrap_or("").to_string(),
                x: rect["x"].as_i64().unwrap_or(0),
                y: rect["y"].as_i64().unwrap_or(0),
                width: rect["width"].as_i64().unwrap_or(0),
                height: rect["height"].as_i64().unwrap_or(0),
                scale: o["scale"].as_f64().unwrap_or(1.0),
                focused: o["focused"].as_bool().unwrap_or(false),
                active: o["active"].as_bool().unwrap_or(false),
            });
        }
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct WinInfo {
    pub id: i64,
    pub name: String,
    pub app_id: String,
    pub x: i64,
    pub y: i64,
    pub width: i64,
    pub height: i64,
    pub focused: bool,
    pub floating: bool,
}

fn collect_windows(node: &Value, floating: bool, acc: &mut Vec<WinInfo>) {
    let ty = node["type"].as_str().unwrap_or("");
    if ty == "con" || ty == "floating_con" {
        let has_layout_children = node["nodes"].as_array().map(|a| !a.is_empty()).unwrap_or(false);
        let app = node["app_id"].as_str().map(|s| s.to_string()).or_else(|| {
            node["window_properties"]["class"].as_str().map(|s| s.to_string())
        });
        if let Some(app_id) = app {
            if !has_layout_children {
                let r = &node["rect"];
                acc.push(WinInfo {
                    id: node["id"].as_i64().unwrap_or(0),
                    name: node["name"].as_str().unwrap_or("").to_string(),
                    app_id,
                    x: r["x"].as_i64().unwrap_or(0),
                    y: r["y"].as_i64().unwrap_or(0),
                    width: r["width"].as_i64().unwrap_or(0),
                    height: r["height"].as_i64().unwrap_or(0),
                    focused: node["focused"].as_bool().unwrap_or(false),
                    floating: floating || ty == "floating_con",
                });
            }
        }
    }
    if let Some(nodes) = node["nodes"].as_array() {
        for n in nodes {
            collect_windows(n, floating, acc);
        }
    }
    if let Some(nodes) = node["floating_nodes"].as_array() {
        for n in nodes {
            collect_windows(n, true, acc);
        }
    }
}

/// Windows on the given output's *visible* workspaces, bottom-to-top
/// (tiling first, floating last = on top).
pub fn windows_on_output(tree: &Value, output_name: &str) -> Vec<WinInfo> {
    fn find_output<'a>(node: &'a Value, name: &str) -> Option<&'a Value> {
        if node["type"].as_str() == Some("output") && node["name"].as_str() == Some(name) {
            return Some(node);
        }
        for key in ["nodes", "floating_nodes"] {
            if let Some(arr) = node[key].as_array() {
                for n in arr {
                    if let Some(f) = find_output(n, name) {
                        return Some(f);
                    }
                }
            }
        }
        None
    }
    let mut acc = Vec::new();
    if let Some(out) = find_output(tree, output_name) {
        let current_ws = out["current_workspace"].as_str().unwrap_or("");
        if let Some(wss) = out["nodes"].as_array() {
            for ws in wss {
                if ws["name"].as_str() == Some(current_ws) {
                    collect_windows(ws, false, &mut acc);
                }
            }
        }
    }
    acc
}

/// The focused window on the output (from sway's focus chain), if any.
pub fn focused_window_on_output(tree: &Value, output_name: &str) -> Option<WinInfo> {
    windows_on_output(tree, output_name)
        .into_iter()
        .find(|w| w.focused)
}

/// Topmost window containing the layout point (x, y), if any.
pub fn window_at(windows: &[WinInfo], x: i64, y: i64) -> Option<&WinInfo> {
    windows
        .iter()
        .rev()
        .find(|w| x >= w.x && x < w.x + w.width && y >= w.y && y < w.y + w.height)
}
