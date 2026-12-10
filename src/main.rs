#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod pet;
mod sidecar;
mod state;
mod win32_ui;

use config::{home_dir, load_config};
use pet::discover_pets;
use serde_json::{json, Value};
use sidecar::{start_sidecar_http, PetItemView, SharedStatus, UiCommand};
use state::{PetStateId, RuntimeEvent};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{TcpStream, UdpSocket};
use std::sync::atomic::AtomicIsize;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use windows::core::w;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    CreateMutexW, OpenProcess, TerminateProcess, PROCESS_TERMINATE,
};

const UDP_ADDR: &str = "127.0.0.1:47891";
/// 运行态/活跃子任务态轮询间隔：仅用于兜底检测手动取消与子任务结束
const POLL_ACTIVE_INTERVAL: Duration = Duration::from_secs(4);
/// 查询子会话列表的最小冷却间隔
const SUBAGENT_RPC_COOLDOWN: Duration = Duration::from_secs(12);

struct LsPollState {
    addr: Option<String>,
    csrf: Option<String>,
    conv_id: Option<String>,
    last_stop_at: Instant,
    active_hint: bool,
    wake_gen: u64,
}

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
        language: cfg.language.clone(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        active_state: PetStateId::Idle,
        status_text: None,
        last_hook_event: None,
        x: cfg.x.unwrap_or(0),
        y: cfg.y.unwrap_or(0),
        pets: initial_pets,
    }));

    let (cmd_tx, cmd_rx) = mpsc::channel::<UiCommand>();
    let ui_hwnd = Arc::new(AtomicIsize::new(0));

    if is_sidecar {
        if let Ok(port_str) = std::env::var("ANTIGRAVITY_SIDECAR_WEB_PORT") {
            if let Ok(port) = port_str.parse::<u16>() {
                let token = std::env::var("ANTIGRAVITY_SIDECAR_UI_TOKEN").ok();
                start_sidecar_http(
                    port,
                    token,
                    Arc::clone(&shared_status),
                    cmd_tx,
                    Arc::clone(&ui_hwnd),
                );
            }
        }
    }

    let _mutex = acquire_single_instance_mutex(is_sidecar);
    if _mutex.is_none() {
        return;
    }

    let (event_tx, event_rx) = mpsc::channel::<RuntimeEvent>();
    let ls_sync = Arc::new((
        Mutex::new(LsPollState {
            addr: std::env::var("ANTIGRAVITY_LS_ADDRESS")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            csrf: std::env::var("ANTIGRAVITY_CSRF_TOKEN")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            conv_id: None,
            last_stop_at: Instant::now(),
            active_hint: false,
            wake_gen: 0,
        }),
        Condvar::new(),
    ));

    // 后台事件唤醒 + 动态降频轮询 ConversationService：
    // 空闲态 30s 极低频兜底（0 磁盘读、0 子任务列表查询），收到 Hook UDP 时瞬间唤醒
    {
        let ls_sync = Arc::clone(&ls_sync);
        let event_tx = event_tx.clone();
        let ui_hwnd = Arc::clone(&ui_hwnd);
        thread::spawn(move || {
            let mut last_run_state = String::new();
            let mut last_subagent_active = false;
            let mut saw_cancelling = false;
            let mut last_subagent_rpc = Instant::now() - SUBAGENT_RPC_COOLDOWN;
            let mut transcript_cache = TranscriptTailCache::default();
            let mut seen_wake_gen = 0u64;

            loop {
                let (addr, csrf, conv_id, active_hint) = {
                    let (lock, _) = &*ls_sync;
                    match lock.lock() {
                        Ok(g) => {
                            seen_wake_gen = g.wake_gen;
                            (
                                g.addr.clone(),
                                g.csrf.clone(),
                                g.conv_id.clone(),
                                g.active_hint,
                            )
                        }
                        Err(_) => (None, None, None, false),
                    }
                };

                let mut is_active = active_hint || last_subagent_active;

                if let (Some(addr), Some(csrf)) = (addr.as_deref(), csrf.as_deref()) {
                    if let Some((resolved_id, name, run_state)) =
                        fetch_session_info(addr, csrf, conv_id.as_deref())
                    {
                        let running_now = matches!(
                            run_state.as_str(),
                            "RUN_STATE_RUNNING" | "RUN_STATE_CANCELLING"
                        );
                        let just_transitioned_idle = run_state == "RUN_STATE_IDLE"
                            && matches!(
                                last_run_state.as_str(),
                                "RUN_STATE_RUNNING" | "RUN_STATE_CANCELLING"
                            );

                        // 仅在运行态、刚切回空闲或已有活跃子任务时才检查 transcript 与 subagent
                        let mut active_sub = last_subagent_active;
                        if running_now || just_transitioned_idle || last_subagent_active {
                            let tail_now = transcript_cache.inspect(&resolved_id);
                            active_sub = tail_now.has_active_subagent;
                            if !active_sub
                                && last_subagent_active
                                && last_subagent_rpc.elapsed() >= SUBAGENT_RPC_COOLDOWN
                            {
                                last_subagent_rpc = Instant::now();
                                active_sub = has_running_subagent(addr, csrf, &resolved_id);
                            }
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
                                win32_ui::wake_ui_window(&ui_hwnd);
                            }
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
                            win32_ui::wake_ui_window(&ui_hwnd);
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
                            win32_ui::wake_ui_window(&ui_hwnd);
                        } else if just_transitioned_idle {
                            thread::sleep(Duration::from_millis(180));
                            let tail = transcript_cache.inspect(&resolved_id);
                            if saw_cancelling
                                || last_run_state == "RUN_STATE_CANCELLING"
                                || tail.turn_canceled
                            {
                                saw_cancelling = false;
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
                                win32_ui::wake_ui_window(&ui_hwnd);
                            } else {
                                let stop_recent = ls_sync
                                    .0
                                    .lock()
                                    .map(|g| g.last_stop_at.elapsed() < Duration::from_secs(2))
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
                                        has_active_subagent: Some(
                                            active_sub || tail.has_active_subagent,
                                        ),
                                        is_daemon: Some(false),
                                        background_task: if tail.has_active_non_daemon_bg {
                                            Some(true)
                                        } else {
                                            None
                                        },
                                    });
                                    win32_ui::wake_ui_window(&ui_hwnd);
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
                            win32_ui::wake_ui_window(&ui_hwnd);
                        }

                        if !running_now && !active_sub {
                            if let Ok(mut g) = ls_sync.0.lock() {
                                if g.wake_gen == seen_wake_gen {
                                    g.active_hint = false;
                                }
                            }
                        }
                        is_active = running_now || active_sub;
                        last_run_state = run_state;
                    }
                }

                let (lock, cv) = &*ls_sync;
                if let Ok(guard) = lock.lock() {
                    if guard.wake_gen == seen_wake_gen {
                        if is_active {
                            drop(cv.wait_timeout(guard, POLL_ACTIVE_INTERVAL));
                        } else {
                            // 空闲态彻底休眠：0 RPC、0 读盘、0 唤醒，等待 Hook UDP 事件唤醒
                            drop(cv.wait(guard));
                        }
                    }
                }
            }
        });
    }

    {
        let ui_hwnd = Arc::clone(&ui_hwnd);
        thread::spawn(move || {
            let mut name_cache: HashMap<String, (String, Instant)> = HashMap::new();
            let mut transcript_cache = TranscriptTailCache::default();

            let Ok(sock) = UdpSocket::bind(UDP_ADDR) else {
                return;
            };
            let mut buf = [0u8; 8192];
            loop {
                if let Ok((len, _)) = sock.recv_from(&mut buf) {
                    if let Ok(mut event) = serde_json::from_slice::<RuntimeEvent>(&buf[..len]) {
                        let kind_lower = event.kind.trim().to_ascii_lowercase();
                        let (lock, cv) = &*ls_sync;
                        let mut should_wake_poll = false;
                        if let Ok(mut g) = lock.lock() {
                            if let Some(addr) =
                                event.ls_address.clone().filter(|s| !s.trim().is_empty())
                            {
                                g.addr = Some(addr);
                            }
                            if let Some(csrf) =
                                event.csrf_token.clone().filter(|s| !s.trim().is_empty())
                            {
                                g.csrf = Some(csrf);
                            }
                            if let Some(cid) = event
                                .conversation_id
                                .clone()
                                .filter(|s| !s.trim().is_empty())
                            {
                                g.conv_id = Some(cid);
                            }
                            if matches!(
                                kind_lower.as_str(),
                                "session.stop" | "session.end" | "stop"
                            ) {
                                g.last_stop_at = Instant::now();
                                g.active_hint = false;
                            } else if matches!(
                                kind_lower.as_str(),
                                "session.start"
                                    | "user.prompt"
                                    | "userpromptsubmit"
                                    | "postinvocation"
                                    | "tool.before"
                                    | "pretooluse"
                                    | "tool.after"
                                    | "posttooluse"
                            ) {
                                g.active_hint = true;
                                g.wake_gen = g.wake_gen.wrapping_add(1);
                                should_wake_poll = true;
                            }
                        }
                        if should_wake_poll {
                            cv.notify_one();
                        }

                        if event.session_name.is_none() {
                            let (addr, csrf) = ls_sync
                                .0
                                .lock()
                                .map(|g| (g.addr.clone(), g.csrf.clone()))
                                .unwrap_or((None, None));
                            if let (Some(addr), Some(csrf)) = (addr.as_deref(), csrf.as_deref()) {
                                let cache_key = event
                                    .conversation_id
                                    .clone()
                                    .unwrap_or_else(|| "_latest_".to_string());
                                let cached = name_cache
                                    .get(&cache_key)
                                    .filter(|(_, ts)| ts.elapsed() < Duration::from_secs(60))
                                    .map(|(n, _)| n.clone());
                                let resolved = cached.or_else(|| {
                                    let fetched = fetch_session_info(
                                        addr,
                                        csrf,
                                        event.conversation_id.as_deref(),
                                    )
                                    .map(|(_, n, _)| n);
                                    if let Some(ref name) = fetched {
                                        name_cache
                                            .insert(cache_key, (name.clone(), Instant::now()));
                                    }
                                    fetched
                                });
                                if resolved.is_some() {
                                    event.session_name = resolved;
                                }
                            }
                        }
                        if matches!(
                            kind_lower.as_str(),
                            "session.stop" | "session.end" | "stop"
                        ) {
                            let cid = event
                                .conversation_id
                                .clone()
                                .or_else(|| ls_sync.0.lock().ok().and_then(|g| g.conv_id.clone()));
                            if let Some(ref cid) = cid {
                                let tail = transcript_cache.inspect(cid);
                                if tail.turn_canceled {
                                    event.kind = "session.interrupted".to_string();
                                } else {
                                    if tail.has_active_subagent {
                                        event.has_active_subagent = Some(true);
                                        if let Ok(mut g) = ls_sync.0.lock() {
                                            g.active_hint = true;
                                            g.wake_gen = g.wake_gen.wrapping_add(1);
                                        }
                                        ls_sync.1.notify_one();
                                    }
                                    if tail.has_active_non_daemon_bg {
                                        event.background_task = Some(true);
                                        event.is_daemon = Some(false);
                                    }
                                }
                            }
                        }
                        let _ = event_tx.send(event);
                        win32_ui::wake_ui_window(&ui_hwnd);
                    }
                }
            }
        });
    }

    if let Err(err) = win32_ui::run_pet_window(cfg, event_rx, cmd_rx, shared_status, ui_hwnd) {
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

#[derive(Debug, Default, Clone)]
struct TranscriptTailInfo {
    turn_canceled: bool,
    has_active_non_daemon_bg: bool,
    has_active_subagent: bool,
}

/// 基于文件 (len, modified) 缓存 transcript 尾部解析结果，避免文件未变时重复读盘
#[derive(Default)]
struct TranscriptTailCache {
    conv_id: String,
    len: u64,
    modified: Option<SystemTime>,
    info: TranscriptTailInfo,
}

impl TranscriptTailCache {
    fn inspect(&mut self, conv_id: &str) -> TranscriptTailInfo {
        if conv_id.trim().is_empty() {
            return TranscriptTailInfo::default();
        }
        let path = home_dir()
            .join(".gemini")
            .join("antigravity")
            .join("brain")
            .join(conv_id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        let Ok(meta) = fs::metadata(&path) else {
            return TranscriptTailInfo::default();
        };
        let len = meta.len();
        let modified = meta.modified().ok();
        if self.conv_id == conv_id && self.len == len && self.modified == modified {
            return self.info.clone();
        }
        let info = inspect_transcript_tail_from_path(&path, len);
        self.conv_id.clear();
        self.conv_id.push_str(conv_id);
        self.len = len;
        self.modified = modified;
        self.info = info.clone();
        info
    }
}

/// 读取当前会话 transcript.jsonl 尾部（最后 48KB），精确判断本轮是否被 CANCELED、是否有未结束的非 Daemon 后台任务及 Subagent
fn inspect_transcript_tail_from_path(path: &std::path::Path, len: u64) -> TranscriptTailInfo {
    let Ok(mut file) = File::open(path) else {
        return TranscriptTailInfo::default();
    };
    let read_start = len.saturating_sub(48 * 1024);
    if file.seek(SeekFrom::Start(read_start)).is_err() {
        return TranscriptTailInfo::default();
    }
    let mut raw = String::new();
    let _ = file.read_to_string(&mut raw);
    let mut lines: Vec<&str> = raw.lines().collect();
    if read_start > 0 && !lines.is_empty() {
        lines.remove(0); // 丢弃可能截断的首行
    }

    let mut active_non_daemon: HashSet<String> = HashSet::new();
    let mut active_subagents: HashSet<String> = HashSet::new();
    let mut last_planner_is_daemon = false;
    let mut turn_canceled = false;
    let mut turn_finished_normally = true;

    for line in &lines {
        if line.contains("\"type\":\"USER_INPUT\"") {
            turn_canceled = false;
            turn_finished_normally = false;
        }
        if line.contains("\"type\":\"PLANNER_RESPONSE\"") {
            // transcript.jsonl 中 args 布尔值可能被序列化为 "IsDaemon":"true" 或 "IsDaemon":true
            last_planner_is_daemon = line.contains("\"IsDaemon\":\"true\"")
                || line.contains("\\\"IsDaemon\\\":true")
                || line.contains("\"IsDaemon\":true");
            if line.contains("\"status\":\"DONE\"") {
                if line.contains("\"tool_calls\"") {
                    turn_finished_normally = false;
                } else {
                    turn_finished_normally = true;
                    turn_canceled = false;
                }
            }
        }
        if line.contains("\"status\":\"CANCELED\"")
            || line.contains("\"status\":\"CANCELLED\"")
            || line.contains("Step was canceled")
        {
            turn_canceled = true;
            turn_finished_normally = false;
        }

        // 仅从真实工具步骤 (type: GENERIC) 中提取后台任务 ID 与 Subagent ID
        if line.contains("\"type\":\"GENERIC\"") {
            if let Some(pos) = line.find("Tool is running as a background task with task id: ") {
                let rest =
                    &line[pos + "Tool is running as a background task with task id: ".len()..];
                let task_id: String = rest
                    .chars()
                    .take_while(|c| !c.is_whitespace() && *c != '\\' && *c != '"')
                    .collect();
                if task_id.contains("/task-") && !last_planner_is_daemon {
                    active_non_daemon.insert(task_id);
                }
                last_planner_is_daemon = false;
            }
            if line.contains("Created the following subagent:") {
                if let Some(pos) = line.find("conversationId\\\": \\\"") {
                    let rest = &line[pos + "conversationId\\\": \\\"".len()..];
                    let sub_id: String = rest
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
                        .collect();
                    if sub_id.len() >= 16 {
                        active_subagents.insert(sub_id);
                    }
                }
            }
        }

        if line.contains("\"type\":\"SYSTEM_MESSAGE\"") {
            if line.contains("All your subagents and background tasks have been stopped") {
                active_non_daemon.clear();
                active_subagents.clear();
            }
            if let Some(pos) = line.find("sender=") {
                let rest = &line[pos + "sender=".len()..];
                let sender_id: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
                    .collect();
                if !sender_id.is_empty() {
                    active_subagents.remove(&sender_id);
                }
            }
            if let Some(pos) = line.find("Task id \\\"") {
                let rest = &line[pos + "Task id \\\"".len()..];
                if let Some(end) = rest.find("\\\" finished with result") {
                    let task_id = &rest[..end];
                    active_non_daemon.remove(task_id);
                }
            } else if let Some(pos) = line.find("Task id \"") {
                let rest = &line[pos + "Task id \"".len()..];
                if let Some(end) = rest.find("\" finished with result") {
                    let task_id = &rest[..end];
                    active_non_daemon.remove(task_id);
                }
            }
        }
    }

    TranscriptTailInfo {
        turn_canceled: turn_canceled || !turn_finished_normally,
        has_active_non_daemon_bg: !active_non_daemon.is_empty(),
        has_active_subagent: !active_subagents.is_empty(),
    }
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
