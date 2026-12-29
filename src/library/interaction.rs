//! 主窗交互补充：可拖动分栏分割条与工具栏撤销/重做。
//!
//! 由 `library.rs` 的主窗窗口过程调用，状态仍保存在 `MainState` 中：
//! - 分割条：分栏模式下位于 `Layout::divider_x` 附近的竖向命中带，
//!   拖动比例保存在 `split_ratio`（0.2~0.8），拖动中标记 `dragging_split`，
//!   并用 `SetCapture` 捕获鼠标，确保移出窗口仍能收到移动与抬起消息。
//! - 撤销/重做：工具栏 `btn_undo` / `btn_redo` 按钮，以及正文/标题焦点下的
//!   Ctrl+Z / Ctrl+Y 快捷键，统一调用 `richedit::undo` / `richedit::redo`。
//!
//! 约束：`with_state` 闭包内只修改状态，Win32 调用（SetCapture、SetCursor、
//! relayout 等）一律放在借用结束之后执行，避免重入期间持有可变引用。

use std::cell::Cell;

use windows_sys::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetFocus, ReleaseCapture, SetCapture};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetWindowRect, LoadCursorW, SetCursor, IDC_SIZEWE,
};

use super::input::{client_size, with_state};
use super::layout::Layout;
use super::model::{MainState, Selection, ViewMode};
use super::richedit;
use super::util::rect_contains;

/// 分割条命中带半宽（逻辑像素）：原版拖拽条宽约 6px，这里两侧各留 6px 命中容错，
/// 并随 DPI 缩放（`Layout::px`）。
const DIVIDER_HIT_HALF: f64 = 6.0;
/// 分割比例下限与上限（与原版 `Math.min(Math.max(ratio, 0.2), 0.8)` 一致）。
const SPLIT_MIN: f64 = 0.2;
const SPLIT_MAX: f64 = 0.8;

thread_local! {
    /// 最近一次获得焦点的 RichEdit 子控件（正文或标题）。
    /// 点击工具栏自绘按钮会先把焦点交给主窗，记录它才能在撤销/重做后准确作用回原编辑框。
    static LAST_EDITOR_FOCUS: Cell<isize> = const { Cell::new(0) };
}

/// 子控件获得焦点时记录（由 `child_subclass_proc` 在 WM_SETFOCUS 中调用）。
pub fn note_editor_focus(hwnd: HWND) {
    LAST_EDITOR_FOCUS.with(|c| c.set(hwnd as isize));
}

/// 分割条的几何信息（物理像素），供命中测试与悬停共用。
pub struct SplitBar {
    /// 编辑/预览内容区域（分割条的纵向范围，也是比例换算的宽度基准）
    pub area: RECT,
    /// 当前分割线中心 x
    pub x: i32,
    /// 命中带左右边界（含容错留白）
    pub hit_left: i32,
    pub hit_right: i32,
}

/// 计算当前布局下的分割条几何；非分栏视图（无分割条）时返回 None。
pub fn split_bar(state: &MainState, layout: &Layout) -> Option<SplitBar> {
    if state.view_mode != ViewMode::Split {
        return None;
    }
    // 内容区域：编辑区与预览区的并集（两半区之间的空白即分割条所在）
    let area = if layout.editor.left < layout.preview.left {
        RECT {
            left: layout.editor.left,
            top: layout.editor.top,
            right: layout.preview.right,
            bottom: layout.editor.bottom,
        }
    } else {
        layout.editor
    };
    let half = layout.px(DIVIDER_HIT_HALF);
    Some(SplitBar {
        area,
        x: layout.divider_x,
        hit_left: layout.divider_x - half,
        hit_right: layout.divider_x + half,
    })
}

/// 判断点 (x, y) 是否落在分割条命中带内（仅分栏模式、无浮层时有效）。
pub fn hit_split(state: &MainState, layout: &Layout, x: i32, y: i32) -> bool {
    if matches!(state.selection, super::model::Selection::None) || state.about_open || super::model::prompt_open() {
        return false;
    }
    let Some(bar) = split_bar(state, layout) else {
        return false;
    };
    x >= bar.hit_left
        && x < bar.hit_right
        && y >= bar.area.top
        && y < bar.area.bottom
}

/// 把客户区 x 坐标换算为分割比例（限制在 0.2~0.8），与原版按容器宽度取比例一致。
fn ratio_from_x(area: &RECT, x: i32) -> f64 {
    let width = (area.right - area.left).max(1);
    ((x - area.left) as f64 / width as f64).clamp(SPLIT_MIN, SPLIT_MAX)
}

/// 左键按下：依次判断是否命中工具栏撤销/重做按钮、分割条。
/// 命中分割条则开始拖动并捕获鼠标，命中按钮则直接执行对应动作。
///
/// 返回 true 表示事件已被本模块消费（主窗不再走普通 input 分派）。
pub fn on_lbutton_down(hwnd: HWND, x: i32, y: i32) -> bool {
    // 先做只读命中判断，Win32 调用放在状态借用之外
    let (split_hit, tool_hit) = with_state(hwnd, |st| {
        let (w, h) = client_size(hwnd);
        let layout = Layout::compute(st, w, h);
        let tool = hit_undo_redo(st, &layout, x, y);
        let split = tool.is_none() && !st.dragging_split && hit_split(st, &layout, x, y);
        (split, tool)
    })
    .unwrap_or((false, None));
    if let Some(action) = tool_hit {
        on_tool_action(hwnd, action);
        return true;
    }
    if !split_hit {
        return false;
    }
    // 拖动开始：比例在移动时按内容区宽度实时换算
    with_state(hwnd, |st| st.dragging_split = true);
    // 捕获鼠标：之后即使移出主窗也能收到 WM_MOUSEMOVE / WM_LBUTTONUP；
    // 捕获被别的窗口夺走时由 WM_CAPTURECHANGED 负责复位拖动状态
    unsafe {
        SetCapture(hwnd);
    }
    true
}

/// 鼠标移动：正在拖动分割条时按 x 更新比例并重排，返回 true。
/// 未拖动时返回 false，由调用方继续走原 input 的悬停分派。
pub fn on_mouse_move(hwnd: HWND, x: i32, y: i32) -> bool {
    let dragging = with_state(hwnd, |st| st.dragging_split).unwrap_or(false);
    if !dragging {
        return false;
    }
    let changed = with_state(hwnd, |st| {
        st.mouse_x = x;
        st.mouse_y = y;
        let (w, h) = client_size(hwnd);
        let layout = Layout::compute(st, w, h);
        let Some(bar) = split_bar(st, &layout) else {
            // 拖动期间视图被切走：直接结束拖动
            st.dragging_split = false;
            return true;
        };
        let ratio = ratio_from_x(&bar.area, x);
        if (st.split_ratio - ratio).abs() > f64::EPSILON {
            st.split_ratio = ratio;
            true
        } else {
            false
        }
    })
    .unwrap_or(false);
    if changed {
        // 布局随比例变化：重新摆放正文与预览子控件并重绘
        super::ui::relayout(hwnd);
    }
    true
}

/// 左键抬起：正在拖动分割条时结束拖动并释放鼠标捕获，返回 true。
/// 未拖动时返回 false，由调用方继续走原 input 的抬起处理。
pub fn on_lbutton_up(hwnd: HWND) -> bool {
    let stopped = with_state(hwnd, |st| {
        let was = st.dragging_split;
        st.dragging_split = false;
        was
    })
    .unwrap_or(false);
    if !stopped {
        return false;
    }
    unsafe {
        ReleaseCapture();
    }
    super::ui::invalidate(hwnd);
    true
}

/// 鼠标捕获丢失（WM_CAPTURECHANGED）：复位拖动状态并重绘。
pub fn on_capture_changed(hwnd: HWND) {
    let stopped = with_state(hwnd, |st| {
        let was = st.dragging_split;
        st.dragging_split = false;
        was
    })
    .unwrap_or(false);
    if stopped {
        super::ui::invalidate(hwnd);
    }
}

/// WM_SETCURSOR：分栏分割条（以及拖动中）显示左右拉伸光标，其余交给默认处理。
/// 返回 Some 表示已处理并设置光标，None 表示交回 DefWindowProc。
pub fn on_setcursor(hwnd: HWND, lparam: LPARAM) -> Option<isize> {
    let hit = (lparam & 0xFFFF) as u32;
    if hit != super::HTCLIENT {
        return None;
    }
    let mut pt = POINT { x: 0, y: 0 };
    unsafe {
        if GetCursorPos(&mut pt) == 0 {
            return None;
        }
        let mut rc: RECT = std::mem::zeroed();
        GetWindowRect(hwnd, &mut rc);
        pt.x -= rc.left;
        pt.y -= rc.top;
    }
    let over = with_state(hwnd, |st| {
        if st.dragging_split {
            return true;
        }
        let (w, h) = client_size(hwnd);
        let layout = Layout::compute(st, w, h);
        hit_split(st, &layout, pt.x, pt.y)
    })
    .unwrap_or(false);
    if !over {
        return None;
    }
    unsafe {
        let cursor = LoadCursorW(std::ptr::null_mut(), IDC_SIZEWE);
        if !cursor.is_null() {
            SetCursor(cursor);
        }
    }
    Some(1)
}

/// 工具栏上的扩展动作（撤销与重做）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolAction {
    Undo,
    Redo,
}

/// 判断点是否命中工具栏撤销/重做按钮（浮层打开时不响应）。
pub fn hit_undo_redo(state: &MainState, layout: &Layout, x: i32, y: i32) -> Option<ToolAction> {
    if matches!(state.selection, super::model::Selection::None) || state.about_open || super::model::prompt_open() {
        return None;
    }
    if rect_contains(&layout.btn_undo, x, y) {
        return Some(ToolAction::Undo);
    }
    if rect_contains(&layout.btn_redo, x, y) {
        return Some(ToolAction::Redo);
    }
    None
}

/// 点击工具栏撤销/重做按钮后的统一入口。
pub fn on_tool_action(hwnd: HWND, action: ToolAction) {
    match action {
        ToolAction::Undo => undo_focused_editor(hwnd),
        ToolAction::Redo => redo_focused_editor(hwnd),
    }
}

/// 根据当前焦点选择要执行撤销/重做的控件。
/// - 焦点在正文或标题：用自身；
/// - 焦点在搜索框：不接管，保留搜索框自带的撤销；
/// - 焦点在主窗自身（刚点击工具栏按钮）：用最近获得焦点的正文/标题，未记录时回退正文。
fn target_editor(hwnd: HWND) -> Option<HWND> {
    let (body, title, search) = with_state(hwnd, |st| (st.body_hwnd, st.title_hwnd, st.search_hwnd))
        .unwrap_or((std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()));
    let focus = unsafe { GetFocus() };
    if !focus.is_null() && focus == search {
        return None;
    }
    if !focus.is_null() && (focus == body || focus == title) {
        return Some(focus);
    }
    // 焦点已不在子控件：优先使用最近记录过的编辑控件
    let last = LAST_EDITOR_FOCUS.with(|c| c.get()) as HWND;
    if !last.is_null() && (last == body || last == title) {
        return Some(last);
    }
    if !body.is_null() {
        Some(body)
    } else if !title.is_null() {
        Some(title)
    } else {
        None
    }
}

/// 未选中任何笔记时不允许撤销/重做。
fn has_selection(hwnd: HWND) -> bool {
    with_state(hwnd, |st| !matches!(st.selection, Selection::None)).unwrap_or(false)
}

/// 撤销：对当前焦点的编辑控件执行。EM_UNDO 会同步触发 EN_CHANGE，
/// 由 on_body_changed / on_title_changed 更新状态、预览与自动保存计时器。
pub fn undo_focused_editor(hwnd: HWND) {
    if !has_selection(hwnd) {
        return;
    }
    let Some(target) = target_editor(hwnd) else {
        return;
    };
    let _ = richedit::undo(target);
    // 撤销后把焦点还给编辑控件，便于继续用键盘输入
    richedit::focus(target);
    super::ui::invalidate(hwnd);
}

/// 重做：对当前焦点的编辑控件执行。
pub fn redo_focused_editor(hwnd: HWND) {
    if !has_selection(hwnd) {
        return;
    }
    let Some(target) = target_editor(hwnd) else {
        return;
    };
    richedit::redo(target);
    richedit::focus(target);
    super::ui::invalidate(hwnd);
}
