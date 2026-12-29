//! 快记和磁贴共用的窗口内菜单。菜单是独立子窗口，不运行嵌套消息循环。
//! 由焦点、捕获和父窗口生命周期管理关闭，按源控件 ID 分派命令。
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, InvalidateRect, MapWindowPoints, ScreenToClient, PAINTSTRUCT,
};
use windows_sys::Win32::System::DataExchange::IsClipboardFormatAvailable;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, SetCapture, SetFocus, VK_CONTROL};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::state::{get_state, rect, rect_contains, Surface};
use super::window::{client_rect, refresh_ui, switch_surface, wide, ID_BODY};
use crate::library::gfx;
use crate::locale::tr;

const MENU_ID: i32 = 1071;
const EDIT: [(&str, &str); 4] = [
    ("剪切", "Ctrl+X"),
    ("复制", "Ctrl+C"),
    ("粘贴", "Ctrl+V"),
    ("全选", "Ctrl+A"),
];
const TILE: [&str; 5] = ["复制", "粘贴", "保存", "转为小窗", "取消钉屏"];

fn px(hwnd: HWND, logical: i32) -> i32 {
    let dpi = unsafe { windows_sys::Win32::UI::HiDpi::GetDpiForWindow(hwnd) }.max(96);
    (logical * dpi as i32 + 48) / 96
}

fn row(hwnd: HWND, tile: bool, index: i32) -> windows_sys::Win32::Foundation::RECT {
    let top = 6 + index * 30 + if !tile && index == 3 { 10 } else { 0 };
    rect(px(hwnd, 5), px(hwnd, top), px(hwnd, 147), px(hwnd, top + 30))
}

unsafe fn can_paste(images: bool) -> bool {
    IsClipboardFormatAvailable(13) != 0 || IsClipboardFormatAvailable(1) != 0
        || (images && (IsClipboardFormatAvailable(8) != 0 || IsClipboardFormatAvailable(15) != 0))
}

/// 未选中文本时禁用剪切、复制。只查询格式，不为显示菜单读取剪贴板内容。
unsafe fn enabled(edit: HWND) -> usize {
    if edit.is_null() {
        return if can_paste(true) { 0b11111 } else { 0b11101 };
    }
    let (mut start, mut end) = (0u32, 0u32);
    SendMessageW(
        edit,
        0xb0,
        &mut start as *mut _ as usize,
        &mut end as *mut _ as isize,
    );
    let mut mask = if start != end { 3 } else { 0 };
    if can_paste(GetDlgCtrlID(edit) == ID_BODY) {
        mask |= 4;
    }
    if GetWindowTextLengthW(edit) > 0 {
        mask |= 8;
    }
    mask
}

/// 坐标可以来自编辑控件、磁贴或键盘。所有菜单都限制在当前便签内。
pub fn open(parent: HWND, edit: HWND, source: HWND, lp: LPARAM) {
    unsafe {
        let old = GetDlgItem(parent, MENU_ID);
        if !old.is_null() {
            DestroyWindow(old);
        }
        let tile = edit.is_null();
        let mut pt = POINT {
            x: lp as i16 as i32,
            y: (lp >> 16) as i16 as i32,
        };
        if lp == -1 {
            pt = POINT {
                x: px(parent, 16),
                y: px(parent, 30),
            };
            if !edit.is_null() {
                MapWindowPoints(edit, parent, &mut pt, 1);
            }
        } else if source.is_null() {
            ScreenToClient(parent, &mut pt);
        } else if source != parent {
            MapWindowPoints(source, parent, &mut pt, 1);
        }
        let bounds = client_rect(parent);
        let w = px(parent, 152);
        let h = px(parent, if tile { 164 } else { 144 });
        let inset = px(parent, 6);
        let x = pt.x.clamp(inset, (bounds.right - w - inset).max(inset));
        let y = pt.y.clamp(inset, (bounds.bottom - h - inset).max(inset));
        let menu = CreateWindowExW(
            0,
            wide("STATIC").as_ptr(),
            null_mut(),
            WS_CHILD | WS_CLIPSIBLINGS | 0x0100, /* SS_NOTIFY */
            x,
            y,
            w,
            h,
            parent,
            MENU_ID as HMENU,
            null_mut(),
            null_mut(),
        );
        if menu.is_null() {
            return;
        }
        let target = if tile { 0 } else { GetDlgCtrlID(edit) as usize };
        if SetWindowSubclass(menu, Some(menu_proc), target, enabled(edit)) == 0 {
            DestroyWindow(menu);
            return;
        }
        gfx::apply_round_region(menu, w, h, px(parent, 8));
        SetWindowPos(menu, HWND_TOP, x, y, w, h, SWP_SHOWWINDOW);
        SetFocus(menu);
        SetCapture(menu);
    }
}

unsafe fn execute(parent: HWND, id: usize, choice: i32) {
    if id != 0 {
        let edit = GetDlgItem(parent, id as i32);
        if edit.is_null() {
            return;
        }
        SetFocus(edit);
        match choice {
            0 => {
                SendMessageW(edit, WM_CUT, 0, 0);
            }
            1 => {
                SendMessageW(edit, WM_COPY, 0, 0);
            }
            2 => {
                SendMessageW(edit, WM_PASTE, 0, 0);
            }
            3 => {
                SendMessageW(edit, 0xb1, 0, -1);
            }
            _ => {}
        }
    } else if get_state(parent, |st| st.surface == Surface::Tile) == Some(true) {
        match choice {
            0 => {
                if super::model::copy_to_clipboard(parent) {
                    refresh_ui(parent);
                }
            }
            1 => super::input::paste_tile(parent, false),
            2 => {
                super::model::save_current(parent, false);
            }
            3 => switch_surface(parent, Surface::Pad),
            4 => {
                SendMessageW(parent, WM_CLOSE, 0, 0);
            }
            _ => {}
        }
    }
}

unsafe extern "system" fn menu_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    id: usize,
    mask: usize,
) -> LRESULT {
    let parent = GetParent(hwnd);
    let tile = id == 0;
    let rows = if tile { TILE.len() } else { EDIT.len() } as i32;
    let selected = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as i32 - 1;
    let highlight = |i: i32| {
        if i != selected {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, (i + 1) as isize);
            InvalidateRect(hwnd, null_mut(), 0);
        }
    };
    let choose = |i: i32| {
        if i < 0 || mask & (1usize << i) != 0 {
            DestroyWindow(hwnd);
            if IsWindow(parent) != 0 {
                execute(parent, id, i);
            }
        }
    };
    match msg {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let dc = BeginPaint(hwnd, &mut ps);
            let area = client_rect(hwnd);
            let dark = get_state(parent, |s| s.dark).unwrap_or_else(|| crate::library::is_dark_window(parent));
            let p = if dark {
                crate::library::theme::Palette::dark()
            } else {
                crate::library::theme::Palette::light()
            };
            let font = gfx::ui_font(px(hwnd, 12), 400, false);
            let key = gfx::ui_font(px(hwnd, 10), 400, false);
            // 暗色下阴影色比纸面更暗，禁用项改用浅灰，菜单与正文分层。
            let disabled = if dark { p.ink_ghost } else { p.shadow };
            let key_color = if dark { p.ink_faint } else { p.ink_ghost };
            let background = if dark { p.paper_warm } else { p.cloud };
            gfx::round_rect(dc, area, px(hwnd, 16), background, Some((1, p.border)));
            if !tile {
                gfx::line(
                    dc,
                    px(hwnd, 7),
                    px(hwnd, 101),
                    px(hwnd, 145),
                    px(hwnd, 101),
                    p.border,
                    1,
                );
            }
            for i in 0..rows {
                let mut r = row(hwnd, tile, i);
                let live = mask & (1 << i) != 0;
                let danger = tile && i == rows - 1;
                if selected == i && live {
                    gfx::round_rect(
                        dc,
                        r,
                        px(hwnd, 10),
                        if danger { p.danger_bg } else { p.hover },
                        None,
                    );
                }
                r.left += px(hwnd, 8);
                r.right -= px(hwnd, 8);
                let label = if tile {
                    TILE[i as usize]
                } else {
                    EDIT[i as usize].0
                };
                let color = if !live {
                    disabled
                } else if danger {
                    0xef4444
                } else {
                    p.ink_soft
                };
                gfx::text(dc, tr(label), r, color, &font, 0, true);
                if !tile || i == 1 {
                    gfx::text(
                        dc,
                        if tile { "Ctrl+V" } else { EDIT[i as usize].1 },
                        r,
                        if live { key_color } else { disabled },
                        &key,
                        2,
                        false,
                    );
                }
            }
            EndPaint(hwnd, &ps);
        }
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN => {
            let (x, y) = (lp as i16 as i32, (lp >> 16) as i16 as i32);
            let i = (0..rows)
                .find(|&i| rect_contains(&row(hwnd, tile, i), x, y))
                .unwrap_or(-1);
            if msg == WM_MOUSEMOVE {
                highlight(i);
            } else if !rect_contains(&client_rect(hwnd), x, y) || msg == WM_RBUTTONDOWN {
                choose(-1);
            } else if msg == WM_LBUTTONUP && i >= 0 {
                choose(i);
            }
        }
        WM_KEYDOWN => match wp {
            0x1b => choose(-1),
            0x56 if tile && GetKeyState(VK_CONTROL as i32) < 0 => choose(1),
            0x0d if selected >= 0 => choose(selected),
            0x26 | 0x28 => {
                let step = if wp == 0x28 { 1 } else { -1 };
                let start = if selected < 0 && step < 0 { 0 } else { selected };
                for d in 1..=rows {
                    let i = (start + d * step).rem_euclid(rows);
                    if mask & (1 << i) != 0 {
                        highlight(i);
                        break;
                    }
                }
            }
            _ if !tile && GetKeyState(VK_CONTROL as i32) < 0 => {
                if let Some(i) = [0x58, 0x43, 0x56, 0x41].iter().position(|&v| v == wp) {
                    choose(i as i32);
                }
            }
            _ => {}
        },
        WM_ERASEBKGND => return 1,
        WM_KILLFOCUS | WM_CANCELMODE | WM_CAPTURECHANGED => {
            // 避免在窗口失焦回调内同步销毁，尤其是切换到另一个进程时。
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
        }
        WM_DESTROY => {
            super::dock::schedule(parent);
            return DefSubclassProc(hwnd, msg, wp, lp);
        }
        _ => return DefSubclassProc(hwnd, msg, wp, lp),
    }
    0
}
