//! 磁贴只复用 Markdown 的文档排版与绘制，不创建任何预览子窗口。
//! 排版、点击、滚动共用同一视口，标题、关闭键和外边缘不属于正文。
use super::{
    bg,
    doc::{Hit, PreviewState},
    render, window,
};
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::{IntersectClipRect, RestoreDC, SaveDC, SetWindowOrgEx, HDC};

pub struct TileDocument {
    state: PreviewState,
    bounds: RECT,
}

#[derive(PartialEq, Eq)]
pub enum Action {
    Task(usize, bool),
    Link(String),
    Navigate(super::doc::Navigation),
    Copy(usize),
}

impl TileDocument {
    pub fn new(hwnd: HWND) -> Self {
        let mut state = PreviewState::new();
        state.tile = true;
        state.attach_background(bg::register(bg::Owner::Tile(hwnd as isize)));
        Self {
            state,
            bounds: RECT::default(),
        }
    }

    pub fn set_content(&mut self, hwnd: HWND, text: String, font_size: u32, dark: bool) {
        let dir = crate::shared::store().data_dir().to_owned();
        self.state.set_content(hwnd, text, dir, font_size, dark, false);
    }

    pub fn resize(&mut self, hwnd: HWND, bounds: RECT) {
        self.bounds = bounds;
        self.state
            .resize(hwnd, bounds.right - bounds.left, bounds.bottom - bounds.top);
    }

    pub fn paint(&mut self, dc: HDC, follow_end: &mut bool) {
        self.state.apply_background_result();
        if *follow_end && self.state.is_current() {
            self.state.scroll_y = self.state.max_scroll();
            *follow_end = false;
        }
        let Some(doc) = self.state.doc.as_ref() else {
            return;
        };
        let rect = self.bounds;
        let y = self.state.scroll_y;
        unsafe {
            let saved = SaveDC(dc);
            if saved == 0 {
                return;
            }
            IntersectClipRect(dc, rect.left, rect.top, rect.right, rect.bottom);
            SetWindowOrgEx(dc, -rect.left, y - rect.top, std::ptr::null_mut());
            render::draw_doc(&self.state, doc, dc, y, y + self.state.viewport_h + 1);
            RestoreDC(dc, saved);
        }
    }

    fn scroll_to(&mut self, target: isize) -> bool {
        let old = self.state.scroll_y;
        self.state.scroll_y = target.clamp(0, self.state.max_scroll() as isize) as i32;
        old != self.state.scroll_y
    }

    pub fn scroll_key(&mut self, key: u16) -> bool {
        self.state
            .key_target(key)
            .is_some_and(|target| self.scroll_to(target))
    }

    pub fn scroll(&mut self, lines: i32) -> bool {
        self.scroll_to(self.state.scroll_y as isize + lines as isize * self.state.line_step())
    }

    pub fn action(&self, x: i32, y: i32) -> Option<Action> {
        let r = self.bounds;
        if x < r.left || x >= r.right || y < r.top || y >= r.bottom {
            return None;
        }
        let (x, y) = (x - r.left, y - r.top);
        if let Some(i) = self.state.hit_copy(x, y) {
            return Some(Action::Copy(i));
        }
        match self.state.hit_test(x, y)? {
            Hit::Task { offset, checked } => Some(Action::Task(offset, !checked)),
            Hit::Link(url) => Some(Action::Link(url)),
            Hit::Navigate(action) => Some(Action::Navigate(action)),
        }
    }

    pub fn navigate(&mut self, action: super::doc::Navigation) {
        self.state.navigate(action);
    }

    pub fn copied(&mut self, index: usize) {
        self.state.copied_index = Some(index);
        self.state.copied_at = Some(std::time::Instant::now());
    }

    pub fn code(&self, index: usize) -> Option<String> {
        self.state.code_text(index).map(str::to_owned)
    }
}

impl Drop for TileDocument {
    fn drop(&mut self) {
        self.state.dispose(self.state.hwnd);
    }
}

pub fn open_link(url: &str) {
    window::open_link(url);
}
pub fn copy(hwnd: HWND, text: &str) -> bool {
    window::write_clipboard_unicode(hwnd, text)
}
