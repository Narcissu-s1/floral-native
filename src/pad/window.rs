//! 快记 / 钉屏窗口的创建、消息分派、子控件管理与窗口生命周期。
//!
//! 每张快记 / 磁贴都是一个独立的无边框工具窗（默认置顶，不占任务栏）：
//! - 外观与交互全部自绘（见 `paint.rs`），正文使用系统多行 EDIT 控件保证中文输入、
//!   选区、撤销、右键菜单与剪贴板行为；
//! - 钉屏与快记在同一窗口内切换，草稿、光标与撤销历史不丢失；
//! - 通过 `crate::shared` 接入跨窗变更、配置变更与退出保护消息。

use std::collections::HashMap;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, UpdateWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, SetFocus, VK_CONTROL, VK_S};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetCursorPos,
    GetWindowLongPtrW, GetWindowRect, IsWindow, IsWindowVisible, KillTimer, LoadCursorW,
    PostMessageW, RegisterClassExW, SendMessageW, SetForegroundWindow, SetTimer,
    SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow, TranslateMessage, WM_SETFONT,
    GWLP_USERDATA, HMENU, IDC_ARROW, MSG, SW_SHOW, SWP_NOZORDER, SWP_SHOWWINDOW, WNDCLASSEXW,
    WM_APP, WM_CLOSE, WM_COMMAND, WM_CTLCOLOREDIT, WM_CTLCOLORSTATIC, WM_MOUSEWHEEL, WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_GETMINMAXINFO,
    WM_DISPLAYCHANGE, WM_EXITSIZEMOVE, SPI_SETWORKAREA,
    WM_NCCALCSIZE, WM_NCDESTROY, WM_PAINT, WM_SETTINGCHANGE, WM_SIZE, WM_TIMER, WS_CLIPCHILDREN,
    WS_CLIPSIBLINGS, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_THICKFRAME,
};
use windows_sys::Win32::UI::WindowsAndMessaging::MINMAXINFO;

use crate::pad::model::{
    apply_note_to_state, has_draft_content, reset_draft_state, save_current, window_title,
};
use crate::pad::paint::{on_erase_background, on_paint, PAD_CLASS};
use crate::pad::state::{
    get_state, has_state, insert_state, layout, prefs_from_config, remove_state, theme_for,
    with_state, Hot, Mode, PadPrefs, PadState, Status, Surface, THEME_LIGHT,
};


/// 子控件 ID：标题编辑框
pub const ID_TITLE: i32 = 101;
/// 子控件 ID：正文编辑框
pub const ID_BODY: i32 = 102;
/// 子控件 ID：打开面板搜索框
pub const ID_SEARCH: i32 = 103;

/// 自动保存定时器 ID
pub const TIMER_AUTOSAVE: usize = 1;
/// 代码块“已复制”反馈到期后只需要重画一次。
pub const TIMER_COPY_RESET: usize = 2;

/// 内部消息：窗口显示后把焦点交给正文（避免在创建流程中同步抢焦点）
pub const WM_PAD_FOCUS_BODY: u32 = WM_APP + 1;
/// 内部消息：请求刷新界面（无效区重绘 + 标题更新）
pub const WM_PAD_REFRESH: u32 = WM_APP + 2;

/// 类是否已注册
static CLASS_REGISTERED: AtomicBool = AtomicBool::new(false);

/// 钉屏窗口映射：笔记 ID -> HWND（用于「按笔记 ID 独立开关磁贴」）
static mut TILE_BY_NOTE: Option<HashMap<String, isize>> = None;
/// 快记窗口映射：笔记 ID -> HWND（同一笔记只保留一个快记编辑窗）
static mut PAD_BY_NOTE: Option<HashMap<String, isize>> = None;

/// 在 UI 线程内取钉屏映射（仅在 UI 线程访问，无并发）。
fn tile_map() -> &'static mut HashMap<String, isize> {
    unsafe {
        let slot = &mut *std::ptr::addr_of_mut!(TILE_BY_NOTE);
        slot.get_or_insert_with(HashMap::new)
    }
}

/// 在 UI 线程内取快记映射。
fn pad_map() -> &'static mut HashMap<String, isize> {
    unsafe {
        let slot = &mut *std::ptr::addr_of_mut!(PAD_BY_NOTE);
        slot.get_or_insert_with(HashMap::new)
    }
}

/// 把字符串转为以 0 结尾的 UTF-16。
pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

// ── 公开入口 ────────────────────────────────────────────────────────

/// 打开快记或开关钉屏磁贴。
///
/// - `note_id = None, pinned = false`：新建空白快记窗口；
/// - `note_id = Some(id), pinned = false`：打开指定笔记的快记（同笔记已打开则唤起）；
/// - `note_id = Some(id), pinned = true`：独立开关该笔记的钉屏磁贴（已开则关闭并返回 null）。
pub fn open(note_id: Option<String>, pinned: bool) -> HWND {
    ensure_class_registered();

    if pinned {
        if let Some(id) = note_id.as_deref() {
            // 已有磁贴：再按一次即关闭（独立开关语义）
            if let Some(raw) = tile_map().get(id).copied() {
                let existing = raw as HWND;
                if unsafe { IsWindow(existing) } != 0 {
                    unsafe { DestroyWindow(existing) };
                    return null_mut();
                }
                tile_map().remove(id);
            }
            // 若该笔记的快记编辑窗已打开，直接把它切换为钉屏形态
            if let Some(raw) = pad_map().get(id).copied() {
                let existing = raw as HWND;
                if unsafe { IsWindow(existing) } != 0 {
                    switch_surface(existing, Surface::Tile);
                    unsafe {
                        ShowWindow(existing, SW_SHOW);
                        SetForegroundWindow(existing);
                    }
                    return existing;
                }
                pad_map().remove(id);
            }
        }
    } else if let Some(id) = note_id.as_deref() {
        // 同笔记的快记已存在则唤起
        if let Some(raw) = pad_map().get(id).copied() {
            let existing = raw as HWND;
            if unsafe { IsWindow(existing) } != 0 {
                if get_state(existing, |st| st.surface == Surface::Tile).unwrap_or(false) {
                    switch_surface(existing, Surface::Pad);
                }
                unsafe {
                    ShowWindow(existing, SW_SHOW);
                    SetForegroundWindow(existing);
                }
                return existing;
            }
            pad_map().remove(id);
        }
    }

    let hwnd = create_window(note_id.as_deref(), pinned);
    if hwnd.is_null() {
        return null_mut();
    }
    if let Some(id) = note_id {
        if pinned {
            tile_map().insert(id, hwnd as isize);
        } else {
            pad_map().insert(id, hwnd as isize);
        }
    }
    unsafe {
        ShowWindow(hwnd, SW_SHOW);
        UpdateWindow(hwnd);
        SetForegroundWindow(hwnd);
    }
    unsafe { PostMessageW(hwnd, WM_PAD_FOCUS_BODY, 0, 0) };
    hwnd
}

/// 注册窗口类（只注册一次）。
fn ensure_class_registered() {
    if CLASS_REGISTERED.load(Ordering::SeqCst) {
        return;
    }
    let hinstance = unsafe { GetModuleHandleW(null_mut()) };
    let class_name = wide(PAD_CLASS);
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: windows_sys::Win32::UI::WindowsAndMessaging::CS_DBLCLKS
            | windows_sys::Win32::UI::WindowsAndMessaging::CS_HREDRAW
            | windows_sys::Win32::UI::WindowsAndMessaging::CS_VREDRAW,
        lpfnWndProc: Some(pad_wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: null_mut(),
        hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
        hbrBackground: null_mut(),
        lpszMenuName: null_mut(),
        lpszClassName: class_name.as_ptr(),
        hIconSm: null_mut(),
    };
    unsafe {
        RegisterClassExW(&wc);
    }
    CLASS_REGISTERED.store(true, Ordering::SeqCst);
}

/// 读取共享配置并转换为本模块的偏好集合。
pub fn current_prefs() -> PadPrefs {
    let cfg = crate::shared::config();
    let mut prefs = prefs_from_config(&cfg);
    if cfg.theme == "system" {
        prefs.dark = system_prefers_dark();
    }
    prefs
}

/// 读取系统「应用使用浅色主题」设置；读取失败按浅色处理。
fn system_prefers_dark() -> bool {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let subkey = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize");
    let value = wide("AppsUseLightTheme");
    let mut data: u32 = 1;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            &mut data as *mut u32 as *mut _,
            &mut size,
        )
    };
    status == 0 && data == 0
}

/// 创建窗口并完成初始装载。
fn create_window(note_id: Option<&str>, pinned: bool) -> HWND {
    let prefs = current_prefs();

    // 计算初始尺寸（逻辑像素 260x260，按 DPI 缩放；记忆尺寸优先）
    let mut pt = POINT { x: 0, y: 0 };
    unsafe { GetCursorPos(&mut pt) };
    let dpi = monitor_dpi_at(pt);
    let s = dpi as f32 / 96.0;
    let (mut width, mut height) = (351.0_f32, 543.0_f32);
    if prefs.remember_size {
        let cfg = crate::shared::config();
        if let (Some(w), Some(h)) = (cfg.surface_width, cfg.surface_height) {
            width = (w as f32).max(220.0);
            height = (h as f32).max(220.0);
        }
    }
    let w_px = (width * s).round() as i32;
    let h_px = (height * s).round() as i32;

    // 新建快记且开启「鼠标附近打开」时以光标为中心；其余情况同样靠近光标并夹到工作区
    let (mut x, mut y) = (pt.x - w_px / 2, pt.y - h_px / 2);
    let monitor = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
    if !monitor.is_null() {
        let mut mi: MONITORINFO = unsafe { std::mem::zeroed() };
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if unsafe { GetMonitorInfoW(monitor, &mut mi) } != 0 {
            let work = mi.rcWork;
            x = x.max(work.left).min((work.right - w_px).max(work.left));
            y = y.max(work.top).min((work.bottom - h_px).max(work.top));
        }
    }

    let style = WS_POPUP | WS_THICKFRAME | WS_CLIPCHILDREN | WS_CLIPSIBLINGS;
    let ex_style = WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
    let class_name = wide(PAD_CLASS);
    let title = wide("花笺快记");
    let hinstance = unsafe { GetModuleHandleW(null_mut()) };
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            class_name.as_ptr(),
            title.as_ptr(),
            style,
            x,
            y,
            w_px,
            h_px,
            null_mut(),
            null_mut(),
            hinstance,
            null_mut(),
        )
    };
    if hwnd.is_null() {
        return null_mut();
    }

    // 初始化状态
    crate::library::gfx::disable_system_frame(hwnd);
    let actual_dpi = unsafe { GetDpiForWindow(hwnd) };
    let mut state = PadState::new(hwnd);
    state.dpi = if actual_dpi > 0 { actual_dpi } else { dpi };
    state.started_as_tile = pinned;
    state.surface = if pinned { Surface::Tile } else { Surface::Pad };
    state.apply_prefs(&prefs);
    insert_state(hwnd, state);

    // 创建子控件
    create_children(hwnd);

    // 初始装载指定笔记
    if let Some(id) = note_id {
        load_note(hwnd, id);
    }

    // 应用形态、布局、预览与计时器
    apply_surface_visibility(hwnd);
    layout_children(hwnd);
    crate::shared::register(hwnd);
    sync_autosave_timer(hwnd);
    refresh_ui(hwnd);
    hwnd
}

/// 取指定光标位置所在显示器的 DPI（96 基准）。
fn monitor_dpi_at(pt: POINT) -> u32 {
    // 使用 MonitorFromPoint + GetDpiForMonitor 需要 Shcore；简化：取主屏 DPI。
    let _ = pt;
    unsafe { windows_sys::Win32::UI::HiDpi::GetDpiForSystem() }.max(96)
}

/// 加载 Msftedit.dll 并返回正文用的 RichEdit 类名；失败时退回标准 EDIT。
fn body_control_class() -> (&'static str, bool) {
    use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;
    let dll = wide("Msftedit.dll");
    let loaded = unsafe { LoadLibraryW(dll.as_ptr()) };
    if loaded.is_null() {
        ("EDIT", false)
    } else {
        // RICHEDIT50W 提供多级撤销与无 32K 文本长度限制
        ("RICHEDIT50W", true)
    }
}

/// 创建标题、正文、搜索三个子编辑控件。
///
/// 正文使用系统 `msftedit.dll` 的 RICHEDIT50W（纯文本输入，使用段落行距）：支持中文输入法、
/// 多级撤销/重做、长文本（取消默认 32K 限制，上限 16M 字符）、选区与剪贴板。
fn create_children(hwnd: HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        ES_AUTOHSCROLL, ES_AUTOVSCROLL, ES_MULTILINE, ES_NOHIDESEL, ES_WANTRETURN, WS_CHILD,
        WS_VISIBLE,
    };
    let hinstance = unsafe { GetModuleHandleW(null_mut()) };
    let edit_class = wide("EDIT");
    let empty = wide("");

    // 标题：多行观感的 EDIT（不显示滚动条，回车由子类过程拦截并跳到正文）
    let title_style = WS_CHILD | WS_CLIPSIBLINGS | WS_VISIBLE | (ES_MULTILINE as u32) | (ES_AUTOHSCROLL as u32) | (ES_NOHIDESEL as u32);

    let title_edit = unsafe {
        CreateWindowExW(
            0,
            edit_class.as_ptr(),
            empty.as_ptr(),
            title_style,
            0,
            0,
            10,
            10,
            hwnd,
            ID_TITLE as HMENU,
            hinstance,
            null_mut(),
        )
    };

    // 通过段落格式控制快记的行距，粘贴在子类中限制为文本或图片附件。
    let (body_class, is_richedit) = body_control_class();
    let body_class_wide = wide(body_class);
    let body_style = WS_CHILD | WS_CLIPSIBLINGS
        | WS_VISIBLE
        | (ES_MULTILINE as u32)
        | (ES_AUTOVSCROLL as u32)
        | (ES_WANTRETURN as u32)
        | (ES_NOHIDESEL as u32);
    let body_edit = unsafe {
        CreateWindowExW(
            0,
            body_class_wide.as_ptr(),
            empty.as_ptr(),
            body_style,
            0,
            0,
            10,
            10,
            hwnd,
            ID_BODY as HMENU,
            hinstance,
            null_mut(),
        )
    };

    let search_style = WS_CHILD | WS_CLIPSIBLINGS | (ES_AUTOHSCROLL as u32);
    let search_edit = unsafe {
        CreateWindowExW(
            0,
            edit_class.as_ptr(),
            empty.as_ptr(),
            search_style,
            0,
            0,
            10,
            10,
            hwnd,
            ID_SEARCH as HMENU,
            hinstance,
            null_mut(),
        )
    };

    unsafe {
        let explorer = wide("Explorer");
        windows_sys::Win32::UI::Controls::SetWindowTheme(title_edit, explorer.as_ptr(), null_mut());
        windows_sys::Win32::UI::Controls::SetWindowTheme(body_edit, explorer.as_ptr(), null_mut());
        windows_sys::Win32::UI::Controls::SetWindowTheme(search_edit, explorer.as_ptr(), null_mut());
    }

    // 标题长度上限 200 字符；正文上限 16M 字符。
    // RichEdit 消息号（Richedit.h）：EM_EXLIMITTEXT = WM_USER+53、EM_SETUNDOLIMIT = WM_USER+82，
    // 注意不能用 EDIT 的 EM_SETLIMITTEXT(0xC5)，那会把正文限制成 200 字符。
    unsafe {
        SendMessageW(title_edit, 0x00C5 /* EM_SETLIMITTEXT */, 200, 0);
        if is_richedit {
            const WM_USER_BASE: u32 = 0x0400;
            const EM_EXLIMITTEXT: u32 = WM_USER_BASE + 53;
            const EM_SETUNDOLIMIT: u32 = WM_USER_BASE + 82;
            const EM_SETTEXTMODE: u32 = WM_USER_BASE + 89;
            const EM_GETEVENTMASK: u32 = WM_USER_BASE + 59;
            const EM_SETEVENTMASK: u32 = WM_USER_BASE + 69;
            // 段落样式 + 多级撤销（TM_RICHTEXT=2 | TM_MULTILEVELUNDO=8）；必须在正文为空时设置
            const TM_RICHTEXT_MULTIUNDO: usize = 2 | 8;
            // ENM_CHANGE = 1：RichEdit 默认不发 EN_CHANGE，必须显式打开，否则无法置脏与自动保存
            const ENM_CHANGE: usize = 1;
            SendMessageW(body_edit, EM_SETTEXTMODE, TM_RICHTEXT_MULTIUNDO, 0);
            SendMessageW(body_edit, EM_EXLIMITTEXT, 0, 16 * 1024 * 1024);
            // 撤销栈上限 200 步，足够日常多级撤销
            SendMessageW(body_edit, EM_SETUNDOLIMIT, 200, 0);
            let mask = SendMessageW(body_edit, EM_GETEVENTMASK, 0, 0) as usize;
            SendMessageW(body_edit, EM_SETEVENTMASK, 0, (mask | ENM_CHANGE) as isize);
        } else {
            SendMessageW(body_edit, 0x00C5 /* EM_SETLIMITTEXT */, 0, 0);
        }
    }

    // 三个子控件都接受文件拖放（WM_DROPFILES 由子类过程转发给父窗口处理）
    unsafe {
        windows_sys::Win32::UI::Shell::DragAcceptFiles(title_edit, 1);
        windows_sys::Win32::UI::Shell::DragAcceptFiles(body_edit, 1);
        windows_sys::Win32::UI::Shell::DragAcceptFiles(search_edit, 1);
    }
    crate::pad::input::attach_subclass(title_edit, crate::pad::input::SubclassKind::Title);
    crate::pad::input::attach_subclass(body_edit, crate::pad::input::SubclassKind::Body);
    crate::pad::input::attach_subclass(search_edit, crate::pad::input::SubclassKind::Search);

    with_state(hwnd, |st| {
        st.title_edit = title_edit;
        st.body_edit = body_edit;
        st.search_edit = search_edit;
    });
    apply_editor_style(hwnd);
}

/// 读取标题与正文编辑框的当前文本。
pub fn read_editor_texts(hwnd: HWND) -> (String, String) {
    let title = get_control_text(hwnd, ID_TITLE);
    let body = get_control_text(hwnd, ID_BODY);
    (title, body)
}

/// 读取子控件文本（同线程直接 GetWindowTextW）。
pub fn get_control_text(hwnd: HWND, id: i32) -> String {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetDlgItem, GetWindowTextLengthW, GetWindowTextW};
    unsafe {
        let child = GetDlgItem(hwnd, id);
        if child.is_null() {
            return String::new();
        }
        let len = GetWindowTextLengthW(child);
        if len <= 0 {
            return String::new();
        }
        let mut buf: Vec<u16> = vec![0; len as usize + 1];
        let n = GetWindowTextW(child, buf.as_mut_ptr(), buf.len() as i32);
        if n <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..n as usize])
    }
}

/// 设置子控件文本（调用方负责置 `loading` 保护标志）。
pub fn set_control_text(hwnd: HWND, id: i32, text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetDlgItem;
    let wide_text = wide(text);
    unsafe {
        let child = GetDlgItem(hwnd, id);
        if !child.is_null() {
            SetWindowTextW(child, wide_text.as_ptr());
            if id == ID_BODY { apply_pad_spacing(hwnd,child); }
        }
    }
}

/// 保存期间检查编辑框内容是否又变化（若变化则保持「未保存」状态）。
pub fn peek_editor_changed(hwnd: HWND, saved_title: &str, saved_content: &str) -> bool {
    let (title, content) = read_editor_texts(hwnd);
    title != saved_title || content != saved_content
}

/// 把存储中的笔记装载进窗口（文本、快照、状态、标题、预览）。
pub fn load_note(hwnd: HWND, id: &str) {
    let note = match crate::shared::store().read_note(id) {
        Ok(note) => note,
        Err(err) => {
            show_notice(hwnd, &format!("打开笔记失败：{}", err.message));
            return;
        }
    };
    // 先置 loading，防止 SetWindowTextW 触发 EN_CHANGE 误判为脏
    with_state(hwnd, |st| st.loading = true);
    set_control_text(hwnd, ID_TITLE, &note.title);
    set_control_text(hwnd, ID_BODY, &note.content);
    with_state(hwnd, |st| {
        st.loading = false;
        st.title_cache = note.title.clone();
        st.content_cache = note.content.clone();
        st.tile_scroll = 0;
        st.tile_follow_end = false;
        apply_note_to_state(st, note);
        st.hover_row = None;
    });
    update_preview(hwnd);
    refresh_ui(hwnd);
}

/// 重新计算界面：更新窗口标题、刷新预览、请求重绘。
pub fn refresh_ui(hwnd: HWND) {
    if !has_state(hwnd) {
        return;
    }
    let caption = get_state(hwnd, window_title).unwrap_or_default();
    let wide_caption = wide(&caption);
    unsafe {
        SetWindowTextW(hwnd, wide_caption.as_ptr());
        windows_sys::Win32::Graphics::Gdi::InvalidateRect(hwnd, null_mut(), 0);
        UpdateWindow(hwnd);
    }
}

/// 以警告消息框提示一条中文信息（调用前必须已结束状态借用）。
pub fn show_notice(hwnd: HWND, message: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONWARNING, MB_OK};
    let text = wide(message);
    let caption = wide("花笺");
    unsafe {
        MessageBoxW(hwnd, text.as_ptr(), caption.as_ptr(), MB_OK | MB_ICONWARNING);
    }
}

/// 询问是否在保存失败时仍然关闭（是 = 放弃草稿关闭）。
pub fn confirm_discard(hwnd: HWND, message: &str) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONWARNING, MB_YESNO, IDYES};
    let text = wide(message);
    let caption = wide("花笺");
    let result = unsafe {
        MessageBoxW(hwnd, text.as_ptr(), caption.as_ptr(), MB_YESNO | MB_ICONWARNING)
    };
    result == IDYES
}

/// 按状态同步自动保存定时器：需要时启动 900ms 定时，否则停止。
pub fn sync_autosave_timer(hwnd: HWND) {
    let need = get_state(hwnd, |st| {
        st.auto_save
            && st.dirty
            && st.mode == Mode::Edit
            && st.surface == Surface::Pad
            && !st.loading
            && (st.note.is_some()
                || !st.title_cache.trim().is_empty()
                || !st.content_cache.trim().is_empty())
    })
    .unwrap_or(false);
    let armed = get_state(hwnd, |st| st.timer_armed).unwrap_or(false);
    if need && !armed {
        with_state(hwnd, |st| st.timer_armed = true);
        unsafe { SetTimer(hwnd, TIMER_AUTOSAVE, 900, None) };
    } else if !need && armed {
        with_state(hwnd, |st| st.timer_armed = false);
        unsafe { KillTimer(hwnd, TIMER_AUTOSAVE) };
    }
}

/// 停止自动保存定时器。
fn stop_autosave_timer(hwnd: HWND) {
    let armed = get_state(hwnd, |st| st.timer_armed).unwrap_or(false);
    if armed {
        with_state(hwnd, |st| st.timer_armed = false);
        unsafe { KillTimer(hwnd, TIMER_AUTOSAVE) };
    }
}

// ── 表面形态切换 ────────────────────────────────────────────────────

/// 切换快记 / 钉屏形态：隐藏或显示子控件、更新预览、置顶与重绘。
/// 同一窗口内切换，保留同一份草稿与撤销历史。
pub fn switch_surface(hwnd: HWND, next: Surface) {
    let current = match get_state(hwnd, |st| st.surface) {
        Some(s) => s,
        None => return,
    };
    if current == next {
        return;
    }
    super::dock::reveal(hwnd);
    // 所有切换入口（含右键、双击、保存后返回）同步登记当前形态。
    tile_map().retain(|_, raw| *raw != hwnd as isize);
    pad_map().retain(|_, raw| *raw != hwnd as isize);
    if let Some(id) = get_state(hwnd, |st| st.note.as_ref().map(|n| n.id.clone())).flatten() {
        let map = if next == Surface::Tile {
            tile_map()
        } else {
            pad_map()
        };
        map.insert(id, hwnd as isize);
    }
    with_state(hwnd, |st| {
        st.surface = next;
        st.mode = Mode::Edit;
        st.hot = Hot::None;
        st.hover_row = None;
        st.tile_scroll = 0;
        st.tile_follow_end = false;
        st.drag_intent = None;
        st.dragging = false;
        st.pressed = Hot::None;
        st.dock = None;
        st.wheel_remainder = 0;
    });
    apply_surface_visibility(hwnd);
    layout_children(hwnd);
    update_preview(hwnd);
    sync_autosave_timer(hwnd);
    refresh_ui(hwnd);
    if next == Surface::Pad {
        unsafe { PostMessageW(hwnd, WM_PAD_FOCUS_BODY, 0, 0) };
    } else {
        super::dock::settle(hwnd);
        // 键盘翻页由磁贴接管，避免焦点停留在已经隐藏的编辑框。
        if unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow() } == hwnd {
            unsafe { SetFocus(hwnd) };
        }
    }
}

/// 根据当前形态与模式显示 / 隐藏子控件。
pub fn apply_surface_visibility(hwnd: HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;
    let Some((surface, mode, title, body, search)) = get_state(hwnd, |st| {
        (st.surface, st.mode, st.title_edit, st.body_edit, st.search_edit)
    }) else {
        return;
    };
    // 隐藏的编辑控件保留撤销栈和选区，磁贴没有任何可见编辑控件或预览子窗。
    let edit = surface == Surface::Pad && mode == Mode::Edit;
    let list = surface == Surface::Pad && mode == Mode::OpenPanel;
    unsafe {
        ShowWindow(title, if edit { SW_SHOW } else { SW_HIDE });
        ShowWindow(body, if edit { SW_SHOW } else { SW_HIDE });
        ShowWindow(search, if list { SW_SHOW } else { SW_HIDE });
    }
}

/// 布局只移动控件。重复设置 RichEdit 的段落和字色会在撤销栈里插入额外步骤。
pub fn layout_children(hwnd: HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetDlgItem, MoveWindow};
    if get_state(hwnd, |st| st.surface == Surface::Tile).unwrap_or(false) {
        let rc = client_rect(hwnd);
        with_state(hwnd, |st| {
            let l = layout(st, rc.right, rc.bottom);
            if let Some(doc) = st.tile_doc.as_mut() {
                doc.resize(hwnd, l.tile_content);
            }
        });
        return;
    }
    let rc = client_rect(hwnd);
    let Some(l) = get_state(hwnd, |st| {
        layout(st, rc.right, rc.bottom)
    }) else {
        return;
    };
    let s = l.s;
    unsafe {
        // 标题编辑框：占满标题区（留出 2px 内边距）
        let title = GetDlgItem(hwnd, ID_TITLE);
        MoveWindow(
            title,
            l.title.left,
            l.title.top,
            (l.title.right - l.title.left).max(10),
            (l.title.bottom - l.title.top).max(10),
            1,
        );
        // 正文编辑框
        let body = GetDlgItem(hwnd, ID_BODY);
        MoveWindow(
            body,
            l.body.left,
            l.body.top,
            (l.body.right - l.body.left).max(10),
            (l.body.bottom - l.body.top).max(10),
            1,
        );
        // 搜索框：左侧给放大镜图标留 28px
        let search = GetDlgItem(hwnd, ID_SEARCH);
        let left = l.search.left + (26.0 * s) as i32;
        let right = l.search.right - (8.0 * s) as i32;
        MoveWindow(
            search,
            left,
            l.search.top + (4.0 * s) as i32,
            (right - left).max(10),
            (l.search.bottom - l.search.top - (8.0 * s) as i32).max(10),
            1,
        );
        // 更新缩放后的占位符。
        windows_sys::Win32::Graphics::Gdi::InvalidateRect(title, null_mut(), 1);
        windows_sys::Win32::Graphics::Gdi::InvalidateRect(body, null_mut(), 1);
        windows_sys::Win32::Graphics::Gdi::InvalidateRect(search, null_mut(), 1);
    }
}

/// 仅在创建、配置变化和 DPI 变化时同步样式，切换钉屏和调整大小保留文本撤销顺序。
fn apply_editor_style(hwnd: HWND) {
    let Some((title, body, search, theme, font_title, font_body, font_search)) =
        get_state(hwnd, |st| (
            st.title_edit, st.body_edit, st.search_edit, st.theme,
            st.font_title, st.font_body, st.font_search,
        ))
    else {
        return;
    };
    unsafe {
        SendMessageW(title, WM_SETFONT, font_title as WPARAM, 1);
        SendMessageW(body, WM_SETFONT, font_body as WPARAM, 1);
        SendMessageW(search, WM_SETFONT, font_search as WPARAM, 1);
    }
    apply_pad_spacing(hwnd, body);
    apply_body_colors(body, theme);
}

/// 14 号正文约 22.4 像素行距，使用缇避免重复放大 DPI。
fn apply_pad_spacing(hwnd: HWND, body: HWND) {
    if let Some(size) = get_state(hwnd, |st| st.font_size) {
        crate::library::richedit::set_line_height(body, size as i32 * 24);
    }
}

/// 给正文 RichEdit 控件设置背景色与文字颜色。
///
/// RichEdit 不使用 `WM_CTLCOLOREDIT` 返回的画刷，必须发送 `EM_SETBKGNDCOLOR`
/// 与 `EM_SETCHARFORMAT`；只设置 `CFM_COLOR` 掩码，保留已选入的字体。
fn apply_body_colors(body: HWND, theme: crate::pad::state::Theme) {
    use windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW;
    if body.is_null() {
        return;
    }
    const EM_SETBKGNDCOLOR: u32 = 0x0443;
    const EM_SETCHARFORMAT: u32 = 0x0444;
    const SCF_ALL: usize = 0x0004;
    const CFM_COLOR: u32 = 0x4000_0000;
    /// CHARFORMATW 结构（只用到颜色字段；共 92 字节，含末尾对齐填充）
    #[repr(C)]
    struct CharFormatW {
        cb_size: u32,
        dw_mask: u32,
        dw_effects: u32,
        y_height: i32,
        y_offset: i32,
        cr_text_color: u32,
        b_char_set: u8,
        b_pitch_and_family: u8,
        sz_face_name: [u16; 32],
    }
    let cf = CharFormatW {
        cb_size: std::mem::size_of::<CharFormatW>() as u32,
        dw_mask: CFM_COLOR,
        dw_effects: 0,
        y_height: 0,
        y_offset: 0,
        cr_text_color: theme.ink_soft,
        b_char_set: 1,
        b_pitch_and_family: 0,
        sz_face_name: [0; 32],
    };
    unsafe {
        // 背景色：浅色为纯白表面，深色为近黑暖灰，与父窗自绘底色一致
        SendMessageW(body, EM_SETBKGNDCOLOR, 0, theme.surface as isize);
        // 现有文本与后续输入都套用新的文字颜色（SCF_ALL + 默认格式）
        SendMessageW(body, EM_SETCHARFORMAT, SCF_ALL, &cf as *const _ as isize);
        SendMessageW(body, EM_SETCHARFORMAT, 0, &cf as *const _ as isize);
    }
}

/// 仅在磁贴模式准备排版数据。显示和输入始终由当前的顶层窗口管理。
pub fn update_preview(hwnd: HWND) {
    let area = client_rect(hwnd);
    with_state(hwnd, |st| {
        if st.surface != Surface::Tile || !st.markdown || st.content_cache.trim().is_empty() {
            st.tile_doc = None;
            return;
        }
        let l = layout(st, area.right, area.bottom);
        let dark = super::state::luminance(st.tile_bg) <= 0.18;
        let doc = st
            .tile_doc
            .get_or_insert_with(|| Box::new(crate::preview::tile::TileDocument::new(hwnd)));
        doc.resize(hwnd, l.tile_content);
        doc.set_content(
            hwnd,
            super::model::normalize_newlines(&st.content_cache),
            st.font_size,
            dark,
        );
    });
}

// ── 关闭流程与退出保护 ──────────────────────────────────────────────

/// 处理关闭：有未保存内容时，自动保存开启则直接保存；自动保存关闭时弹出
/// 「保存 / 放弃 / 取消」三选对话框。返回 true 表示允许销毁窗口。
pub fn request_close(hwnd: HWND) -> bool {
    let already_closing = get_state(hwnd, |st| st.closing).unwrap_or(false);
    if already_closing {
        return true;
    }
    with_state(hwnd, |st| st.closing = true);
    stop_autosave_timer(hwnd);

    let (title, content) = read_editor_texts(hwnd);
    // 打开面板（OpenPanel）下正文编辑框被隐藏但仍保留同一份草稿，因此不再限定 Mode::Edit
    let (should_save, auto_save, caption) = get_state(hwnd, |st| {
        (
            has_draft_content(st, &title, &content) && (st.dirty || st.note.is_none()),
            st.auto_save,
            window_title(st),
        )
    })
    .unwrap_or((false, true, "花笺".to_string()));

    if should_save {
        if auto_save {
            // 自动保存开启：关闭即保存；失败则询问是否放弃草稿
            if !save_current(hwnd, false)
                && !confirm_discard(hwnd, "保存失败，草稿尚未写入磁盘。\n\n是否仍要关闭窗口并放弃本次修改？")
            {
                with_state(hwnd, |st| st.closing = false);
                sync_autosave_timer(hwnd);
                return false;
            }
        } else {
            // 自动保存关闭：保存 / 放弃 / 取消
            match ask_save_discard_cancel(hwnd, &caption) {
                CloseChoice::Save => {
                    if !save_current(hwnd, false) {
                        // 保存失败：不关闭，保留草稿
                        with_state(hwnd, |st| st.closing = false);
                        return false;
                    }
                }
                CloseChoice::Discard => {}
                CloseChoice::Cancel => {
                    with_state(hwnd, |st| st.closing = false);
                    sync_autosave_timer(hwnd);
                    return false;
                }
            }
        }
    }
    true
}

/// 关闭时的三选结果。
enum CloseChoice {
    Save,
    Discard,
    Cancel,
}

/// 弹出「是否保存对笔记的修改？」三选对话框（是=保存，否=放弃，取消=返回继续编辑）。
fn ask_save_discard_cancel(hwnd: HWND, caption: &str) -> CloseChoice {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, MB_ICONQUESTION, MB_YESNOCANCEL, IDCANCEL, IDNO, IDYES,
    };
    let text = wide("这篇笔记有尚未保存的修改。\n\n是：保存\n否：放弃修改\n取消：返回继续编辑");
    let cap = wide(caption);
    let result = unsafe {
        MessageBoxW(hwnd, text.as_ptr(), cap.as_ptr(), MB_YESNOCANCEL | MB_ICONQUESTION)
    };
    match result {
        IDYES => CloseChoice::Save,
        IDNO => CloseChoice::Discard,
        _ => {
            let _ = IDCANCEL;
            CloseChoice::Cancel
        }
    }
}

/// 统一草稿保护：切换笔记、清空草稿、图钉前判断当前未保存草稿能否离开。
/// 返回 true 表示可以继续执行后续动作（已保存或用户明确放弃）；返回 false 表示
/// 必须保留当前草稿（自动保存失败、用户取消或保存失败）。
///
/// - 没有未保存改动：直接放行；
/// - 自动保存开启：先写盘，失败则保留草稿并阻止离开；
/// - 自动保存关闭：弹出「保存 / 放弃 / 取消」，只有选「保存」才写入，失败或取消均保留草稿。
pub fn confirm_leave_draft(hwnd: HWND) -> bool {
    let (title, content) = read_editor_texts(hwnd);
    let (has_draft, auto_save, caption) = get_state(hwnd, |st| {
        (
            has_draft_content(st, &title, &content) && (st.dirty || st.note.is_none()),
            st.auto_save,
            window_title(st),
        )
    })
    .unwrap_or((false, true, "花笺".to_string()));
    if !has_draft {
        return true;
    }
    if auto_save {
        // 自动保存开启：先保存，失败（含冲突）时保留草稿
        save_current(hwnd, false)
    } else {
        // 自动保存关闭：明确询问，保存才写盘
        match ask_save_discard_cancel(hwnd, &caption) {
            CloseChoice::Save => save_current(hwnd, false),
            CloseChoice::Discard => true,
            CloseChoice::Cancel => false,
        }
    }
}

/// 窗口销毁时的清理：注销共享层、移除映射与状态、释放 GDI、记忆尺寸。
fn cleanup_window(hwnd: HWND) {
    crate::shared::unregister(hwnd);
    let note_id = get_state(hwnd, |st| st.note.as_ref().map(|n| n.id.clone())).flatten();
    if let Some(id) = note_id {
        if pad_map().get(&id).copied() == Some(hwnd as isize) {
            pad_map().remove(&id);
        }
        if tile_map().get(&id).copied() == Some(hwnd as isize) {
            tile_map().remove(&id);
        }
    }
    // 清理映射中可能残留的失效句柄（新草稿窗口等）
    pad_map().retain(|_, v| unsafe { IsWindow(*v as HWND) } != 0 && *v != hwnd as isize);
    tile_map().retain(|_, v| unsafe { IsWindow(*v as HWND) } != 0 && *v != hwnd as isize);

    // 记忆表面尺寸（仅在开启且成功保存配置时生效）
    if let Some((remember, dpi)) = get_state(hwnd, |st| (st.remember_size, st.dpi)) {
        if remember {
            let mut rc: RECT = unsafe { std::mem::zeroed() };
            unsafe { GetWindowRect(hwnd, &mut rc) };
            let scale = dpi as f32 / 96.0;
            let w = ((rc.right - rc.left) as f32 / scale).round().max(220.0) as u32;
            let h = ((rc.bottom - rc.top) as f32 / scale).round().max(220.0) as u32;
            let mut cfg = crate::shared::config();
            if cfg.surface_width != Some(w) || cfg.surface_height != Some(h) {
                cfg.surface_width = Some(w);
                cfg.surface_height = Some(h);
                let _ = crate::shared::save_config(cfg);
            }
        }
    }

    if let Some(mut state) = remove_state(hwnd) {
        state.release_gdi();
    }
}

/// 任务复选框点击消息（预览子窗口同步发送 `WM_APP + 40`）。
pub const WM_APP_PREVIEW_TASK: u32 = WM_APP + 40;

/// `WM_CTLCOLOREDIT`：让 EDIT / RichEdit 控件背景透明（露出父窗自绘纸色底与占位符），
/// 文字颜色跟随主题。
fn on_ctlcolor_edit(hwnd: HWND, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let hdc = wparam as windows_sys::Win32::Graphics::Gdi::HDC;
    let control = lparam as HWND;
    let (theme, ink_id, brush) = get_state(hwnd, |st| {
        let id = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetDlgCtrlID(control) };
        let ink = if id == ID_TITLE { st.theme.ink } else { st.theme.ink_soft };
        // 搜索框用搜索底画刷，其余编辑框用表面底色画刷，避免系统默认白色矩形盖住自绘纸色
        let brush = if id == ID_SEARCH { st.brush_search } else { st.brush_bg };
        (st.theme, ink, brush)
    })
    .unwrap_or((THEME_LIGHT, 0x0018181a, null_mut()));
    unsafe {
        windows_sys::Win32::Graphics::Gdi::SetBkMode(hdc, windows_sys::Win32::Graphics::Gdi::TRANSPARENT as i32);
        windows_sys::Win32::Graphics::Gdi::SetBkColor(hdc, theme.surface);
        windows_sys::Win32::Graphics::Gdi::SetTextColor(hdc, ink_id);
        if brush.is_null() {
            windows_sys::Win32::Graphics::Gdi::GetStockObject(
                windows_sys::Win32::Graphics::Gdi::WHITE_BRUSH,
            ) as LRESULT
        } else {
            brush as LRESULT
        }
    }
}

/// 响应跨窗变更消息：若变更的是当前笔记且本地没有未保存修改，则静默重新装载。
pub fn on_notes_changed(hwnd: HWND, token: usize) {
    let Some(change_id) = crate::shared::take_change(token) else {
        return;
    };
    let Some(note_id) = get_state(hwnd, |st| st.note.as_ref().map(|n| n.id.clone())).flatten() else {
        return;
    };
    // 空串表示列表整体变化；仅关心当前笔记自身的变化
    if change_id.is_empty() || change_id != note_id {
        return;
    }
    let dirty = get_state(hwnd, |st| st.dirty).unwrap_or(false);
    if dirty {
        // 有未保存草稿时不覆盖，保存时由 save_checked 报告冲突
        return;
    }
    // 笔记可能已被删除
    if crate::shared::store().read_note(&note_id).is_err() {
        return;
    }
    load_note(hwnd, &note_id);
}

/// 响应配置变更：重新读取偏好，重建字体 / 配色，刷新布局与预览。
pub fn on_config_changed(hwnd: HWND) {
    let prefs = current_prefs();
    let dpi = get_state(hwnd, |st| st.dpi).unwrap_or(96);
    with_state(hwnd, |st| {
        st.dpi = dpi;
        st.apply_prefs(&prefs);
    });
    apply_editor_style(hwnd);
    apply_surface_visibility(hwnd);
    layout_children(hwnd);
    update_preview(hwnd);
    sync_autosave_timer(hwnd);
    refresh_ui(hwnd);
}

/// 响应 DPI 变化：更新缩放系数、重建字体并按建议矩形调整窗口。
pub fn on_dpi_changed(hwnd: HWND, new_dpi: u32, suggested: *const RECT) {
    let prefs = current_prefs();
    with_state(hwnd, |st| {
        st.dpi = if new_dpi > 0 { new_dpi } else { st.dpi };
        st.apply_prefs(&prefs);
    });
    apply_editor_style(hwnd);
    if !suggested.is_null() {
        let rc = unsafe { *suggested };
        unsafe {
            SetWindowPos(
                hwnd,
                null_mut(),
                rc.left,
                rc.top,
                rc.right - rc.left,
                rc.bottom - rc.top,
                SWP_NOZORDER | SWP_SHOWWINDOW,
            );
        }
    }
    layout_children(hwnd);
    update_preview(hwnd);
    refresh_ui(hwnd);
}

/// 处理退出前询问（`WM_APP+12`）：有未保存内容时按「自动保存」设置处理，
/// 返回 1 允许退出、0 阻止退出。
///
/// - 自动保存开启：直接尝试保存，失败则阻止退出并提示；
/// - 自动保存关闭：不写盘，弹出「保存 / 放弃 / 取消」三选，只有选「保存」才写入并放行，
///   选「取消」或保存失败均返回 0 保留草稿（与关窗流程一致）。
/// - 打开面板（OpenPanel）下同样保护脏稿，不再限定 Mode::Edit。
pub fn on_query_exit(hwnd: HWND) -> LRESULT {
    let (title, content) = read_editor_texts(hwnd);
    let (has_draft, auto_save, caption) = get_state(hwnd, |st| {
        (
            has_draft_content(st, &title, &content) && (st.dirty || st.note.is_none()),
            st.auto_save,
            window_title(st),
        )
    })
    .unwrap_or((false, true, "花笺".to_string()));
    if !has_draft {
        return 1;
    }
    if auto_save {
        if save_current(hwnd, false) {
            1
        } else {
            // 保存失败：阻止退出并提示，避免草稿丢失
            show_notice(hwnd, "有笔记保存失败，已取消退出。请处理保存问题后再退出。");
            0
        }
    } else {
        // 自动保存关闭：不自动写盘，交由用户选择保存、放弃或取消
        match ask_save_discard_cancel(hwnd, &caption) {
            CloseChoice::Save => {
                if save_current(hwnd, false) {
                    1
                } else {
                    // 保存失败：阻止退出并保留草稿
                    0
                }
            }
            CloseChoice::Discard => 1,
            CloseChoice::Cancel => 0,
        }
    }
}

/// 处理「新建 / 编辑」页签：切回编辑模式（若当前是打开面板），或清空草稿。
pub fn reset_to_new_draft(hwnd: HWND) {
    let in_open_panel = get_state(hwnd, |st| st.mode == Mode::OpenPanel).unwrap_or(false);
    if in_open_panel {
        with_state(hwnd, |st| st.mode = Mode::Edit);
        apply_surface_visibility(hwnd);
        layout_children(hwnd);
        refresh_ui(hwnd);
        return;
    }
    // 已有笔记时点击「编辑」页签只是回到编辑态，不丢内容；只有空白草稿才无副作用
    let has_note = get_state(hwnd, |st| st.note.is_some()).unwrap_or(false);
    if has_note {
        return;
    }
    clear_draft(hwnd);
}

/// 「清空」按钮：清空标题与正文并回到空白草稿（已有笔记则解除绑定，下次保存新建）。
/// 清空前先走统一草稿保护：保存失败或用户取消时保留当前草稿不清空。
pub fn clear_draft(hwnd: HWND) {
    if !confirm_leave_draft(hwnd) {
        return;
    }
    stop_autosave_timer(hwnd);
    with_state(hwnd, |st| st.loading = true);
    set_control_text(hwnd, ID_TITLE, "");
    set_control_text(hwnd, ID_BODY, "");
    with_state(hwnd, |st| {
        st.loading = false;
        st.title_cache.clear();
        st.content_cache.clear();
        reset_draft_state(st);
        st.tile_scroll = 0;
        st.tile_follow_end = false;
    });
    update_preview(hwnd);
    refresh_ui(hwnd);
    focus_body(hwnd);
}

/// 把焦点交给正文编辑框。
pub fn focus_body(hwnd: HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetDlgItem;
    let (surface, mode) = get_state(hwnd, |st| (st.surface, st.mode)).unwrap_or((Surface::Pad, Mode::Edit));
    if surface != Surface::Pad {
        return;
    }
    unsafe {
        let target = match mode {
            Mode::Edit => GetDlgItem(hwnd, ID_BODY),
            Mode::OpenPanel => GetDlgItem(hwnd, ID_SEARCH),
        };
        if !target.is_null() {
            SetFocus(target);
        }
    }
}

/// 处理 `WM_COMMAND`：子控件通知与菜单命令。
pub fn on_command(hwnd: HWND, wparam: WPARAM, lparam: LPARAM) {
    let id = (wparam & 0xffff) as i32;
    let code = ((wparam >> 16) & 0xffff) as u32;
    let control = lparam as HWND;
    // EN_CHANGE = 0x0300
    if code == 0x0300 {
        on_edit_change(hwnd, id, control);
    }
}

/// 编辑框内容变化（EN_CHANGE）：同步文本缓存、置脏、更新字数、启动防抖定时器。
pub(super) fn on_edit_change(hwnd: HWND, id: i32, control: HWND) {
    if id == ID_SEARCH {
        let text = get_control_text(hwnd, ID_SEARCH);
        with_state(hwnd, |st| {
            st.query = text;
            st.list_scroll = 0;
            st.hover_row = None;
        });
        refresh_ui(hwnd);
        return;
    }
    if id != ID_TITLE && id != ID_BODY {
        return;
    }
    let _ = control;
    let (title, content) = read_editor_texts(hwnd);
    let loading = get_state(hwnd, |st| st.loading).unwrap_or(false);
    if loading {
        return;
    }
    // RichEdit 的 EN_CHANGE 可能异步投递：若取到的文本与缓存一致（装载/清空/勾选回写后的
    // 延迟通知），说明内容并未变化，直接忽略，避免刚打开笔记就被误判为未保存。
    let unchanged = get_state(hwnd, |st| {
        st.title_cache == title && st.content_cache == content
    })
    .unwrap_or(false);
    if unchanged {
        return;
    }
    with_state(hwnd, |st| {
        st.title_cache = title;
        st.content_cache = content;
        st.dirty = true;
        st.status = Status::Dirty;
    });
    // 磁贴开启 Markdown 时，正文变化同步刷新预览
    let need_preview = get_state(hwnd, |st| st.surface == Surface::Tile && st.markdown).unwrap_or(false);
    if need_preview {
        update_preview(hwnd);
    }
    sync_autosave_timer(hwnd);
    refresh_ui(hwnd);
}

// ── 窗口过程 ────────────────────────────────────────────────────────

/// 快记 / 钉屏窗口过程。
pub unsafe extern "system" fn pad_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // 用 GWLP_USERDATA 标记「状态已初始化」，区分创建早期消息
    if msg == windows_sys::Win32::UI::WindowsAndMessaging::WM_NCCREATE {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 1);
        // 去掉 WS_THICKFRAME 带来的标准边框，保留可缩放能力（命中测试自行处理）
        return 1;
    }
    let initialized = GetWindowLongPtrW(hwnd, GWLP_USERDATA) != 0;
    if !initialized {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    match msg {
        WM_NCCALCSIZE | windows_sys::Win32::UI::WindowsAndMessaging::WM_NCPAINT => 0,
        windows_sys::Win32::UI::WindowsAndMessaging::WM_NCACTIVATE => 1,
        WM_GETMINMAXINFO => {
            let info = lparam as *mut MINMAXINFO;
            if !info.is_null() {
                let s = get_state(hwnd, |st| st.dpi as f32 / 96.0).unwrap_or(1.0);
                (*info).ptMinTrackSize.x = (220.0 * s) as i32;
                (*info).ptMinTrackSize.y = (220.0 * s) as i32;
            }
            0
        }
        WM_ERASEBKGND => on_erase_background(),
        WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC => on_ctlcolor_edit(hwnd, wparam, lparam),
        crate::pad::window::WM_APP_PREVIEW_TASK => {
            crate::pad::model::on_task_checkbox(hwnd, wparam, lparam);
            0
        }
        WM_MOUSEWHEEL => {
            crate::pad::input::on_mouse_wheel(hwnd, wparam, lparam);
            0
        }
        WM_PAINT => {
            on_paint(hwnd);
            0
        }
        WM_SIZE => {
            let area = client_rect(hwnd);
            with_state(hwnd, |st| st.handle = None);
            let radius = get_state(hwnd, |st| (14 * st.dpi / 96) as i32).unwrap_or(14);
            crate::library::gfx::apply_round_region(hwnd,area.right,area.bottom,radius);
            layout_children(hwnd);
            windows_sys::Win32::Graphics::Gdi::InvalidateRect(hwnd, null_mut(), 0);
            0
        }
        WM_COMMAND => {
            on_command(hwnd, wparam, lparam);
            0
        }
        WM_TIMER => {
            if wparam == super::dock::TIMER_FOLD {
                super::dock::fold(hwnd);
            } else if wparam == TIMER_COPY_RESET {
                KillTimer(hwnd,TIMER_COPY_RESET);
                windows_sys::Win32::Graphics::Gdi::InvalidateRect(hwnd,null_mut(),0);
            } else if wparam == TIMER_AUTOSAVE {
                stop_autosave_timer(hwnd);
                let should = get_state(hwnd, |st| {
                    st.auto_save && st.dirty && st.mode == Mode::Edit && st.surface == Surface::Pad
                })
                .unwrap_or(false);
                if should {
                    save_current(hwnd, true);
                }
            }
            0
        }
        WM_CLOSE => {
            if request_close(hwnd) {
                DestroyWindow(hwnd);
            }
            0
        }
        WM_DESTROY => {
            cleanup_window(hwnd);
            0
        }
        WM_NCDESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam & 0xffff) as u32;
            on_dpi_changed(hwnd, new_dpi, lparam as *const RECT);
            super::dock::settle(hwnd);
            0
        }
        WM_EXITSIZEMOVE | WM_DISPLAYCHANGE => {
            super::dock::settle(hwnd);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_SETTINGCHANGE => {
            if wparam == SPI_SETWORKAREA as usize {
                super::dock::settle(hwnd);
            }
            // 系统主题变化时若配置为跟随系统则刷新配色
            let theme = crate::shared::config().theme;
            if theme == "system" {
                on_config_changed(hwnd);
            }
            0
        }
        WM_PAD_FOCUS_BODY => {
            focus_body(hwnd);
            0
        }
        WM_PAD_REFRESH => {
            refresh_ui(hwnd);
            0
        }
        crate::shared::WM_CHANGED => {
            on_notes_changed(hwnd, wparam);
            0
        }
        crate::shared::WM_CONFIG_CHANGED => {
            on_config_changed(hwnd);
            0
        }
        crate::shared::WM_QUERY_EXIT => on_query_exit(hwnd),
        crate::shared::WM_FORCE_DESTROY => {
            // 整库恢复已写入新配置，不能再用旧窗口的配置回写尺寸。
            if wparam == 1 {
                with_state(hwnd, |st| st.remember_size = false);
            }
            // 宿主已确认退出：跳过关闭确认直接销毁（未保存内容已由 QUERY_EXIT 处理）
            DestroyWindow(hwnd);
            0
        }
        _ => crate::pad::input::on_input_message(hwnd, msg, wparam, lparam),
    }
}

/// 消息循环辅助：分派一条消息（供自测 / 调试使用）。
#[allow(dead_code)]
pub fn dispatch_one(msg: &MSG) {
    unsafe {
        TranslateMessage(msg);
        DispatchMessageW(msg);
    }
}

/// 读取客户区矩形。
pub fn client_rect(hwnd: HWND) -> RECT {
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetClientRect(hwnd, &mut rc) };
    rc
}

/// 读取窗口矩形。
pub fn window_rect(hwnd: HWND) -> RECT {
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetWindowRect(hwnd, &mut rc) };
    rc
}

/// 窗口是否可见。
pub fn is_visible(hwnd: HWND) -> bool {
    unsafe { IsWindowVisible(hwnd) != 0 }
}

/// 该窗口是否正在显示指定笔记。
pub fn holds_note(hwnd: HWND, id: &str) -> bool {
    get_state(hwnd, |st| st.note.as_ref().map(|n| n.id == id).unwrap_or(false)).unwrap_or(false)
}

/// 读取主题（供子类过程设置编辑框文字颜色）。
pub fn edit_colors(hwnd: HWND) -> (u32, u32) {
    get_state(hwnd, |st| (st.theme.ink, st.theme.paper)).unwrap_or((0x0018181a, 0x00ecf3f6))
}

/// 确保子控件存在（占位，供后续扩展）。
#[allow(dead_code)]
pub fn theme_for_prefs(prefs: &PadPrefs) -> crate::pad::state::Theme {
    theme_for(prefs.dark)
}

/// 判断按键是否按下了 Ctrl。
pub fn ctrl_down() -> bool {
    unsafe { GetKeyState(VK_CONTROL as i32) < 0 }
}

/// 按键是否为 S（Ctrl+S）。
pub fn is_s_key(vk: u32) -> bool {
    vk == VK_S as u32
}

/// 窗口句柄是否仍然有效。
pub fn alive(hwnd: HWND) -> bool {
    unsafe { IsWindow(hwnd) != 0 }
}

/// 为兼容保留：获取窗口长指针（避免未使用导入警告）。
#[allow(dead_code)]
pub fn user_data(hwnd: HWND) -> isize {
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) }
}

/// 避免未使用常量警告：WS_EX_NOACTIVATE 在钉屏未来可选用。
#[allow(dead_code)]
pub const EX_NO_ACTIVATE: u32 = WS_EX_NOACTIVATE;
