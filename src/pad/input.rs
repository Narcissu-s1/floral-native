//! 快记 / 钉屏的输入处理：子控件子类化（键盘、粘贴、Tab 缩进）、主窗口鼠标命中测试、
//! 悬停与点击、右键菜单、拖放图片与剪贴板图片。

use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetCapture, GetKeyState, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT,
    VK_CONTROL, VK_DOWN, VK_ESCAPE, VK_RETURN, VK_S, VK_TAB, VK_UP,
};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, DragFinish, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, GetDlgItem,
    GetWindowRect, SendMessageW, SetTimer, SetWindowPos, WM_CANCELMODE, WM_CAPTURECHANGED, WM_CHAR, WM_CONTEXTMENU, WM_DROPFILES,
    WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCHITTEST,
    WM_NCLBUTTONDOWN, WM_NCMOUSEMOVE, WM_NCMOUSELEAVE, WM_PAINT, WM_PASTE, WM_RBUTTONUP, WM_SETCURSOR, HTCAPTION, HTCLIENT,
    HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT,
    SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOMOVE, HWND_TOPMOST, HWND_NOTOPMOST,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, LoadCursorW, SetCursor, IDC_ARROW, IDC_HAND, IDC_SIZENS, IDC_SIZENESW, IDC_SIZENWSE,
    IDC_SIZEALL, IDC_SIZEWE,
};

use crate::pad::model::{filter_notes, save_current};
use crate::library::richedit;
use crate::pad::state::{
    get_state, layout, rect_contains, with_state, Hot, Mode, PadState, Surface,
};
use crate::pad::window::{
    apply_surface_visibility, clear_draft, confirm_leave_draft, focus_body, layout_children, load_note, refresh_ui,
    request_close, reset_to_new_draft, show_notice, switch_surface, ID_BODY,
    ID_SEARCH, ID_TITLE,
};

/// 子类种类：区分挂在标题、正文、搜索框上的子类过程。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SubclassKind {
    Title,
    Body,
    Search,
}

/// TrackMouseEvent 发送的系统离开通知。
const WM_MOUSELEAVE: u32 = 0x02a3;

/// 子类化一个子控件。子类过程通过 `dwRefData` 区分种类。
pub fn attach_subclass(control: HWND, kind: SubclassKind) {
    unsafe {
        SetWindowSubclass(control, Some(edit_subclass_proc), kind as usize, kind as usize);
    }
}

/// 编辑控件的子类过程：处理回车跳转、Ctrl+S、Tab 缩进、图片粘贴与搜索框快捷键。
unsafe extern "system" fn edit_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    uid: usize,
    _ref_data: usize,
) -> LRESULT {
    let kind = match uid {
        0 => SubclassKind::Title,
        1 => SubclassKind::Body,
        _ => SubclassKind::Search,
    };
    let parent = windows_sys::Win32::UI::WindowsAndMessaging::GetParent(hwnd);

    match msg {
        // 无滚动条的 RichEdit 不一定消费滚轮，统一由快记按行滚动。
        windows_sys::Win32::UI::WindowsAndMessaging::WM_MOUSEWHEEL
            if kind == SubclassKind::Body || kind == SubclassKind::Title => {
            on_mouse_wheel(parent, wparam, lparam);
            return 0;
        }
        WM_KEYDOWN => {
            let vk = wparam as u32;
            let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
            match kind {
                SubclassKind::Title => {
                    // 标题框：回车 / 下方向键跳到正文
                    if vk == VK_RETURN as u32 || vk == VK_DOWN as u32 {
                        focus_body(parent);
                        return 0;
                    }
                }
                SubclassKind::Body => {
                    // 正文框：Ctrl+S 手动保存
                    if ctrl && vk == VK_S as u32 {
                        save_current(parent, false);
                        return 0;
                    }
                    // Tab 缩进：插入 tab_indent 个空格
                    if vk == VK_TAB as u32 {
                        insert_tab_indent(hwnd, parent);
                        return 0;
                    }
                    // 上方向键且光标在第一行时回到标题框
                    if vk == VK_UP as u32 && caret_at_start(hwnd) {
                        let title = GetDlgItem(parent, ID_TITLE);
                        if !title.is_null() {
                            SetFocus(title);
                        }
                        return 0;
                    }
                    // 图片仍走附件逻辑，其余只接收纯文本，避免把外部字体或段落样式写入快记。
                    let shift = GetKeyState(0x10) < 0;
                    if richedit::paste_shortcut(vk, ctrl, shift) {
                        if ctrl && shift {
                            richedit::paste_text(hwnd, false);
                        } else {
                            SendMessageW(hwnd, WM_PASTE, 0, 0);
                        }
                        return 0;
                    }
                }
                SubclassKind::Search => {
                    // 搜索框：Esc 回到编辑模式
                    if vk == VK_ESCAPE as u32 {
                        switch_to_edit_mode(parent);
                        return 0;
                    }
                    // 回车：打开过滤结果中的第一条笔记
                    if vk == VK_RETURN as u32 {
                        open_first_filtered(parent);
                        return 0;
                    }
                }
            }
        }
        WM_RBUTTONUP | WM_CONTEXTMENU => {
            SetFocus(hwnd);
            let source = if msg == WM_CONTEXTMENU { null_mut() } else { hwnd };
            super::menu::open(parent, hwnd, source, lparam);
            return 0;
        }
        WM_PASTE if kind == SubclassKind::Body => {
            if !try_paste_clipboard_image(parent) {
                richedit::paste_text(hwnd, false);
            }
            return 0;
        }
        WM_DROPFILES => {
            // 子控件收到拖放：转给父窗口的图片处理逻辑
            on_drop_files(parent, wparam);
            return 0;
        }
        WM_CHAR => {
            // 按键阶段已经处理，避免再次插入。
            if kind == SubclassKind::Body && matches!(wparam, 0x09 | 0x16) {
                return 0;
            }
        }
        WM_PAINT => {
            // 先让系统完成编辑框自身的绘制，再在空控件上叠加占位文字
            let result = DefSubclassProc(hwnd, msg, wparam, lparam);
            let slot = match kind {
                SubclassKind::Title => 0,
                SubclassKind::Body => 1,
                SubclassKind::Search => 2,
            };
            crate::pad::paint::paint_placeholder(parent, hwnd, slot);
            return result;
        }
        _ => {}
    }
    DefSubclassProc(hwnd, msg, wparam, lparam)
}

/// 光标是否位于正文开头（用于上方向键回标题）。
fn caret_at_start(control: HWND) -> bool {
    let mut sel: [u32; 2] = [0, 0];
    unsafe {
        SendMessageW(control, 0x00B0 /* EM_GETSEL */, &mut sel[0] as *mut u32 as WPARAM, &mut sel[1] as *mut u32 as LPARAM);
    }
    sel[0] == 0 && sel[1] == 0
}

/// 在正文当前选区插入缩进空格。
fn insert_tab_indent(control: HWND, parent: HWND) {
    let count = get_state(parent, |st| st.tab_indent).unwrap_or(2) as usize;
    let spaces: String = " ".repeat(count);
    richedit::replace_sel(control, &spaces);
}

/// 切回编辑模式（用于搜索框 Esc 与打开面板返回）。
fn switch_to_edit_mode(parent: HWND) {
    with_state(parent, |st| st.mode = Mode::Edit);
    apply_surface_visibility(parent);
    layout_children(parent);
    refresh_ui(parent);
    focus_body(parent);
}

/// 打开过滤结果中的第一条笔记。
fn open_first_filtered(parent: HWND) {
    let Some(first_id) = get_state(parent, |st| {
        filter_notes(&st.notes, &st.query).first().map(|n| n.id.clone())
    })
    .flatten() else {
        return;
    };
    open_note_in_pad(parent, &first_id);
}

/// 在快记中打开指定笔记（装载文本、刷新列表状态）。
/// 装载前先走统一草稿保护，避免 load_note 直接覆盖未保存草稿；保存失败或取消时
/// 保留当前草稿并切回正文编辑。
fn open_note_in_pad(parent: HWND, note_id: &str) {
    if !confirm_leave_draft(parent) {
        switch_to_edit_mode(parent);
        return;
    }
    load_note(parent, note_id);
    with_state(parent, |st| st.mode = Mode::Edit);
    apply_surface_visibility(parent);
    layout_children(parent);
    focus_body(parent);
}

/// 打开「在编辑器中打开」：通知主窗模块（若已实现）或提示。
fn open_in_editor(parent: HWND, note_id: &str) {
    let _ = parent;
    // 主窗模块提供 `crate::library::open(Some(id), None)`，由它负责打开编辑器
    let hwnd = crate::library::open(Some(note_id.to_string()), None);
    if hwnd.is_null() {
        show_notice(parent, "无法打开主窗");
    }
}

// ── 剪贴板 / 拖放图片 ───────────────────────────────────────────────

/// 支持的图片扩展名（与原版 MIME 清单一致）。
const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp", "svg"];
/// 图片大小上限：20 MB（与原版 `MAX_IMAGE_SIZE` 一致）。
const MAX_IMAGE_SIZE: usize = 20 * 1024 * 1024;

/// 尝试从剪贴板读取图片（CF_DIB）并插入 Markdown 图片引用。
/// 返回 true 表示已处理（无论成功与否都拦截默认粘贴）。
fn try_paste_clipboard_image(parent: HWND) -> bool {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows_sys::Win32::System::Ole::CF_DIB;

    // 优先检查文件列表（资源管理器复制的图片文件）
    if unsafe { IsClipboardFormatAvailable(windows_sys::Win32::System::Ole::CF_HDROP as u32) } != 0 {
        let paths = read_clipboard_files();
        let images: Vec<std::path::PathBuf> = paths
            .into_iter()
            .filter(|p| {
                p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| IMAGE_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
                    .unwrap_or(false)
            })
            .collect();
        if !images.is_empty() {
            insert_image_files(parent, &images);
            return true;
        }
    }

    if unsafe { IsClipboardFormatAvailable(CF_DIB as u32) } == 0 {
        return false;
    }
    // 读取 CF_DIB 数据并封装为 BMP 文件字节
    let bmp_bytes = unsafe {
        if !richedit::open_clipboard(null_mut()) {
            return false;
        }
        let handle = GetClipboardData(CF_DIB as u32);
        let mut out: Option<Vec<u8>> = None;
        if !handle.is_null() {
            let size = GlobalSize(handle);
            let ptr = GlobalLock(handle) as *const u8;
            if !ptr.is_null() && size > 0 {
                let slice = std::slice::from_raw_parts(ptr, size);
                out = Some(dib_to_bmp(slice));
                GlobalUnlock(handle);
            }
        }
        CloseClipboard();
        out
    };
    let Some(bytes) = bmp_bytes else {
        return false;
    };
    if bytes.len() > MAX_IMAGE_SIZE {
        show_notice(parent, "图片文件过大（上限 20 MB）");
        return true;
    }
    insert_image_bytes(parent, &bytes, "bmp");
    true
}

/// 把 CF_DIB 内存块封装成完整 BMP 文件（补 14 字节 BITMAPFILEHEADER）。
fn dib_to_bmp(dib: &[u8]) -> Vec<u8> {
    if dib.len() < 40 {
        return Vec::new();
    }
    // BITMAPINFOHEADER 第 1 个 DWORD 是头大小
    let header_size = u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]) as usize;
    // 第 11 个 DWORD（偏移 32）是 biClrUsed；BITMAPCOREHEADER(12) 需另行处理
    let (bpp, clr_used) = if header_size >= 40 && dib.len() >= 36 {
        let bpp = u16::from_le_bytes([dib[14], dib[15]]);
        let clr = u32::from_le_bytes([dib[32], dib[33], dib[34], dib[35]]);
        (bpp, clr)
    } else {
        (24u16, 0u32)
    };
    let palette_bytes = if header_size >= 40 {
        if clr_used == 0 && bpp <= 8 {
            (1usize << bpp) * 4
        } else {
            clr_used as usize * 4
        }
    } else {
        0
    };
    let pixel_offset = 14 + header_size + palette_bytes;
    let file_size = 14 + dib.len();
    let mut out = Vec::with_capacity(file_size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(pixel_offset as u32).to_le_bytes());
    out.extend_from_slice(dib);
    out
}

/// 读取 CF_HDROP 中的文件路径列表。
fn read_clipboard_files() -> Vec<std::path::PathBuf> {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData,
    };
    use windows_sys::Win32::UI::Shell::DragQueryFileW;
    let mut out = Vec::new();
    unsafe {
        if !richedit::open_clipboard(null_mut()) {
            return out;
        }
        let hdrop = GetClipboardData(windows_sys::Win32::System::Ole::CF_HDROP as u32);
        if !hdrop.is_null() {
            let count = DragQueryFileW(hdrop as _, 0xFFFFFFFF, null_mut(), 0);
            for i in 0..count {
                let len = DragQueryFileW(hdrop as _, i, null_mut(), 0);
                let mut buf: Vec<u16> = vec![0; len as usize + 1];
                DragQueryFileW(hdrop as _, i, buf.as_mut_ptr(), buf.len() as u32);
                out.push(std::path::PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])));
            }
        }
        CloseClipboard();
    }
    out
}

/// 处理拖入的图片文件列表。
fn insert_image_files(parent: HWND, paths: &[std::path::PathBuf]) {
    let mut lines = Vec::new();
    for path in paths {
        let Some(ext) = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
        else {
            continue;
        };
        if !IMAGE_EXTENSIONS.contains(&ext.as_str()) {
            continue;
        }
        match std::fs::read(path) {
            Ok(bytes) if bytes.len() > MAX_IMAGE_SIZE => {
                show_notice(parent, "图片文件过大（上限 20 MB）");
            }
            Ok(bytes) => {
                if let Some(rel) = save_image_for_note(parent, &bytes, &ext) {
                    lines.push(format!("![]({rel})"));
                }
            }
            Err(err) => show_notice(parent, &format!("读取图片失败：{err}")),
        }
    }
    if !lines.is_empty() {
        insert_markdown_lines(parent, &lines);
    }
}

/// 把图片字节保存到当前笔记的图片目录，返回相对路径。
fn save_image_for_note(parent: HWND, bytes: &[u8], ext: &str) -> Option<String> {
    let note_id = ensure_note_saved(parent)?;
    match crate::shared::store().save_image(&note_id, bytes, ext) {
        Ok(rel) => Some(rel),
        Err(err) => {
            show_notice(parent, &format!("保存图片失败：{}", err.message));
            None
        }
    }
}

/// 确保当前草稿已入库（新建草稿先保存），返回笔记 ID。
fn ensure_note_saved(parent: HWND) -> Option<String> {
    if let Some(id) = get_state(parent, |st| st.note.as_ref().map(|n| n.id.clone())).flatten() {
        return Some(id);
    }
    if save_current(parent, false) {
        get_state(parent, |st| st.note.as_ref().map(|n| n.id.clone())).flatten()
    } else {
        None
    }
}

/// 直接保存图片字节并插入正文。
fn insert_image_bytes(parent: HWND, bytes: &[u8], ext: &str) {
    if let Some(rel) = save_image_for_note(parent, bytes, ext) {
        insert_markdown_lines(parent, &[format!("![]({rel})")]);
    }
}

/// 在正文光标处插入 Markdown 行：若光标前没有换行则先补一个换行，行末补换行。
fn insert_markdown_lines(parent: HWND, lines: &[String]) {
    let body = unsafe { GetDlgItem(parent, ID_BODY) };
    if body.is_null() {
        return;
    }
    let mut insertion = String::new();
    if richedit::needs_newline(body) {
        insertion.push_str("\r\n");
    }
    insertion.push_str(&lines.join("\r\n"));
    insertion.push_str("\r\n");
    richedit::replace_sel(body, &insertion);
    focus_body(parent);
}

/// 先将旧选区折叠到文末，避免覆盖钉屏前选中的文字。复用编辑控件的撤销与附件处理。
pub(super) fn paste_tile(hwnd: HWND, text_only: bool) {
    use windows_sys::Win32::UI::WindowsAndMessaging::WM_GETTEXTLENGTH;
    if get_state(hwnd, |st| st.surface) != Some(Surface::Tile) {
        return;
    }
    let body = unsafe { GetDlgItem(hwnd, ID_BODY) };
    if body.is_null() {
        return;
    }
    let before = unsafe {
        SetFocus(hwnd);
        SendMessageW(body, 0x00b1 /* EM_SETSEL */, i32::MAX as usize, i32::MAX as isize);
        SendMessageW(body, WM_GETTEXTLENGTH, 0, 0)
    };
    if text_only || !try_paste_clipboard_image(hwnd) {
        richedit::paste_text(body, true);
    }
    if unsafe { SendMessageW(body, WM_GETTEXTLENGTH, 0, 0) } == before {
        return;
    }
    // 通知可能延迟到达。按文本去重后，立即同步磁贴预览和保存状态。
    super::window::on_edit_change(hwnd, ID_BODY, body);
    if with_state(hwnd, |st| {
        st.tile_follow_end = true;
        st.auto_save && st.dirty
    }) == Some(true) {
        save_current(hwnd, true);
    }
    refresh_ui(hwnd);
}

// ── 主窗口输入消息 ──────────────────────────────────────────────────

/// 命中测试结果。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Region {
    /// 可交互按钮 / 列表行
    Hot(Hot),
    /// 窗口可拖动区域
    Drag,
    /// 可缩放边缘
    Resize(u32),
    /// 无操作
    None,
}

/// 根据鼠标客户区坐标计算命中的区域。
fn hit_test(st: &PadState, x: i32, y: i32, w: i32, h: i32) -> Region {
    if st.handle.is_some() {
        return Region::None;
    }
    let l = layout(st, w, h);
    if rect_contains(&l.topmost, x, y) {
        return Region::Hot(Hot::Topmost);
    }
    if st.surface == Surface::Tile {
        if rect_contains(&l.tile_close, x, y) {
            return Region::Hot(Hot::TileClose);
        }
        // 边缘 6px 可缩放
        let edge = (6.0 * l.s) as i32;
        if let Some(ht) = resize_edge(x, y, w, h, edge) {
            return Region::Resize(ht);
        }
        return Region::Drag;
    }
    match st.mode {
        Mode::OpenPanel => {
            if rect_contains(&l.tab_new, x, y) {
                return Region::Hot(Hot::TabNew);
            }
            if rect_contains(&l.tab_open, x, y) {
                return Region::Hot(Hot::TabOpen);
            }
            if rect_contains(&l.pin, x, y) {
                return Region::Hot(Hot::Pin);
            }
            if rect_contains(&l.close, x, y) {
                return Region::Hot(Hot::Close);
            }
            if rect_contains(&l.list, x, y) {
                let index = ((y - l.list.top + st.list_scroll) / l.row_h) as usize;
                let filtered_len = filter_notes(&st.notes, &st.query).len();
                if index < filtered_len {
                    let row_top = l.list.top + index as i32 * l.row_h - st.list_scroll;
                    let row = crate::pad::state::rect(
                        l.list.left + (2.0 * l.s) as i32,
                        row_top + (2.0 * l.s) as i32,
                        l.list.right - (2.0 * l.s) as i32,
                        row_top + l.row_h - (2.0 * l.s) as i32,
                    );
                    let icon_box = crate::pad::state::rect(
                        row.right - (78.0 * l.s) as i32,
                        row.top + (5.0 * l.s) as i32,
                        row.right - (58.0 * l.s) as i32,
                        row.top + (25.0 * l.s) as i32,
                    );
                    if rect_contains(&icon_box, x, y) {
                        return Region::Hot(Hot::OpenInEditor(index));
                    }
                    return Region::Hot(Hot::Row(index));
                }
            }
            // 顶部空白区域可拖动
            if y < l.divider_y && x > l.tab_open.right && x < l.pin.left {
                return Region::Drag;
            }
            Region::None
        }
        Mode::Edit => {
            if rect_contains(&l.tab_new, x, y) {
                return Region::Hot(Hot::TabNew);
            }
            if rect_contains(&l.tab_open, x, y) {
                return Region::Hot(Hot::TabOpen);
            }
            if rect_contains(&l.pin, x, y) {
                return Region::Hot(Hot::Pin);
            }
            if rect_contains(&l.close, x, y) {
                return Region::Hot(Hot::Close);
            }
            if rect_contains(&l.clear, x, y) {
                return Region::Hot(Hot::Clear);
            }
            if y < l.divider_y {
                return Region::Drag;
            }
            if let Some(ht) = resize_edge(x, y, w, h, (6.0 * l.s) as i32) {
                return Region::Resize(ht);
            }
            Region::None
        }
    }
}

/// 计算边缘缩放命中码。
fn resize_edge(x: i32, y: i32, w: i32, h: i32, edge: i32) -> Option<u32> {
    let left = x < edge;
    let right = x >= w - edge;
    let top = y < edge;
    let bottom = y >= h - edge;
    match (left, right, top, bottom) {
        (true, _, true, _) => Some(HTTOPLEFT),
        (_, true, true, _) => Some(HTTOPRIGHT),
        (true, _, _, true) => Some(HTBOTTOMLEFT),
        (_, true, _, true) => Some(HTBOTTOMRIGHT),
        (true, _, _, _) => Some(HTLEFT),
        (_, true, _, _) => Some(HTRIGHT),
        (_, _, true, _) => Some(HTTOP),
        (_, _, _, true) => Some(HTBOTTOM),
        _ => None,
    }
}

/// 处理主窗口输入消息；返回 None 表示交回 `DefWindowProcW`。
pub fn on_input_message(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_NCHITTEST => on_nchittest(hwnd, lparam),
        WM_PASTE if get_state(hwnd, |st| st.surface) == Some(Surface::Tile) => {
            paste_tile(hwnd, false);
            0
        }
        WM_KEYDOWN if get_state(hwnd, |st| st.surface) == Some(Surface::Tile) => {
            let ctrl = unsafe { GetKeyState(VK_CONTROL as i32) < 0 };
            let shift = unsafe { GetKeyState(0x10) < 0 };
            if richedit::paste_shortcut(wparam as u32, ctrl, shift) {
                paste_tile(hwnd, ctrl && shift);
                return 0;
            }
            let changed = with_state(hwnd, |st| {
                st.tile_doc
                    .as_mut()
                    .is_some_and(|doc| doc.scroll_key(wparam as u16))
            })
            .unwrap_or(false);
            if changed {
                unsafe {
                    windows_sys::Win32::Graphics::Gdi::InvalidateRect(hwnd, null_mut(), 0);
                }
            }
            0
        }
        WM_NCMOUSEMOVE => {
            if get_state(hwnd, |st| st.dock.is_some()) == Some(true) {
                track_leave(hwnd, TME_LEAVE | TME_NONCLIENT);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_MOUSEMOVE => {
            if get_state(hwnd, |st| st.handle.is_some()) == Some(true) {
                super::dock::reveal(hwnd);
            }
            on_mousemove(hwnd, lparam);
            0
        }
        WM_LBUTTONDOWN => {
            if super::dock::reveal(hwnd) {
                track_leave(hwnd, TME_LEAVE);
                return 0;
            }
            on_lbutton_down(hwnd, lparam);
            0
        }
        WM_LBUTTONUP => {
            if get_state(hwnd, |st| st.surface == Surface::Tile || st.pressed == Hot::Topmost) == Some(true) {
                finish_tile_press(hwnd, Some(client_xy(lparam)));
            } else {
                on_lbutton_up(hwnd);
            }
            0
        }
        WM_LBUTTONDBLCLK => {
            on_lbutton_dblclk(hwnd, lparam);
            0
        }
        WM_RBUTTONUP | WM_CONTEXTMENU => {
            if get_state(hwnd, |st| st.surface == Surface::Tile).unwrap_or(false) {
                if unsafe { GetKeyState(VK_CONTROL as i32) < 0 }
                    && get_state(hwnd, |st| st.ctrl_close).unwrap_or(false)
                {
                    close_window(hwnd);
                } else {
                    let source = if msg == WM_CONTEXTMENU { null_mut() } else { hwnd };
                    super::menu::open(hwnd, null_mut(), source, lparam);
                }
            }
            0
        }
        WM_DROPFILES => {
            on_drop_files(hwnd, wparam);
            0
        }
        // 允许菜单和编辑控件自己选择光标，不能用父窗的拖动光标覆盖。
        WM_SETCURSOR if wparam as HWND == hwnd => on_setcursor(hwnd, lparam),
        WM_CANCELMODE | WM_CAPTURECHANGED => {
            finish_tile_press(hwnd, None);
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_MOUSELEAVE | WM_NCMOUSELEAVE => {
            super::dock::schedule(hwnd);
            on_mouse_leave(hwnd);
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// `WM_NCHITTEST`：按区域返回拖动 / 缩放 / 客户区命中码。
fn on_nchittest(hwnd: HWND, lparam: LPARAM) -> LRESULT {
    let x = (lparam & 0xffff) as i16 as i32;
    let y = ((lparam >> 16) & 0xffff) as i16 as i32;
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetWindowRect(hwnd, &mut rc) };
    let mut pt = POINT { x, y };
    unsafe { ScreenToClient(hwnd, &mut pt) };
    let Some(region) = get_state(hwnd, |st| hit_test(st, pt.x, pt.y, rc.right - rc.left, rc.bottom - rc.top)) else {
        return HTCLIENT as LRESULT;
    };
    match region {
        Region::Hot(_) => HTCLIENT as LRESULT,
        // 磁贴的拖动、双击和右键需要先经过客户区处理，不能被系统标题栏截走。
        Region::Drag if get_state(hwnd, |s| s.surface == Surface::Tile).unwrap_or(false) => HTCLIENT as LRESULT,
        Region::Drag => HTCAPTION as LRESULT,
        Region::Resize(ht) => ht as LRESULT,
        Region::None => HTCLIENT as LRESULT,
    }
}

/// 客户区坐标解包。
fn client_xy(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam & 0xffff) as i16 as i32;
    let y = ((lparam >> 16) & 0xffff) as i16 as i32;
    (x, y)
}

/// `WM_MOUSEMOVE`：更新悬停区域、追踪鼠标离开、处理钉屏双击编辑的拖动阈值。
fn on_mousemove(hwnd: HWND, lparam: LPARAM) {
    let (x, y) = client_xy(lparam);
    if move_tile(hwnd, x, y) {
        return;
    }
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetWindowRect(hwnd, &mut rc) };
    let w = rc.right - rc.left;
    let h = rc.bottom - rc.top;
    let new_hot = get_state(hwnd, |st| match hit_test(st, x, y, w, h) {
        Region::Hot(hot) => hot,
        _ => Hot::None,
    })
    .unwrap_or(Hot::None);
    let old_hot = get_state(hwnd, |st| st.hot).unwrap_or(Hot::None);
    let row = match new_hot {
        Hot::Row(i) | Hot::OpenInEditor(i) => Some(i),
        _ => None,
    };
    if new_hot != old_hot {
        with_state(hwnd, |st| st.hot = new_hot);
    }
    let old_row = get_state(hwnd, |st| st.hover_row).unwrap_or(None);
    if old_row != row {
        with_state(hwnd, |st| st.hover_row = row);
    }
    if new_hot != old_hot || old_row != row {
        unsafe {
            windows_sys::Win32::Graphics::Gdi::InvalidateRect(hwnd, null_mut(), 0);
        }
    }
    track_leave(hwnd, TME_LEAVE);
}

fn track_leave(hwnd: HWND, flags: u32) {
    unsafe {
        let mut tme = TRACKMOUSEEVENT {
            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: flags,
            hwndTrack: hwnd,
            dwHoverTime: 0,
        };
        TrackMouseEvent(&mut tme);
    }
}

/// 鼠标离开窗口：清空悬停。
fn on_mouse_leave(hwnd: HWND) {
    let changed = get_state(hwnd, |st| st.hot != Hot::None || st.hover_row.is_some()).unwrap_or(false);
    if changed {
        with_state(hwnd, |st| {
            st.hot = Hot::None;
            st.hover_row = None;
        });
        unsafe { windows_sys::Win32::Graphics::Gdi::InvalidateRect(hwnd, null_mut(), 0) };
    }
}

/// 捕获期间以按下点为锚。滚动过的正文、留白和标题都使用同一套拖动逻辑。
fn move_tile(hwnd: HWND, x: i32, y: i32) -> bool {
    let Some((sx, sy, threshold, dragging)) = get_state(hwnd, |st| {
        let (sx, sy) = st.drag_intent?;
        Some((sx, sy, (4 * st.dpi / 96) as i32, st.dragging))
    })
    .flatten() else {
        return false;
    };
    let (dx, dy) = (x - sx, y - sy);
    if !dragging && dx.abs().max(dy.abs()) < threshold {
        return true;
    }
    if !dragging {
        with_state(hwnd, |st| st.dragging = true);
        unsafe {
            SetCursor(LoadCursorW(null_mut(), IDC_SIZEALL));
            windows_sys::Win32::Graphics::Gdi::InvalidateRect(hwnd, null_mut(), 0);
        }
    }
    let rc = super::window::window_rect(hwnd);
    let pointer = POINT {
        x: rc.left + x,
        y: rc.top + y,
    };
    let bounds = RECT {
        left: rc.left + dx,
        top: rc.top + dy,
        right: rc.right + dx,
        bottom: rc.bottom + dy,
    };
    super::dock::place(hwnd, bounds, pointer);
    true
}

fn toggle_topmost(hwnd: HWND) {
    let Some(enabled) = get_state(hwnd, |st| !st.topmost) else { return };
    let order = if enabled { HWND_TOPMOST } else { HWND_NOTOPMOST };
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    if unsafe { SetWindowPos(hwnd, order, 0, 0, 0, 0, flags) } != 0 {
        with_state(hwnd, |st| st.topmost = enabled);
        unsafe { windows_sys::Win32::Graphics::Gdi::InvalidateRect(hwnd, null_mut(), 0) };
    }
}

fn finish_tile_press(hwnd: HWND, release: Option<(i32, i32)>) {
    let rc = super::window::client_rect(hwnd);
    let Some((pressed, action, dragging)) = with_state(hwnd, |st| {
        let pressed = st.pressed != Hot::None || st.drag_intent.is_some();
        let action = match release {
            Some((x, y)) if hit_test(st, x, y, rc.right, rc.bottom) == Region::Hot(st.pressed) => st.pressed,
            _ => Hot::None,
        };
        let dragging = st.dragging;
        st.pressed = Hot::None;
        st.drag_intent = None;
        st.dragging = false;
        (pressed, action, dragging)
    }) else {
        return;
    };
    if !pressed {
        return;
    }
    unsafe {
        if GetCapture() == hwnd {
            ReleaseCapture();
        }
        if dragging {
            SetCursor(LoadCursorW(null_mut(), IDC_ARROW));
        }
        windows_sys::Win32::Graphics::Gdi::InvalidateRect(hwnd, null_mut(), 0);
    }
    if dragging {
        super::dock::settle(hwnd);
        track_leave(hwnd, TME_LEAVE);
    } else {
        super::dock::schedule(hwnd);
    }
    match action {
        Hot::TileClose => close_window(hwnd),
        Hot::Topmost => toggle_topmost(hwnd),
        _ => {}
    }
}

/// Markdown 的可操作项优先，只有实际命中时才接管点击。外部调用不能持有状态借用。
fn tile_down(hwnd: HWND, region: Region, x: i32, y: i32) {
    use crate::preview::tile::{self, Action};
    if get_state(hwnd, |st| st.surface) == Some(Surface::Tile) {
        unsafe { SetFocus(hwnd) };
    }
    if let Region::Hot(button @ (Hot::TileClose | Hot::Topmost)) = region {
        with_state(hwnd, |st| st.pressed = button);
    } else if region == Region::Drag {
        let action = get_state(hwnd, |st| st.tile_doc.as_ref()?.action(x, y)).flatten();
        match action {
            Some(Action::Task(offset, checked)) => {
                return super::model::on_task_checkbox(hwnd, offset, checked as isize)
            }
            Some(Action::Link(url)) => return tile::open_link(&url),
            Some(Action::Navigate(action)) => {
                with_state(hwnd, |st| {
                    if let Some(doc) = &mut st.tile_doc {
                        doc.navigate(action);
                    }
                });
                unsafe { windows_sys::Win32::Graphics::Gdi::InvalidateRect(hwnd, null_mut(), 0); }
                return;
            }
            Some(Action::Copy(index)) => {
                let text = get_state(hwnd, |st| st.tile_doc.as_ref()?.code(index)).flatten();
                if text.is_some_and(|text| tile::copy(hwnd, &text)) {
                    with_state(hwnd, |st| {
                        if let Some(doc) = &mut st.tile_doc {
                            doc.copied(index);
                        }
                    });
                    unsafe {
                        windows_sys::Win32::Graphics::Gdi::InvalidateRect(hwnd, null_mut(), 0);
                        SetTimer(hwnd, super::window::TIMER_COPY_RESET, 1600, None);
                    }
                }
                return;
            }
            None => {
                with_state(hwnd, |st| st.drag_intent = Some((x, y)));
            }
        }
    } else {
        return;
    }
    unsafe {
        SetCapture(hwnd);
    }
}

/// `WM_LBUTTONDOWN`：按钮操作与钉屏双击编辑的拖动意图。
fn on_lbutton_down(hwnd: HWND, lparam: LPARAM) {
    let (x, y) = client_xy(lparam);
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetWindowRect(hwnd, &mut rc) };
    let w = rc.right - rc.left;
    let h = rc.bottom - rc.top;
    let region = get_state(hwnd, |st| hit_test(st, x, y, w, h)).unwrap_or(Region::None);

    if region == Region::Hot(Hot::Topmost) || get_state(hwnd, |st| st.surface) == Some(Surface::Tile) {
        tile_down(hwnd, region, x, y);
        return;
    }
    // 主窗口拖动区域（顶部空白）同样转为系统拖动
    if region == Region::Drag {
        unsafe {
            ReleaseCapture();
            windows_sys::Win32::UI::WindowsAndMessaging::DefWindowProcW(
                hwnd,
                WM_NCLBUTTONDOWN,
                HTCAPTION as WPARAM,
                lparam,
            );
        }
        return;
    }
    if let Region::Hot(hot) = region {
        // 打开面板行点击直接打开笔记
        match hot {
            Hot::Row(index) => {
                let note_id = get_state(hwnd, |st| {
                    filter_notes(&st.notes, &st.query)
                        .get(index)
                        .map(|n| n.id.clone())
                })
                .flatten();
                if let Some(id) = note_id {
                    open_note_in_pad(hwnd, &id);
                }
                return;
            }
            Hot::OpenInEditor(index) => {
                let note_id = get_state(hwnd, |st| {
                    filter_notes(&st.notes, &st.query)
                        .get(index)
                        .map(|n| n.id.clone())
                })
                .flatten();
                if let Some(id) = note_id {
                    open_in_editor(hwnd, &id);
                }
                return;
            }
            _ => {}
        }
        // 其余按钮在抬起时触发（见 on_lbutton_up），这里只记录按下状态
        with_state(hwnd, |st| st.hot = hot);
    }
}

/// `WM_LBUTTONUP`：触发按钮点击动作。
fn on_lbutton_up(hwnd: HWND) {
    let hot = get_state(hwnd, |st| st.hot).unwrap_or(Hot::None);
    match hot {
        Hot::TabNew => reset_to_new_draft(hwnd),
        Hot::TabOpen => open_panel(hwnd),
        Hot::Pin => pin_or_toggle(hwnd),
        Hot::Close | Hot::TileClose => close_window(hwnd),
        Hot::Clear => clear_draft(hwnd),
        _ => {}
    }
    // 若悬停仍在按钮上，保持高亮
    unsafe { windows_sys::Win32::Graphics::Gdi::InvalidateRect(hwnd, null_mut(), 0) };
}

/// 打开「打开」面板：刷新笔记索引、清空搜索、切换模式。
pub fn open_panel(hwnd: HWND) {
    crate::pad::model::refresh_notes(hwnd);
    with_state(hwnd, |st| {
        st.mode = Mode::OpenPanel;
        st.query.clear();
        st.list_scroll = 0;
        st.hover_row = None;
        st.hot = Hot::None;
    });
    // 清空搜索框文本
    crate::pad::window::set_control_text(hwnd, ID_SEARCH, "");
    apply_surface_visibility(hwnd);
    layout_children(hwnd);
    refresh_ui(hwnd);
    focus_body(hwnd);
}

/// 图钉按钮：保存当前草稿并切到钉屏（若已有笔记）；无内容则提示。
/// 钉住前走统一草稿保护：自动保存关闭时脏稿必须经用户明确选择后才写盘，取消则保留草稿。
fn pin_or_toggle(hwnd: HWND) {
    if !confirm_leave_draft(hwnd) {
        return;
    }
    if get_state(hwnd, |st| st.note.is_some()).unwrap_or(false) {
        switch_surface(hwnd, Surface::Tile);
    } else {
        show_notice(hwnd, "请先写点内容再钉住");
    }
}

/// 关闭窗口：走统一的关闭保护流程。
fn close_window(hwnd: HWND) {
    if request_close(hwnd) {
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
        }
    }
}

/// `WM_LBUTTONDBLCLK`：钉屏双击进入编辑（仅在开启双击编辑且非按钮区域时）。
fn on_lbutton_dblclk(hwnd: HWND, lparam: LPARAM) {
    let (x, y) = client_xy(lparam);
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetWindowRect(hwnd, &mut rc) };
    let w = rc.right - rc.left;
    let h = rc.bottom - rc.top;
    let (tile, dbl, region) = get_state(hwnd, |st| {
        (
            st.surface == Surface::Tile,
            st.dbl_click_edit,
            hit_test(st, x, y, w, h),
        )
    })
    .unwrap_or((false, false, Region::None));
    let interactive = get_state(hwnd, |st| st.tile_doc.as_ref()?.action(x, y))
        .flatten()
        .is_some();
    if tile && dbl && region == Region::Drag && !interactive {
        with_state(hwnd, |st| st.drag_intent = None);
        switch_surface(hwnd, Surface::Pad);
    }
}

/// `WM_SETCURSOR`：根据命中区域设置手型 / 缩放光标。
fn on_setcursor(hwnd: HWND, lparam: LPARAM) -> LRESULT {
    let hit = (lparam & 0xffff) as u32;
    if hit != HTCLIENT {
        return unsafe { DefWindowProcW(hwnd, WM_SETCURSOR, hwnd as WPARAM, lparam) };
    }
    let mut pt = POINT { x: 0, y: 0 };
    unsafe { GetCursorPos(&mut pt) };
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetWindowRect(hwnd, &mut rc) };
    let region = get_state(hwnd, |st| {
        hit_test(
            st,
            pt.x - rc.left,
            pt.y - rc.top,
            rc.right - rc.left,
            rc.bottom - rc.top,
        )
    })
    .unwrap_or(Region::None);
    let cursor_id = match region {
        Region::Hot(_) => IDC_HAND,
        Region::Resize(ht) if ht == HTTOPLEFT || ht == HTBOTTOMRIGHT => IDC_SIZENWSE,
        Region::Resize(ht) if ht == HTTOPRIGHT || ht == HTBOTTOMLEFT => IDC_SIZENESW,
        Region::Resize(ht) if ht == HTLEFT || ht == HTRIGHT => IDC_SIZEWE,
        Region::Resize(_) => IDC_SIZENS,
        Region::Drag => get_state(hwnd, |st| {
            if st.dragging {
                IDC_SIZEALL
            } else if st
                .tile_doc
                .as_ref()
                .and_then(|doc| doc.action(pt.x - rc.left, pt.y - rc.top))
                .is_some()
            {
                IDC_HAND
            } else {
                IDC_ARROW
            }
        })
        .unwrap_or(IDC_ARROW),
        Region::None => IDC_ARROW,
    };
    unsafe {
        let cursor = LoadCursorW(null_mut(), cursor_id);
        SetCursor(cursor);
    }
    1
}

/// `WM_DROPFILES`：拖入图片文件时保存并插入引用。
fn on_drop_files(hwnd: HWND, wparam: WPARAM) {
    use windows_sys::Win32::UI::Shell::DragQueryFileW;
    let hdrop = wparam as windows_sys::Win32::UI::Shell::HDROP;
    let mut paths = Vec::new();
    unsafe {
        let count = DragQueryFileW(hdrop, 0xFFFFFFFF, null_mut(), 0);
        for i in 0..count {
            let len = DragQueryFileW(hdrop, i, null_mut(), 0);
            let mut buf: Vec<u16> = vec![0; len as usize + 1];
            DragQueryFileW(hdrop, i, buf.as_mut_ptr(), buf.len() as u32);
            paths.push(std::path::PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])));
        }
        DragFinish(hdrop);
    }
    if paths.is_empty() {
        return;
    }
    let only_images = paths.iter().all(|p| {
        p.extension()
            .and_then(|e| e.to_str())
            .map(|e| IMAGE_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
            .unwrap_or(false)
    });
    if only_images {
        insert_image_files(hwnd, &paths);
    }
}


/// 累积精密滚轮的小步输入。发送编辑消息前要释放状态借用，避免同步重入。
pub fn on_mouse_wheel(hwnd: HWND, wparam: WPARAM, _lparam: LPARAM) {
    let delta = ((wparam >> 16) & 0xffff) as i16 as i32;
    let Some((ticks, surface, mode, body)) = with_state(hwnd, |st| {
        st.wheel_remainder += delta;
        let ticks = st.wheel_remainder / 120;
        st.wheel_remainder %= 120;
        (ticks, st.surface, st.mode, st.body_edit)
    }) else { return };
    if ticks == 0 {
        return;
    }
    if surface == Surface::Pad {
        if mode == Mode::Edit {
            richedit::scroll_lines(body, -3 * ticks);
        }
        return;
    }
    let changed = with_state(hwnd, |st| {
        if let Some(doc) = st.tile_doc.as_mut() {
            return doc.scroll(-3 * ticks);
        }
        let s = st.dpi as f32 / 96.0;
        let line = ((st.font_size as f32) * 1.8 * s).round() as i32;
        let step = (line * 3).max(1);
        let max_scroll = st.tile_scroll_limit;
        let next = (st.tile_scroll - ticks * step).clamp(0, max_scroll);
        let changed = next != st.tile_scroll;
        st.tile_scroll = next;
        changed
    })
    .unwrap_or(false);
    if changed {
        unsafe { windows_sys::Win32::Graphics::Gdi::InvalidateRect(hwnd, null_mut(), 0) };
    }
}
