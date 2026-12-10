use crate::config::{save_config, AppConfig};
use crate::pet::{discover_pets, load_pet_sheet, DiscoveredPet, LoadedPetSheet};
use crate::sidecar::{PetItemView, SharedStatus, UiCommand};
use crate::state::{DragDir, PetStateId, PetStateMachine, RuntimeEvent};
use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use windows::core::{w, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, BOOL, COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW,
    SelectObject, SetBkMode, SetTextColor, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
    DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_CALCRECT, DT_END_ELLIPSIS, DT_LEFT,
    DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, FW_NORMAL, FW_SEMIBOLD, HBITMAP, HDC, HFONT, HGDIOBJ,
    OUT_DEFAULT_PRECIS, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentThreadId, OpenProcess, QueryFullProcessImageNameW,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, BringWindowToTop, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, EnumWindows, GetClassNameW, GetCursorPos, GetForegroundWindow, GetMessageW,
    GetWindow, GetWindowLongPtrW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId,
    IsIconic, IsWindowVisible, KillTimer, LoadCursorW, PostMessageW, PostQuitMessage,
    RegisterClassW, SetForegroundWindow, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    SystemParametersInfoW, TranslateMessage, UpdateLayeredWindow, CS_DBLCLKS, GWL_EXSTYLE,
    GWLP_USERDATA, GW_OWNER, HWND_NOTOPMOST, HWND_TOPMOST, IDC_ARROW, IDC_HAND, MSG,
    SPI_GETWORKAREA, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SW_HIDE, SW_RESTORE, SW_SHOW, SW_SHOWNOACTIVATE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    ULW_ALPHA, WM_ACTIVATE, WM_APP, WM_DESTROY, WM_DISPLAYCHANGE, WM_KEYDOWN, WM_LBUTTONDBLCLK,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_RBUTTONUP, WM_SETTINGCHANGE, WM_TIMER,
    WNDCLASSW, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
};

const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_APP_WAKE: u32 = WM_APP + 1;

const TIMER_ID: usize = 1;

pub fn wake_ui_window(ui_hwnd: &AtomicIsize) {
    let raw = ui_hwnd.load(Ordering::Acquire);
    if raw != 0 {
        unsafe {
            let _ = PostMessageW(HWND(raw as *mut c_void), WM_APP_WAKE, WPARAM(0), LPARAM(0));
        }
    }
}
const BUBBLE_SLOT: u32 = 70; // 上下各预留气泡槽位（默认放下方，贴近屏幕底部时自动翻到头顶）
const MIN_WIN_WIDTH: u32 = 268; // 对齐 Codex Mini Pet 宽胶囊卡片宽度

const CMD_RESCAN: u32 = 1001;
const CMD_TOGGLE_TOPMOST: u32 = 1002;
const CMD_HIDE: u32 = 1004;
const CMD_TEST_BASE: u32 = 1200;
const CMD_PET_BASE: u32 = 2000;

const TEST_STATES: &[(PetStateId, &str, &str)] = &[
    (PetStateId::Idle, "待机", "Idle"),
    (PetStateId::Running, "工作中", "Running"),
    (PetStateId::Review, "已完成", "Done"),
    (PetStateId::Waiting, "等待确认", "Waiting"),
    (PetStateId::Waving, "打招呼", "Waving"),
    (PetStateId::Jumping, "跳跃", "Jumping"),
    (PetStateId::Failed, "出错", "Failed"),
];

#[derive(Clone, PartialEq, Eq)]
struct BubbleKey {
    title: String,
    status: String,
    state: PetStateId,
    place_above: bool,
    hover_close: bool,
    is_light: bool,
    pet_h: u32,
}

impl BubbleKey {
    fn matches(
        &self,
        title: &str,
        status: &str,
        state: PetStateId,
        place_above: bool,
        hover_close: bool,
        is_light: bool,
        pet_h: u32,
    ) -> bool {
        self.state == state
            && self.place_above == place_above
            && self.hover_close == hover_close
            && self.is_light == is_light
            && self.pet_h == pet_h
            && self.title == title
            && self.status == status
    }
}

struct CachedBubble {
    key: BubbleKey,
    y_start: u32,
    bgra: Vec<u8>,
    card_rect: RECT,
    close_rect: RECT,
}

#[derive(Clone, PartialEq, Eq)]
struct RenderKey {
    row: u32,
    col: u32,
    has_bubble: bool,
    title: String,
    status: String,
    state: PetStateId,
    place_above: bool,
    hover_close: bool,
    is_light: bool,
}

impl RenderKey {
    fn matches(
        &self,
        row: u32,
        col: u32,
        bubble: Option<(&str, &str)>,
        state: PetStateId,
        place_above: bool,
        hover_close: bool,
        is_light: bool,
    ) -> bool {
        if self.row != row || self.col != col {
            return false;
        }
        match bubble {
            Some((t, s)) => {
                self.has_bubble
                    && self.state == state
                    && self.place_above == place_above
                    && self.hover_close == hover_close
                    && self.is_light == is_light
                    && self.title == t
                    && self.status == s
            }
            None => !self.has_bubble,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct StatusKey {
    selected_pet: String,
    scale_bits: u32,
    idle_speed_bits: u32,
    show_bubble: bool,
    visible: bool,
    always_on_top: bool,
    language: String,
    active_state: PetStateId,
    status_text: Option<String>,
    last_hook_event: Option<String>,
    win_x: i32,
    win_y: i32,
}

struct GdiSurface {
    hdc: HDC,
    hbmp: HBITMAP,
    old_obj: HGDIOBJ,
    font_title: HFONT,
    font_status: HFONT,
    bits: *mut u8,
    width: u32,
    height: u32,
    cached_bubble: Option<CachedBubble>,
}

impl GdiSurface {
    fn new(width: u32, height: u32) -> Result<Self, String> {
        unsafe {
            let hdc = CreateCompatibleDC(HDC::default());
            if hdc.is_invalid() {
                return Err("CreateCompatibleDC 失败".into());
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32), // top-down DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let hbmp = CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
                .map_err(|e| format!("CreateDIBSection 失败: {e}"))?;
            let old_obj = SelectObject(hdc, hbmp);
            let font_title = CreateFontW(
                -13,
                0,
                0,
                0,
                FW_SEMIBOLD.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET.0 as u32,
                OUT_DEFAULT_PRECIS.0 as u32,
                CLIP_DEFAULT_PRECIS.0 as u32,
                CLEARTYPE_QUALITY.0 as u32,
                DEFAULT_PITCH.0 as u32,
                w!("Microsoft YaHei UI"),
            );
            let font_status = CreateFontW(
                -12,
                0,
                0,
                0,
                FW_NORMAL.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET.0 as u32,
                OUT_DEFAULT_PRECIS.0 as u32,
                CLIP_DEFAULT_PRECIS.0 as u32,
                CLEARTYPE_QUALITY.0 as u32,
                DEFAULT_PITCH.0 as u32,
                w!("Microsoft YaHei UI"),
            );
            Ok(Self {
                hdc,
                hbmp,
                old_obj,
                font_title,
                font_status,
                bits: bits as *mut u8,
                width,
                height,
                cached_bubble: None,
            })
        }
    }

    fn blit_frame_with_bubble(
        &mut self,
        hwnd: HWND,
        x: i32,
        y: i32,
        pet_w: u32,
        pet_h: u32,
        pet_bgra: &[u8],
        bubble: Option<(&str, &str)>,
        bubble_state: PetStateId,
        place_above: bool,
        hover_close: bool,
        is_light: bool,
    ) -> Option<(RECT, RECT)> {
        let pet_bytes = (pet_w * pet_h * 4) as usize;
        if pet_bgra.len() != pet_bytes || self.bits.is_null() {
            return None;
        }
        let mut rects: Option<(RECT, RECT)> = None;
        let total_bytes = (self.width * self.height * 4) as usize;
        let pet_offset_x = (self.width.saturating_sub(pet_w) / 2) as usize;
        unsafe {
            // 1. 清空整张画布，把桌宠帧居中绘制在中间区域（上下各留 BUBBLE_SLOT 透明区）
            std::ptr::write_bytes(self.bits, 0, total_bytes);
            let row_bytes = (pet_w * 4) as usize;
            let stride = (self.width * 4) as usize;
            for py in 0..pet_h as usize {
                let dst_y = BUBBLE_SLOT as usize + py;
                if dst_y >= self.height as usize {
                    break;
                }
                let src_off = py * row_bytes;
                let dst_off = dst_y * stride + pet_offset_x * 4;
                std::ptr::copy_nonoverlapping(
                    pet_bgra.as_ptr().add(src_off),
                    self.bits.add(dst_off),
                    row_bytes,
                );
            }

            // 2. Codex Mini Pet 风格大圆角全胶囊双行气泡（优先命中预渲染位图缓存，避免每帧重算 SDF/GDI）
            if let Some((title, status)) = bubble {
                if let Some(ref cached) = self.cached_bubble {
                    if cached.key.matches(
                        title,
                        status,
                        bubble_state,
                        place_above,
                        hover_close,
                        is_light,
                        pet_h,
                    ) {
                        let dst_off = cached.y_start as usize * stride;
                        std::ptr::copy_nonoverlapping(
                            cached.bgra.as_ptr(),
                            self.bits.add(dst_off),
                            cached.bgra.len(),
                        );
                        rects = Some((cached.card_rect, cached.close_rect));
                    }
                }

                if rects.is_none() {
                    let mut wtitle: Vec<u16> = title.encode_utf16().collect();
                    let mut wstatus: Vec<u16> = status.encode_utf16().collect();

                    let is_done = bubble_state == PetStateId::Review;
                    let pad_l = 20i32;
                    let pad_r = 20i32;
                    let icon_space = if is_done { 22i32 } else { 14i32 };
                    let max_card_w = (self.width as i32 - 28).max(160);
                    let max_content_w = (max_card_w - pad_l - pad_r).max(80);

                    let old_font = SelectObject(self.hdc, self.font_title);
                    let mut m_title = RECT {
                        left: 0,
                        top: 0,
                        right: max_content_w,
                        bottom: 20,
                    };
                    DrawTextW(
                        self.hdc,
                        &mut wtitle,
                        &mut m_title,
                        DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
                    );

                    SelectObject(self.hdc, self.font_status);
                    let mut m_status = RECT {
                        left: 0,
                        top: 0,
                        right: max_content_w,
                        bottom: 18,
                    };
                    DrawTextW(
                        self.hdc,
                        &mut wstatus,
                        &mut m_status,
                        DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
                    );

                    let title_w = (m_title.right - m_title.left).min(max_content_w - icon_space)
                        + if is_done { icon_space } else { 0 };
                    let status_w = (m_status.right - m_status.left).min(max_content_w - icon_space)
                        + if is_done { 0 } else { icon_space };
                    let card_w = (title_w.max(status_w) + pad_l + pad_r).clamp(156, max_card_w);
                    let card_h = 50i32;
                    let card_x = ((self.width as i32 - card_w) / 2).max(6);
                    let card_y = if place_above {
                        (BUBBLE_SLOT as i32 - card_h - 6).max(4)
                    } else {
                        (BUBBLE_SLOT as i32 + pet_h as i32 + 6).min(self.height as i32 - card_h - 6)
                    };

                    let dot_rgb: (u8, u8, u8) = match bubble_state {
                        PetStateId::Running => (59, 130, 246),   // #3B82F6 蓝
                        PetStateId::Review => (22, 163, 74),     // #16A34A 绿（已完成对勾）
                        PetStateId::Waiting => (245, 158, 11),   // #F59E0B 琥珀
                        PetStateId::Failed => (239, 68, 68),     // #EF4444 红
                        _ => (160, 160, 170),                    // #A0A0AA 灰
                    };

                    draw_capsule_bubble_card(
                        self.bits,
                        self.width as i32,
                        self.height as i32,
                        card_x,
                        card_y,
                        card_w,
                        card_h,
                        is_light,
                        dot_rgb,
                        is_done,
                    );

                    SetBkMode(self.hdc, TRANSPARENT);
                    // 第一行：标题（已完成时左侧有绿色对勾徽章）
                    SelectObject(self.hdc, self.font_title);
                    SetTextColor(
                        self.hdc,
                        if is_light {
                            COLORREF(0x001B_1818) // #18181B
                        } else {
                            COLORREF(0x00F6_F4F4) // #F4F4F6
                        },
                    );
                    let mut r_title = RECT {
                        left: card_x + pad_l + if is_done { icon_space } else { 0 },
                        top: card_y + 8,
                        right: card_x + card_w - pad_r,
                        bottom: card_y + 26,
                    };
                    DrawTextW(
                        self.hdc,
                        &mut wtitle,
                        &mut r_title,
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                    );

                    // 第二行：状态文案（非完成态左侧有状态圆点）
                    SelectObject(self.hdc, self.font_status);
                    SetTextColor(
                        self.hdc,
                        if is_light {
                            COLORREF(0x007A_7171) // #71717A
                        } else {
                            COLORREF(0x00AA_A1A1) // #A1A1AA
                        },
                    );
                    let mut r_status = RECT {
                        left: card_x + pad_l + if is_done { 0 } else { icon_space },
                        top: card_y + 26,
                        right: card_x + card_w - pad_r,
                        bottom: card_y + 43,
                    };
                    DrawTextW(
                        self.hdc,
                        &mut wstatus,
                        &mut r_status,
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                    );

                    fix_pill_text_alpha_rounded(
                        self.bits,
                        self.width as i32,
                        self.height as i32,
                        card_x,
                        card_y,
                        card_w,
                        card_h,
                    );
                    SelectObject(self.hdc, old_font);

                    // 气泡右上角边框外的独立圆形关闭按钮 (×)
                    let close_cx = (card_x + card_w - 6).min(self.width as i32 - 11);
                    let close_cy = (card_y + 9).max(10);
                    draw_floating_close_button(
                        self.bits,
                        self.width as i32,
                        self.height as i32,
                        close_cx,
                        close_cy,
                        is_light,
                        hover_close,
                    );
                    let card_rect = RECT {
                        left: card_x,
                        top: card_y,
                        right: card_x + card_w,
                        bottom: card_y + card_h,
                    };
                    let close_rect = RECT {
                        left: close_cx - 10,
                        top: close_cy - 10,
                        right: close_cx + 10,
                        bottom: close_cy + 10,
                    };

                    // 缓存气泡槽位整段像素，后续切帧直接 memcpy
                    let (y_start, band_h) = if place_above {
                        (0u32, BUBBLE_SLOT.min(self.height))
                    } else {
                        let start = (BUBBLE_SLOT + pet_h).min(self.height);
                        (start, self.height.saturating_sub(start))
                    };
                    let band_bytes = band_h as usize * stride;
                    if band_bytes > 0 {
                        let mut bgra = vec![0u8; band_bytes];
                        std::ptr::copy_nonoverlapping(
                            self.bits.add(y_start as usize * stride),
                            bgra.as_mut_ptr(),
                            band_bytes,
                        );
                        self.cached_bubble = Some(CachedBubble {
                            key: BubbleKey {
                                title: title.to_string(),
                                status: status.to_string(),
                                state: bubble_state,
                                place_above,
                                hover_close,
                                is_light,
                                pet_h,
                            },
                            y_start,
                            bgra,
                            card_rect,
                            close_rect,
                        });
                    }
                    rects = Some((card_rect, close_rect));
                }
            }

            let pt_dst = POINT { x, y };
            let size = SIZE {
                cx: self.width as i32,
                cy: self.height as i32,
            };
            let pt_src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let _ = UpdateLayeredWindow(
                hwnd,
                HDC::default(),
                Some(&pt_dst),
                Some(&size),
                self.hdc,
                Some(&pt_src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
        }
        rects
    }
}

fn is_windows_light_theme() -> bool {
    let mut val: u32 = 1;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut val as *mut u32 as *mut c_void),
            Some(&mut size),
        )
    };
    if status.is_ok() {
        val != 0
    } else {
        true
    }
}

unsafe fn draw_capsule_bubble_card(
    bits: *mut u8,
    buf_w: i32,
    buf_h: i32,
    px: i32,
    py: i32,
    pw: i32,
    ph: i32,
    is_light: bool,
    dot_rgb: (u8, u8, u8),
    is_done: bool,
) {
    // 对齐 Codex Mini Pet：全圆角胶囊卡片（radius = ph / 2）+ 柔和投影 + 1px 细描边
    let radius = (ph as f32) * 0.5;
    let left = px as f32;
    let right = (px + pw) as f32;
    let top = py as f32;
    let bottom = (py + ph) as f32;

    let (bg, border) = if is_light {
        ((255u8, 255u8, 255u8), (232u8, 232u8, 236u8))
    } else {
        ((39u8, 39u8, 44u8), (68u8, 68u8, 76u8))
    };

    // 1. 先绘制柔和阴影（严格位于卡片下方，无硬边偏移）
    for y in (py - 2).max(0)..(py + ph + 8).min(buf_h) {
        for x in (px - 6).max(0)..(px + pw + 6).min(buf_w) {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            let d_shadow = sd_rounded_box(fx, fy - 2.0, left, top, right, bottom, radius);
            if d_shadow < 5.0 {
                let t = ((5.0 - d_shadow.max(0.0)) / 5.0).clamp(0.0, 1.0);
                let max_a = if is_light { 26.0 } else { 64.0 };
                let a = (t * t * max_a) as u8;
                if a > 0 {
                    blend_premul(bits, buf_w, x, y, 0, 0, 0, a);
                }
            }
        }
    }

    // 2. 再把全圆角胶囊底板与 1px 边框抗锯齿合成到阴影之上
    for y in (py - 1).max(0)..(py + ph + 2).min(buf_h) {
        for x in (px - 1).max(0)..(px + pw + 2).min(buf_w) {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            let d_body = sd_rounded_box(fx, fy, left, top, right, bottom, radius);
            if d_body <= 0.5 {
                let cov = (0.5 - d_body).clamp(0.0, 1.0);
                let (r, g, b) = if d_body > -1.0 { border } else { bg };
                let a = (cov * 255.0).round() as u8;
                blend_premul(bits, buf_w, x, y, r, g, b, a);
            }
        }
    }

    // 2. 状态图标：已完成绘绿色圆形对勾徽章（第一行左侧），其他状态绘 8x8 圆点（第二行左侧）
    if is_done {
        let cx = (px + 28) as f32;
        let cy = (py + 17) as f32;
        let r = 7.0f32;
        for y in (py + 9).max(0)..(py + 26).min(buf_h) {
            for x in (px + 20).max(0)..(px + 37).min(buf_w) {
                let dx = x as f32 + 0.5 - cx;
                let dy = y as f32 + 0.5 - cy;
                let dist = (dx * dx + dy * dy).sqrt();
                if dist <= r + 0.6 {
                    let cov = (r + 0.6 - dist).clamp(0.0, 1.0);
                    let rr = (dot_rgb.0 as f32 * cov + bg.0 as f32 * (1.0 - cov)).round() as u8;
                    let gg = (dot_rgb.1 as f32 * cov + bg.1 as f32 * (1.0 - cov)).round() as u8;
                    let bb = (dot_rgb.2 as f32 * cov + bg.2 as f32 * (1.0 - cov)).round() as u8;
                    put_premul(bits, buf_w, x, y, rr, gg, bb, 255);
                }
            }
        }
        // 白色对勾（两段折线）
        let p0 = (cx - 3.2, cy + 0.2);
        let p1 = (cx - 0.8, cy + 2.6);
        let p2 = (cx + 3.4, cy - 2.4);
        for y in (py + 12).max(0)..(py + 23).min(buf_h) {
            for x in (px + 23).max(0)..(px + 34).min(buf_w) {
                let fx = x as f32 + 0.5;
                let fy = y as f32 + 0.5;
                let d = dist_segment(fx, fy, p0.0, p0.1, p1.0, p1.1)
                    .min(dist_segment(fx, fy, p1.0, p1.1, p2.0, p2.1));
                if d <= 1.15 {
                    let cov = (1.15 - d).clamp(0.0, 1.0);
                    let rr = (255.0 * cov + dot_rgb.0 as f32 * (1.0 - cov)).round() as u8;
                    let gg = (255.0 * cov + dot_rgb.1 as f32 * (1.0 - cov)).round() as u8;
                    let bb = (255.0 * cov + dot_rgb.2 as f32 * (1.0 - cov)).round() as u8;
                    put_premul(bits, buf_w, x, y, rr, gg, bb, 255);
                }
            }
        }
    } else {
        let dot_cx = (px + 24) as f32;
        let dot_cy = (py + 34) as f32;
        let dot_r = 3.8f32;
        for y in (py + 28).max(0)..(py + 41).min(buf_h) {
            for x in (px + 18).max(0)..(px + 31).min(buf_w) {
                let dx = x as f32 + 0.5 - dot_cx;
                let dy = y as f32 + 0.5 - dot_cy;
                let dist = (dx * dx + dy * dy).sqrt();
                if dist <= dot_r + 0.6 {
                    let cov = (dot_r + 0.6 - dist).clamp(0.0, 1.0);
                    let rr = (dot_rgb.0 as f32 * cov + bg.0 as f32 * (1.0 - cov)).round() as u8;
                    let gg = (dot_rgb.1 as f32 * cov + bg.1 as f32 * (1.0 - cov)).round() as u8;
                    let bb = (dot_rgb.2 as f32 * cov + bg.2 as f32 * (1.0 - cov)).round() as u8;
                    put_premul(bits, buf_w, x, y, rr, gg, bb, 255);
                }
            }
        }
    }
}

fn dist_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let vx = bx - ax;
    let vy = by - ay;
    let len2 = vx * vx + vy * vy;
    if len2 <= 1e-6 {
        return ((px - ax).powi(2) + (py - ay).powi(2)).sqrt();
    }
    let t = (((px - ax) * vx + (py - ay) * vy) / len2).clamp(0.0, 1.0);
    let cx = ax + t * vx;
    let cy = ay + t * vy;
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
}

unsafe fn draw_floating_close_button(
    bits: *mut u8,
    buf_w: i32,
    buf_h: i32,
    cx: i32,
    cy: i32,
    is_light: bool,
    hovered: bool,
) {
    let fcx = cx as f32;
    let fcy = cy as f32;
    let r = 8.0f32;
    let (bg, border, icon_rgb) = if is_light {
        (
            if hovered { (244u8, 244u8, 246u8) } else { (255u8, 255u8, 255u8) },
            if hovered { (196u8, 198u8, 206u8) } else { (222u8, 224u8, 230u8) },
            if hovered { (24u8, 24u8, 27u8) } else { (113u8, 113u8, 122u8) },
        )
    } else {
        (
            if hovered { (66u8, 66u8, 74u8) } else { (48u8, 48u8, 54u8) },
            if hovered { (110u8, 110u8, 122u8) } else { (78u8, 78u8, 88u8) },
            if hovered { (244u8, 244u8, 246u8) } else { (161u8, 161u8, 170u8) },
        )
    };

    for y in (cy - 12).max(0)..(cy + 13).min(buf_h) {
        for x in (cx - 12).max(0)..(cx + 13).min(buf_w) {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            let dx = fx - fcx;
            let dy = fy - fcy;
            let dist = (dx * dx + dy * dy).sqrt();

            if dist <= r + 0.5 {
                let cov = (r + 0.5 - dist).clamp(0.0, 1.0);
                let (mut rr, mut gg, mut bb) = if dist > r - 1.0 { border } else { bg };
                let d_cross = dist_segment(fx, fy, fcx - 2.8, fcy - 2.8, fcx + 2.8, fcy + 2.8)
                    .min(dist_segment(fx, fy, fcx + 2.8, fcy - 2.8, fcx - 2.8, fcy + 2.8));
                if d_cross <= 1.05 {
                    let icov = (1.05 - d_cross).clamp(0.0, 1.0);
                    rr = (icon_rgb.0 as f32 * icov + rr as f32 * (1.0 - icov)).round() as u8;
                    gg = (icon_rgb.1 as f32 * icov + gg as f32 * (1.0 - icov)).round() as u8;
                    bb = (icon_rgb.2 as f32 * icov + bb as f32 * (1.0 - icov)).round() as u8;
                }
                let a = (cov * 255.0).round() as u8;
                blend_premul(bits, buf_w, x, y, rr, gg, bb, a);
            } else {
                let sd_shadow = ((dx * dx) + ((dy - 1.0) * (dy - 1.0))).sqrt() - r;
                if sd_shadow > 0.0 && sd_shadow < 3.0 {
                    let t = 1.0 - sd_shadow / 3.0;
                    let a = (t * t * if is_light { 24.0 } else { 54.0 }) as u8;
                    if a > 0 {
                        blend_premul(bits, buf_w, x, y, 0, 0, 0, a);
                    }
                }
            }
        }
    }
}

fn sd_rounded_box(x: f32, y: f32, l: f32, t: f32, r: f32, b: f32, rad: f32) -> f32 {
    let cx = (l + r) * 0.5;
    let cy = (t + b) * 0.5;
    let hx = (r - l) * 0.5 - rad;
    let hy = (b - t) * 0.5 - rad;
    let qx = (x - cx).abs() - hx;
    let qy = (y - cy).abs() - hy;
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - rad
}

#[inline]
unsafe fn put_premul(bits: *mut u8, buf_w: i32, x: i32, y: i32, r: u8, g: u8, b: u8, a: u8) {
    let offset = ((y * buf_w + x) * 4) as usize;
    if a == 255 {
        *bits.add(offset) = b;
        *bits.add(offset + 1) = g;
        *bits.add(offset + 2) = r;
        *bits.add(offset + 3) = 255;
    } else {
        let a32 = a as u32;
        *bits.add(offset) = ((b as u32 * a32 + 127) / 255) as u8;
        *bits.add(offset + 1) = ((g as u32 * a32 + 127) / 255) as u8;
        *bits.add(offset + 2) = ((r as u32 * a32 + 127) / 255) as u8;
        *bits.add(offset + 3) = a;
    }
}

#[inline]
unsafe fn blend_premul(bits: *mut u8, buf_w: i32, x: i32, y: i32, r: u8, g: u8, b: u8, a: u8) {
    if a == 0 {
        return;
    }
    let offset = ((y * buf_w + x) * 4) as usize;
    if a == 255 {
        *bits.add(offset) = b;
        *bits.add(offset + 1) = g;
        *bits.add(offset + 2) = r;
        *bits.add(offset + 3) = 255;
        return;
    }
    let sa = a as u32;
    let inv = 255 - sa;
    let sb = (b as u32 * sa + 127) / 255;
    let sg = (g as u32 * sa + 127) / 255;
    let sr = (r as u32 * sa + 127) / 255;

    let db = *bits.add(offset) as u32;
    let dg = *bits.add(offset + 1) as u32;
    let dr = *bits.add(offset + 2) as u32;
    let da = *bits.add(offset + 3) as u32;

    *bits.add(offset) = (sb + (db * inv + 127) / 255).min(255) as u8;
    *bits.add(offset + 1) = (sg + (dg * inv + 127) / 255).min(255) as u8;
    *bits.add(offset + 2) = (sr + (dr * inv + 127) / 255).min(255) as u8;
    *bits.add(offset + 3) = (sa + (da * inv + 127) / 255).min(255) as u8;
}

unsafe fn fix_pill_text_alpha_rounded(
    bits: *mut u8,
    buf_w: i32,
    buf_h: i32,
    px: i32,
    py: i32,
    pw: i32,
    ph: i32,
) {
    // 仅在圆角胶囊内部（避开边框和四角透明区）把 GDI DrawTextW 清零的 alpha 补回 255
    let radius = (ph as f32) * 0.5;
    let left = px as f32;
    let right = (px + pw) as f32;
    let top = py as f32;
    let bottom = (py + ph) as f32;

    for y in (py + 2).max(0)..(py + ph - 2).min(buf_h) {
        for x in (px + 2).max(0)..(px + pw - 2).min(buf_w) {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            if sd_rounded_box(fx, fy, left, top, right, bottom, radius) <= -1.2 {
                let offset = ((y * buf_w + x) * 4) as usize;
                if *bits.add(offset + 3) == 0 {
                    *bits.add(offset + 3) = 255;
                }
            }
        }
    }
}

impl Drop for GdiSurface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.hdc, self.old_obj);
            let _ = DeleteObject(self.font_title);
            let _ = DeleteObject(self.font_status);
            let _ = DeleteObject(self.hbmp);
            let _ = DeleteDC(self.hdc);
        }
    }
}

struct WindowApp {
    config: AppConfig,
    pets: Vec<DiscoveredPet>,
    sheet: LoadedPetSheet,
    surface: GdiSurface,
    fsm: PetStateMachine,
    event_rx: Receiver<RuntimeEvent>,
    cmd_rx: Receiver<UiCommand>,
    shared_status: Arc<Mutex<SharedStatus>>,
    started_at: Instant,
    last_rendered: Option<RenderKey>,
    last_hook_event: Option<String>,
    win_x: i32,
    win_y: i32,

    // 拖拽状态
    pointer_down: bool,
    closing_bubble: bool,
    clicking_bubble: bool,
    is_dragging: bool,
    drag_start_cursor: POINT,
    drag_start_win: POINT,
    last_cursor_x: i32,
    last_drag_dir: DragDir,

    // Hover 状态（基于 WM_MOUSEMOVE + TrackMouseEvent(TME_LEAVE) 事件驱动）
    is_hovering: bool,
    is_hovering_close: bool,
    tracking_mouse: bool,
    bubble_card_rect: Option<RECT>,
    bubble_close_rect: Option<RECT>,

    // 低开销缓存：主题、工作区底边、状态脏检查、动态定时器状态
    is_light_theme: bool,
    work_area_bottom: Option<i32>,
    pets_dirty: bool,
    last_status_key: Option<StatusKey>,
    timer_active: bool,
    ui_hwnd: Arc<AtomicIsize>,
}

impl WindowApp {
    fn now_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    fn sync_status(&mut self, active_state: PetStateId) {
        let status_text = self.fsm.status_text();
        let scale_bits = self.config.scale.to_bits();
        let idle_speed_bits = self.config.idle_speed.to_bits();
        if !self.pets_dirty {
            if let Some(ref prev) = self.last_status_key {
                if prev.active_state == active_state
                    && prev.win_x == self.win_x
                    && prev.win_y == self.win_y
                    && prev.scale_bits == scale_bits
                    && prev.idle_speed_bits == idle_speed_bits
                    && prev.show_bubble == self.config.show_bubble
                    && prev.visible == self.config.visible
                    && prev.always_on_top == self.config.always_on_top
                    && prev.language == self.config.language
                    && prev.selected_pet == self.sheet.info.id
                    && prev.status_text.as_deref() == status_text
                    && prev.last_hook_event == self.last_hook_event
                {
                    return;
                }
            }
        }
        self.last_status_key = Some(StatusKey {
            selected_pet: self.sheet.info.id.clone(),
            scale_bits,
            idle_speed_bits,
            show_bubble: self.config.show_bubble,
            visible: self.config.visible,
            always_on_top: self.config.always_on_top,
            language: self.config.language.clone(),
            active_state,
            status_text: status_text.map(ToString::to_string),
            last_hook_event: self.last_hook_event.clone(),
            win_x: self.win_x,
            win_y: self.win_y,
        });
        if let Ok(mut s) = self.shared_status.lock() {
            s.selected_pet = self.sheet.info.id.clone();
            s.scale = self.config.scale;
            s.idle_speed = self.config.idle_speed;
            s.show_bubble = self.config.show_bubble;
            s.visible = self.config.visible;
            s.always_on_top = self.config.always_on_top;
            s.language = self.config.language.clone();
            s.active_state = active_state;
            s.status_text = status_text.map(ToString::to_string);
            s.last_hook_event = self.last_hook_event.clone();
            s.x = self.win_x;
            s.y = self.win_y;
            if self.pets_dirty {
                s.pets = self
                    .pets
                    .iter()
                    .map(|p| PetItemView {
                        id: p.id.clone(),
                        display_name: p.display_name.clone(),
                        frame_width: p.manifest.frame_width,
                        frame_height: p.manifest.frame_height,
                        grid_columns: p.manifest.grid_columns,
                        grid_rows: p.manifest.resolved_grid_rows(),
                    })
                    .collect();
                self.pets_dirty = false;
            }
        }
    }

    fn update_hover_from_point(&mut self, pt: POINT, now: u64) -> bool {
        if self.is_dragging || !self.config.visible {
            let changed = self.is_hovering || self.is_hovering_close;
            if self.is_hovering {
                self.is_hovering = false;
                self.fsm.set_hovering(false, now);
            }
            self.is_hovering_close = false;
            return changed;
        }
        let pet_off_x = (self.surface.width.saturating_sub(self.sheet.frame_width) / 2) as i32;
        let left = self.win_x + pet_off_x + 10;
        let right = self.win_x + pet_off_x + self.sheet.frame_width as i32 - 10;
        let top = self.win_y + BUBBLE_SLOT as i32 + 10;
        let bottom = self.win_y + (self.sheet.frame_height + BUBBLE_SLOT) as i32 - 6;
        let inside = pt.x >= left && pt.x <= right && pt.y >= top && pt.y <= bottom;
        let close_hover = self.point_in_close_btn(pt);
        let changed = inside != self.is_hovering || close_hover != self.is_hovering_close;
        if inside != self.is_hovering {
            self.is_hovering = inside;
            self.fsm.set_hovering(inside, now);
        }
        self.is_hovering_close = close_hover;
        changed
    }

    fn schedule_next_timer(&mut self, hwnd: HWND, now: u64) {
        unsafe {
            if !self.config.visible {
                if self.timer_active {
                    let _ = KillTimer(hwnd, TIMER_ID);
                    self.timer_active = false;
                }
                return;
            }
            let delay_ms = self.fsm.next_tick_delay_ms(now);
            let _ = SetTimer(hwnd, TIMER_ID, delay_ms, None);
            self.timer_active = true;
        }
    }

    fn process_commands(&mut self, hwnd: HWND) {
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            match cmd {
                UiCommand::SelectPet(id) => {
                    let scale = self.config.scale;
                    self.reload_pet(hwnd, &id, scale);
                }
                UiCommand::SetScale(scale) => {
                    let id = self.sheet.info.id.clone();
                    self.reload_pet(hwnd, &id, scale);
                }
                UiCommand::SetIdleSpeed(speed) => {
                    self.config.idle_speed = speed.clamp(0.1, 2.0);
                    save_config(&self.config);
                    self.fsm.set_idle_speed(self.config.idle_speed);
                    self.last_rendered = None;
                }
                UiCommand::SetShowBubble(show) => {
                    self.config.show_bubble = show;
                    save_config(&self.config);
                    self.last_rendered = None;
                }
                UiCommand::SetVisible(visible) => {
                    self.config.visible = visible;
                    save_config(&self.config);
                    unsafe {
                        let _ = ShowWindow(hwnd, if visible { SW_SHOWNOACTIVATE } else { SW_HIDE });
                    }
                    if visible {
                        self.last_rendered = None;
                    }
                }
                UiCommand::SetAlwaysOnTop(top) => {
                    self.config.always_on_top = top;
                    save_config(&self.config);
                    unsafe {
                        let insert_after = if top { HWND_TOPMOST } else { HWND_NOTOPMOST };
                        let _ = SetWindowPos(
                            hwnd,
                            insert_after,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                        );
                    }
                }
                UiCommand::SetLanguage(lang) => {
                    self.config.language = if lang == "en" { "en" } else { "zh" }.to_string();
                    save_config(&self.config);
                }
                UiCommand::ResetPosition { center } => {
                    let (nx, ny) = compute_preset_position(
                        center,
                        self.surface.width as i32,
                        self.surface.height as i32,
                    );
                    self.win_x = nx;
                    self.win_y = ny;
                    self.config.x = Some(nx);
                    self.config.y = Some(ny);
                    self.config.visible = true;
                    save_config(&self.config);
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                        let _ = SetWindowPos(
                            hwnd,
                            if self.config.always_on_top {
                                HWND_TOPMOST
                            } else {
                                HWND_NOTOPMOST
                            },
                            nx,
                            ny,
                            0,
                            0,
                            SWP_NOSIZE | SWP_NOACTIVATE,
                        );
                    }
                    self.last_rendered = None;
                }
                UiCommand::PreviewState(st) => {
                    let now = self.now_ms();
                    self.fsm.force_state(st, now);
                    self.last_rendered = None;
                }
                UiCommand::RescanPets => {
                    self.pets = discover_pets();
                    self.pets_dirty = true;
                }
            }
        }
    }

    fn render_if_needed(&mut self, hwnd: HWND, force: bool) {
        self.process_commands(hwnd);
        let now = self.now_ms();
        while let Ok(ev) = self.event_rx.try_recv() {
            self.last_hook_event = Some(match &ev.tool {
                Some(t) => format!("{} ({})", ev.kind, t),
                None => ev.kind.clone(),
            });
            self.fsm.apply_event(&ev, now);
        }

        let (state, row, col) = self.fsm.tick(now, self.sheet.grid_rows);
        self.sync_status(state);
        self.schedule_next_timer(hwnd, now);

        if !self.config.visible {
            self.bubble_card_rect = None;
            self.bubble_close_rect = None;
            return;
        }
        let bubble = if self.config.show_bubble {
            self.fsm.bubble_info()
        } else {
            None
        };
        let place_above = self
            .work_area_bottom
            .map(|bottom| self.win_y + BUBBLE_SLOT as i32 + self.sheet.frame_height as i32 + BUBBLE_SLOT as i32 > bottom)
            .unwrap_or(false);
        if !force {
            if let Some(ref prev) = self.last_rendered {
                if prev.matches(
                    row,
                    col,
                    bubble,
                    state,
                    place_above,
                    self.is_hovering_close,
                    self.is_light_theme,
                ) {
                    return;
                }
            }
        }
        let bubble_owned = bubble.map(|(t, s)| (t.to_string(), s.to_string()));
        self.last_rendered = Some(RenderKey {
            row,
            col,
            has_bubble: bubble_owned.is_some(),
            title: bubble_owned.as_ref().map(|(t, _)| t.clone()).unwrap_or_default(),
            status: bubble_owned.as_ref().map(|(_, s)| s.clone()).unwrap_or_default(),
            state,
            place_above,
            hover_close: self.is_hovering_close,
            is_light: self.is_light_theme,
        });
        let frame = self.sheet.frame_bgra(row, col);
        let bubble_ref = bubble_owned.as_ref().map(|(t, s)| (t.as_str(), s.as_str()));
        if let Some((card_r, close_r)) = self.surface.blit_frame_with_bubble(
            hwnd,
            self.win_x,
            self.win_y,
            self.sheet.frame_width,
            self.sheet.frame_height,
            frame,
            bubble_ref,
            state,
            place_above,
            self.is_hovering_close,
            self.is_light_theme,
        ) {
            self.bubble_card_rect = Some(card_r);
            self.bubble_close_rect = Some(close_r);
        } else {
            self.bubble_card_rect = None;
            self.bubble_close_rect = None;
        }
    }

    fn point_in_close_btn(&self, screen_pt: POINT) -> bool {
        let Some(r) = self.bubble_close_rect else {
            return false;
        };
        let lx = screen_pt.x - self.win_x;
        let ly = screen_pt.y - self.win_y;
        lx >= r.left && lx <= r.right && ly >= r.top && ly <= r.bottom
    }

    fn point_in_bubble_card(&self, screen_pt: POINT) -> bool {
        let Some(r) = self.bubble_card_rect else {
            return false;
        };
        let lx = screen_pt.x - self.win_x;
        let ly = screen_pt.y - self.win_y;
        lx >= r.left && lx <= r.right && ly >= r.top && ly <= r.bottom
    }

    fn reload_pet(&mut self, hwnd: HWND, pet_id: &str, scale: f32) {
        let Some(target) = self.pets.iter().find(|p| p.id == pet_id).cloned() else {
            return;
        };
        let Ok(sheet) = load_pet_sheet(&target, scale) else {
            return;
        };
        let win_w = sheet.frame_width.max(MIN_WIN_WIDTH);
        let win_h = sheet.frame_height + BUBBLE_SLOT * 2;
        let Ok(surface) = GdiSurface::new(win_w, win_h) else {
            return;
        };
        self.config.selected_pet = target.id.clone();
        self.config.scale = scale;
        save_config(&self.config);

        self.sheet = sheet;
        self.surface = surface;
        self.last_rendered = None;

        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                self.win_x,
                self.win_y,
                win_w as i32,
                win_h as i32,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        self.render_if_needed(hwnd, true);
    }

    fn show_context_menu(&mut self, hwnd: HWND) {
        let is_en = self.config.language == "en";
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }

        let pet_items: Vec<MenuItem> = self
            .pets
            .iter()
            .enumerate()
            .map(|(idx, pet)| MenuItem {
                label: pet.display_name.clone(),
                cmd: Some(CMD_PET_BASE + idx as u32),
                checked: pet.id == self.sheet.info.id,
                submenu_id: None,
                separator_before: false,
            })
            .chain(std::iter::once(MenuItem {
                label: if is_en { "Rescan" } else { "重新扫描" }.to_string(),
                cmd: Some(CMD_RESCAN),
                checked: false,
                submenu_id: None,
                separator_before: true,
            }))
            .collect();

        let state_items: Vec<MenuItem> = TEST_STATES
            .iter()
            .enumerate()
            .map(|(idx, (_, zh, en))| MenuItem {
                label: if is_en { *en } else { *zh }.to_string(),
                cmd: Some(CMD_TEST_BASE + idx as u32),
                checked: false,
                submenu_id: None,
                separator_before: false,
            })
            .collect();

        let root_items = vec![
            MenuItem {
                label: if is_en { "Switch Pet" } else { "切换宠物" }.to_string(),
                cmd: None,
                checked: false,
                submenu_id: Some(0),
                separator_before: false,
            },
            MenuItem {
                label: if is_en { "Preview" } else { "预览动作" }.to_string(),
                cmd: None,
                checked: false,
                submenu_id: Some(1),
                separator_before: false,
            },
            MenuItem {
                label: if is_en { "Always on Top" } else { "置顶显示" }.to_string(),
                cmd: Some(CMD_TOGGLE_TOPMOST),
                checked: self.config.always_on_top,
                submenu_id: None,
                separator_before: true,
            },
            MenuItem {
                label: if is_en { "Hide Pet" } else { "隐藏桌宠" }.to_string(),
                cmd: Some(CMD_HIDE),
                checked: false,
                submenu_id: None,
                separator_before: false,
            },
        ];

        let cmd = show_styled_popup_menu(
            hwnd,
            pt,
            self.is_light_theme,
            root_items,
            vec![pet_items, state_items],
        );

        if cmd == 0 {
            return;
        }
        if cmd == CMD_HIDE {
            self.config.visible = false;
            save_config(&self.config);
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            self.render_if_needed(hwnd, false);
        } else if cmd == CMD_RESCAN {
            self.pets = discover_pets();
            self.pets_dirty = true;
            self.render_if_needed(hwnd, false);
        } else if cmd == CMD_TOGGLE_TOPMOST {
            self.config.always_on_top = !self.config.always_on_top;
            save_config(&self.config);
            unsafe {
                let insert_after = if self.config.always_on_top {
                    HWND_TOPMOST
                } else {
                    HWND_NOTOPMOST
                };
                let _ = SetWindowPos(
                    hwnd,
                    insert_after,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        } else if cmd >= CMD_TEST_BASE && cmd < CMD_TEST_BASE + TEST_STATES.len() as u32 {
            let st = TEST_STATES[(cmd - CMD_TEST_BASE) as usize].0;
            let now = self.now_ms();
            self.fsm.force_state(st, now);
            self.render_if_needed(hwnd, true);
        } else if cmd >= CMD_PET_BASE && cmd < CMD_PET_BASE + self.pets.len() as u32 {
            let pet_id = self.pets[(cmd - CMD_PET_BASE) as usize].id.clone();
            let scale = self.config.scale;
            self.reload_pet(hwnd, &pet_id, scale);
        }
    }
}

#[derive(Clone)]
struct MenuItem {
    label: String,
    cmd: Option<u32>,
    checked: bool,
    submenu_id: Option<usize>,
    separator_before: bool,
}

struct PopupPanel {
    hwnd: HWND,
    items: Vec<MenuItem>,
    rects: Vec<RECT>,
    width: i32,
    height: i32,
    hovered: Option<usize>,
}

struct PopupSession {
    is_light: bool,
    root: PopupPanel,
    submenus: Vec<Vec<MenuItem>>,
    active_sub: Option<(usize, PopupPanel)>,
    selected_cmd: u32,
    closed: bool,
}

const MENU_PAD_OUTER: i32 = 8; // 留给柔和投影的透明边距
const MENU_PAD_Y: i32 = 6;
const MENU_ROW_H: i32 = 30;
const MENU_SEP_H: i32 = 7;

fn compute_menu_layout(items: &[MenuItem], width: i32) -> (Vec<RECT>, i32) {
    let mut rects = Vec::with_capacity(items.len());
    let mut y = MENU_PAD_OUTER + MENU_PAD_Y;
    for item in items {
        if item.separator_before {
            y += MENU_SEP_H;
        }
        rects.push(RECT {
            left: MENU_PAD_OUTER + 5,
            top: y,
            right: width - MENU_PAD_OUTER - 5,
            bottom: y + MENU_ROW_H,
        });
        y += MENU_ROW_H;
    }
    (rects, y + MENU_PAD_Y + MENU_PAD_OUTER)
}

fn render_menu_panel(panel: &PopupPanel, is_light: bool) {
    let Ok(surf) = GdiSurface::new(panel.width as u32, panel.height as u32) else {
        return;
    };
    let w = panel.width;
    let h = panel.height;
    let card_l = MENU_PAD_OUTER as f32;
    let card_t = MENU_PAD_OUTER as f32;
    let card_r = (w - MENU_PAD_OUTER) as f32;
    let card_b = (h - MENU_PAD_OUTER) as f32;
    let radius = 10.0f32;

    let (bg, border, hover_bg, text_col, sep_col) = if is_light {
        (
            (255u8, 255u8, 255u8),
            (228u8, 228u8, 232u8),
            (241u8, 243u8, 246u8),
            COLORREF(0x001B_1818),
            (234u8, 234u8, 238u8),
        )
    } else {
        (
            (30u8, 30u8, 34u8),
            (58u8, 58u8, 66u8),
            (46u8, 46u8, 52u8),
            COLORREF(0x00EF_ECEC),
            (52u8, 52u8, 58u8),
        )
    };
    let accent = (59u8, 130u8, 246u8);

    unsafe {
        std::ptr::write_bytes(surf.bits, 0, (w * h * 4) as usize);

        // 1. 柔和投影
        for y in 0..h {
            for x in 0..w {
                let d = sd_rounded_box(
                    x as f32 + 0.5,
                    y as f32 - 1.5,
                    card_l,
                    card_t,
                    card_r,
                    card_b,
                    radius,
                );
                if d < 6.0 {
                    let t = ((6.0 - d.max(0.0)) / 6.0).clamp(0.0, 1.0);
                    let a = (t * t * if is_light { 30.0 } else { 78.0 }) as u8;
                    if a > 0 {
                        blend_premul(surf.bits, w, x, y, 0, 0, 0, a);
                    }
                }
            }
        }

        // 2. 卡片底板 + 1px 细边框
        for y in (MENU_PAD_OUTER - 1).max(0)..(h - MENU_PAD_OUTER + 2).min(h) {
            for x in (MENU_PAD_OUTER - 1).max(0)..(w - MENU_PAD_OUTER + 2).min(w) {
                let d = sd_rounded_box(
                    x as f32 + 0.5,
                    y as f32 + 0.5,
                    card_l,
                    card_t,
                    card_r,
                    card_b,
                    radius,
                );
                if d <= 0.5 {
                    let cov = (0.5 - d).clamp(0.0, 1.0);
                    let (r, g, b) = if d > -1.0 { border } else { bg };
                    blend_premul(surf.bits, w, x, y, r, g, b, (cov * 255.0).round() as u8);
                }
            }
        }

        // 3. 悬停高亮圆角条 + 分割线 + 选中蓝色圆点
        for (idx, item) in panel.items.iter().enumerate() {
            let r = panel.rects[idx];
            if item.separator_before {
                let sy = r.top - 4;
                for x in (MENU_PAD_OUTER + 10)..(w - MENU_PAD_OUTER - 10) {
                    put_premul(surf.bits, w, x, sy, sep_col.0, sep_col.1, sep_col.2, 255);
                }
            }
            if panel.hovered == Some(idx) {
                for y in r.top..r.bottom {
                    for x in r.left..r.right {
                        let d = sd_rounded_box(
                            x as f32 + 0.5,
                            y as f32 + 0.5,
                            r.left as f32,
                            r.top as f32,
                            r.right as f32,
                            r.bottom as f32,
                            6.0,
                        );
                        if d <= 0.5 {
                            let cov = (0.5 - d).clamp(0.0, 1.0);
                            blend_premul(
                                surf.bits,
                                w,
                                x,
                                y,
                                hover_bg.0,
                                hover_bg.1,
                                hover_bg.2,
                                (cov * 255.0).round() as u8,
                            );
                        }
                    }
                }
            }
            if item.checked {
                let dcx = (r.left + 11) as f32;
                let dcy = ((r.top + r.bottom) / 2) as f32;
                for y in (r.top + 6)..(r.bottom - 6) {
                    for x in (r.left + 5)..(r.left + 18) {
                        let dx = x as f32 + 0.5 - dcx;
                        let dy = y as f32 + 0.5 - dcy;
                        let dist = (dx * dx + dy * dy).sqrt();
                        if dist <= 3.5 {
                            let cov = (3.5 - dist).clamp(0.0, 1.0);
                            blend_premul(
                                surf.bits,
                                w,
                                x,
                                y,
                                accent.0,
                                accent.1,
                                accent.2,
                                (cov * 255.0).round() as u8,
                            );
                        }
                    }
                }
            }
            if item.submenu_id.is_some() {
                // 右侧小箭头 ›
                let ax = (r.right - 12) as f32;
                let ay = ((r.top + r.bottom) / 2) as f32;
                for y in (r.top + 8)..(r.bottom - 8) {
                    for x in (r.right - 17)..(r.right - 7) {
                        let fx = x as f32 + 0.5;
                        let fy = y as f32 + 0.5;
                        let d = dist_segment(fx, fy, ax - 2.0, ay - 3.5, ax + 1.5, ay)
                            .min(dist_segment(fx, fy, ax + 1.5, ay, ax - 2.0, ay + 3.5));
                        if d <= 0.9 {
                            let cov = (0.9 - d).clamp(0.0, 1.0);
                            let mut c = if is_light { 110u8 } else { 170u8 };
                            if panel.hovered == Some(idx) {
                                c = if is_light { 40 } else { 230 };
                            }
                            blend_premul(surf.bits, w, x, y, c, c, c, (cov * 255.0).round() as u8);
                        }
                    }
                }
            }
        }

        // 4. 绘制文字并修复卡片内部 alpha
        let old_font = SelectObject(surf.hdc, surf.font_status);
        SetBkMode(surf.hdc, TRANSPARENT);
        SetTextColor(surf.hdc, text_col);
        for (idx, item) in panel.items.iter().enumerate() {
            let r = panel.rects[idx];
            let mut wtext: Vec<u16> = item.label.encode_utf16().collect();
            let mut tr = RECT {
                left: r.left + 21,
                top: r.top,
                right: r.right - if item.submenu_id.is_some() { 18 } else { 8 },
                bottom: r.bottom,
            };
            DrawTextW(
                surf.hdc,
                &mut wtext,
                &mut tr,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
        }
        SelectObject(surf.hdc, old_font);
        fix_pill_text_alpha_rounded(
            surf.bits,
            w,
            h,
            MENU_PAD_OUTER,
            MENU_PAD_OUTER,
            w - MENU_PAD_OUTER * 2,
            h - MENU_PAD_OUTER * 2,
        );

        let mut rc = RECT::default();
        let _ = GetWindowRect(panel.hwnd, &mut rc);
        let pt_dst = POINT { x: rc.left, y: rc.top };
        let size = SIZE { cx: w, cy: h };
        let pt_src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let _ = UpdateLayeredWindow(
            panel.hwnd,
            HDC::default(),
            Some(&pt_dst),
            Some(&size),
            surf.hdc,
            Some(&pt_src),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );
    }
}

fn show_styled_popup_menu(
    owner: HWND,
    cursor: POINT,
    is_light: bool,
    root_items: Vec<MenuItem>,
    submenus: Vec<Vec<MenuItem>>,
) -> u32 {
    unsafe {
        let Ok(hinstance) = GetModuleHandleW(None) else {
            return 0;
        };
        let class_name = w!("AgyMiniPetPopupMenu");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(popup_menu_wnd_proc),
            hInstance: hinstance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassW(&wc);

        let root_w = 136i32;
        let (rects, root_h) = compute_menu_layout(&root_items, root_w);
        let (rx, ry) = clamp_popup_pos(cursor.x, cursor.y - root_h + MENU_PAD_OUTER, root_w, root_h);

        let Ok(root_hwnd) = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            class_name,
            w!(""),
            WS_POPUP | WS_VISIBLE,
            rx,
            ry,
            root_w,
            root_h,
            owner,
            None,
            hinstance,
            None,
        ) else {
            return 0;
        };

        let mut session = Box::new(PopupSession {
            is_light,
            root: PopupPanel {
                hwnd: root_hwnd,
                items: root_items,
                rects,
                width: root_w,
                height: root_h,
                hovered: None,
            },
            submenus,
            active_sub: None,
            selected_cmd: 0,
            closed: false,
        });
        let session_ptr = &mut *session as *mut PopupSession;
        SetWindowLongPtrW(root_hwnd, GWLP_USERDATA, session_ptr as isize);
        render_menu_panel(&session.root, is_light);
        let _ = SetForegroundWindow(root_hwnd);

        let mut msg = MSG::default();
        while !session.closed && GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if let Some((_, sub)) = session.active_sub.take() {
            let _ = DestroyWindow(sub.hwnd);
        }
        let _ = DestroyWindow(root_hwnd);
        session.selected_cmd
    }
}

fn clamp_popup_pos(x: i32, y: i32, w: i32, h: i32) -> (i32, i32) {
    let mut work = RECT::default();
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut work as *mut RECT as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
    };
    if !ok {
        return (x, y);
    }
    (
        x.clamp(work.left, (work.right - w).max(work.left)),
        y.clamp(work.top, (work.bottom - h).max(work.top)),
    )
}

fn hit_test_panel(panel: &PopupPanel, screen_pt: POINT) -> Option<usize> {
    let mut rc = RECT::default();
    unsafe {
        if GetWindowRect(panel.hwnd, &mut rc).is_err() {
            return None;
        }
    }
    let lx = screen_pt.x - rc.left;
    let ly = screen_pt.y - rc.top;
    panel
        .rects
        .iter()
        .position(|r| lx >= r.left && lx <= r.right && ly >= r.top && ly <= r.bottom)
}

unsafe extern "system" fn popup_menu_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut PopupSession;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let session = &mut *ptr;

    match msg {
        WM_ACTIVATE if (wparam.0 & 0xFFFF) == 0 => {
            let other = HWND(lparam.0 as *mut c_void);
            let is_own = other == session.root.hwnd
                || session
                    .active_sub
                    .as_ref()
                    .is_some_and(|(_, s)| s.hwnd == other);
            if !is_own {
                session.closed = true;
            }
            LRESULT(0)
        }
        WM_KEYDOWN if wparam.0 == 0x1B => {
            session.closed = true;
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            if hwnd == session.root.hwnd {
                let hit = hit_test_panel(&session.root, pt);
                if hit != session.root.hovered {
                    session.root.hovered = hit;
                    render_menu_panel(&session.root, session.is_light);
                }
                if let Some(idx) = hit {
                    if let Some(sub_id) = session.root.items[idx].submenu_id {
                        let need_open = session
                            .active_sub
                            .as_ref()
                            .is_none_or(|(cur, _)| *cur != sub_id);
                        if need_open {
                            if let Some((_, old)) = session.active_sub.take() {
                                let _ = DestroyWindow(old.hwnd);
                            }
                            if let Some(items) = session.submenus.get(sub_id).cloned() {
                                let sub_w = if sub_id == 0 { 164 } else { 132 };
                                let (rects, sub_h) = compute_menu_layout(&items, sub_w);
                                let mut root_rc = RECT::default();
                                let _ = GetWindowRect(session.root.hwnd, &mut root_rc);
                                let row_r = session.root.rects[idx];
                                let pref_x = root_rc.right - MENU_PAD_OUTER + 2;
                                let pref_y = root_rc.top + row_r.top - MENU_PAD_OUTER - MENU_PAD_Y;
                                let (mut sx, sy) = clamp_popup_pos(pref_x, pref_y, sub_w, sub_h);
                                if sx < root_rc.right - MENU_PAD_OUTER {
                                    sx = (root_rc.left - sub_w + MENU_PAD_OUTER - 2).max(0);
                                }
                                if let Ok(hinstance) = GetModuleHandleW(None) {
                                    if let Ok(sub_hwnd) = CreateWindowExW(
                                        WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                                        w!("AgyMiniPetPopupMenu"),
                                        w!(""),
                                        WS_POPUP | WS_VISIBLE,
                                        sx,
                                        sy,
                                        sub_w,
                                        sub_h,
                                        session.root.hwnd,
                                        None,
                                        hinstance,
                                        None,
                                    ) {
                                        SetWindowLongPtrW(sub_hwnd, GWLP_USERDATA, ptr as isize);
                                        let sub = PopupPanel {
                                            hwnd: sub_hwnd,
                                            items,
                                            rects,
                                            width: sub_w,
                                            height: sub_h,
                                            hovered: None,
                                        };
                                        render_menu_panel(&sub, session.is_light);
                                        session.active_sub = Some((sub_id, sub));
                                    }
                                }
                            }
                        }
                    } else if let Some((_, old)) = session.active_sub.take() {
                        let _ = DestroyWindow(old.hwnd);
                    }
                }
            } else if let Some((_, ref mut sub)) = session.active_sub {
                if hwnd == sub.hwnd {
                    let hit = hit_test_panel(sub, pt);
                    if hit != sub.hovered {
                        sub.hovered = hit;
                        render_menu_panel(sub, session.is_light);
                    }
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            if hwnd == session.root.hwnd {
                if let Some(idx) = hit_test_panel(&session.root, pt) {
                    if let Some(cmd) = session.root.items[idx].cmd {
                        session.selected_cmd = cmd;
                        session.closed = true;
                    }
                }
            } else if let Some((_, ref sub)) = session.active_sub {
                if hwnd == sub.hwnd {
                    if let Some(idx) = hit_test_panel(sub, pt) {
                        if let Some(cmd) = sub.items[idx].cmd {
                            session.selected_cmd = cmd;
                            session.closed = true;
                        }
                    }
                }
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

pub fn run_pet_window(
    config: AppConfig,
    event_rx: Receiver<RuntimeEvent>,
    cmd_rx: Receiver<UiCommand>,
    shared_status: Arc<Mutex<SharedStatus>>,
    ui_hwnd: Arc<AtomicIsize>,
) -> Result<(), String> {
    let pets = discover_pets();
    if pets.is_empty() {
        return Err(
            "未找到任何 Codex 宠物包。请先运行 `npx codex-pets add xiao-xiao-monthly-salary-meow`。"
                .into(),
        );
    }

    let initial_pet = pets
        .iter()
        .find(|p| p.id == config.selected_pet)
        .unwrap_or(&pets[0])
        .clone();

    let sheet = load_pet_sheet(&initial_pet, config.scale)?;
    let win_w = sheet.frame_width.max(MIN_WIN_WIDTH);
    let win_h = sheet.frame_height + BUBBLE_SLOT * 2;
    let surface = GdiSurface::new(win_w, win_h)?;

    let (init_x, init_y) = resolve_initial_position(&config, win_w as i32, win_h as i32);

    let visible = config.visible;
    let always_on_top = config.always_on_top;
    let idle_speed = config.idle_speed;
    let width = win_w as i32;
    let height = win_h as i32;

    let app = Box::new(WindowApp {
        config,
        pets,
        sheet,
        surface,
        fsm: PetStateMachine::new(0, idle_speed),
        event_rx,
        cmd_rx,
        shared_status,
        started_at: Instant::now(),
        last_rendered: None,
        last_hook_event: None,
        win_x: init_x,
        win_y: init_y,
        pointer_down: false,
        closing_bubble: false,
        clicking_bubble: false,
        is_dragging: false,
        drag_start_cursor: POINT::default(),
        drag_start_win: POINT::default(),
        last_cursor_x: 0,
        last_drag_dir: DragDir::Right,
        is_hovering: false,
        is_hovering_close: false,
        tracking_mouse: false,
        bubble_card_rect: None,
        bubble_close_rect: None,
        is_light_theme: is_windows_light_theme(),
        work_area_bottom: query_work_area_bottom(),
        pets_dirty: true,
        last_status_key: None,
        timer_active: false,
        ui_hwnd: Arc::clone(&ui_hwnd),
    });

    unsafe {
        let hinstance =
            GetModuleHandleW(None).map_err(|e| format!("GetModuleHandleW 失败: {e}"))?;
        let class_name = w!("AgyMiniPetLayeredWindow");
        let wc = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance.into(),
            hCursor: LoadCursorW(None, IDC_HAND).unwrap_or_default(),
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassW(&wc);

        let ex_style = WS_EX_LAYERED
            | WS_EX_TOOLWINDOW
            | if always_on_top {
                WS_EX_TOPMOST
            } else {
                Default::default()
            };

        let style = if visible {
            WS_POPUP | WS_VISIBLE
        } else {
            WS_POPUP
        };

        let hwnd = CreateWindowExW(
            ex_style,
            class_name,
            w!("Antigravity Mini Pet"),
            style,
            init_x,
            init_y,
            width,
            height,
            None,
            None,
            hinstance,
            None,
        )
        .map_err(|e| format!("CreateWindowExW 失败: {e}"))?;

        let app_ptr = Box::into_raw(app);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, app_ptr as isize);
        ui_hwnd.store(hwnd.0 as isize, Ordering::Release);

        (*app_ptr).render_if_needed(hwnd, true);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        ui_hwnd.store(0, Ordering::Release);
        let _ = Box::from_raw(app_ptr);
    }

    Ok(())
}

/// 查询主屏工作区底边 Y 坐标（启动与显示变化时缓存，避免每帧调用 SystemParametersInfoW）
fn query_work_area_bottom() -> Option<i32> {
    let mut work = RECT::default();
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut work as *mut RECT as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
    };
    ok.then_some(work.bottom)
}

fn compute_preset_position(center: bool, width: i32, height: i32) -> (i32, i32) {
    let mut work = RECT::default();
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut work as *mut RECT as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
    };
    if ok {
        if center {
            (
                work.left + (work.right - work.left - width) / 2,
                work.top + (work.bottom - work.top - height) / 2,
            )
        } else {
            (work.right - width - 36, work.bottom - height - 12)
        }
    } else if center {
        (600, 350)
    } else {
        (1200, 700)
    }
}

fn resolve_initial_position(cfg: &AppConfig, width: i32, height: i32) -> (i32, i32) {
    let mut work = RECT::default();
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut work as *mut RECT as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
    };
    if let (Some(x), Some(y)) = (cfg.x, cfg.y) {
        if ok {
            let clamped_x = x.clamp(work.left - width / 2, work.right - width / 2);
            let clamped_y = y.clamp(work.top, work.bottom - height / 2);
            return (clamped_x, clamped_y);
        }
        return (x, y);
    }
    compute_preset_position(false, width, height)
}

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct EnumTarget {
    ignore: HWND,
    best_visible_chrome: HWND,
    best_any_chrome: HWND,
    best_fallback: HWND,
}

fn read_window_class(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len > 0 {
        String::from_utf16_lossy(&buf[..len as usize])
    } else {
        String::new()
    }
}

fn read_window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if len > 0 {
        String::from_utf16_lossy(&buf[..len as usize])
    } else {
        String::new()
    }
}

fn is_antigravity_process(pid: u32) -> bool {
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return false;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        let exe = path.rsplit(['\\', '/']).next().unwrap_or("");
        exe.eq_ignore_ascii_case("antigravity.exe")
    }
}

unsafe extern "system" fn enum_antigravity_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = &mut *(lparam.0 as *mut EnumTarget);
    if hwnd == state.ignore {
        return BOOL(1);
    }
    if let Ok(owner) = GetWindow(hwnd, GW_OWNER) {
        if !owner.0.is_null() {
            return BOOL(1);
        }
    }
    let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
    if (ex & WS_EX_TOOLWINDOW.0) != 0 {
        return BOOL(1);
    }

    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid == 0 {
        return BOOL(1);
    }

    let cls = read_window_class(hwnd);
    let title = read_window_title(hwnd);
    if title.trim().is_empty() {
        return BOOL(1);
    }
    let is_agy_proc = is_antigravity_process(pid);
    if !is_agy_proc && !(cls == "Chrome_WidgetWin_1" && title.contains("Antigravity")) {
        return BOOL(1);
    }

    let vis = IsWindowVisible(hwnd).as_bool();
    let icon = IsIconic(hwnd).as_bool();
    if cls == "Chrome_WidgetWin_1" {
        if (vis || icon) && state.best_visible_chrome.0.is_null() {
            state.best_visible_chrome = hwnd;
        }
        if state.best_any_chrome.0.is_null() {
            state.best_any_chrome = hwnd;
        }
    } else if (vis || icon) && state.best_fallback.0.is_null() {
        state.best_fallback = hwnd;
    }
    BOOL(1)
}

fn focus_antigravity_window(ignore_hwnd: HWND) {
    unsafe {
        let mut target = EnumTarget {
            ignore: ignore_hwnd,
            best_visible_chrome: HWND::default(),
            best_any_chrome: HWND::default(),
            best_fallback: HWND::default(),
        };
        let _ = EnumWindows(
            Some(enum_antigravity_proc),
            LPARAM(&mut target as *mut EnumTarget as isize),
        );
        let hwnd = if !target.best_visible_chrome.0.is_null() {
            target.best_visible_chrome
        } else if !target.best_any_chrome.0.is_null() {
            target.best_any_chrome
        } else {
            target.best_fallback
        };
        if hwnd.0.is_null() {
            return;
        }

        let mut target_pid = 0u32;
        let target_thread = GetWindowThreadProcessId(hwnd, Some(&mut target_pid));
        let _ = AllowSetForegroundWindow(target_pid);

        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        } else if !IsWindowVisible(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }

        let fg = GetForegroundWindow();
        let cur_thread = GetCurrentThreadId();
        let fg_thread = if !fg.0.is_null() {
            GetWindowThreadProcessId(fg, None)
        } else {
            0
        };
        let att_fg = fg_thread != 0
            && fg_thread != cur_thread
            && AttachThreadInput(cur_thread, fg_thread, true).as_bool();
        let att_target = target_thread != 0
            && target_thread != cur_thread
            && target_thread != fg_thread
            && AttachThreadInput(cur_thread, target_thread, true).as_bool();

        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        if GetForegroundWindow() != hwnd {
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
            let _ = SetWindowPos(
                hwnd,
                HWND_NOTOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
            let _ = SetForegroundWindow(hwnd);
        }

        if att_target {
            let _ = AttachThreadInput(cur_thread, target_thread, false);
        }
        if att_fg {
            let _ = AttachThreadInput(cur_thread, fg_thread, false);
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowApp;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let app = &mut *ptr;

    match msg {
        WM_TIMER if wparam.0 == TIMER_ID => {
            app.render_if_needed(hwnd, false);
            LRESULT(0)
        }
        WM_APP_WAKE => {
            app.render_if_needed(hwnd, false);
            LRESULT(0)
        }
        WM_SETTINGCHANGE | WM_DISPLAYCHANGE => {
            let next_light = is_windows_light_theme();
            let next_bottom = query_work_area_bottom();
            if next_light != app.is_light_theme || next_bottom != app.work_area_bottom {
                app.is_light_theme = next_light;
                app.work_area_bottom = next_bottom;
                app.render_if_needed(hwnd, true);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            if app.point_in_close_btn(pt) {
                app.closing_bubble = true;
                SetCapture(hwnd);
                return LRESULT(0);
            }
            if app.point_in_bubble_card(pt) {
                app.clicking_bubble = true;
                SetCapture(hwnd);
                return LRESULT(0);
            }
            let mut rect = RECT::default();
            let _ = GetWindowRect(hwnd, &mut rect);
            app.pointer_down = true;
            app.is_dragging = false;
            app.drag_start_cursor = pt;
            app.drag_start_win = POINT {
                x: rect.left,
                y: rect.top,
            };
            app.last_cursor_x = pt.x;
            SetCapture(hwnd);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let now = app.now_ms();
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);

            if !app.tracking_mouse {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                if TrackMouseEvent(&mut tme).is_ok() {
                    app.tracking_mouse = true;
                }
            }

            if app.pointer_down {
                let dx = pt.x - app.drag_start_cursor.x;
                let dy = pt.y - app.drag_start_cursor.y;
                if !app.is_dragging && (dx.abs() > 4 || dy.abs() > 4) {
                    app.is_dragging = true;
                    if dx < 0 {
                        app.last_drag_dir = DragDir::Left;
                    } else if dx > 0 {
                        app.last_drag_dir = DragDir::Right;
                    }
                }
                if app.is_dragging {
                    let step_x = pt.x - app.last_cursor_x;
                    app.last_cursor_x = pt.x;
                    if step_x >= 1 {
                        app.last_drag_dir = DragDir::Right;
                    } else if step_x <= -1 {
                        app.last_drag_dir = DragDir::Left;
                    }
                    // 拖动停顿期间保持当前移动方向，不切回静止
                    app.fsm.set_dragging(Some(app.last_drag_dir), now);
                    let nx = app.drag_start_win.x + dx;
                    let ny = app.drag_start_win.y + dy;
                    app.win_x = nx;
                    app.win_y = ny;
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        nx,
                        ny,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                    app.render_if_needed(hwnd, true);
                }
            } else if app.update_hover_from_point(pt, now) {
                app.render_if_needed(hwnd, false);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            app.tracking_mouse = false;
            let now = app.now_ms();
            let changed = app.is_hovering || app.is_hovering_close;
            if app.is_hovering {
                app.is_hovering = false;
                app.fsm.set_hovering(false, now);
            }
            app.is_hovering_close = false;
            if changed {
                app.render_if_needed(hwnd, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if app.closing_bubble {
                app.closing_bubble = false;
                let _ = ReleaseCapture();
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                if app.point_in_close_btn(pt) {
                    app.fsm.dismiss_bubble(app.now_ms());
                    app.is_hovering_close = false;
                    app.render_if_needed(hwnd, true);
                }
                return LRESULT(0);
            }
            if app.clicking_bubble {
                app.clicking_bubble = false;
                let _ = ReleaseCapture();
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                if app.point_in_bubble_card(pt) {
                    app.fsm.dismiss_bubble(app.now_ms());
                    focus_antigravity_window(hwnd);
                    app.render_if_needed(hwnd, true);
                }
                return LRESULT(0);
            }
            if app.pointer_down {
                app.pointer_down = false;
                let _ = ReleaseCapture();
                let now = app.now_ms();
                if app.is_dragging {
                    app.is_dragging = false;
                    app.fsm.set_dragging(None, now);
                    app.config.x = Some(app.win_x);
                    app.config.y = Some(app.win_y);
                    save_config(&app.config);
                } else {
                    // 单击桌宠：关闭通知气泡（已完成则回 Idle）、挥手打招呼并置前 Antigravity 主窗口
                    app.fsm.dismiss_bubble(now);
                    app.fsm.trigger_input(PetStateId::Waving, 700, now);
                    focus_antigravity_window(hwnd);
                }
                app.render_if_needed(hwnd, true);
            }
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            let now = app.now_ms();
            app.fsm.trigger_input(PetStateId::Waving, 700, now);
            app.render_if_needed(hwnd, true);
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            app.show_context_menu(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            app.ui_hwnd.store(0, Ordering::Release);
            let _ = KillTimer(hwnd, TIMER_ID);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
