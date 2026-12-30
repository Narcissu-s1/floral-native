//! 预览子窗口的 Win32 外壳：窗口创建、消息处理、滚动状态与对外接口。
//!
//! 公开接口：
//! - `create(parent)`：创建可滚动的预览子窗口（`WS_CHILD | WS_VISIBLE`）。
//! - `set_content(hwnd, text, base_dir, font_size, dark, allow_html)`：设置正文。
//! - `scroll_to(hwnd, offset)`：按源文 UTF-8 字节滚动到对应块。
//!
//! 重入约定：窗口状态放在 `Box<RefCell<WindowState>>` 中，经
//! `SetWindowLongPtrW(GWLP_USERDATA)` 关联。窗口过程中，凡是可能触发重入或同步回调的操作
//! （`SendMessageW` 到父窗、`SetFocus`、`SetTimer`、剪贴板调用等）都在 `RefCell` 可变借用
//! 释放之后执行；若同步重入时状态正被借用，`try_borrow_mut` 会安全跳过本次更新。

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::Foundation::{GlobalFree, HANDLE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, InvalidateRect, UpdateWindow,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetClientRect, GetWindowLongPtrW, KillTimer,
    LoadCursorW, SetCursor, IDC_HAND, PostMessageW, RegisterClassExW, SendMessageW, SetTimer, SetWindowLongPtrW,
    CS_DBLCLKS, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, IDC_ARROW, SB_BOTTOM, SB_ENDSCROLL,
    SB_LINEDOWN, SB_LINEUP, SB_PAGEDOWN, SB_PAGEUP, SB_THUMBPOSITION, SB_THUMBTRACK, SB_TOP,
    SW_SHOWNORMAL, WM_APP,
    WM_CAPTURECHANGED, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCDESTROY, WM_PAINT, WM_SETFOCUS, WM_SIZE, WM_TIMER,
    WM_VSCROLL, WNDCLASSEXW, WS_CHILD, WS_EX_CONTROLPARENT, WS_TABSTOP, WS_VISIBLE,
};

use super::bg;
use super::doc::PreviewState;
use super::{PREVIEW_CLASS, WM_APP_PREVIEW_SCROLL, WM_APP_PREVIEW_TASK};

/// 内部消息：跨线程投递 `set_content`（lParam 为 `*mut SetContentPayload`）。
const WM_PREVIEW_SET_CONTENT: u32 = WM_APP + 50;
/// 内部消息：`scroll_to`（wParam 为源文字节偏移）。
const WM_PREVIEW_SCROLL_TO: u32 = WM_APP + 51;
/// 定时器 ID：清除“已复制”按钮反馈。
const TIMER_COPY_RESET: usize = 1;

/// `set_content` 的堆上参数包。
struct SetContentPayload {
    text: String,
    base_dir: PathBuf,
    font_size: u32,
    dark: bool,
    allow_html: bool,
}

/// 每个预览窗口的状态。
struct WindowState {
    /// 父窗口（用于发送 `WM_APP+40` / `WM_APP+41`）。
    parent: HWND,
    /// 文档状态：源文、排版结果、主题、滚动位置等。
    preview: PreviewState,
    /// 滚轮累计量（触控板会发送小于 120 的增量）。
    wheel_accum: i32,
    /// 上次向父窗回报的可见块起点（避免重复发送相同锚点）。
    last_reported_scroll: Option<usize>,
}

/// 窗口句柄旁保存的状态指针类型。
type StatePtr = *mut RefCell<WindowState>;

// ---------------------------------------------------------------------------
// 对外安全函数
// ---------------------------------------------------------------------------

/// 创建预览子窗口，失败返回 `std::ptr::null_mut()`。
///
/// 必须在 UI 线程调用；`parent` 应为一个已创建的父窗口 HWND。
pub fn create(parent: HWND) -> HWND {
    if parent.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        ensure_class_registered();
        let hinstance = GetModuleHandleW(std::ptr::null());
        let class_name = wide(PREVIEW_CLASS);
        let hwnd = CreateWindowExW(
            WS_EX_CONTROLPARENT,
            class_name.as_ptr(),
            std::ptr::null(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | windows_sys::Win32::UI::WindowsAndMessaging::WS_CLIPSIBLINGS,
            0,
            0,
            100,
            100,
            parent,
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return std::ptr::null_mut();
        }
        let cell: *mut RefCell<WindowState> = Box::into_raw(Box::new(RefCell::new(WindowState {
            parent,
            preview: PreviewState::new(),
            wheel_accum: 0,
            last_reported_scroll: None,
        })));
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, cell as isize);
        // 初始化视口尺寸与 DPI
        let mut rc: RECT = std::mem::zeroed();
        GetClientRect(hwnd, &mut rc);
        if let Ok(mut st) = (*cell).try_borrow_mut() {
            st.preview.hwnd = hwnd;
            st.preview.dpi = GetDpiForWindow(hwnd).max(96);
            st.preview.viewport_w = (rc.right - rc.left).max(1);
            st.preview.viewport_h = (rc.bottom - rc.top).max(1);
            // 注册后台排版令牌；失败（0）时预览只走同步排版，功能不受影响
            let token = bg::register(bg::Owner::Preview(hwnd as isize));
            st.preview.attach_background(token);
        }
        hwnd
    }
}

/// 设置预览内容并重新排版。
///
/// - `text`：Markdown 原文；
/// - `base_dir`：图片基目录（相对图片路径在此目录下解析）；
/// - `font_size`：正文字号（逻辑像素，96 DPI 下的 px 值，原版默认 14）；
/// - `dark`：是否深色主题；
/// - `allow_html`：是否渲染安全 HTML 子集（`<details>/<summary>`、`<mark>`、`<font>` 等）。
///
/// 可从任意线程调用：通过 `SendMessageW` 把工作同步投递到窗口所属 UI 线程。
pub fn set_content(
    hwnd: HWND,
    text: &str,
    base_dir: &std::path::Path,
    font_size: u32,
    dark: bool,
    allow_html: bool,
) {
    if hwnd.is_null() {
        return;
    }
    let payload = Box::new(SetContentPayload {
        text: text.to_string(),
        base_dir: base_dir.to_path_buf(),
        font_size,
        dark,
        allow_html,
    });
    let ptr = Box::into_raw(payload) as isize;
    unsafe {
        SendMessageW(hwnd, WM_PREVIEW_SET_CONTENT, 0, ptr);
    }
}

/// 把预览滚动到源文 UTF-8 字节位置 `offset` 对应的块。
///
/// 同线程直接调用窗口过程；其他线程通过 `SendMessageW` 同步投递。
/// 程序定位不会向父窗发送 `WM_APP+41`。
pub fn scroll_to(hwnd: HWND, offset: usize) {
    if hwnd.is_null() {
        return;
    }
    unsafe {
        SendMessageW(hwnd, WM_PREVIEW_SCROLL_TO, offset, 0);
    }
}

// ---------------------------------------------------------------------------
// 窗口类注册与状态辅助
// ---------------------------------------------------------------------------

/// 全局只注册一次的窗口类。
fn ensure_class_registered() {
    static REGISTERED: AtomicBool = AtomicBool::new(false);
    if REGISTERED.load(Ordering::Acquire) {
        return;
    }
    unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let class_name = wide(PREVIEW_CLASS);
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
            lpfnWndProc: Some(preview_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: std::ptr::null_mut(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            // 背景由 WM_PAINT 双缓冲完整绘制，禁止系统擦除避免闪烁
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        RegisterClassExW(&wc);
        REGISTERED.store(true, Ordering::Release);
    }
}

/// 把 UTF-8 字符串转为以 0 结尾的 UTF-16 向量。
pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 取窗口关联的状态指针；窗口销毁后返回 null。
fn state_ptr(hwnd: HWND) -> StatePtr {
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as StatePtr }
}

/// 在状态存在且未被重入借用时执行一段逻辑并取得返回值；否则返回 None。
fn with_state<R>(hwnd: HWND, f: impl FnOnce(&mut WindowState) -> R) -> Option<R> {
    let ptr = state_ptr(hwnd);
    if ptr.is_null() {
        return None;
    }
    let cell = unsafe { &*ptr };
    let mut st = cell.try_borrow_mut().ok()?;
    Some(f(&mut st))
}

// ---------------------------------------------------------------------------
// 滚动
// ---------------------------------------------------------------------------

/// 主窗在独立窄栏绘制滑块。始终读取实际文档高度，不改变预览客户区宽度。
pub(crate) fn scroll_range(hwnd: HWND) -> Option<(i32, i32, i32)> {
    with_state(hwnd, |st| (st.preview.scroll_y, st.preview.max_scroll(), st.preview.viewport_h))
}

/// 拖动与滚轮共用滚动位置和锚点回报，长文不经过 16 位的消息参数。
pub(crate) fn scroll_pixels(hwnd: HWND, y: i32) {
    let offset = with_state(hwnd, |st| {
        set_scroll_y(st, y as isize);
        st.preview.visible_block_offset()
    });
    dispatch_user_scroll(hwnd, offset.flatten());
}

fn sync_scrollbar(st: &WindowState) {
    use crate::library::scrollbar;
    scrollbar::refresh(st.parent, scrollbar::PREVIEW);
}

/// 设置滚动位置并只重绘窗口（供用户滚动与程序定位共用）。
fn set_scroll_y(st: &mut WindowState, y: isize) {
    let max = st.preview.max_scroll() as isize;
    let clamped = y.clamp(0, max.max(0)) as i32;
    if clamped == st.preview.scroll_y {
        return;
    }
    st.preview.scroll_y = clamped;
    sync_scrollbar(st);
    let hwnd = st.preview.hwnd;
    unsafe {
        let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
    }
}

/// 程序定位：把预览滚动到源文字节 `offset` 所在的块。
fn scroll_to_offset(st: &mut WindowState, offset: usize) {
    if st.preview.doc.is_none() {
        return;
    }
    let target = if offset > 0 && offset >= st.preview.text.len() {
        st.preview.max_scroll() as isize
    } else {
        st.preview.target_scroll_for(offset)
    };
    st.preview.programmatic_anchor = Some(offset);
    st.last_reported_scroll = None;
    // 只标记脏区。同步调用 UpdateWindow 会在仍持有可变借用时重入 WM_PAINT。
    set_scroll_y(st, target);
}

/// 用户滚动后向父窗回报可见首块的源文起点；与上次相同则不重复发送。
///
/// 必须在窗口状态的可变借用释放之后调用，保证 `PostMessageW` 不携带借用。
fn report_scroll(parent: HWND, offset: usize) {
    if parent.is_null() {
        return;
    }
    unsafe {
        let _ = PostMessageW(parent, WM_APP_PREVIEW_SCROLL, offset, 0);
    }
}

/// 记录并派发一次用户滚动锚点：先去重，再 PostMessage 给父窗。
fn dispatch_user_scroll(hwnd: HWND, offset: Option<usize>) {
    let Some(offset) = offset else {
        return;
    };
    let update = with_state(hwnd, |st| {
        let offset = if st.preview.scroll_y > 0 && st.preview.scroll_y == st.preview.max_scroll() {
            st.preview.text.len()
        } else {
            offset
        };
        if st.last_reported_scroll == Some(offset) {
            return None;
        }
        st.last_reported_scroll = Some(offset);
        Some((st.parent, offset))
    });
    if let Some(Some((parent, offset))) = update {
        report_scroll(parent, offset);
    }
}

// ---------------------------------------------------------------------------
// 窗口过程
// ---------------------------------------------------------------------------

/// 后台排版完成通知（由 `bg.rs` 的通知窗口在 UI 线程调用；`token` 为窗口令牌）。
///
/// 只在本窗口状态空闲时应用结果；若同步重入正借用状态，则重新投递消息稍后处理。
/// 返回是否已处理（无需应用时也视为已处理，避免过期结果反复重投）。
pub(crate) fn on_layout_done(token: usize) {
    let hwnd = match bg::owner(token) {
        Some(bg::Owner::Preview(raw)) => raw as HWND,
        Some(bg::Owner::Tile(raw)) => {
            // 由磁贴自己的重绘周期接收结果，不读取主预览窗口的私有指针。
            unsafe { InvalidateRect(raw as HWND, std::ptr::null(), 0); }
            return;
        }
        None => return,
    };
    let ptr = state_ptr(hwnd);
    if ptr.is_null() {
        return;
    }
    let cell = unsafe { &*ptr };
    let Ok(mut st) = cell.try_borrow_mut() else {
        // 状态正被同步重入借用：重新投递，等本次消息处理结束后再取结果
        bg::repost(token);
        return;
    };
    if !st.preview.apply_background_result() {
        return;
    }
    sync_scrollbar(&mut st);
    // 状态借用已释放后再请求重绘
    drop(st);
    unsafe {
        let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
    }
}

/// 预览子窗口过程。
pub(crate) unsafe extern "system" fn preview_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCDESTROY => {
            // 窗口销毁：先释放 GDI 资源，再释放状态对象
            let ptr = state_ptr(hwnd);
            if !ptr.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                let cell = Box::from_raw(ptr);
                {
                    let borrowed = cell.try_borrow_mut();
                    if let Ok(mut st) = borrowed {
                        st.preview.dispose(hwnd);
                    }
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_SIZE => {
            let w = (lparam & 0xFFFF) as i32;
            let h = ((lparam >> 16) & 0xFFFF) as i32;
            with_state(hwnd, |st| {
                st.preview.resize(hwnd, w, h);
                sync_scrollbar(st);
                let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
            });
            0
        }
        WM_ERASEBKGND => {
            // 由双缓冲绘制覆盖整个客户区
            1
        }
        WM_PAINT => {
            let mut ps = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            if !hdc.is_null() {
                let painted = with_state(hwnd, |st| {
                    super::render::paint(&st.preview, hdc, &ps.rcPaint);
                });
                EndPaint(hwnd, &ps);
                // 同步消息重入时保留上一帧。待外层释放排版状态后再绘制失效区域。
                if painted.is_none() && !state_ptr(hwnd).is_null() {
                    InvalidateRect(hwnd, &ps.rcPaint, 0);
                }
            }
            0
        }
        WM_VSCROLL => {
            handle_vscroll(hwnd, wparam);
            0
        }
        WM_MOUSEWHEEL => {
            handle_wheel(hwnd, wparam);
            0
        }
        WM_KEYDOWN => {
            // 分栏中点击预览后，粘贴仍写入左侧光标处。主窗负责检查正文是否可见。
            use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_SHIFT};
            if crate::library::richedit::paste_shortcut(
                wparam as u32,
                GetKeyState(VK_CONTROL as i32) < 0,
                GetKeyState(VK_SHIFT as i32) < 0,
            ) {
                let parent = windows_sys::Win32::UI::WindowsAndMessaging::GetParent(hwnd);
                SendMessageW(parent, WM_KEYDOWN, wparam, lparam);
                return 0;
            }
            handle_keydown(hwnd, wparam);
            0
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            // 先让子窗口获得键盘焦点（可能同步发送 WM_SETFOCUS，放在借用之外）
            SetFocus(hwnd);
            handle_click(hwnd, lparam);
            0
        }
        WM_LBUTTONUP | WM_CAPTURECHANGED => 0,
        WM_MOUSEMOVE => {
            // 自绘控件与链接共享指针反馈。
            let x = (lparam & 0xFFFF) as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            let changed = with_state(hwnd, |st| {
                let hover = st.preview.hit_copy(x, y);
                let pointer = hover.is_some() || st.preview.hit_test(x, y).is_some();
                SetCursor(LoadCursorW(std::ptr::null_mut(), if pointer { IDC_HAND } else { IDC_ARROW }));
                if hover != st.preview.hover_copy {
                    st.preview.hover_copy = hover;
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false);
            if changed {
                let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_SETFOCUS => {
            let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        m if m == WM_TIMER => {
            if wparam == TIMER_COPY_RESET {
                KillTimer(hwnd, TIMER_COPY_RESET);
                with_state(hwnd, |st| {
                    st.preview.copied_index = None;
                    st.preview.copied_at = None;
                });
                let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        m if m == WM_PREVIEW_SET_CONTENT => {
            let ptr = lparam as *mut SetContentPayload;
            if !ptr.is_null() {
                let payload = Box::from_raw(ptr);
                with_state(hwnd, |st| {
                    st.preview.hwnd = hwnd;
                    st.preview.set_content(
                        hwnd,
                        payload.text,
                        payload.base_dir,
                        payload.font_size,
                        payload.dark,
                        payload.allow_html,
                    );
                    st.last_reported_scroll = None;
                    sync_scrollbar(st);
                    let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
                });
            }
            0
        }
        m if m == WM_PREVIEW_SCROLL_TO => {
            with_state(hwnd, |st| {
                scroll_to_offset(st, wparam);
            });
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

// ---------------------------------------------------------------------------
// 消息处理
// ---------------------------------------------------------------------------

/// 处理竖向滚动条消息（用户拖动/点击滚动条、键盘滚屏等）。
fn handle_vscroll(hwnd: HWND, wparam: WPARAM) {
    let code = (wparam & 0xFFFF) as i32;
    let outcome: Option<Option<usize>> = with_state(hwnd, |st| {
        let cur = st.preview.scroll_y as isize;
        let line = st.preview.line_step();
        let page = (st.preview.viewport_h as isize) - line;
        let page = if page > line { page } else { line };
        let target = match code {
            SB_LINEUP => cur - line,
            SB_LINEDOWN => cur + line,
            SB_PAGEUP => cur - page,
            SB_PAGEDOWN => cur + page,
            SB_TOP => 0,
            SB_BOTTOM => st.preview.max_scroll() as isize,
            SB_THUMBTRACK | SB_THUMBPOSITION => ((wparam >> 16) & 0xFFFF) as isize,
            SB_ENDSCROLL => return None,
            _ => return None,
        };
        set_scroll_y(st, target);
        st.preview.visible_block_offset()
    });
    if let Some(offset) = outcome {
        dispatch_user_scroll(hwnd, offset);
    }
}

/// 处理滚轮消息：每 120 单位滚动 3 行。
fn handle_wheel(hwnd: HWND, wparam: WPARAM) {
    let delta = ((wparam >> 16) & 0xFFFF) as i16 as i32;
    let outcome: Option<Option<usize>> = with_state(hwnd, |st| {
        st.wheel_accum += delta;
        let steps = st.wheel_accum / 120;
        if steps == 0 {
            return None;
        }
        st.wheel_accum -= steps * 120;
        let line = st.preview.line_step();
        let cur = st.preview.scroll_y as isize;
        set_scroll_y(st, cur - steps as isize * line * 3);
        st.preview.visible_block_offset()
    });
    if let Some(offset) = outcome {
        dispatch_user_scroll(hwnd, offset);
    }
}

/// 处理键盘翻页：PageUp/PageDown/Home/End/上下方向键。
fn handle_keydown(hwnd: HWND, wparam: WPARAM) {
    let outcome: Option<Option<usize>> = with_state(hwnd, |st| {
        let target = st.preview.key_target(wparam as u16)?;
        set_scroll_y(st, target);
        st.preview.visible_block_offset()
    });
    if let Some(offset) = outcome {
        dispatch_user_scroll(hwnd, offset);
    }
}

/// 点击命中的动作（在释放窗口状态借用后执行）。
enum ClickAction {
    Anchor(usize),
    Task {
        parent: HWND,
        offset: usize,
        desired: bool,
    },
    Link(String),
    Copy {
        index: usize,
        text: String,
    },
}

/// 处理鼠标左键按下：复制按钮、任务复选框、链接。
///
/// 状态更新与可能重入的系统调用（`SendMessageW`、剪贴板、`ShellExecuteW`）严格分离：
/// 第一阶段在 `with_state` 内只收集动作，第二阶段在借用释放后执行动作。
fn handle_click(hwnd: HWND, lparam: LPARAM) {
    let x = (lparam & 0xFFFF) as i16 as i32;
    let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
    let action = with_state(hwnd, |st| {
        // 复制按钮优先：它位于代码块右上角，不与其他命中区重叠
        if let Some(index) = st.preview.hit_copy(x, y) {
            let text = st.preview.code_text(index).map(str::to_string);
            return match text {
                Some(text) => Some(ClickAction::Copy { index, text }),
                None => None,
            };
        }
        match st.preview.hit_test(x, y) {
            Some(super::doc::Hit::Task { offset, checked }) => {
                let desired = !checked;
                // 先本地切换（仅改源文一个字节），父窗校验后会以权威内容覆盖
                st.preview.toggle_task_local(offset, desired);
                sync_scrollbar(st);
                Some(ClickAction::Task {
                    parent: st.parent,
                    offset,
                    desired,
                })
            }
            Some(super::doc::Hit::Link(url)) => Some(ClickAction::Link(url)),
            Some(super::doc::Hit::Navigate(action)) => {
                st.preview.navigate(action);
                sync_scrollbar(st);
                unsafe { InvalidateRect(hwnd, std::ptr::null(), 0); }
                if let super::doc::Navigation::Anchor(offset) = action {
                    return Some(ClickAction::Anchor(offset));
                }
                None
            }
            None => None,
        }
    })
    .flatten();
    let Some(action) = action else {
        return;
    };
    match action {
        ClickAction::Task {
            parent,
            offset,
            desired,
        } => {
            // 借用已释放：同步通知父窗（父窗校验当前版本与字符后再修改）
            unsafe {
                let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
                SendMessageW(parent, WM_APP_PREVIEW_TASK, offset, desired as LPARAM);
            }
        }
        ClickAction::Anchor(offset) => dispatch_user_scroll(hwnd, Some(offset)),
        ClickAction::Link(url) => {
            open_link(&url);
        }
        ClickAction::Copy { index, text } => {
            // 实际写入 Unicode 剪贴板；仅在成功后显示“已复制”并启动复位计时
            if write_clipboard_unicode(hwnd, &text) {
                with_state(hwnd, |st| {
                    st.preview.copied_index = Some(index);
                    st.preview.copied_at = Some(std::time::Instant::now());
                });
                unsafe {
                    SetTimer(hwnd, TIMER_COPY_RESET, 1600, None);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                    // 立即重绘“已复制”状态
                    UpdateWindow(hwnd);
                }
            }
            // 失败时不显示“已复制”（保持原按钮文案），避免误导
        }
    }
}

/// 把一段文本以 `CF_UNICODETEXT` 写入系统剪贴板。返回是否成功。
///
/// - 剪贴板可能被其他程序短暂占用，`OpenClipboard` 最多重试 5 次（每次间隔 10 毫秒）；
/// - 使用 `GlobalAlloc(GMEM_MOVEABLE)` 分配 UTF-16（含结尾 0）内存块；
/// - 只有 `SetClipboardData` 成功后所有权才归系统，失败时自行 `GlobalFree`；
/// - 任何路径都确保 `CloseClipboard`。
pub(super) fn write_clipboard_unicode(hwnd: HWND, text: &str) -> bool {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = wide.len() * std::mem::size_of::<u16>();
    unsafe {
        if !crate::library::richedit::open_clipboard(hwnd) {
            return false;
        }
        let mut ok = false;
        if EmptyClipboard() != 0 {
            let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes);
            if !hmem.is_null() {
                let dst = GlobalLock(hmem);
                if !dst.is_null() {
                    std::ptr::copy_nonoverlapping(
                        wide.as_ptr() as *const u8,
                        dst as *mut u8,
                        bytes,
                    );
                    GlobalUnlock(hmem);
                    // SetClipboardData 成功后内存归系统所有，不能再释放
                    if !SetClipboardData(CF_UNICODETEXT as u32, hmem as HANDLE).is_null() {
                        ok = true;
                    } else {
                        GlobalFree(hmem);
                    }
                } else {
                    GlobalFree(hmem);
                }
            }
        }
        CloseClipboard();
        ok
    }
}

/// 打开链接：仅允许 http/https，使用系统默认浏览器（`ShellExecuteW open`）。
pub(super) fn open_link(url: &str) {
    let trimmed = url.trim();
    if !super::web_link(trimmed) {
        return;
    }
    let verb = wide("open");
    let target = wide(trimmed);
    unsafe {
        let _ = ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}
