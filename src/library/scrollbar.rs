//! 主窗正文与预览的细滚动条。只绘制滑块，实际滚动位置始终以各自的文档为准。
//! 单独占用边距，不覆盖文字，也不让系统滚动条显隐改变排版宽度。

use super::{
    gfx, richedit,
    theme::Palette,
    ui,
    util::{dpi_of, rect, scale, wide},
};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{BeginPaint, EndPaint, InvalidateRect};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetCapture, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, GetClientRect, GetDlgItem, GetParent, GetWindowLongPtrW, SendMessageW,
    SetWindowLongPtrW, GWLP_USERDATA, WM_CAPTURECHANGED, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCDESTROY, WM_PAINT, WS_CHILD, WS_CLIPSIBLINGS,
};

pub const BODY: i32 = 107;
pub const PREVIEW: i32 = 108;
const WM_MOUSELEAVE: u32 = 0x02a3;

pub fn create(parent: HWND, id: i32, target: HWND) {
    if target.is_null() {
        return;
    }
    unsafe {
        // SS_NOTIFY 使静态控件接收鼠标命中，不进入 Tab 焦点顺序。
        let hwnd = CreateWindowExW(
            0,
            wide("STATIC").as_ptr(),
            std::ptr::null(),
            WS_CHILD | WS_CLIPSIBLINGS | 0x0100,
            0,
            0,
            0,
            0,
            parent,
            id as _,
            std::ptr::null_mut(),
            std::ptr::null(),
        );
        if !hwnd.is_null() {
            SetWindowSubclass(hwnd, Some(bar_proc), id as usize, target as usize);
        }
    }
}

pub fn place(parent: HWND, id: i32, area: RECT, show: bool) {
    let hwnd = unsafe { GetDlgItem(parent, id) };
    ui::rich_place(hwnd, area, show);
    if show {
        refresh(parent, id);
    }
}

pub fn refresh(parent: HWND, id: i32) {
    unsafe {
        let hwnd = GetDlgItem(parent, id);
        if !hwnd.is_null() {
            InvalidateRect(hwnd, std::ptr::null(), 0);
        }
    }
}

/// 正文按显示行计量，取相邻两行的实际坐标，兼容自动折行、字号和缩放变化。
pub(super) fn body_range(hwnd: HWND) -> Option<(i32, i32, i32)> {
    const EM_GETLINECOUNT: u32 = 0x00ba;
    const EM_POSFROMCHAR: u32 = 0x0400 + 38;
    unsafe {
        let lines = SendMessageW(hwnd, EM_GETLINECOUNT, 0, 0) as i32;
        if lines < 2 {
            return None;
        }
        let y = |line| {
            let mut point = POINT::default();
            let index = richedit::line_index(hwnd, line);
            SendMessageW(
                hwnd,
                EM_POSFROMCHAR,
                &mut point as *mut _ as usize,
                index as isize,
            );
            point.y
        };
        let step = y(1) - y(0);
        if step <= 0 {
            return None;
        }
        let mut rc = RECT::default();
        GetClientRect(hwnd, &mut rc);
        let page = (rc.bottom / step).max(1);
        Some((richedit::first_visible_line(hwnd) as i32, lines - page, page))
    }
}

/// EM_LINESCROLL 允许把最后一行移到视口顶部。限制在最后一整页，避免底部留空。
pub(super) fn scroll_body(hwnd: HWND, line: i32) {
    if let Some((pos, max, _)) = body_range(hwnd) {
        richedit::scroll_lines(hwnd, line.clamp(0, max.max(0)) - pos);
    }
}

struct Thumb {
    top: i32,
    height: i32,
    travel: i32,
    inset: i32,
    pos: i32,
    max: i32,
    page: i32,
}

impl Thumb {
    fn measure(target: HWND, preview: bool, height: i32, dpi: u32) -> Option<Self> {
        let (pos, max, page) = if preview {
            crate::preview::scroll_range(target)
        } else {
            body_range(target)
        }?;
        let inset = scale(4., dpi);
        let track = height - inset * 2;
        let min_size = scale(28., dpi);
        if max <= 0 || track <= min_size {
            return None;
        }
        let size = ((track as f64 * page as f64 / (max as f64 + page as f64)).round() as i32)
            .clamp(min_size, track - 1);
        let travel = track - size;
        let top = inset + (travel as f64 * pos.clamp(0, max) as f64 / max as f64).round() as i32;
        Some(Self {
            top,
            height: size,
            travel,
            inset,
            pos,
            max,
            page,
        })
    }

    fn drag_to(&self, y: i32, grab: i32) -> i32 {
        let offset = (y - grab - self.inset).clamp(0, self.travel);
        (offset as f64 * self.max as f64 / self.travel as f64).round() as i32
    }
}

unsafe extern "system" fn bar_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    let target = data as HWND;
    let preview = id == PREVIEW as usize;
    let mut rc = RECT::default();
    GetClientRect(hwnd, &mut rc);
    let dpi = dpi_of(hwnd);
    let thumb = || Thumb::measure(target, preview, rc.bottom, dpi);
    // 0 为静止，-1 为悬停，拖动时保存按下位置相对滑块顶部的偏移加一。
    let mode = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
    let set_mode = |value| {
        if mode != value {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, value);
            InvalidateRect(hwnd, std::ptr::null(), 0);
        }
    };
    let scroll = |value: i32| {
        if preview {
            crate::preview::scroll_pixels(target, value);
        } else {
            richedit::scroll_to_line(target, value.max(0) as usize);
        }
        InvalidateRect(hwnd, std::ptr::null(), 0);
    };
    let y = (l >> 16) as i16 as i32;
    match msg {
        WM_ERASEBKGND => return 1,
        WM_PAINT => {
            let mut ps = std::mem::zeroed();
            let dc = BeginPaint(hwnd, &mut ps);
            let dark = super::is_dark_window(GetParent(hwnd));
            let palette = if dark { Palette::dark() } else { Palette::light() };
            gfx::fill(dc, rc, if dark { palette.paper } else { palette.cloud });
            if let Some(t) = thumb() {
                let width = scale(if mode == 0 { 4. } else { 7. }, dpi);
                let x = (rc.right - width) / 2;
                let color = if mode > 0 {
                    palette.bamboo
                } else if mode < 0 {
                    palette.ink_faint
                } else if dark {
                    0x58554f
                } else {
                    0xd7d3ca
                };
                gfx::round_rect(
                    dc,
                    rect(x, t.top, x + width, t.top + t.height),
                    width,
                    color,
                    None,
                );
            }
            EndPaint(hwnd, &ps);
        }
        WM_LBUTTONDOWN => {
            if let Some(t) = thumb() {
                if y < t.top {
                    scroll((t.pos - t.page).max(0));
                } else if y >= t.top + t.height {
                    scroll(t.pos.saturating_add(t.page).min(t.max));
                } else {
                    SetCapture(hwnd);
                    set_mode((y - t.top + 1) as isize);
                }
            }
        }
        WM_MOUSEMOVE => {
            if mode > 0 {
                if let Some(t) = thumb() {
                    scroll(t.drag_to(y, mode as i32 - 1));
                }
            } else if mode == 0 {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut track);
                set_mode(-1);
            }
        }
        WM_MOUSELEAVE if mode < 0 => set_mode(0),
        WM_LBUTTONUP if GetCapture() == hwnd => {
            ReleaseCapture();
        }
        WM_CAPTURECHANGED => set_mode(0),
        WM_MOUSEWHEEL => return SendMessageW(target, msg, w, l),
        WM_NCDESTROY => {
            RemoveWindowSubclass(hwnd, Some(bar_proc), id);
            return DefSubclassProc(hwnd, msg, w, l);
        }
        _ => return DefSubclassProc(hwnd, msg, w, l),
    }
    0
}
