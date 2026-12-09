#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod pet;
mod sidecar;
mod state;
mod win32_ui;

use config::load_config;
use pet::discover_pets;
use serde_json::{json, Value};
use sidecar::{start_sidecar_http, PetItemView, SharedStatus, UiCommand};
use state::{PetStateId, RuntimeEvent};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpStream, UdpSocket};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use windows::core::w;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    CreateMutexW, OpenProcess, TerminateProcess, PROCESS_TERMINATE,
};

const UDP_ADDR: &str = "127.0.0.1:47891";

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let is_sidecar = args.get(1).map(String::as_str) == Some("sidecar");

    let cfg = load_config();
    let initial_pets: Vec<PetItemView> = discover_pets()
        .into_iter()
        .map(|p| PetItemView {
            id: p.id,
            display_name: p.display_name,
            frame_width: p.manifest.frame_width,
            frame_height: p.manifest.frame_height,
            grid_columns: p.manifest.grid_columns,
            grid_rows: p.manifest.resolved_grid_rows(),
        })
        .collect();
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
        pets: initial_pets,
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

    let _mutex = acquire_single_instance_mutex(is_sidecar);
    if _mutex.is_none() {
        return;
    }

    let (event_tx, event_rx) = mpsc::channel::<RuntimeEvent>();
    let ls_state = Arc::new(Mutex::new((
        std::env::var("ANTIGRAVITY_LS_ADDRESS")
            .ok()
            .filter(|s| !s.trim().is_empty()),
        std::env::var("ANTIGRAVITY_CSRF_TOKEN")
            .ok()
            .filter(|s| !s.trim().is_empty()),
        Option::<String>::None, // active conversation_id
        Instant::now(),         // last_stop_at
    )));

    // 后台轮询 ConversationService：及时感知新对话开始（清除旧的"已完成"）以及中断/取消
    {
        let ls_state = Arc::clone(&ls_state);
        let event_tx = event_tx.clone();
        thread::spawn(move || {
            let mut last_run_state = String::new();
            let mut last_subagent_active = false;
            let mut saw_cancelling = false;
            loop {
                let (addr, csrf, conv_id, _) = ls_state
                    .lock()
                    .map(|g| (g.0.clone(), g.1.clone(), g.2.clone(), g.3))
                    .unwrap_or((None, None, None, Instant::now()));

                if let (Some(addr), Some(csrf)) = (addr.as_deref(), csrf.as_deref()) {
                    if let Some((resolved_id, name, run_state)) =
                        fetch_session_info(addr, csrf, conv_id.as_deref())
                    {
                        let active_sub = has_running_subagent(addr, csrf, &resolved_id);
                        if active_sub != last_subagent_active {
                            last_subagent_active = active_sub;
                            let _ = event_tx.send(RuntimeEvent {
                                kind: "subagent.status".to_string(),
                                tool: None,
                                tool_input: None,
                                conversation_id: Some(resolved_id.clone()),
                                session_name: Some(name.clone()),
                                ls_address: None,
                                csrf_token: None,
                                prompt: None,
                                has_active_subagent: Some(active_sub),
                                is_daemon: None,
                                background_task: None,
                            });
                        }

                        if run_state == "RUN_STATE_RUNNING" && last_run_state != "RUN_STATE_RUNNING" {
                            saw_cancelling = false;
                            let _ = event_tx.send(RuntimeEvent {
                                kind: "conversation.running".to_string(),
                                tool: None,
                                tool_input: None,
                                conversation_id: Some(resolved_id.clone()),
                                session_name: Some(name.clone()),
                                ls_address: None,
                                csrf_token: None,
                                prompt: None,
                                has_active_subagent: None,
                                is_daemon: None,
                                background_task: None,
                            });
                        } else if run_state == "RUN_STATE_CANCELLING"
                            && last_run_state != "RUN_STATE_CANCELLING"
                        {
                            saw_cancelling = true;
                            let _ = event_tx.send(RuntimeEvent {
                                kind: "session.interrupted".to_string(),
                                tool: None,
                                tool_input: None,
                                conversation_id: Some(resolved_id.clone()),
                                session_name: Some(name.clone()),
                                ls_address: None,
                                csrf_token: None,
                                prompt: None,
                                has_active_subagent: None,
                                is_daemon: None,
                                background_task: None,
                            });
                        } else if run_state == "RUN_STATE_IDLE"
                            && matches!(
                                last_run_state.as_str(),
                                "RUN_STATE_RUNNING" | "RUN_STATE_CANCELLING"
                            )
                        {
                            if saw_cancelling || last_run_state == "RUN_STATE_CANCELLING" {
                                saw_cancelling = false;
                            } else {
                                // 等待短暂宽限，若纯文本轮次未触发 Stop hook，则补发正常完成事件（不再误判为中断）
                                thread::sleep(Duration::from_millis(300));
                                let stop_recent = ls_state
                                    .lock()
                                    .map(|g| g.3.elapsed() < Duration::from_secs(2))
                                    .unwrap_or(false);
                                if !stop_recent {
                                    let _ = event_tx.send(RuntimeEvent {
                                        kind: "session.stop".to_string(),
                                        tool: None,
                                        tool_input: None,
                                        conversation_id: Some(resolved_id.clone()),
                                        session_name: Some(name.clone()),
                                        ls_address: None,
                                        csrf_token: None,
                                        prompt: None,
                                        has_active_subagent: None,
                                        is_daemon: None,
                                        background_task: None,
                                    });
                                }
                            }
                        } else if last_run_state.is_empty() {
                            let _ = event_tx.send(RuntimeEvent {
                                kind: "session.meta".to_string(),
                                tool: None,
                                tool_input: None,
                                conversation_id: Some(resolved_id),
                                session_name: Some(name),
                                ls_address: None,
                                csrf_token: None,
                                prompt: None,
                                has_active_subagent: None,
                                is_daemon: None,
                                background_task: None,
                            });
                        }
                        last_run_state = run_state;
                    }
                }
                thread::sleep(Duration::from_millis(350));
            }
        });
    }

    thread::spawn(move || {
        let mut name_cache: HashMap<String, (String, Instant)> = HashMap::new();

        let Ok(sock) = UdpSocket::bind(UDP_ADDR) else {
            return;
        };
        let mut buf = [0u8; 8192];
        loop {
            if let Ok((len, _)) = sock.recv_from(&mut buf) {
                if let Ok(mut event) = serde_json::from_slice::<RuntimeEvent>(&buf[..len]) {
                    let kind_lower = event.kind.trim().to_ascii_lowercase();
                    if let Ok(mut g) = ls_state.lock() {
                        if let Some(addr) = event.ls_address.clone().filter(|s| !s.trim().is_empty()) {
                            g.0 = Some(addr);
                        }
                        if let Some(csrf) = event.csrf_token.clone().filter(|s| !s.trim().is_empty()) {
                            g.1 = Some(csrf);
                        }
                        if let Some(cid) = event.conversation_id.clone().filter(|s| !s.trim().is_empty()) {
                            g.2 = Some(cid);
                        }
                        if matches!(kind_lower.as_str(), "session.stop" | "session.end" | "stop") {
                            g.3 = Instant::now();
                        }
                    }
                    if event.session_name.is_none() {
                        let (addr, csrf) = ls_state
                            .lock()
                            .map(|g| (g.0.clone(), g.1.clone()))
                            .unwrap_or((None, None));
                        if let (Some(addr), Some(csrf)) = (addr.as_deref(), csrf.as_deref()) {
                            let cache_key = event
                                .conversation_id
                                .clone()
                                .unwrap_or_else(|| "_latest_".to_string());
                            let cached = name_cache
                                .get(&cache_key)
                                .filter(|(_, ts)| ts.elapsed() < Duration::from_secs(15))
                                .map(|(n, _)| n.clone());
                            let resolved = cached.or_else(|| {
                                let fetched = fetch_session_info(
                                    addr,
                                    csrf,
                                    event.conversation_id.as_deref(),
                                )
                                .map(|(_, n, _)| n);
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

/// Sidecar 模式优先接管桌宠窗口（终止旧进程后重新持有单实例互斥锁）；非 Sidecar 若已有实例则直接退出
fn acquire_single_instance_mutex(is_sidecar: bool) -> Option<HANDLE> {
    unsafe {
        for attempt in 0..10 {
            let Ok(handle) = CreateMutexW(None, false, w!("Local\\AgyMiniPetSingleInstanceMutex")) else {
                return None;
            };
            if GetLastError() != ERROR_ALREADY_EXISTS {
                return Some(handle);
            }
            let _ = CloseHandle(handle);
            if !is_sidecar {
                return None;
            }
            if attempt == 0 {
                terminate_other_pet_instances();
            }
            thread::sleep(Duration::from_millis(120));
        }
        None
    }
}

unsafe fn terminate_other_pet_instances() {
    let self_pid = std::process::id();
    let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
        return;
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    if Process32FirstW(snap, &mut entry).is_ok() {
        loop {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            if name.eq_ignore_ascii_case("agy-mini-pet.exe") && entry.th32ProcessID != self_pid {
                if let Ok(proc_handle) = OpenProcess(PROCESS_TERMINATE, false, entry.th32ProcessID) {
                    let _ = TerminateProcess(proc_handle, 0);
                    let _ = CloseHandle(proc_handle);
                }
            }
            if Process32NextW(snap, &mut entry).is_err() {
                break;
            }
        }
    }
    let _ = CloseHandle(snap);
}

/// 通过 Antigravity 本地 ConversationService 查询会话 (id, title/summary, runState)
fn fetch_session_info(
    addr: &str,
    csrf: &str,
    conv_id: Option<&str>,
) -> Option<(String, String, String)> {
    let (method, body) = match conv_id.filter(|s| !s.trim().is_empty()) {
        Some(id) => ("GetConversation", json!({ "conversationId": id }).to_string()),
        None => (
            "ListConversations",
            json!({ "pageSize": 1, "includeArchived": false }).to_string(),
        ),
    };
    let Some(v) = call_conversation_service(addr, csrf, method, &body) else {
        return None;
    };
    let conv = if method == "GetConversation" {
        &v
    } else {
        v.get("conversations")?.as_array()?.first()?
    };
    let id = conv
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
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
    let name = title
        .or(summary)
        .map(|s| s.lines().next().unwrap_or(s).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Current Session".to_string());
    let run_state = conv
        .get("state")
        .and_then(|s| s.get("runState"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Some((id, name, run_state))
}

fn has_running_subagent(addr: &str, csrf: &str, parent_id: &str) -> bool {
    if parent_id.trim().is_empty() {
        return false;
    }
    let body = json!({
        "parentConversationId": parent_id,
        "pageSize": 20,
        "includeArchived": false
    })
    .to_string();
    let Some(v) = call_conversation_service(addr, csrf, "ListConversations", &body) else {
        return false;
    };
    v.get("conversations")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter().any(|c| {
                matches!(
                    c.get("state")
                        .and_then(|s| s.get("runState"))
                        .and_then(Value::as_str),
                    Some("RUN_STATE_RUNNING" | "RUN_STATE_CANCELLING")
                )
            })
        })
        .unwrap_or(false)
}

fn call_conversation_service(addr: &str, csrf: &str, method: &str, body: &str) -> Option<Value> {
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
    serde_json::from_slice(&raw[split + 4..]).ok()
}
