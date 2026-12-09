#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod pet;
mod sidecar;
mod state;
mod win32_ui;

use config::load_config;
use serde_json::{json, Value};
use sidecar::{start_sidecar_http, SharedStatus, UiCommand};
use state::{PetStateId, RuntimeEvent};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpStream, UdpSocket};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use windows::core::w;
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
use windows::Win32::System::Threading::CreateMutexW;

const UDP_ADDR: &str = "127.0.0.1:47891";

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let is_sidecar = args.get(1).map(String::as_str) == Some("sidecar");

    let cfg = load_config();
    let shared_status = Arc::new(Mutex::new(SharedStatus {
        selected_pet: cfg.selected_pet.clone(),
        scale: cfg.scale,
        idle_speed: cfg.idle_speed,
        show_bubble: cfg.show_bubble,
        visible: cfg.visible,
        always_on_top: cfg.always_on_top,
        active_state: PetStateId::Idle,
        status_text: None,
        last_hook_event: None,
        x: cfg.x.unwrap_or(0),
        y: cfg.y.unwrap_or(0),
        pets: Vec::new(),
    }));

    let (cmd_tx, cmd_rx) = mpsc::channel::<UiCommand>();

    if is_sidecar {
        if let Ok(port_str) = std::env::var("ANTIGRAVITY_SIDECAR_WEB_PORT") {
            if let Ok(port) = port_str.parse::<u16>() {
                let token = std::env::var("ANTIGRAVITY_SIDECAR_UI_TOKEN").ok();
                start_sidecar_http(port, token, Arc::clone(&shared_status), cmd_tx);
            }
        }
    }

    let _mutex = unsafe {
        let handle = CreateMutexW(None, false, w!("Local\\AgyMiniPetSingleInstanceMutex"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if is_sidecar {
                loop {
                    thread::sleep(std::time::Duration::from_secs(60));
                }
            }
            return;
        }
        handle.ok()
    };

    let (event_tx, event_rx) = mpsc::channel::<RuntimeEvent>();
    thread::spawn(move || {
        let mut ls_address = std::env::var("ANTIGRAVITY_LS_ADDRESS")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let mut csrf_token = std::env::var("ANTIGRAVITY_CSRF_TOKEN")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let mut name_cache: HashMap<String, (String, Instant)> = HashMap::new();

        // 启动时尝试预取一次当前最近会话名称，避免预览状态时显示默认占位名
        if let (Some(addr), Some(csrf)) = (ls_address.as_deref(), csrf_token.as_deref()) {
            if let Some(name) = fetch_session_name(addr, csrf, None) {
                let _ = event_tx.send(RuntimeEvent {
                    kind: "session.meta".to_string(),
                    tool: None,
                    tool_input: None,
                    conversation_id: None,
                    session_name: Some(name),
                    ls_address: None,
                    csrf_token: None,
                    prompt: None,
                });
            }
        }

        let Ok(sock) = UdpSocket::bind(UDP_ADDR) else {
            return;
        };
        let mut buf = [0u8; 8192];
        loop {
            if let Ok((len, _)) = sock.recv_from(&mut buf) {
                if let Ok(mut event) = serde_json::from_slice::<RuntimeEvent>(&buf[..len]) {
                    if let Some(addr) = event.ls_address.clone().filter(|s| !s.trim().is_empty()) {
                        ls_address = Some(addr);
                    }
                    if let Some(csrf) = event.csrf_token.clone().filter(|s| !s.trim().is_empty()) {
                        csrf_token = Some(csrf);
                    }
                    if event.session_name.is_none() {
                        if let (Some(addr), Some(csrf)) =
                            (ls_address.as_deref(), csrf_token.as_deref())
                        {
                            let cache_key = event
                                .conversation_id
                                .clone()
                                .unwrap_or_else(|| "_latest_".to_string());
                            let cached = name_cache
                                .get(&cache_key)
                                .filter(|(_, ts)| ts.elapsed() < Duration::from_secs(15))
                                .map(|(n, _)| n.clone());
                            let resolved = cached.or_else(|| {
                                let fetched = fetch_session_name(
                                    addr,
                                    csrf,
                                    event.conversation_id.as_deref(),
                                );
                                if let Some(ref name) = fetched {
                                    name_cache.insert(cache_key, (name.clone(), Instant::now()));
                                }
                                fetched
                            });
                            if resolved.is_some() {
                                event.session_name = resolved;
                            }
                        }
                    }
                    let _ = event_tx.send(event);
                }
            }
        }
    });

    if let Err(err) = win32_ui::run_pet_window(cfg, event_rx, cmd_rx, shared_status) {
        eprintln!("agy-mini-pet 启动失败: {err}");
        std::process::exit(1);
    }
}

/// 通过 Antigravity 本地 ConversationService 查询会话名称（优先 annotations.title，回退 state.summary）
fn fetch_session_name(addr: &str, csrf: &str, conv_id: Option<&str>) -> Option<String> {
    let (method, body) = match conv_id.filter(|s| !s.trim().is_empty()) {
        Some(id) => ("GetConversation", json!({ "conversationId": id }).to_string()),
        None => (
            "ListConversations",
            json!({ "pageSize": 1, "includeArchived": false }).to_string(),
        ),
    };
    let mut stream = TcpStream::connect(addr).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(350)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(350)));
    let req = format!(
        "POST /product.v1.ConversationService/{method} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nConnect-Protocol-Version: 1\r\nx-antigravity-csrf-token: {csrf}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).ok()?;
    let _ = stream.flush();

    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let json_bytes = &raw[split + 4..];
    let v: Value = serde_json::from_slice(json_bytes).ok()?;
    let conv = if method == "GetConversation" {
        &v
    } else {
        v.get("conversations")?.as_array()?.first()?
    };
    let title = conv
        .get("annotations")
        .and_then(|a| a.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let summary = conv
        .get("state")
        .and_then(|s| s.get("summary"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    title
        .or(summary)
        .map(|s| s.lines().next().unwrap_or(s).trim().to_string())
        .filter(|s| !s.is_empty())
}
