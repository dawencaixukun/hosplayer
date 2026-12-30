//! 零抢焦点、轻量原生 Win32 桌面右下角圆角通知弹窗。
//! - WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_LAYERED
//! - 绝不抢占微信焦点、绝不打断录音；比第二个 WebView2 节省约 40MB 内存，弹出延迟 <1ms。
use parking_lot::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreatePen, CreateRoundRectRgn, CreateSolidBrush, DeleteObject,
    DrawTextW, Ellipse, EndPaint, FillRect, GetDC, GetDeviceCaps, ReleaseDC, RoundRect,
    SelectObject, SetBkMode, SetTextColor, SetWindowRgn, CLEARTYPE_QUALITY, DT_CENTER,
    DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, FW_BOLD, FW_NORMAL,
    LOGPIXELSX, PAINTSTRUCT, PS_SOLID, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, KillTimer, PeekMessageW,
    RegisterClassW, SetLayeredWindowAttributes, SetTimer, ShowWindow, SystemParametersInfoW,
    TranslateMessage, LWA_ALPHA, MSG, PM_REMOVE, SPI_GETWORKAREA, SW_SHOWNOACTIVATE, WM_CLOSE,
    WM_DESTROY, WM_LBUTTONDOWN, WM_PAINT, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ToastTone {
    Success,   // 翠绿 ✓（播完 / 内录已保存）
    Recording, // 绯红 ●（开始内录）
    Info,      // 灰蓝 ■（取消 / 已停止）
}

#[derive(Clone)]
struct ToastPayload {
    title: String,
    subtitle: String,
    tone: ToastTone,
}

static TOAST_DATA: Mutex<Option<ToastPayload>> = Mutex::new(None);
static TOAST_SEQ: AtomicU64 = AtomicU64::new(0);

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

unsafe fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn scale_px(base: i32) -> i32 {
    let hdc = GetDC(None);
    let dpi = if hdc.is_invalid() {
        96
    } else {
        let d = GetDeviceCaps(hdc, LOGPIXELSX);
        let _ = ReleaseDC(None, hdc);
        if d <= 0 { 96 } else { d }
    };
    ((base as i64) * (dpi as i64) / 96).max(1) as i32
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            rc.right = ps.rcPaint.right.max(scale_px(272));
            rc.bottom = ps.rcPaint.bottom.max(scale_px(64));
            let w = rc.right;
            let h = rc.bottom;

            // 外框纯白圆角卡片 + 1px 精致边框 (#E4E6EB)
            let bg_brush = CreateSolidBrush(rgb(255, 255, 255));
            FillRect(hdc, &rc, bg_brush);
            let border_pen = CreatePen(PS_SOLID, 1, rgb(228, 230, 235));
            let old_pen = SelectObject(hdc, border_pen);
            let old_brush = SelectObject(hdc, bg_brush);
            let rad = scale_px(12);
            let _ = RoundRect(hdc, 0, 0, w, h, rad, rad);

            // 左侧圆形状态徽标（按语义切换翠绿 / 绯红 / 灰蓝）
            let data = TOAST_DATA.lock().clone().unwrap_or(ToastPayload {
                title: "已播完，可以松开发送".into(),
                subtitle: String::new(),
                tone: ToastTone::Success,
            });
            let (badge_rgb, badge_glyph) = match data.tone {
                ToastTone::Success => (rgb(16, 185, 129), "✓"),
                ToastTone::Recording => (rgb(220, 38, 38), "●"),
                ToastTone::Info => (rgb(100, 116, 139), "■"),
            };

            let dot_x = scale_px(16);
            let dot_sz = scale_px(30);
            let dot_y = (h - dot_sz) / 2;
            let green_brush = CreateSolidBrush(badge_rgb);
            let green_pen = CreatePen(PS_SOLID, 1, badge_rgb);
            SelectObject(hdc, green_brush);
            SelectObject(hdc, green_pen);
            let _ = Ellipse(hdc, dot_x, dot_y, dot_x + dot_sz, dot_y + dot_sz);

            // 白色符号
            let _ = SetBkMode(hdc, TRANSPARENT);
            let _ = SetTextColor(hdc, rgb(255, 255, 255));
            let face = wide("Microsoft YaHei UI");
            let font_check = CreateFontW(
                -scale_px(if data.tone == ToastTone::Success { 14 } else { 11 }),
                0,
                0,
                0,
                FW_BOLD.0 as i32,
                0,
                0,
                0,
                1,
                0,
                0,
                CLEARTYPE_QUALITY.0 as u32,
                0,
                PCWSTR(face.as_ptr()),
            );
            let old_font = SelectObject(hdc, font_check);
            let mut check_rc = RECT {
                left: dot_x,
                top: dot_y - scale_px(1),
                right: dot_x + dot_sz,
                bottom: dot_y + dot_sz,
            };
            let mut check_txt: Vec<u16> = badge_glyph.encode_utf16().collect();
            DrawTextW(hdc, &mut check_txt, &mut check_rc, DT_SINGLELINE | DT_VCENTER | DT_CENTER | DT_NOPREFIX);

            // 文案：标题 + 副标题
            let text_left = dot_x + dot_sz + scale_px(12);
            let text_right = w - scale_px(14);

            let font_title = CreateFontW(
                -scale_px(13),
                0,
                0,
                0,
                FW_BOLD.0 as i32,
                0,
                0,
                0,
                1,
                0,
                0,
                CLEARTYPE_QUALITY.0 as u32,
                0,
                PCWSTR(face.as_ptr()),
            );
            SelectObject(hdc, font_title);
            let _ = SetTextColor(hdc, rgb(24, 24, 27));
            let mut t_rc = RECT {
                left: text_left,
                top: scale_px(13),
                right: text_right,
                bottom: scale_px(33),
            };
            let mut t_buf: Vec<u16> = data.title.encode_utf16().collect();
            DrawTextW(hdc, &mut t_buf, &mut t_rc, DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX);

            let font_sub = CreateFontW(
                -scale_px(11),
                0,
                0,
                0,
                FW_NORMAL.0 as i32,
                0,
                0,
                0,
                1,
                0,
                0,
                CLEARTYPE_QUALITY.0 as u32,
                0,
                PCWSTR(face.as_ptr()),
            );
            SelectObject(hdc, font_sub);
            let _ = SetTextColor(hdc, rgb(113, 113, 122));
            let mut s_rc = RECT {
                left: text_left,
                top: scale_px(33),
                right: text_right,
                bottom: scale_px(51),
            };
            let mut s_buf: Vec<u16> = data.subtitle.encode_utf16().collect();
            DrawTextW(hdc, &mut s_buf, &mut s_rc, DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS);

            // 清理 GDI 对象
            SelectObject(hdc, old_font);
            SelectObject(hdc, old_pen);
            SelectObject(hdc, old_brush);
            let _ = DeleteObject(font_check);
            let _ = DeleteObject(font_title);
            let _ = DeleteObject(font_sub);
            let _ = DeleteObject(green_brush);
            let _ = DeleteObject(green_pen);
            let _ = DeleteObject(border_pen);
            let _ = DeleteObject(bg_brush);

            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_TIMER => {
            let _ = KillTimer(hwnd, 1);
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => LRESULT(0),
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// 在桌面右下角（任务栏上方）弹出一条不抢焦点、自动淡出的极简通知。
pub fn show_done_toast(title: String, subtitle: String) {
    show_toast(title, subtitle, ToastTone::Success);
}

pub fn show_toast(title: String, subtitle: String, tone: ToastTone) {
    let seq = TOAST_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    *TOAST_DATA.lock() = Some(ToastPayload { title, subtitle, tone });

    thread::Builder::new()
        .name("vp-toast".into())
        .spawn(move || unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let class_name = wide("WechatVoicepackToastWnd");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wnd_proc),
                hInstance: hinst.into(),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let w = scale_px(272);
            let h = scale_px(64);
            let margin = scale_px(16);

            let mut work = RECT::default();
            let _ = SystemParametersInfoW(
                SPI_GETWORKAREA,
                0,
                Some(&mut work as *mut RECT as *mut _),
                Default::default(),
            );
            let x = (work.right - w - margin).max(0);
            let y = (work.bottom - h - margin).max(0);

            let Ok(hwnd) = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(class_name.as_ptr()),
                WS_POPUP,
                x,
                y,
                w,
                h,
                None,
                None,
                hinst,
                None,
            ) else {
                return;
            };

            let rad = scale_px(12);
            let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, rad, rad);
            let _ = SetWindowRgn(hwnd, rgn, true);
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 245, LWA_ALPHA);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = SetTimer(hwnd, 1, 2400, None);

            let started = Instant::now();
            let hold = Duration::from_millis(2000);
            let total = Duration::from_millis(2400);
            let mut msg = MSG::default();

            loop {
                if TOAST_SEQ.load(Ordering::Relaxed) != seq {
                    let _ = DestroyWindow(hwnd);
                    break;
                }
                while PeekMessageW(&mut msg, hwnd, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                let elapsed = started.elapsed();
                if elapsed >= total {
                    let _ = DestroyWindow(hwnd);
                    break;
                }
                if elapsed > hold {
                    let t = (elapsed - hold).as_secs_f32() / 0.4;
                    let alpha = ((1.0 - t.clamp(0.0, 1.0)) * 245.0) as u8;
                    let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA);
                }
                if !windows::Win32::UI::WindowsAndMessaging::IsWindow(hwnd).as_bool() {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        })
        .ok();
}
