use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 对应 openai/codex (`codex-rs/tui/src/pets/model.rs`) 标准动作行与帧时长
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PetStateId {
    Idle,
    RunningRight,
    RunningLeft,
    Waving,
    Jumping,
    Failed,
    Waiting,
    Running,
    Review,
}

#[derive(Debug, Clone, Copy)]
pub struct FrameTiming {
    pub col: u32,
    pub duration_ms: u64,
}

const IDLE_FRAMES: &[FrameTiming] = &[
    FrameTiming { col: 0, duration_ms: 1680 },
    FrameTiming { col: 1, duration_ms: 660 },
    FrameTiming { col: 2, duration_ms: 660 },
    FrameTiming { col: 3, duration_ms: 840 },
    FrameTiming { col: 4, duration_ms: 840 },
    FrameTiming { col: 5, duration_ms: 1920 },
];

impl PetStateId {
    pub const fn row(self) -> u32 {
        match self {
            Self::Idle => 0,
            Self::RunningRight => 1,
            Self::RunningLeft => 2,
            Self::Waving => 3,
            Self::Jumping => 4,
            Self::Failed => 5,
            Self::Waiting => 6,
            Self::Running => 7,
            Self::Review => 8,
        }
    }

    /// 按 openai/codex `model.rs` 的精确帧列与每帧时长计算当前帧列
    pub fn sample_col(self, elapsed_ms: u64, idle_speed: f32) -> u32 {
        if self == Self::Idle {
            let speed = idle_speed.clamp(0.1, 2.0) as f64;
            let total_ms: u64 = IDLE_FRAMES
                .iter()
                .map(|f| ((f.duration_ms as f64 / speed).round() as u64).max(80))
                .sum();
            let mut t = elapsed_ms % total_ms.max(1);
            for f in IDLE_FRAMES {
                let d = ((f.duration_ms as f64 / speed).round() as u64).max(80);
                if t < d {
                    return f.col;
                }
                t -= d;
            }
            return 0;
        }

        let (frames, step_ms, final_ms): (u32, u64, u64) = match self {
            Self::RunningRight | Self::RunningLeft => (8, 120, 220),
            Self::Waving => (4, 140, 280),
            // Hover 跳跃循环按 0.8x 速度（140/0.8=175ms, 280/0.8=350ms）
            Self::Jumping => (5, 175, 350),
            Self::Failed => (8, 140, 240),
            Self::Waiting => (6, 150, 260),
            Self::Running => (6, 120, 220),
            Self::Review => (6, 150, 280),
            Self::Idle => (6, 800, 1200),
        };
        let total_ms = step_ms * (frames as u64 - 1) + final_ms;
        let t = elapsed_ms % total_ms.max(1);
        let prefix = step_ms * (frames as u64 - 1);
        if t >= prefix {
            frames - 1
        } else {
            (t / step_ms) as u32
        }
    }

    /// 计算距离下一帧切换还剩多少毫秒，用于动态调整 Win32 定时器
    pub fn next_frame_delay_ms(self, elapsed_ms: u64, idle_speed: f32) -> u32 {
        if self == Self::Idle {
            let speed = idle_speed.clamp(0.1, 2.0) as f64;
            let total_ms: u64 = IDLE_FRAMES
                .iter()
                .map(|f| ((f.duration_ms as f64 / speed).round() as u64).max(80))
                .sum();
            let mut t = elapsed_ms % total_ms.max(1);
            for f in IDLE_FRAMES {
                let d = ((f.duration_ms as f64 / speed).round() as u64).max(80);
                if t < d {
                    return (d - t).clamp(50, 2000) as u32;
                }
                t -= d;
            }
            return 500;
        }

        let (frames, step_ms, final_ms): (u32, u64, u64) = match self {
            Self::RunningRight | Self::RunningLeft => (8, 120, 220),
            Self::Waving => (4, 140, 280),
            Self::Jumping => (5, 175, 350),
            Self::Failed => (8, 140, 240),
            Self::Waiting => (6, 150, 260),
            Self::Running => (6, 120, 220),
            Self::Review => (6, 150, 280),
            Self::Idle => (6, 800, 1200),
        };
        let total_ms = step_ms * (frames as u64 - 1) + final_ms;
        let t = elapsed_ms % total_ms.max(1);
        let prefix = step_ms * (frames as u64 - 1);
        let remain = if t >= prefix {
            total_ms.saturating_sub(t)
        } else {
            step_ms.saturating_sub(t % step_ms)
        };
        remain.clamp(40, 2000) as u32
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeEvent {
    pub kind: String,
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default, alias = "tool_input")]
    pub tool_input: Option<Value>,
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub session_name: Option<String>,
    #[serde(default)]
    pub ls_address: Option<String>,
    #[serde(default)]
    pub csrf_token: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub has_active_subagent: Option<bool>,
    #[serde(default)]
    pub is_daemon: Option<bool>,
    #[serde(default)]
    pub background_task: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragDir {
    Left,
    Right,
}

pub struct PetStateMachine {
    agent_state: PetStateId,
    agent_idle_after_ms: Option<u64>,
    session_name: Option<String>,
    bubble_status: Option<String>,
    active_subagents: bool,
    pending_stop_for_subagent: bool,
    pending_bg_task: bool,

    input_state: Option<(PetStateId, u64)>,
    hovering: bool,
    dragging: Option<DragDir>,

    active_state: PetStateId,
    active_since_ms: u64,
    idle_speed: f32,
}

impl PetStateMachine {
    pub fn new(now_ms: u64, idle_speed: f32) -> Self {
        Self {
            agent_state: PetStateId::Idle,
            agent_idle_after_ms: None,
            session_name: None,
            bubble_status: None,
            active_subagents: false,
            pending_stop_for_subagent: false,
            pending_bg_task: false,
            input_state: None,
            hovering: false,
            dragging: None,
            active_state: PetStateId::Idle,
            active_since_ms: now_ms,
            idle_speed,
        }
    }

    pub fn set_idle_speed(&mut self, idle_speed: f32) {
        self.idle_speed = idle_speed.clamp(0.1, 2.0);
    }

    pub fn status_text(&self) -> Option<&str> {
        self.bubble_status.as_deref()
    }

    pub fn bubble_info(&self) -> Option<(&str, &str)> {
        let status = self.bubble_status.as_deref()?;
        let title = self
            .session_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Current Session");
        Some((title, status))
    }

    pub fn apply_event(&mut self, event: &RuntimeEvent, now_ms: u64) {
        if let Some(name) = event
            .session_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.session_name = Some(name.to_string());
        } else if self.session_name.is_none() {
            if let Some(prompt) = event
                .prompt
                .as_deref()
                .and_then(|p| p.lines().next())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                self.session_name = Some(prompt.to_string());
            }
        }

        let kind = event.kind.trim().to_ascii_lowercase();
        match kind.as_str() {
            "session.meta" => {
                return;
            }
            "subagent.status" => {
                let active = event.has_active_subagent.unwrap_or(false);
                self.active_subagents = active;
                if active {
                    if self.agent_state == PetStateId::Review {
                        self.agent_state = PetStateId::Running;
                        self.agent_idle_after_ms = None;
                        self.bubble_status = Some("子任务运行中".to_string());
                        self.pending_stop_for_subagent = true;
                    }
                } else if self.pending_stop_for_subagent {
                    self.pending_stop_for_subagent = false;
                    self.agent_state = PetStateId::Review;
                    self.agent_idle_after_ms = None;
                    self.bubble_status = Some("已完成".to_string());
                }
            }
            "conversation.running" => {
                self.pending_bg_task = false;
                self.pending_stop_for_subagent = false;
                // 会话重新开始运行：若此前停留在已完成/待机/出错，立即丢弃旧状态并进入工作中
                if matches!(
                    self.agent_state,
                    PetStateId::Idle | PetStateId::Review | PetStateId::Failed
                ) {
                    self.agent_state = PetStateId::Running;
                    self.agent_idle_after_ms = None;
                    self.bubble_status = Some("思考中".to_string());
                }
            }
            "user.prompt" | "userpromptsubmit" | "postinvocation" => {
                self.pending_bg_task = false;
                self.pending_stop_for_subagent = false;
                self.agent_state = PetStateId::Running;
                self.agent_idle_after_ms = None;
                self.bubble_status = Some("思考中".to_string());
            }
            "tool.before" | "pretooluse" => {
                self.pending_bg_task = false;
                self.pending_stop_for_subagent = false;
                let is_review =
                    is_review_tool(event.tool.as_deref()) || is_test_command(event.tool_input.as_ref());
                self.agent_state = if is_review {
                    PetStateId::Review
                } else {
                    PetStateId::Running
                };
                self.agent_idle_after_ms = None;
                self.bubble_status = Some(format_tool_status(event.tool.as_deref(), is_review));
            }
            "tool.after" | "posttooluse" => {
                if event.background_task == Some(true) && event.is_daemon != Some(true) {
                    self.pending_bg_task = true;
                }
            }
            "permission.waiting" | "session.waiting" | "notification" | "permissionrequest" => {
                self.agent_state = PetStateId::Waiting;
                self.agent_idle_after_ms = None;
                self.bubble_status = Some("等待确认".to_string());
            }
            "session.stop" | "session.end" | "stop" => {
                if self.active_subagents || event.has_active_subagent == Some(true) {
                    self.pending_stop_for_subagent = true;
                    self.agent_state = PetStateId::Running;
                    self.agent_idle_after_ms = None;
                    self.bubble_status = Some("子任务运行中".to_string());
                } else if self.pending_bg_task
                    || (event.background_task == Some(true) && event.is_daemon != Some(true))
                {
                    self.pending_bg_task = true;
                    self.agent_state = PetStateId::Running;
                    self.agent_idle_after_ms = None;
                    self.bubble_status = Some("后台脚本运行中".to_string());
                } else {
                    self.agent_state = PetStateId::Review;
                    self.agent_idle_after_ms = None;
                    self.bubble_status = Some("已完成".to_string());
                }
            }
            "session.interrupted" | "session.error" | "posttoolusefailure" => {
                self.pending_bg_task = false;
                self.pending_stop_for_subagent = false;
                // Failed 动画 1 个周期 = 7 * 140 + 240 = 1220ms，循环 4 次 = 4880ms 后回到 Idle
                self.agent_state = PetStateId::Failed;
                self.agent_idle_after_ms = Some(now_ms.saturating_add(4 * (7 * 140 + 240)));
                self.bubble_status = Some(if kind == "session.interrupted" {
                    "已中断".to_string()
                } else {
                    "执行出错".to_string()
                });
            }
            "thinking" => {
                self.agent_state = PetStateId::Running;
                self.agent_idle_after_ms = None;
                self.bubble_status = Some("思考中".to_string());
            }
            _ => {}
        }
        self.recompute(now_ms);
    }

    pub fn trigger_input(&mut self, state: PetStateId, duration_ms: u64, now_ms: u64) {
        self.input_state = Some((state, now_ms.saturating_add(duration_ms)));
        self.recompute(now_ms);
    }

    pub fn set_hovering(&mut self, hovering: bool, now_ms: u64) {
        self.hovering = hovering;
        self.recompute(now_ms);
    }

    pub fn set_dragging(&mut self, dir: Option<DragDir>, now_ms: u64) {
        self.dragging = dir;
        self.recompute(now_ms);
    }

    pub fn dismiss_bubble(&mut self, now_ms: u64) {
        self.bubble_status = None;
        if self.agent_state == PetStateId::Review {
            self.agent_state = PetStateId::Idle;
            self.agent_idle_after_ms = None;
        }
        self.recompute(now_ms);
    }

    pub fn force_state(&mut self, state: PetStateId, now_ms: u64) {
        self.input_state = None;
        self.dragging = None;
        self.hovering = false;
        self.agent_state = state;
        self.agent_idle_after_ms = None;
        match state {
            PetStateId::Idle => {
                self.bubble_status = None;
            }
            PetStateId::Running => {
                self.bubble_status = Some("工作中".to_string());
            }
            PetStateId::Review => {
                self.bubble_status = Some("已完成".to_string());
            }
            PetStateId::Waiting => {
                self.bubble_status = Some("等待确认".to_string());
            }
            PetStateId::Waving | PetStateId::Jumping | PetStateId::RunningLeft | PetStateId::RunningRight => {
                self.bubble_status = None;
            }
            PetStateId::Failed => {
                self.agent_idle_after_ms = Some(now_ms.saturating_add(4 * (7 * 140 + 240)));
                self.bubble_status = Some("执行出错".to_string());
            }
        }
        self.recompute(now_ms);
    }

    /// 返回 (当前状态, 精灵表 row, 精灵表 col)
    pub fn tick(&mut self, now_ms: u64, _grid_rows: u32) -> (PetStateId, u32, u32) {
        if let Some((_, until)) = self.input_state {
            if now_ms >= until {
                self.input_state = None;
            }
        }
        if let Some(until) = self.agent_idle_after_ms {
            if now_ms >= until {
                self.agent_state = PetStateId::Idle;
                self.agent_idle_after_ms = None;
                self.bubble_status = None;
            }
        }
        self.recompute(now_ms);

        let elapsed = now_ms.saturating_sub(self.active_since_ms);
        let col = self.active_state.sample_col(elapsed, self.idle_speed);
        (self.active_state, self.active_state.row(), col)
    }

    /// 返回距离下一次状态过期或精灵帧切换的毫秒数
    pub fn next_tick_delay_ms(&self, now_ms: u64) -> u32 {
        let elapsed = now_ms.saturating_sub(self.active_since_ms);
        let mut delay = self.active_state.next_frame_delay_ms(elapsed, self.idle_speed) as u64;
        if let Some((_, until)) = self.input_state {
            delay = delay.min(until.saturating_sub(now_ms).max(33));
        }
        if let Some(until) = self.agent_idle_after_ms {
            delay = delay.min(until.saturating_sub(now_ms).max(33));
        }
        delay.clamp(33, 2000) as u32
    }

    fn recompute(&mut self, now_ms: u64) {
        let composed = if let Some(dir) = self.dragging {
            match dir {
                DragDir::Left => PetStateId::RunningLeft,
                DragDir::Right => PetStateId::RunningRight,
            }
        } else if matches!(self.agent_state, PetStateId::Failed | PetStateId::Waiting) {
            self.agent_state
        } else if let Some((input_st, _)) = self.input_state {
            input_st
        } else if self.agent_state != PetStateId::Idle {
            self.agent_state
        } else if self.hovering {
            PetStateId::Jumping
        } else {
            PetStateId::Idle
        };

        if composed != self.active_state {
            self.active_state = composed;
            self.active_since_ms = now_ms;
        }
    }
}

fn format_tool_status(tool: Option<&str>, is_review: bool) -> String {
    let Some(t) = tool.map(str::trim).filter(|s| !s.is_empty()) else {
        return if is_review {
            "思考 / 审查中".to_string()
        } else {
            "工作中...".to_string()
        };
    };
    let short = if t.chars().count() > 16 {
        let prefix: String = t.chars().take(15).collect();
        format!("{prefix}…")
    } else {
        t.to_string()
    };
    if is_review {
        format!("查看 {short}")
    } else {
        format!("执行 {short}")
    }
}

fn is_review_tool(tool: Option<&str>) -> bool {
    let Some(t) = tool else { return false };
    let lower = t.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "read"
            | "read_file"
            | "grep"
            | "glob"
            | "ls"
            | "find"
            | "search"
            | "search_web"
            | "websearch"
            | "batch_search"
            | "quick_outline"
            | "read_slices"
    ) || lower.contains("search")
        || lower.contains("read")
        || lower.contains("outline")
}

fn is_test_command(tool_input: Option<&Value>) -> bool {
    let Some(cmd) = tool_input
        .and_then(|v| v.get("command").or_else(|| v.get("CommandLine")))
        .and_then(Value::as_str)
    else {
        return false;
    };
    let lower = cmd.to_ascii_lowercase();
    [
        "cargo test",
        "npm test",
        "pnpm test",
        "pytest",
        "go test",
        "vitest",
        "jest",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}
