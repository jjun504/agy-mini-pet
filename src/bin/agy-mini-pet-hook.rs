use serde_json::{json, Value};
use std::io::{self, Read, Write};
use std::net::UdpSocket;
use std::os::windows::process::CommandExt;
use std::process::Command;
use windows::core::w;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};

const UDP_ADDR: &str = "127.0.0.1:47891";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DETACHED_PROCESS: u32 = 0x0000_0008;

fn is_pet_running() -> bool {
    unsafe {
        if let Ok(handle) = OpenMutexW(
            SYNCHRONIZATION_SYNCHRONIZE,
            false,
            w!("Local\\AgyMiniPetSingleInstanceMutex"),
        ) {
            let _ = CloseHandle(handle);
            return true;
        }
    }
    false
}

fn main() {
    let kind = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "tool.before".to_string());

    if kind.eq_ignore_ascii_case("session.start") && !is_pet_running() {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let pet_exe = dir.join("agy-mini-pet.exe");
                if pet_exe.is_file() {
                    let _ = Command::new(pet_exe)
                        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
                        .spawn();
                }
            }
        }
    }

    let mut stdin_raw = String::new();
    let _ = io::stdin().read_to_string(&mut stdin_raw);
    let parsed: Option<Value> = serde_json::from_str(&stdin_raw).ok();

    let tool = parsed.as_ref().and_then(|v| {
        v.get("tool_name")
            .or_else(|| v.get("toolName"))
            .or_else(|| v.get("tool"))
            .and_then(Value::as_str)
            .map(ToString::to_string)
    });
    let tool_input = parsed
        .as_ref()
        .and_then(|v| v.get("tool_input").or_else(|| v.get("toolInput")).cloned());
    let is_daemon = tool_input
        .as_ref()
        .and_then(|v| v.get("IsDaemon").or_else(|| v.get("isDaemon")))
        .and_then(Value::as_bool);
    let lower_raw = stdin_raw.to_ascii_lowercase();
    let background_task = if lower_raw.contains("background task")
        || lower_raw.contains("is_background")
        || lower_raw.contains("backgrounded")
    {
        Some(true)
    } else {
        None
    };
    let conversation_id = std::env::var("ANTIGRAVITY_CONVERSATION_ID")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            parsed.as_ref().and_then(|v| {
                v.get("conversation_id")
                    .or_else(|| v.get("conversationId"))
                    .or_else(|| v.get("session_id"))
                    .or_else(|| v.get("sessionId"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            })
        });
    let prompt = parsed.as_ref().and_then(|v| {
        v.get("prompt")
            .or_else(|| v.get("user_prompt"))
            .or_else(|| v.get("message"))
            .and_then(Value::as_str)
            .map(ToString::to_string)
    });
    let ls_address = std::env::var("ANTIGRAVITY_LS_ADDRESS")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let csrf_token = std::env::var("ANTIGRAVITY_CSRF_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty());

    let payload = json!({
        "kind": kind,
        "tool": tool,
        "toolInput": tool_input,
        "isDaemon": is_daemon,
        "backgroundTask": background_task,
        "conversationId": conversation_id,
        "lsAddress": ls_address,
        "csrfToken": csrf_token,
        "prompt": prompt,
    });
    if let Ok(bytes) = serde_json::to_vec(&payload) {
        if let Ok(sock) = UdpSocket::bind("127.0.0.1:0") {
            let _ = sock.send_to(&bytes, UDP_ADDR);
        }
    }

    // Antigravity 的 PreToolUse 和 Stop hook 必须返回 {"decision":"allow"} 放行
    let response = if matches!(kind.as_str(), "tool.before" | "session.stop") {
        "{\"decision\":\"allow\"}\n"
    } else {
        "{}\n"
    };
    let mut out = io::stdout();
    let _ = out.write_all(response.as_bytes());
    let _ = out.flush();
}
