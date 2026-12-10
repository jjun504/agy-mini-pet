use crate::config::home_dir;
use crate::pet::{discover_pets, generate_pet_thumb_png};
use crate::state::PetStateId;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::atomic::AtomicIsize;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const REPO_SLUG: &str = "jjun504/agy-mini-pet";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PetItemView {
    pub id: String,
    pub display_name: String,
    pub frame_width: u32,
    pub frame_height: u32,
    pub grid_columns: u32,
    pub grid_rows: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedStatus {
    pub selected_pet: String,
    pub scale: f32,
    pub idle_speed: f32,
    pub show_bubble: bool,
    pub visible: bool,
    pub always_on_top: bool,
    pub language: String,
    pub version: String,
    pub active_state: PetStateId,
    pub status_text: Option<String>,
    pub last_hook_event: Option<String>,
    pub x: i32,
    pub y: i32,
    pub pets: Vec<PetItemView>,
}

#[derive(Debug, Clone)]
pub enum UiCommand {
    SelectPet(String),
    SetScale(f32),
    SetIdleSpeed(f32),
    SetShowBubble(bool),
    SetVisible(bool),
    SetAlwaysOnTop(bool),
    SetLanguage(String),
    ResetPosition { center: bool },
    PreviewState(PetStateId),
    RescanPets,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "camelCase", rename_all_fields = "camelCase")]
enum ActionRequest {
    SelectPet { id: String },
    SetScale { scale: f32 },
    SetIdleSpeed { idle_speed: f32 },
    SetShowBubble { show_bubble: bool },
    SetVisible { visible: bool },
    SetAlwaysOnTop { always_on_top: bool },
    SetLanguage { language: String },
    ResetPosition { #[serde(default)] center: bool },
    PreviewState { state: PetStateId },
    RescanPets,
    ApplyUpdate,
}

type ThumbCache = Arc<Mutex<HashMap<String, Vec<u8>>>>;

pub fn start_sidecar_http(
    port: u16,
    token: Option<String>,
    status: Arc<Mutex<SharedStatus>>,
    cmd_tx: Sender<UiCommand>,
    ui_hwnd: Arc<AtomicIsize>,
) {
    let thumb_cache: ThumbCache = Arc::new(Mutex::new(HashMap::new()));
    thread::spawn(move || {
        let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) else {
            return;
        };
        let _ = writeln!(std::io::stdout(), "[sidecar] listening on 127.0.0.1:{port}");
        let _ = std::io::stdout().flush();

        for stream in listener.incoming().flatten() {
            let token = token.clone();
            let status = Arc::clone(&status);
            let cmd_tx = cmd_tx.clone();
            let thumb_cache = Arc::clone(&thumb_cache);
            let ui_hwnd = Arc::clone(&ui_hwnd);
            thread::spawn(move || {
                handle_connection(
                    stream,
                    token.as_deref(),
                    &status,
                    &cmd_tx,
                    &thumb_cache,
                    &ui_hwnd,
                );
            });
        }
    });
}

fn handle_connection(
    mut stream: TcpStream,
    expected_token: Option<&str>,
    status: &Arc<Mutex<SharedStatus>>,
    cmd_tx: &Sender<UiCommand>,
    thumb_cache: &ThumbCache,
    ui_hwnd: &AtomicIsize,
) {
    let mut reader = BufReader::new(stream.try_clone().unwrap_or_else(|_| stream.try_clone().unwrap()));
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    let method = parts[0];
    let raw_target = parts[1];

    let mut headers: HashMap<String, String> = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_len = headers
        .get("content-length")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0)
        .min(1024 * 1024);
    let mut body_bytes = vec![0u8; content_len];
    if content_len > 0 {
        let _ = reader.read_exact(&mut body_bytes);
    }

    let (path, query_str) = raw_target
        .split_once('?')
        .map(|(p, q)| (p, q))
        .unwrap_or((raw_target, ""));
    let query = parse_query(query_str);

    if method != "GET" && path != "/preload.js" {
        if let Some(expected) = expected_token {
            let provided = headers
                .get("x-sidecar-token")
                .map(String::as_str)
                .or_else(|| query.get("token").map(String::as_str));
            if provided != Some(expected) {
                write_response(
                    &mut stream,
                    401,
                    "application/json; charset=utf-8",
                    br#"{"error":"unauthorized"}"#,
                );
                return;
            }
        }
    }

    match (method, path) {
        ("GET", "/") => {
            write_response(&mut stream, 200, "text/html; charset=utf-8", SIDEBAR_HTML.as_bytes());
        }
        ("GET", "/preload.js") => {
            let preload = load_host_preload();
            write_response(
                &mut stream,
                200,
                "application/javascript; charset=utf-8",
                preload.as_bytes(),
            );
        }
        ("GET", "/api/update-check") => {
            let current = env!("CARGO_PKG_VERSION").to_string();
            let latest = fetch_latest_version();
            let update_available = latest
                .as_deref()
                .map(|l| is_newer_version(l, &current))
                .unwrap_or(false);
            let body = json!({
                "currentVersion": current,
                "latestVersion": latest,
                "updateAvailable": update_available,
            })
            .to_string();
            write_response(
                &mut stream,
                200,
                "application/json; charset=utf-8",
                body.as_bytes(),
            );
        }
        ("GET", "/api/state") => {
            let json_str = status
                .lock()
                .ok()
                .and_then(|s| serde_json::to_string(&*s).ok())
                .unwrap_or_else(|| "{}".to_string());
            write_response(
                &mut stream,
                200,
                "application/json; charset=utf-8",
                json_str.as_bytes(),
            );
        }
        ("GET", "/api/logo") => {
            let logo_path = home_dir()
                .join(".gemini")
                .join("config")
                .join("plugins")
                .join("agy-mini-pet")
                .join("assets")
                .join("logo.jpg");
            let Ok(bytes) = fs::read(logo_path) else {
                write_response(&mut stream, 404, "text/plain", b"not found");
                return;
            };
            write_response_cached(
                &mut stream,
                200,
                "image/jpeg",
                &bytes,
                "public, max-age=86400",
            );
        }
        ("GET", "/api/thumb") => {
            let Some(id) = query.get("id") else {
                write_response(&mut stream, 400, "text/plain", b"missing id");
                return;
            };
            if let Ok(cache) = thumb_cache.lock() {
                if let Some(bytes) = cache.get(id) {
                    write_response_cached(
                        &mut stream,
                        200,
                        "image/png",
                        bytes,
                        "public, max-age=3600",
                    );
                    return;
                }
            }
            let pets = discover_pets();
            let Some(pet) = pets.into_iter().find(|p| p.id == *id) else {
                write_response(&mut stream, 404, "text/plain", b"not found");
                return;
            };
            let Some(png_bytes) = generate_pet_thumb_png(&pet) else {
                write_response(&mut stream, 500, "text/plain", b"thumb decode error");
                return;
            };
            if let Ok(mut cache) = thumb_cache.lock() {
                cache.insert(id.clone(), png_bytes.clone());
            }
            write_response_cached(
                &mut stream,
                200,
                "image/png",
                &png_bytes,
                "public, max-age=3600",
            );
        }
        ("GET", "/api/sprite") => {
            let Some(id) = query.get("id") else {
                write_response(&mut stream, 400, "text/plain", b"missing id");
                return;
            };
            let pets = discover_pets();
            let Some(pet) = pets.into_iter().find(|p| p.id == *id) else {
                write_response(&mut stream, 404, "text/plain", b"not found");
                return;
            };
            let Ok(bytes) = fs::read(&pet.sprite_path) else {
                write_response(&mut stream, 404, "text/plain", b"read error");
                return;
            };
            let ct = if pet.sprite_path.extension().and_then(|e| e.to_str()) == Some("png") {
                "image/png"
            } else {
                "image/webp"
            };
            write_response_cached(&mut stream, 200, ct, &bytes, "public, max-age=3600");
        }
        ("POST", "/api/action") => {
            let parsed: Result<ActionRequest, _> = serde_json::from_slice(&body_bytes);
            match parsed {
                Ok(req) => {
                    if matches!(req, ActionRequest::ApplyUpdate) {
                        spawn_hot_update();
                        let body = json!({ "ok": true, "updating": true }).to_string();
                        write_response(
                            &mut stream,
                            200,
                            "application/json; charset=utf-8",
                            body.as_bytes(),
                        );
                        return;
                    }
                    let cmd = match req {
                        ActionRequest::SelectPet { id } => UiCommand::SelectPet(id),
                        ActionRequest::SetScale { scale } => UiCommand::SetScale(scale),
                        ActionRequest::SetIdleSpeed { idle_speed } => {
                            UiCommand::SetIdleSpeed(idle_speed)
                        }
                        ActionRequest::SetShowBubble { show_bubble } => {
                            UiCommand::SetShowBubble(show_bubble)
                        }
                        ActionRequest::SetVisible { visible } => UiCommand::SetVisible(visible),
                        ActionRequest::SetAlwaysOnTop { always_on_top } => {
                            UiCommand::SetAlwaysOnTop(always_on_top)
                        }
                        ActionRequest::SetLanguage { language } => {
                            UiCommand::SetLanguage(language)
                        }
                        ActionRequest::ResetPosition { center } => {
                            UiCommand::ResetPosition { center }
                        }
                        ActionRequest::PreviewState { state } => UiCommand::PreviewState(state),
                        ActionRequest::RescanPets => {
                            if let Ok(mut cache) = thumb_cache.lock() {
                                cache.clear();
                            }
                            UiCommand::RescanPets
                        }
                        ActionRequest::ApplyUpdate => unreachable!(),
                    };
                    let _ = cmd_tx.send(cmd);
                    crate::win32_ui::wake_ui_window(ui_hwnd);
                    thread::sleep(std::time::Duration::from_millis(25));
                    let body = status
                        .lock()
                        .ok()
                        .and_then(|s| serde_json::to_string(&*s).ok())
                        .unwrap_or_else(|| json!({"ok": true}).to_string());
                    write_response(
                        &mut stream,
                        200,
                        "application/json; charset=utf-8",
                        body.as_bytes(),
                    );
                }
                Err(e) => {
                    let body = json!({ "error": format!("{e}") }).to_string();
                    write_response(
                        &mut stream,
                        400,
                        "application/json; charset=utf-8",
                        body.as_bytes(),
                    );
                }
            }
        }
        ("POST", "/_sidecar/send-message" | "/_sidecar/new-conversation" | "/_sidecar/get-conversation-metadata") => {
            let empty = Value::Object(Default::default()).to_string();
            write_response(&mut stream, 200, "application/json", empty.as_bytes());
        }
        _ => {
            write_response(&mut stream, 404, "text/plain", b"Not found");
        }
    }
}

fn fetch_latest_version() -> Option<String> {
    let api_url = format!("https://api.github.com/repos/{REPO_SLUG}/releases/latest");
    if let Ok(out) = Command::new("curl.exe")
        .args(["-fsSL", "--max-time", "5", "-A", "agy-mini-pet", &api_url])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        if out.status.success() {
            if let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) {
                if let Some(tag) = v.get("tag_name").and_then(Value::as_str) {
                    let clean = tag.trim().trim_start_matches('v').to_string();
                    if !clean.is_empty() {
                        return Some(clean);
                    }
                }
            }
        }
    }
    let raw_url = format!("https://raw.githubusercontent.com/{REPO_SLUG}/main/plugin.json");
    let out = Command::new("curl.exe")
        .args(["-fsSL", "--max-time", "5", "-A", "agy-mini-pet", &raw_url])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v: Value = serde_json::from_slice(&out.stdout).ok()?;
    v.get("version")
        .and_then(Value::as_str)
        .map(|s| s.trim().trim_start_matches('v').to_string())
        .filter(|s| !s.is_empty())
}

fn parse_semver(s: &str) -> (u64, u64, u64) {
    let mut parts = s
        .trim()
        .trim_start_matches('v')
        .split(['.', '-'])
        .filter_map(|p| p.parse::<u64>().ok());
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

fn is_newer_version(latest: &str, current: &str) -> bool {
    parse_semver(latest) > parse_semver(current)
}

fn spawn_hot_update() {
    let script = format!(
        "Start-Sleep -Milliseconds 300; irm https://raw.githubusercontent.com/{REPO_SLUG}/main/install.ps1 | iex; $exe = Join-Path $env:USERPROFILE '.gemini\\config\\plugins\\agy-mini-pet\\bin\\agy-mini-pet.exe'; if ((Test-Path $exe) -and -not (Get-Process agy-mini-pet -ErrorAction SilentlyContinue)) {{ Start-Process -FilePath $exe -WindowStyle Hidden }}"
    );
    let _ = Command::new("powershell")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

fn load_host_preload() -> String {
    let preload_path = home_dir()
        .join(".gemini")
        .join("antigravity")
        .join("lib")
        .join("node_modules")
        .join("sidecar_sdk")
        .join("preload.js");
    fs::read_to_string(preload_path).unwrap_or_default()
}

fn parse_query(q: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(percent_decode(k), percent_decode(v));
    }
    map
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn write_response(stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8]) {
    write_response_cached(stream, status, content_type, body, "no-store");
}

fn write_response_cached(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    cache_control: &str,
) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        _ => "Error",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: {cache_control}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Write);
}

const SIDEBAR_HTML: &str = r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1" />
<title>Antigravity Mini Pet</title>
<style>
  :root {
    color-scheme: light dark;
    --bg: light-dark(#f8f9fa, #141416);
    --card: light-dark(#ffffff, #1e1e22);
    --border: light-dark(rgba(0,0,0,.09), rgba(255,255,255,.10));
    --fg: light-dark(#18181b, #ececef);
    --muted: light-dark(#6b7280, #9ca3af);
    --accent: #3b82f6;
  }
  * { box-sizing: border-box; margin: 0; padding: 0; }
  body {
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", "Microsoft YaHei UI", sans-serif;
    font-size: 12.5px;
    background: var(--bg);
    color: var(--fg);
    padding: 12px;
    line-height: 1.45;
  }
  .header { display: flex; align-items: center; justify-content: space-between; margin-bottom: 10px; gap: 8px; }
  .title { font-size: 14px; font-weight: 600; display: flex; align-items: center; gap: 6px; min-width: 0; }
  .header-right { display: flex; align-items: center; gap: 6px; flex-shrink: 0; }
  .lang-btn { font-size: 11px; padding: 2px 7px; border-radius: 6px; font-weight: 500; }
  .update-banner {
    display: none;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    background: rgba(59,130,246,.12);
    border: 1px solid rgba(59,130,246,.35);
    border-radius: 10px;
    padding: 8px 10px;
    margin-bottom: 10px;
  }
  .update-banner.show { display: flex; }
  .update-text { font-size: 12px; font-weight: 500; color: var(--fg); }
  .btn-primary { background: var(--accent); border-color: var(--accent); color: #fff; font-weight: 500; }
  .btn-primary:hover { opacity: .9; }
  .btn-primary:disabled { opacity: .6; cursor: default; }
  .card {
    background: var(--card);
    border: 1px solid var(--border);
    border-radius: 10px;
    padding: 10px 12px;
    margin-bottom: 10px;
  }
  .card-title { font-size: 11.5px; font-weight: 600; color: var(--muted); margin-bottom: 8px; display: flex; justify-content: space-between; align-items: center; }
  .row { display: flex; align-items: center; justify-content: space-between; gap: 8px; padding: 5px 0; }
  .row + .row { border-top: 1px solid var(--border); }
  .btn-group { display: flex; flex-wrap: wrap; gap: 6px; }
  button {
    font: inherit;
    font-size: 11.5px;
    padding: 4px 9px;
    border-radius: 6px;
    border: 1px solid var(--border);
    background: transparent;
    color: var(--fg);
    cursor: pointer;
    transition: background .12s, border-color .12s;
  }
  button:not(.switch):not(.active):hover { background: rgba(128,128,128,.12); }
  button.active { background: var(--accent); border-color: var(--accent); color: #fff; }
  .switch { position: relative; width: 34px; height: 18px; border-radius: 999px; background: rgba(128,128,128,.35); border: 0; padding: 0; cursor: pointer; flex-shrink: 0; }
  .switch::after { content: ""; position: absolute; top: 2px; left: 2px; width: 14px; height: 14px; border-radius: 50%; background: #fff; transition: transform .15s; }
  .switch.on { background: var(--accent); }
  .switch.on::after { transform: translateX(16px); }
  .slider-wrap { display: flex; align-items: center; gap: 8px; flex: 1; justify-content: flex-end; max-width: 190px; }
  .slider-wrap input[type="range"] { width: 120px; accent-color: var(--accent); cursor: pointer; }
  .slider-val { min-width: 42px; text-align: right; font-variant-numeric: tabular-nums; font-size: 11.5px; color: var(--muted); }
  .pet-grid { display: grid; grid-template-columns: repeat(auto-fill, minmax(112px, 1fr)); gap: 8px; }
  .pet-card {
    border: 1px solid var(--border);
    border-radius: 8px;
    padding: 8px;
    text-align: center;
    cursor: pointer;
    transition: border-color .15s, background .15s;
  }
  .pet-card:hover { background: rgba(128,128,128,.08); }
  .pet-card.selected { border-color: var(--accent); background: rgba(59,130,246,.08); }
  .pet-preview {
    width: 64px; height: 69px; margin: 0 auto 4px;
    object-fit: contain;
    display: block;
  }
  .pet-name { font-size: 12px; font-weight: 500; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .hint { font-size: 11px; color: var(--muted); margin-top: 6px; }
  code { font-family: ui-monospace, Consolas, monospace; font-size: 11px; background: rgba(128,128,128,.14); padding: 1px 4px; border-radius: 4px; }
  .meta { font-size: 11px; color: var(--muted); }
</style>
</head>
<body>
  <div class="header">
    <div class="title"><img src="/api/logo" alt="" style="width:20px;height:20px;border-radius:6px;object-fit:cover;" onerror="this.style.display='none'" />Antigravity Mini Pet</div>
    <div class="header-right">
      <button class="lang-btn" id="btnCheckUpdate" title="Check Updates">v0.1.0</button>
      <button class="lang-btn" id="btnLang">EN</button>
    </div>
  </div>
  <div class="meta" id="metaInfo" style="margin-bottom:10px;">加载中...</div>

  <div class="update-banner" id="updateBanner">
    <span class="update-text" id="updateText"></span>
    <button class="btn-primary" id="btnApplyUpdate"></button>
  </div>

  <div class="card">
    <div class="card-title" id="tWinTitle">桌宠窗口</div>
    <div class="row">
      <span id="tShowPet">显示桌面宠物</span>
      <button class="switch" id="toggleVisible" aria-label="Show Pet"></button>
    </div>
    <div class="row">
      <span id="tShowBubble">工作状态气泡</span>
      <button class="switch" id="toggleBubble" aria-label="Show Bubble"></button>
    </div>
    <div class="row">
      <span id="tAlwaysTop">窗口置顶</span>
      <button class="switch" id="toggleTopmost" aria-label="Always on Top"></button>
    </div>
    <div class="row">
      <span id="tResetPos">位置重置</span>
      <div class="btn-group">
        <button id="btnCenter">移到屏幕中央</button>
        <button id="btnBottomRight">右下角</button>
      </div>
    </div>
  </div>

  <div class="card">
    <div class="card-title" id="tSpeedTitle">待机速度 &amp; 缩放</div>
    <div class="row">
      <span id="tIdleSpeed">Idle 速度</span>
      <div class="slider-wrap">
        <input type="range" id="idleSpeedSlider" min="0.1" max="2.0" step="0.05" value="1.0" />
        <span class="slider-val" id="idleSpeedVal">1.00x</span>
      </div>
    </div>
    <div class="row">
      <span id="tScale">缩放比例</span>
      <div class="slider-wrap">
        <input type="range" id="scaleSlider" min="0.3" max="1.8" step="0.05" value="0.75" />
        <span class="slider-val" id="scaleVal">75%</span>
      </div>
    </div>
  </div>

  <div class="card">
    <div class="card-title">
      <span id="tSkinsTitle">宠物皮肤（兼容 Codex Pets）</span>
      <button id="btnRescan">重新扫描</button>
    </div>
    <div class="pet-grid" id="petGrid"></div>
    <div class="hint" id="tSkinsHint">终端运行 <code>npx codex-pets add &lt;宠物名&gt;</code> 后点「重新扫描」即可切换。</div>
  </div>

  <div class="card">
    <div class="card-title">
      <span id="tPreviewTitle">预览动作</span>
      <span class="meta" id="hookMeta"></span>
    </div>
    <div class="btn-group" id="stateGroup"></div>
  </div>

<script>
const token = new URLSearchParams(location.search).get('token') || '';
const I18N = {
  zh: {
    langBtn: 'EN',
    winTitle: '桌宠窗口',
    showPet: '显示桌面宠物',
    showBubble: '工作状态气泡',
    alwaysTop: '窗口置顶',
    resetPos: '位置重置',
    center: '屏幕中央',
    bottomRight: '右下角',
    speedTitle: '待机速度 & 缩放',
    idleSpeed: 'Idle 速度',
    scale: '缩放比例',
    skinsTitle: '宠物皮肤（兼容 Codex Pets）',
    rescan: '重新扫描',
    skinsHint: '终端运行 <code>npx codex-pets add &lt;宠物名&gt;</code> 后点「重新扫描」即可切换。',
    previewTitle: '预览动作',
    waitingHook: '等待 Hook 事件',
    recentHook: '最近 Hook: ',
    updateFound: (v) => `发现新版本 v${v}`,
    updateBtn: '立即热更新',
    updating: '正在热更新...',
    upToDate: '已是最新',
    states: {
      idle: '待机', running: '工作中', review: '已完成/审查',
      waiting: '等待确认', waving: '打招呼', jumping: '跳跃', failed: '出错'
    },
  },
  en: {
    langBtn: '中',
    winTitle: 'Pet Window',
    showPet: 'Show Desktop Pet',
    showBubble: 'Status Bubble',
    alwaysTop: 'Always on Top',
    resetPos: 'Position',
    center: 'Center',
    bottomRight: 'Bottom Right',
    speedTitle: 'Idle Speed & Scale',
    idleSpeed: 'Idle Speed',
    scale: 'Scale',
    skinsTitle: 'Pet Skins (Codex Pets)',
    rescan: 'Rescan',
    skinsHint: 'Run <code>npx codex-pets add &lt;name&gt;</code> then click Rescan.',
    previewTitle: 'Preview States',
    waitingHook: 'Waiting for Hook',
    recentHook: 'Last Hook: ',
    updateFound: (v) => `Update v${v} available`,
    updateBtn: 'Hot Update',
    updating: 'Updating...',
    upToDate: 'Up to date',
    states: {
      idle: 'Idle', running: 'Running', review: 'Done / Review',
      waiting: 'Waiting', waving: 'Waving', jumping: 'Jumping', failed: 'Failed'
    },
  },
};
const STATE_IDS = ['idle', 'running', 'review', 'waiting', 'waving', 'jumping', 'failed'];

let latestState = null;
let currentLang = 'zh';
let updateInfo = null;
let isUpdating = false;
let renderedPetsKey = '';
let thumbRev = 0;
let draggingIdle = false;
let draggingScale = false;

async function api(path, body) {
  const opts = body ? {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', ...(token ? { 'x-sidecar-token': token } : {}) },
    body: JSON.stringify(body),
  } : {};
  const url = token ? `${path}${path.includes('?') ? '&' : '?'}token=${encodeURIComponent(token)}` : path;
  const res = await fetch(url, opts);
  const data = await res.json();
  if (!res.ok || data.error) {
    throw new Error(data.error || `HTTP ${res.status}`);
  }
  return data;
}

function applyLang(lang) {
  currentLang = lang === 'en' ? 'en' : 'zh';
  const t = I18N[currentLang];
  document.documentElement.lang = currentLang === 'en' ? 'en' : 'zh-CN';
  document.getElementById('btnLang').textContent = t.langBtn;
  document.getElementById('tWinTitle').textContent = t.winTitle;
  document.getElementById('tShowPet').textContent = t.showPet;
  document.getElementById('tShowBubble').textContent = t.showBubble;
  document.getElementById('tAlwaysTop').textContent = t.alwaysTop;
  document.getElementById('tResetPos').textContent = t.resetPos;
  document.getElementById('btnCenter').textContent = t.center;
  document.getElementById('btnBottomRight').textContent = t.bottomRight;
  document.getElementById('tSpeedTitle').textContent = t.speedTitle;
  document.getElementById('tIdleSpeed').textContent = t.idleSpeed;
  document.getElementById('tScale').textContent = t.scale;
  document.getElementById('tSkinsTitle').textContent = t.skinsTitle;
  document.getElementById('btnRescan').textContent = t.rescan;
  document.getElementById('tSkinsHint').innerHTML = t.skinsHint;
  document.getElementById('tPreviewTitle').textContent = t.previewTitle;
  for (const b of document.querySelectorAll('#stateGroup button')) {
    b.textContent = t.states[b.dataset.id] || b.dataset.id;
  }
  renderUpdateBanner();
}

function renderUpdateBanner() {
  const t = I18N[currentLang];
  const banner = document.getElementById('updateBanner');
  const btn = document.getElementById('btnApplyUpdate');
  const verBtn = document.getElementById('btnCheckUpdate');
  const curVer = (latestState && latestState.version) || (updateInfo && updateInfo.currentVersion) || '0.1.0';
  verBtn.textContent = `v${curVer}`;
  if (updateInfo && updateInfo.updateAvailable && updateInfo.latestVersion) {
    banner.classList.add('show');
    document.getElementById('updateText').textContent = t.updateFound(updateInfo.latestVersion);
    btn.textContent = isUpdating ? t.updating : t.updateBtn;
    btn.disabled = isUpdating;
  } else {
    banner.classList.remove('show');
  }
}

function checkUpdates(manual) {
  api('/api/update-check').then((info) => {
    updateInfo = info;
    renderUpdateBanner();
    if (manual && !info.updateAvailable) {
      const verBtn = document.getElementById('btnCheckUpdate');
      verBtn.textContent = I18N[currentLang].upToDate;
      setTimeout(renderUpdateBanner, 1800);
    }
  }).catch(() => {});
}

function initStaticControls() {
  const stg = document.getElementById('stateGroup');
  for (const id of STATE_IDS) {
    const b = document.createElement('button');
    b.dataset.id = id;
    b.textContent = I18N[currentLang].states[id];
    b.onclick = () => api('/api/action', { action: 'previewState', state: id }).then(render).catch(() => {});
    stg.appendChild(b);
  }

  const idleSlider = document.getElementById('idleSpeedSlider');
  const idleVal = document.getElementById('idleSpeedVal');
  idleSlider.addEventListener('pointerdown', () => { draggingIdle = true; });
  idleSlider.addEventListener('pointerup', () => { draggingIdle = false; });
  idleSlider.addEventListener('input', () => {
    const v = parseFloat(idleSlider.value);
    idleVal.textContent = `${v.toFixed(2)}x`;
  });
  idleSlider.addEventListener('change', () => {
    draggingIdle = false;
    const v = parseFloat(idleSlider.value);
    idleVal.textContent = `${v.toFixed(2)}x`;
    api('/api/action', { action: 'setIdleSpeed', idleSpeed: v }).then(render).catch(() => {});
  });

  const scaleSlider = document.getElementById('scaleSlider');
  const scaleVal = document.getElementById('scaleVal');
  scaleSlider.addEventListener('pointerdown', () => { draggingScale = true; });
  scaleSlider.addEventListener('pointerup', () => { draggingScale = false; });
  scaleSlider.addEventListener('input', () => {
    const v = parseFloat(scaleSlider.value);
    scaleVal.textContent = `${Math.round(v * 100)}%`;
  });
  scaleSlider.addEventListener('change', () => {
    draggingScale = false;
    const v = parseFloat(scaleSlider.value);
    scaleVal.textContent = `${Math.round(v * 100)}%`;
    api('/api/action', { action: 'setScale', scale: v }).then(render).catch(() => {});
  });
}

function render(s) {
  if (!s || typeof s !== 'object' || !Array.isArray(s.pets)) return;
  latestState = s;
  if (s.language && s.language !== currentLang) {
    applyLang(s.language);
  } else {
    renderUpdateBanner();
  }
  const t = I18N[currentLang];
  const txt = s.statusText ? ` · ${s.statusText}` : '';
  document.getElementById('metaInfo').textContent = `${s.activeState || 'idle'}${txt} (${s.x}, ${s.y})`;
  document.getElementById('hookMeta').textContent = s.lastHookEvent ? `${t.recentHook}${s.lastHookEvent}` : t.waitingHook;

  document.getElementById('toggleVisible').classList.toggle('on', !!s.visible);
  document.getElementById('toggleBubble').classList.toggle('on', s.showBubble !== false);
  document.getElementById('toggleTopmost').classList.toggle('on', !!s.alwaysOnTop);

  if (!draggingIdle) {
    const v = Number(s.idleSpeed ?? 1.0);
    document.getElementById('idleSpeedSlider').value = String(v);
    document.getElementById('idleSpeedVal').textContent = `${v.toFixed(2)}x`;
  }
  if (!draggingScale) {
    const v = Number(s.scale ?? 0.75);
    document.getElementById('scaleSlider').value = String(v);
    document.getElementById('scaleVal').textContent = `${Math.round(v * 100)}%`;
  }

  for (const b of document.querySelectorAll('#stateGroup button')) {
    b.classList.toggle('active', s.activeState === b.dataset.id);
  }

  const pets = s.pets || [];
  const petsKey = `${thumbRev}|` + pets.map(p => `${p.id}:${p.displayName}`).join('|');
  const pg = document.getElementById('petGrid');
  if (petsKey !== renderedPetsKey) {
    renderedPetsKey = petsKey;
    pg.innerHTML = '';
    for (const p of pets) {
      const c = document.createElement('div');
      c.className = 'pet-card';
      c.dataset.id = p.id;
      const pv = document.createElement('img');
      pv.className = 'pet-preview';
      pv.alt = p.displayName || p.id;
      pv.decoding = 'async';
      pv.src = `/api/thumb?id=${encodeURIComponent(p.id)}&v=${thumbRev}${token ? '&token=' + encodeURIComponent(token) : ''}`;
      const nm = document.createElement('div');
      nm.className = 'pet-name';
      nm.textContent = p.displayName || p.id;
      c.appendChild(pv);
      c.appendChild(nm);
      c.onclick = () => api('/api/action', { action: 'selectPet', id: p.id }).then(render).catch(() => {});
      pg.appendChild(c);
    }
  }
  for (const c of pg.querySelectorAll('.pet-card')) {
    c.classList.toggle('selected', c.dataset.id === s.selectedPet);
  }
}

initStaticControls();
applyLang(currentLang);
document.getElementById('btnLang').onclick = () => {
  const next = currentLang === 'zh' ? 'en' : 'zh';
  applyLang(next);
  api('/api/action', { action: 'setLanguage', language: next }).then(render).catch(() => {});
};
document.getElementById('btnCheckUpdate').onclick = () => checkUpdates(true);
document.getElementById('btnApplyUpdate').onclick = () => {
  if (isUpdating) return;
  isUpdating = true;
  renderUpdateBanner();
  api('/api/action', { action: 'applyUpdate' }).catch(() => {});
  setTimeout(() => {
    isUpdating = false;
    checkUpdates(false);
    refreshState();
  }, 4500);
};
document.getElementById('toggleVisible').onclick = () => latestState && api('/api/action', { action: 'setVisible', visible: !latestState.visible }).then(render).catch(() => {});
document.getElementById('toggleBubble').onclick = () => latestState && api('/api/action', { action: 'setShowBubble', showBubble: !latestState.showBubble }).then(render).catch(() => {});
document.getElementById('toggleTopmost').onclick = () => latestState && api('/api/action', { action: 'setAlwaysOnTop', alwaysOnTop: !latestState.alwaysOnTop }).then(render).catch(() => {});
document.getElementById('btnCenter').onclick = () => api('/api/action', { action: 'resetPosition', center: true }).then(render).catch(() => {});
document.getElementById('btnBottomRight').onclick = () => api('/api/action', { action: 'resetPosition', center: false }).then(render).catch(() => {});
document.getElementById('btnRescan').onclick = () => {
  thumbRev += 1;
  api('/api/action', { action: 'rescanPets' }).then(render).catch(() => {});
};

let pollTimer = null;
function refreshState() {
  api('/api/state').then(render).catch(() => {});
}
function startPolling() {
  if (pollTimer !== null) return;
  pollTimer = setInterval(() => {
    if (!document.hidden) refreshState();
  }, 5000);
}
function stopPolling() {
  if (pollTimer !== null) {
    clearInterval(pollTimer);
    pollTimer = null;
  }
}
document.addEventListener('visibilitychange', () => {
  if (document.hidden) {
    stopPolling();
  } else {
    refreshState();
    startPolling();
  }
});
if (!document.hidden) {
  refreshState();
  startPolling();
}
checkUpdates(false);
</script>
</body>
</html>
"#;
