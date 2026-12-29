//! 快记与钉屏模块。
//!
//! 对外公开接口：
//! - `pub fn open(note_id: Option<String>, pinned: bool) -> HWND`
//!   - `None, false`：新建空白快记；
//!   - `Some(id), false`：打开指定笔记的快记（同笔记已开则唤起）；
//!   - `Some(id), true`：按笔记 ID 独立开关钉屏磁贴（已开则关闭并返回 null）。
//!
//! 模块划分：
//! - `state`：窗口状态表、主题配色、磁贴调色、布局度量；
//! - `paint`：全部自绘（纸色工具窗、页签、图标按钮、打开面板、磁贴与角标）；
//! - `model`：装载、保存（乐观并发）、自动保存、复制、列表过滤等业务逻辑；
//! - `window`：建窗、子控件、消息分派、形态切换、跨窗变更与关闭保护；
//! - `input`：子控件子类化（键盘 / Tab 缩进 / 图片粘贴 / 拖放）、命中测试、悬停、右键菜单。

mod dock;
mod input;
pub(crate) mod menu;
mod model;
mod paint;
mod state;
mod window;

use windows_sys::Win32::Foundation::HWND;

pub(crate) fn has_unsaved(hwnd: HWND) -> bool {
    state::get_state(hwnd, |st| st.dirty).unwrap_or(false)
}

/// 打开快记或开关钉屏磁贴，返回窗口句柄；失败返回 null。
///
/// - `note_id`：`None` 表示新建草稿；`Some(id)` 表示打开指定笔记；
/// - `pinned`：为 `true` 时按笔记 ID 独立开关对应磁贴（已存在则关闭并返回 null）。
pub fn open(note_id: Option<String>, pinned: bool) -> HWND {
    window::open(note_id, pinned)
}
