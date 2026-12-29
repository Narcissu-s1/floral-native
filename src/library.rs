//! 花笺原生主窗模块。
//!
//! 对外只暴露一个入口：`open(note_id, external)`。
//! 主窗为进程内单例：首次调用创建无边框纸色窗口（标题栏、侧栏搜索与分类、
//! 可滚动笔记列表、正文 RichEdit 编辑、预览子窗、格式工具、设置与关于面板），
//! 之后调用只负责唤起并把请求（选中笔记 / 打开外部文件）放入队列交给窗口主线程。
//!
//! 子模块划分：
//! - `model`：状态模型与请求队列
//! - `theme` / `gfx` / `util`：配色、自绘与工具
//! - `layout` / `paint`：布局计算与离屏绘制
//! - `ops`：列表、保存、分类、导入导出、外部文件与草稿保护
//! - `input` / `ui`：命中测试、鼠标键盘处理、子控件同步与定时器
//! - `richedit` / `format` / `settings`：编辑器封装、Markdown 格式化、设置面板

#![allow(clippy::too_many_arguments)]

mod format;
pub(crate) mod gfx;
mod images;
mod input;
mod interaction;
mod layout;
mod model;
mod ops;
mod paint;
pub(crate) mod richedit;
pub(crate) mod scrollbar;
mod settings;
pub(crate) mod theme;
mod ui;
mod util;

use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, Ordering};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{BeginPaint, EndPaint, GetMonitorInfoW, MonitorFromPoint, ScreenToClient, SetWindowRgn, MONITORINFO, MONITOR_DEFAULTTONEAREST, PAINTSTRUCT};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_SHIFT};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, DragAcceptFiles, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetWindowLongPtrW,
    GetWindowRect, IsIconic, IsWindow, IsWindowVisible, IsZoomed, LoadCursorW, PostMessageW, RegisterClassExW,
    SendMessageW, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    GWLP_USERDATA, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCLIENT, HTLEFT, HTRIGHT,
    HTTOP, HTTOPLEFT, HTTOPRIGHT, HWND_TOP, IDC_ARROW, MINMAXINFO, SW_RESTORE, SW_SHOW,
    SWP_NOACTIVATE, SWP_NOZORDER, WM_CAPTURECHANGED, WM_CLOSE, WM_COMMAND, WM_CTLCOLOREDIT, WM_DESTROY,
    WM_DPICHANGED, WM_DROPFILES, WM_ERASEBKGND, WM_EXITSIZEMOVE, WM_GETMINMAXINFO, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCCALCSIZE, WM_NCDESTROY, WM_NCHITTEST, WM_PAINT,
    WM_RBUTTONUP, WM_SETCURSOR, WM_SETFOCUS, WM_SIZE, WM_TIMER, WNDCLASSEXW, WS_CLIPCHILDREN, WS_CLIPSIBLINGS,
    WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_POPUP, WS_THICKFRAME, CS_DBLCLKS,
    CS_HREDRAW, CS_VREDRAW,
};

use model::{MainState, OpenRequest, MAIN_CLASS, PENDING};
use util::wide;

/// 标题栏“关于”按钮点击处理：在设置面板与关于面板之间切换（同一时间只开一个）。
/// 复用 `about_open` 状态与 `ui::relayout`，不经过 input 分派（避免改动 input.rs）。
fn on_about_button(hwnd: HWND) {
    // 先只在状态借用内更新开关标记，relayout 放到借用之外执行
    input::with_state(hwnd, |st| {
        if st.about_open {
            st.about_open = false;
        } else {
            // 从设置面板切换过来时先关掉设置（放弃未保存草稿）
            settings::close(st);
            st.about_open = true;
        }
    });
    ui::relayout(hwnd);
}

/// 点击“关于”按钮时判断是否命中（浮层已打开时只允许在关于面板本身处理，不重复触发）。
fn hit_about_button(hwnd: HWND, x: i32, y: i32) -> bool {
    let (w, h) = input::client_size(hwnd);
    input::with_state(hwnd, |st| {
        let layout = layout::Layout::compute(st, w, h);
        util::rect_contains(&layout.btn_about, x, y)
    })
    .unwrap_or(false)
}

/// 侧栏计数行「新建分类」加号按钮命中：仅侧栏显示、且未打开设置/关于面板或输入浮层时有效。
/// 命中矩形与 paint.rs 绘制共用 `Layout::btn_new_category`，保证热区与图标一致。
/// 在状态借用内只做只读判断并返回 bool，借用结束后再由调用方弹出分类名输入框。
fn hit_new_category_button(hwnd: HWND, x: i32, y: i32) -> bool {
    if model::prompt_open() {
        return false;
    }
    let (w, h) = input::client_size(hwnd);
    input::with_state(hwnd, |st| {
        if st.about_open || st.prompt {
            return false;
        }
        let layout = layout::Layout::compute(st, w, h);
        st.sidebar_visible
            && layout.sidebar.right > layout.sidebar.left
            && util::rect_contains(&layout.btn_new_category(), x, y)
    })
    .unwrap_or(false)
}

/// 状态栏「清理未使用图片」按钮命中：仅当前选中笔记库笔记（Selection::Note）时有效，
/// 且未打开设置/关于面板或输入浮层。命中时返回该笔记 ID 的副本（先释放 state 借用，
/// 由调用方在借用之外执行清理命令）；矩形与 paint.rs 绘制共用 `Layout::btn_clean_images`。
fn hit_clean_images_button(hwnd: HWND, x: i32, y: i32) -> Option<String> {
    if model::prompt_open() {
        return None;
    }
    let (w, h) = input::client_size(hwnd);
    input::with_state(hwnd, |st| {
        if st.about_open || st.prompt {
            return None;
        }
        let layout = layout::Layout::compute(st, w, h);
        match &st.selection {
            model::Selection::Note(id) if util::rect_contains(&layout.btn_clean_images(), x, y) => {
                Some(id.clone())
            }
            _ => None,
        }
    })
    .flatten()
}

/// 主窗是否已经创建过（单例标记；销毁后由 open 复位）。
static EXISTING: AtomicIsize = AtomicIsize::new(0);

// 编辑控件粘贴消息（windows-sys 未在本次导入，显式定义避免被当作匹配变量）
const WM_PASTE: u32 = 0x0302;

// RichEdit 通知码（WM_COMMAND 的 HIWORD）
const EN_CHANGE: u32 = 0x0300;
const EN_SELCHANGE: u32 = 0x0702;
const EN_VSCROLL: u32 = 0x0602;

/// 共享右键菜单使用所在窗口的配色。
pub(crate) fn is_dark_window(hwnd: HWND) -> bool {
    input::with_state(hwnd, |st| st.is_dark).unwrap_or(false)
}

/// 打开（或唤起）主窗，返回主窗句柄；失败返回 null。
///
/// - `note_id`：Some 表示切换到该笔记，None 表示保持当前状态
/// - `external`：Some 表示打开外部 .md/.markdown/.txt 文件
pub fn open(note_id: Option<String>, external: Option<PathBuf>) -> HWND {
    let existing = EXISTING.load(Ordering::SeqCst) as HWND;
    if !existing.is_null() && unsafe { IsWindow(existing) } != 0 {
        // 已有主窗：请求入队并投递唤醒消息
        if let Ok(mut q) = PENDING.lock() {
            q.push_back(OpenRequest { note_id, external });
        }
        unsafe {
            PostMessageW(existing, model::WM_APP_OPEN_REQ, 0, 0);
        }
        wake_and_show(existing);
        return existing;
    }
    if note_id.is_some() || external.is_some() {
        if let Ok(mut q) = PENDING.lock() {
            q.push_back(OpenRequest { note_id, external });
        }
    }
    let hwnd = create_main_window();
    if hwnd.is_null() {
        return hwnd;
    }
    EXISTING.store(hwnd as isize, Ordering::SeqCst);
    unsafe {
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        PostMessageW(hwnd, model::WM_APP_OPEN_REQ, 0, 0);
    }
    hwnd
}

/// 唤起已有主窗：恢复、置前。
fn wake_and_show(hwnd: HWND) {
    unsafe {
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        } else if IsWindowVisible(hwnd) == 0 {
            ShowWindow(hwnd, SW_SHOW);
        }
        SetForegroundWindow(hwnd);
    }
}

/// 注册窗口类（只注册一次；重名时忽略失败）。
fn ensure_class_registered() {
    let class_name = wide(MAIN_CLASS);
    unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
            lpfnWndProc: Some(main_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: std::ptr::null_mut(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        RegisterClassExW(&wc);
    }
}

/// 创建主窗口与全部子控件并绑定状态。
fn create_main_window() -> HWND {
    ensure_class_registered();
    let class_name = wide(MAIN_CLASS);
    let title = wide("花笺");
    unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let style = WS_POPUP | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX | WS_CLIPCHILDREN | WS_CLIPSIBLINGS;
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            style,
            0,
            0,
            1196,
            760,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return hwnd;
        }
        let dpi = util::dpi_of(hwnd);
        gfx::disable_system_frame(hwnd);
        // 恢复上次的窗口位置与尺寸；没有记录时按 1196×760 居中到主显示器工作区
        let saved_rect = model::SESSION.lock().ok().and_then(|g| g.as_ref().and_then(|s| s.window_rect));
        let (x, y, ww, wh) = match saved_rect {
            Some((l, t, r, b)) if r - l > 400 && b - t > 300 => (l, t, r - l, b - t),
            _ => {
                let (cx, cy) = centered_position(dpi);
                (cx, cy, util::scale(1196.0, dpi), util::scale(760.0, dpi))
            }
        };
        SetWindowPos(hwnd, std::ptr::null_mut(), x, y, ww, wh, SWP_NOZORDER | SWP_NOACTIVATE);

        // 绑定状态
        let mut state = Box::new(MainState::new(hwnd));
        state.dpi = dpi;
        state.maximized = IsZoomed(hwnd) != 0;
        let state_ptr = &mut *state as *mut MainState;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
        // 首帧加载数据：笔记列表、分类与配置
        let _ = ops::reload_notes(&mut state);
        // 创建子控件
        create_children(hwnd, &mut state);
        // 恢复上次会话（选中/滚动/草稿）或默认选中首篇笔记并分屏
        let restore = ops::restore_on_startup(&mut state);
        let _ = restore;
        // 保留状态所有权：窗口销毁时在 WM_NCDESTROY 中回收
        std::mem::forget(state);
        let _ = state_ptr;
        ui::relayout(hwnd);
        ui::apply_restore(hwnd);
        ui::update_window_title(hwnd);
        hwnd
    }
}

/// 计算主显示器工作区内居中的窗口左上角。
fn centered_position(_dpi: u32) -> (i32, i32) {
    unsafe {
        let pt = POINT { x: 0, y: 0 };
        let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(mon, &mut info) != 0 {
            let r = info.rcWork;
            let w = util::scale(1196.0, util::dpi_of(std::ptr::null_mut()));
            let h = util::scale(760.0, util::dpi_of(std::ptr::null_mut()));
            let x = r.left + ((r.right - r.left - w) / 2).max(0);
            let y = r.top + ((r.bottom - r.top - h) / 2).max(0);
            return (x, y);
        }
    }
    (120, 80)
}

/// 创建标题、正文、搜索 RichEdit，预览子窗口与输入浮层编辑框，并登记共享窗口。
fn create_children(hwnd: HWND, state: &mut MainState) {
    let title = richedit::create(hwnd, model::ID_TITLE, false, false);
    let body = richedit::create(hwnd, model::ID_BODY, true, false);
    let search = richedit::create(hwnd, model::ID_SEARCH, false, false);
    let prompt = richedit::create(hwnd, model::PROMPT_EDIT_ID, false, false);
    let preview = crate::preview::create(hwnd);
    scrollbar::create(hwnd, scrollbar::BODY, body);
    scrollbar::create(hwnd, scrollbar::PREVIEW, preview);
    state.title_hwnd = title;
    state.body_hwnd = body;
    state.search_hwnd = search;
    state.preview_hwnd = preview;
    model::PROMPT_HWND.with(|c| c.set(prompt as usize));
    // 子控件子类化：拦截键盘快捷键、Tab 缩进与输入浮层的回车/Esc
    for child in [title, body, search, prompt] {
        if !child.is_null() {
            unsafe {
                SetWindowSubclass(child, Some(child_subclass_proc), 0x46584C4C, hwnd as usize);
            }
        }
    }
    // 图片拖入：主窗与正文子控件接受文件拖放（WM_DROPFILES 仅处理全为图片的拖放）
    unsafe {
        DragAcceptFiles(hwnd, 1);
        if !body.is_null() {
            DragAcceptFiles(body, 1);
        }
    }
    // 初始提示文字与占位
    richedit::set_cue(search, "搜索笔记…");
    richedit::set_cue(title, "标题");
    richedit::set_cue(body, "开始写作……");
    // 搜索框用单行模式，不需要多行撤销
    let _ = prompt;
    crate::shared::register(hwnd);
}

/// 子控件子类化回调：把键盘事件转给主窗统一处理。
unsafe extern "system" fn child_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    ref_data: usize,
) -> LRESULT {
    let owner = ref_data as HWND;
    match msg {
        // 无系统滚动条时 RichEdit 不再主动滚轮翻行，按预览相同的步长滚动。
        WM_MOUSEWHEEL if windows_sys::Win32::UI::WindowsAndMessaging::GetDlgCtrlID(hwnd)
            == model::ID_BODY as i32 => {
            let delta = (wparam >> 16) as i16 as i32;
            let lines = input::with_state(owner, |st| {
                st.body_wheel_remainder -= delta * 3;
                let lines = st.body_wheel_remainder / 120;
                st.body_wheel_remainder %= 120;
                lines
            }).unwrap_or(0);
            if lines != 0 {
                let first = richedit::first_visible_line(hwnd) as i32;
                scrollbar::scroll_body(hwnd, first.saturating_add(lines));
            }
            return 0;
        }
        // 搜索框获得焦点时，滚轮仍按鼠标位置交给字体列表或主窗口。
        WM_MOUSEWHEEL if windows_sys::Win32::UI::WindowsAndMessaging::GetDlgCtrlID(hwnd)
            == settings::fonts::SEARCH_ID as i32 => {
            return SendMessageW(owner, msg, wparam, lparam);
        }
        WM_KEYDOWN => {
            let vk = wparam as u32;
            if windows_sys::Win32::UI::WindowsAndMessaging::GetDlgCtrlID(hwnd) == settings::fonts::SEARCH_ID as i32
                && settings::fonts::key(owner, vk) {
                return 0;
            }
            if model::prompt_open() {
                // 模态输入浮层打开：Esc 取消（回车由输入子控件子类化处理）
                if vk == 0x1B {
                    ui::finish_prompt(hwnd, false, String::new());
                    return 0;
                }
            }
            let ctrl = (GetKeyState(VK_CONTROL as i32) as u32 & 0x8000) != 0;
            let shift = (GetKeyState(VK_SHIFT as i32) as u32 & 0x8000) != 0;
            // 输入浮层编辑框：回车确认、Esc 取消
            if hwnd == model::prompt_edit_child(owner).unwrap_or(std::ptr::null_mut()) {
                if vk == 0x0D {
                    let value = richedit::get_text(hwnd);
                    ui::finish_prompt(owner, true, value);
                    return 0;
                }
                if vk == 0x1B {
                    ui::finish_prompt(owner, false, String::new());
                    return 0;
                }
                return DefSubclassProc(hwnd, msg, wparam, lparam);
            }
            // 正文粘贴（Ctrl+V / Shift+Insert）：剪贴板含图片时优先按图片插入；
            // 其余按纯文本粘贴，阻止外部富文本进入 Markdown。标题与搜索框保持原有行为。
            let body_hwnd = input::with_state(owner, |st| st.body_hwnd).unwrap_or(std::ptr::null_mut());
            if hwnd == body_hwnd && richedit::paste_shortcut(vk, ctrl, shift) {
                if ctrl && shift {
                    richedit::paste_text(hwnd, false);
                } else {
                    SendMessageW(hwnd, WM_PASTE, 0, 0);
                }
                return 0;
            }
            // 主窗快捷键优先（Ctrl+S/N/F/B/I、Esc 等）
            if input::on_keydown(owner, vk, ctrl, shift) {
                return 0;
            }
            // 正文 Tab 缩进
            if hwnd == model::prompt_edit_child(owner).unwrap_or(std::ptr::null_mut()) || false {
                return DefSubclassProc(hwnd, msg, wparam, lparam);
            }
            let is_body = input::with_state(owner, |st| st.body_hwnd == hwnd).unwrap_or(false);
            if is_body && vk == 0x09 {
                if ui::on_body_keydown(owner, vk) {
                    return 0;
                }
            }
            DefSubclassProc(hwnd, msg, wparam, lparam)
        }
        WM_SETFOCUS => {
            // 记录最近获得焦点的编辑子控件，供工具栏撤销/重做按钮定位目标
            interaction::note_editor_focus(hwnd);
            DefSubclassProc(hwnd, msg, wparam, lparam)
        }
        // Ctrl+V 的按键已处理，避免 TranslateMessage 产生的控制字符再次粘贴。
        windows_sys::Win32::UI::WindowsAndMessaging::WM_CHAR if wparam == 0x16
            && input::with_state(owner, |st| st.body_hwnd == hwnd).unwrap_or(false) => 0,
        WM_RBUTTONUP | windows_sys::Win32::UI::WindowsAndMessaging::WM_CONTEXTMENU => {
            windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus(hwnd);
            let source = if msg == WM_RBUTTONUP { hwnd } else { std::ptr::null_mut() };
            crate::pad::menu::open(owner, hwnd, source, lparam);
            0
        }
        WM_PASTE => {
            // 正文（右键菜单/系统“粘贴”）：先检查图片，其余只粘贴纯文本；
            // 标题、搜索等其他子控件保持 RichEdit 默认粘贴
            let body_hwnd = input::with_state(owner, |st| st.body_hwnd).unwrap_or(std::ptr::null_mut());
            if hwnd == body_hwnd {
                if !images::on_body_paste(hwnd, owner) {
                    richedit::paste_text(hwnd, false);
                }
                return 0;
            }
            DefSubclassProc(hwnd, msg, wparam, lparam)
        }
        WM_DROPFILES => {
            // 正文/标题等子控件收到拖放：统一交给主窗图片处理（只接管全图片文件拖放）
            images::on_drop_files(owner, wparam as windows_sys::Win32::UI::Shell::HDROP);
            0
        }
        WM_NCDESTROY => {
            RemoveWindowSubclass(hwnd, Some(child_subclass_proc), 0x46584C4C);
            DefSubclassProc(hwnd, msg, wparam, lparam)
        }
        _ => DefSubclassProc(hwnd, msg, wparam, lparam),
    }
}

/// 主窗窗口过程。
pub(crate) unsafe extern "system" fn main_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        // 激活、失焦和调整窗口尺寸时均由程序自己绘制边缘。
        WM_NCCALCSIZE | windows_sys::Win32::UI::WindowsAndMessaging::WM_NCPAINT => 0,
        windows_sys::Win32::UI::WindowsAndMessaging::WM_NCACTIVATE => 1,
        WM_NCHITTEST => {
            if IsZoomed(hwnd) != 0 {
                return HTCLIENT as LRESULT;
            }
            // 四周 6px 为可缩放边框；其余区域交给客户区命中（标题栏空白区由客户区拖动）
            let x = (lparam & 0xFFFF) as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            let mut rc: RECT = std::mem::zeroed();
            GetWindowRect(hwnd, &mut rc);
            unsafe {
                let l = rc.left as isize;
                let t = rc.top as isize;
                let r = rc.right as isize;
                let b = rc.bottom as isize;
                let (px, py) = (x as isize, y as isize);
                let border = util::scale(6.0, util::dpi_of(hwnd)).max(4) as isize;
                let left = px < l + border;
                let right = px >= r - border;
                let top = py < t + border;
                let bottom = py >= b - border;
                let hit: windows_sys::Win32::Foundation::LRESULT = if top && left {
                    HTTOPLEFT as _
                } else if top && right {
                    HTTOPRIGHT as _
                } else if bottom && left {
                    HTBOTTOMLEFT as _
                } else if bottom && right {
                    HTBOTTOMRIGHT as _
                } else if left {
                    HTLEFT as _
                } else if right {
                    HTRIGHT as _
                } else if top {
                    HTTOP as _
                } else if bottom {
                    HTBOTTOM as _
                } else {
                    HTCLIENT as _
                };
                return hit;
            }
        }
        WM_GETMINMAXINFO => {
            let info = &mut *(lparam as *mut MINMAXINFO);
            let dpi = util::dpi_of(hwnd);
            info.ptMinTrackSize.x = util::scale(820.0, dpi);
            info.ptMinTrackSize.y = util::scale(540.0, dpi);
            // 自绘边框不占空间，最大化时贴合当前屏幕工作区。
            let monitor = windows_sys::Win32::Graphics::Gdi::MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(monitor, &mut mi) != 0 {
                info.ptMaxPosition.x = mi.rcWork.left - mi.rcMonitor.left;
                info.ptMaxPosition.y = mi.rcWork.top - mi.rcMonitor.top;
                info.ptMaxSize.x = mi.rcWork.right - mi.rcWork.left;
                info.ptMaxSize.y = mi.rcWork.bottom - mi.rcWork.top;
            }
            0
        }
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            input::with_state(hwnd, |st| {
                paint::paint_frame(st, hdc, &ps.rcPaint);
            });
            EndPaint(hwnd, &ps);
            0
        }
        WM_SIZE => {
            let maximized = IsZoomed(hwnd) != 0;
            input::with_state(hwnd, |st| {
                st.maximized = maximized;
                if !maximized && wparam as u32 != 1 {
                    let mut rc: RECT = std::mem::zeroed();
                    GetWindowRect(hwnd, &mut rc);
                    st.normal_rect = rc;
                }
            });
            // 圆角区域（最大化时铺满）
            let (w, h) = input::client_size(hwnd);
            if maximized || wparam as u32 == 1 {
                SetWindowRgn(hwnd, std::ptr::null_mut(), 1);
            } else {
                let dpi = util::dpi_of(hwnd);
                gfx::apply_round_region(hwnd, w, h, util::scale(layout::WINDOW_RADIUS, dpi));
            }
            if wparam as u32 != 1 {
                ui::relayout(hwnd);
            }
            0
        }
        WM_EXITSIZEMOVE => {
            // 移动/缩放结束：记录非最大化状态的窗口矩形
            let maximized = IsZoomed(hwnd) != 0;
            if !maximized {
                let mut rc: RECT = std::mem::zeroed();
                GetWindowRect(hwnd, &mut rc);
                input::with_state(hwnd, |st| st.window_rect = Some((rc.left, rc.top, rc.right, rc.bottom)));
            }
            0
        }
        WM_DPICHANGED => {
            let dpi = (wparam & 0xFFFF) as u32;
            input::with_state(hwnd, |st| {
                st.dpi = dpi;
            });
            let suggested = &*(lparam as *const RECT);
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                suggested.left,
                suggested.top,
                suggested.right - suggested.left,
                suggested.bottom - suggested.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let (w, h) = input::client_size(hwnd);
            gfx::apply_round_region(hwnd, w, h, util::scale(layout::WINDOW_RADIUS, dpi));
            ui::relayout(hwnd);
            0
        }
        WM_COMMAND => {
            let id = (wparam & 0xFFFF) as usize;
            let code = ((wparam >> 16) & 0xFFFF) as u32;
            match (id, code) {
                (model::ID_BODY, EN_CHANGE) => {
                    scrollbar::refresh(hwnd, scrollbar::BODY);
                    ui::on_body_changed(hwnd);
                }
                (model::ID_BODY, EN_SELCHANGE) => ui::on_sel_changed(hwnd),
                (model::ID_BODY, EN_VSCROLL) => ui::on_body_scrolled(hwnd),
                (model::ID_TITLE, EN_CHANGE) => ui::on_title_changed(hwnd),
                (model::ID_SEARCH, EN_CHANGE) => ui::on_search_changed(hwnd),
                (settings::fonts::SEARCH_ID, EN_CHANGE) => settings::fonts::filter(hwnd, lparam as HWND),
                _ => {}
            }
            0
        }
        WM_CTLCOLOREDIT => {
            // 子控件背景由 EM_SETBKGNDCOLOR 设置；这里返回任意画刷避免默认白底
            // 用缓存的画刷避免每次绘制都泄漏 GDI 句柄；主题切换时先释放旧画刷
            let dark = input::with_state(hwnd, |st| st.is_dark).unwrap_or(false);
            static LAST_BRUSH: AtomicIsize = AtomicIsize::new(0);
            static LAST_DARK: AtomicIsize = AtomicIsize::new(-1);
            let want = if dark { 1 } else { 0 };
            if LAST_DARK.load(Ordering::SeqCst) == want {
                let b = LAST_BRUSH.load(Ordering::SeqCst);
                if b != 0 {
                    return b as LRESULT;
                }
            }
            let c = if dark { 0x2c2a27 } else { 0xfbfaf6 };
            let r = (c & 0xFF) << 16 | (c & 0xFF00) | ((c >> 16) & 0xFF);
            let brush = windows_sys::Win32::Graphics::Gdi::CreateSolidBrush(r) as isize;
            let old = LAST_BRUSH.swap(brush, Ordering::SeqCst);
            if old != 0 {
                windows_sys::Win32::Graphics::Gdi::DeleteObject(old as windows_sys::Win32::Graphics::Gdi::HGDIOBJ);
            }
            LAST_DARK.store(want, Ordering::SeqCst);
            brush as LRESULT
        }
        WM_MOUSEMOVE => {
            let x = (lparam & 0xFFFF) as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            // 正在拖动分割条时由 interaction 消费；否则保持原 input 分派
            if !interaction::on_mouse_move(hwnd, x, y) {
                input::on_mouse_move(hwnd, x, y);
            }
            0
        }
        WM_LBUTTONDOWN => {
            let x = (lparam & 0xFFFF) as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            // 标题栏“关于”按钮：输入浮层打开时不响应；命中则切换关于面板并结束本次按下
            if !model::prompt_open() && hit_about_button(hwnd, x, y) {
                on_about_button(hwnd);
                return 0;
            }
            // 状态栏「清理未使用图片」按钮：仅选中笔记库笔记时命中，命中后执行现有清理命令并结束本次按下
            if let Some(note_id) = hit_clean_images_button(hwnd, x, y) {
                input::on_note_menu_command(hwnd, &note_id, input::CMD_NOTE_CLEAN_IMAGES, &[]);
                return 0;
            }
            // 侧栏计数行「新建分类」加号：仅侧栏显示时命中，命中后执行现有新建分类命令并结束本次按下
            if hit_new_category_button(hwnd, x, y) {
                input::on_category_menu_command(hwnd, "", input::CMD_CAT_NEW);
                return 0;
            }
            // 先给分割条与工具栏撤销/重做按钮机会，未命中再走原 input 分派
            if !interaction::on_lbutton_down(hwnd, x, y) {
                input::on_lbutton_down(hwnd, x, y);
            }
            0
        }
        WM_LBUTTONUP => {
            // 分割条拖动结束由 interaction 处理，否则保持原 input 分派
            if !interaction::on_lbutton_up(hwnd) {
                input::on_lbutton_up(hwnd);
            }
            0
        }
        WM_CAPTURECHANGED => {
            // 捕获被系统或其他窗口夺走：复位分割条拖动状态（及列表滚动条拖动）
            interaction::on_capture_changed(hwnd);
            0
        }
        WM_SETCURSOR => {
            // 分割条命中带与拖动中显示左右拉伸光标；其余交给默认处理
            if let Some(r) = interaction::on_setcursor(hwnd, lparam) {
                return r;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_RBUTTONUP => {
            let x = (lparam & 0xFFFF) as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            input::on_rbutton_up(hwnd, x, y);
            0
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam >> 16) & 0xFFFF) as i16 as i32;
            let mut pt = POINT { x: (lparam & 0xFFFF) as i16 as i32, y: ((lparam >> 16) & 0xFFFF) as i16 as i32 };
            ScreenToClient(hwnd, &mut pt);
            input::on_mouse_wheel(hwnd, pt.x, pt.y, delta);
            0
        }
        WM_KEYDOWN => {
            let vk = wparam as u32;
            if model::prompt_open() {
                // 模态输入浮层打开：Esc 取消（回车由输入子控件子类化处理）
                if vk == 0x1B {
                    ui::finish_prompt(hwnd, false, String::new());
                    return 0;
                }
            }
            let ctrl = (GetKeyState(VK_CONTROL as i32) as u32 & 0x8000) != 0;
            let shift = (GetKeyState(VK_SHIFT as i32) as u32 & 0x8000) != 0;
            if !model::prompt_open() && richedit::paste_shortcut(vk, ctrl, shift) {
                let editor = input::with_state(hwnd, |st| {
                    (!st.about_open && !st.settings_open).then_some(st.body_hwnd)
                }).flatten();
                if let Some(body) = editor.filter(|&h| IsWindowVisible(h) != 0) {
                    windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus(body);
                    SendMessageW(body, WM_KEYDOWN, wparam, lparam);
                    return 0;
                }
            }
            if input::on_keydown(hwnd, vk, ctrl, shift) {
                return 0;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_DROPFILES => {
            // 文件拖入主窗：仅全为图片时保存并插入 Markdown 引用
            images::on_drop_files(hwnd, wparam as windows_sys::Win32::UI::Shell::HDROP);
            0
        }
        WM_TIMER => {
            ui::on_timer(hwnd, wparam & 0xFFFF);
            0
        }
        m if m == model::WM_APP_OPEN_REQ => {
            // 取出全部待处理请求，在状态借用之外逐个处理
            let reqs: Vec<OpenRequest> = match PENDING.lock() {
                Ok(mut q) => q.drain(..).collect(),
                Err(_) => Vec::new(),
            };
            for req in reqs {
                ui::process_open_request(hwnd, req);
            }
            0
        }
        m if m == model::WM_PREVIEW_TASK => {
            ui::on_preview_task(hwnd, wparam, lparam != 0);
            0
        }
        m if m == model::WM_PREVIEW_SCROLL => {
            ui::on_preview_scroll(hwnd, wparam);
            0
        }
        m if m == crate::shared::WM_CHANGED => {
            if let Some(id) = crate::shared::take_change(wparam) {
                ui::on_shared_changed(hwnd, id);
            }
            0
        }
        crate::shared::WM_CONFIG_CHANGED => {
            ui::on_config_changed(hwnd);
            0
        }
        crate::shared::WM_QUERY_EXIT => {
            if ui::on_query_exit(hwnd) {
                1
            } else {
                0
            }
        }
        crate::shared::WM_FORCE_DESTROY => {
            // 退出前同样记录会话（进程内），并销毁主窗
            ui::save_session(hwnd);
            DestroyWindow(hwnd);
            0
        }
        WM_CLOSE => {
            // 关闭按钮行为：面板/提示优先关闭；否则按“关闭到托盘”配置隐藏或请求退出
            let (panel_open, close_to_tray) = input::with_state(hwnd, |st| {
                (st.settings_open || st.about_open || st.prompt, st.config.close_to_tray)
            })
            .unwrap_or((false, false));
            if panel_open {
                input::with_state(hwnd, |st| {
                    settings::close(st);
                    st.about_open = false;
                });
                ui::relayout(hwnd);
                return 0;
            }
            // 未保存草稿保护：保存失败/冲突、或自动保存关闭时保留主窗实例（关闭到托盘仅隐藏），
            // 只有无未保存草稿时才销毁主窗释放编辑器与索引。
            if !ui::confirm_leave_for_close(hwnd, close_to_tray) {
                return 0;
            }
            if close_to_tray {
                // 无未保存草稿：保存会话并销毁主窗，托盘再次唤起时重建并从会话恢复
                ui::save_session(hwnd);
                DestroyWindow(hwnd);
                0
            } else {
                crate::shared::quit();
                0
            }
        }
        WM_DESTROY => {
            crate::shared::unregister(hwnd);
            EXISTING.store(0, Ordering::SeqCst);
            if let Ok(mut q) = PENDING.lock() {
                q.clear();
            }
            0
        }
        WM_NCDESTROY => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut MainState;
            if !ptr.is_null() {
                let _ = Box::from_raw(ptr);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        _ => {
            let _ = (HWND_TOP, GetClientRect);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    }
}
