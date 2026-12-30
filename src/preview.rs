//! 原生 Markdown 预览子窗口。
//!
//! 公开接口：
//! - `create(parent: HWND) -> HWND`：创建可滚动的预览子窗口。
//! - `set_content(hwnd, text, base_dir, font_size, dark, allow_html)`：设置正文并重新排版。
//! - `scroll_to(hwnd, offset: usize)`：把预览滚动到源文 UTF-8 字节位置对应的块。
//!
//! 交互约定：
//! - 用户点击任务复选框时，向父窗同步发送 `WM_APP + 40`，wParam 为源文 `[` 字节位置，
//!   lParam 为期望的选中状态（1 选中 / 0 取消）。
//! - 用户滚动时向父窗发送 `WM_APP + 41`，wParam 为当前可见块在源文中的起始字节。
//!   程序调用 `scroll_to` 引起的滚动不会回发该消息。

#![allow(dead_code)]

mod bg;
mod block;
mod doc;
mod html;
mod layout;
mod math;
mod render;
#[cfg(test)]
mod tests;
mod window;
pub(crate) mod tile;

pub(crate) use window::{scroll_pixels, scroll_range};
pub use window::{create, scroll_to, set_content};

/// 任务复选框点击通知（父窗：wParam = `[` 字节偏移，lParam = 期望选中 1/0）。
pub(crate) const WM_APP_PREVIEW_TASK: u32 =
    windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 40;
/// 用户滚动通知（父窗：wParam = 可见块起点字节偏移）。
pub(crate) const WM_APP_PREVIEW_SCROLL: u32 =
    windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 41;

/// 窗口类名（UTF-16，含结尾 0）。
pub(crate) const PREVIEW_CLASS: &str = "FloralNativePreview";

pub(super) fn web_link(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    (lower.starts_with("https://") || lower.starts_with("http://"))
        && !url.chars().any(char::is_control)
}
