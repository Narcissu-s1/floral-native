//! 设置抽屉内的字体列表。仅展开时保留字体名，只为屏幕上可见的样例创建字体。
use super::{FontRole, SettingControl};
use crate::library::util::{rect, rect_contains, Font};
use crate::library::{gfx, input, layout::Layout, model::MainState, richedit, ui};
use crate::locale::tr;
use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    EnumFontFamiliesExW, GetDC, ReleaseDC, DEFAULT_CHARSET, HDC, LOGFONTW, TEXTMETRICW,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows_sys::Win32::UI::Shell::SetWindowSubclass;
use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyWindow, GetDlgItem};

pub const SEARCH_ID: usize = 106;

unsafe extern "system" fn collect(font: *const LOGFONTW, _: *const TEXTMETRICW, _: u32, data: LPARAM) -> i32 {
    let face = &(*font).lfFaceName;
    let end = face.iter().position(|&c| c == 0).unwrap_or(face.len());
    // @ 前缀是竖排变体，横排笔记只列正常字族。
    if end > 0 && face[0] != b'@' as u16 {
        let names = &mut *(data as *mut Vec<String>);
        names.push(String::from_utf16_lossy(&face[..end]));
    }
    1
}

fn installed() -> Vec<String> {
    let mut names = Vec::<String>::new();
    let filter = LOGFONTW {
        lfCharSet: DEFAULT_CHARSET,
        ..Default::default()
    };
    unsafe {
        let dc = GetDC(std::ptr::null_mut());
        if !dc.is_null() {
            EnumFontFamiliesExW(dc, &filter, Some(collect), &mut names as *mut _ as isize, 0);
            ReleaseDC(std::ptr::null_mut(), dc);
        }
    }
    names.sort_by_cached_key(|s| s.to_lowercase());
    names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    names
}

pub struct Picker {
    pub role: FontRole,
    pub names: Vec<String>,
    matches: Vec<usize>,
    first: usize,
    cursor: Option<usize>,
    wheel: i32,
}

impl Picker {
    pub fn new(role: FontRole, current: &str) -> Self {
        let names = installed();
        let first = names
            .iter()
            .position(|n| n.eq_ignore_ascii_case(current))
            .unwrap_or(0);
        Self {
            role,
            first: first.saturating_sub(1),
            matches: (0..names.len()).collect(),
            names,
            cursor: None,
            wheel: 0,
        }
    }

    fn visible(l: &Layout) -> usize {
        ((l.drawer.bottom - list_top(l) - l.px(8.)) / l.px(54.)).max(1) as usize
    }

    fn limit(&self, l: &Layout) -> usize {
        self.matches.len().saturating_sub(Self::visible(l))
    }

    fn rows(&self, l: &Layout) -> impl Iterator<Item = (usize, RECT)> + '_ {
        let d = l.drawer;
        let top = list_top(l);
        let step = l.px(54.);
        let inset = l.px(12.);
        let gap = l.px(2.);
        self.matches
            .iter()
            .skip(self.first.min(self.limit(l)))
            .take(Self::visible(l))
            .enumerate()
            .map(move |(i, &id)| {
                let y = top + i as i32 * step;
                (id, rect(d.left + inset, y, d.right - inset, y + step - gap))
            })
    }

    pub fn hit(&self, l: &Layout, x: i32, y: i32) -> Option<SettingControl> {
        if rect_contains(&back(l), x, y) {
            return Some(SettingControl::FontBack);
        }
        self.rows(l)
            .find(|(_, r)| rect_contains(r, x, y))
            .map(|(id, _)| SettingControl::FontChoice(id))
    }

    pub fn scroll(&mut self, l: &Layout, delta: i32) -> bool {
        self.wheel += delta;
        let steps = self.wheel / 120;
        self.wheel %= 120;
        let max = self.limit(l);
        let old = self.first.min(max);
        self.first = (old as i32 - steps * 3).clamp(0, max as i32) as usize;
        self.cursor = None;
        old != self.first
    }
}

fn list_top(l: &Layout) -> i32 {
    l.drawer.top + l.px(128.)
}

fn back(l: &Layout) -> RECT {
    let d = l.drawer;
    rect(
        d.left + l.px(10.),
        d.top + l.px(6.),
        d.left + l.px(42.),
        d.top + l.px(38.),
    )
}

fn search(l: &Layout) -> RECT {
    let d = l.drawer;
    rect(
        d.left + l.px(16.),
        d.top + l.px(58.),
        d.right - l.px(16.),
        d.top + l.px(92.),
    )
}

fn search_bg(dark: bool) -> u32 {
    if dark {
        0x302e2b
    } else {
        0xf3efe7
    }
}

/// 搜索使用独立的单行 RichEdit，支持中文输入法，避免改变左栏的笔记筛选。
pub fn place(hwnd: HWND, l: &Layout, show: bool, dark: bool, ink: u32) {
    unsafe {
        let mut edit = GetDlgItem(hwnd, SEARCH_ID as i32);
        if !show {
            if !edit.is_null() {
                DestroyWindow(edit);
            }
            return;
        }
        let created = edit.is_null();
        if created {
            edit = richedit::create(hwnd, SEARCH_ID, false, false);
            if edit.is_null() {
                return;
            }
            SetWindowSubclass(
                edit,
                Some(crate::library::child_subclass_proc),
                0x46584C4C,
                hwnd as usize,
            );
            richedit::set_background(edit, search_bg(dark));
            richedit::set_font(edit, &crate::shared::fonts().ui, l.px(13.), 400, false, ink);
        }
        let r = search(l);
        richedit::place(
            edit,
            rect(
                r.left + l.px(31.),
                r.top + l.px(7.),
                r.right - l.px(10.),
                r.bottom - l.px(5.),
            ),
            true,
        );
        if created {
            SetFocus(edit);
        }
    }
}

pub fn filter(hwnd: HWND, edit: HWND) {
    let query = richedit::get_text(edit).trim().to_lowercase();
    input::with_state(hwnd, |st| {
        let Some(p) = st.settings_ui.picker.as_mut() else {
            return;
        };
        p.matches = (0..p.names.len())
            .filter(|&i| p.names[i].to_lowercase().contains(&query))
            .collect();
        // 回车默认选第一项，先列出同名项，再列出前缀与其他匹配项。
        if !query.is_empty() {
            p.matches.sort_by_cached_key(|&i| {
                let name = p.names[i].to_lowercase();
                if name == query {
                    0
                } else if name.starts_with(&query) {
                    1
                } else {
                    2
                }
            });
        }
        p.first = 0;
        p.cursor = (!query.is_empty() && !p.matches.is_empty()).then_some(0);
        p.wheel = 0;
        st.settings_ui.hover = None;
    });
    ui::invalidate(hwnd);
}

/// 键盘移动只改变候选项，按回车或点选才写入，Esc 返回设置。
pub fn key(hwnd: HWND, vk: u32) -> bool {
    if !matches!(vk, 0x1b | 0x0d | 0x26 | 0x28) {
        return false;
    }
    let (w, h) = input::client_size(hwnd);
    let action = input::with_state(hwnd, |st| {
        let l = Layout::compute(st, w, h);
        let p = st.settings_ui.picker.as_mut()?;
        if vk == 0x1b {
            return Some(SettingControl::FontBack);
        }
        if vk == 0x0d {
            return p
                .cursor
                .and_then(|i| p.matches.get(i).copied())
                .map(SettingControl::FontChoice);
        }
        if !p.matches.is_empty() {
            let n = Picker::visible(&l);
            let first = p.first.min(p.limit(&l));
            let next = match p.cursor {
                None => first,
                Some(i) if vk == 0x26 => i.saturating_sub(1),
                Some(i) => (i + 1).min(p.matches.len() - 1),
            };
            p.cursor = Some(next);
            p.first = first.min(next).max((next + 1).saturating_sub(n));
            st.settings_ui.hover = None;
        }
        None
    })
    .flatten();
    if let Some(action) = action {
        input::with_state(hwnd, |st| super::toggle(st, action));
        ui::apply_settings_changes(hwnd);
    } else {
        ui::invalidate(hwnd);
    }
    true
}

/// 列表名称始终使用界面字体，符号类字体也能识别。下一行用候选字族实际绘制。
pub fn paint(dc: HDC, st: &MainState, l: &Layout, picker: &Picker) {
    let d = l.drawer;
    let p = st.theme;
    let px = |n| l.px(n);
    let hover = st.settings_ui.hover;
    let selected = picker.role.name(&st.config.fonts);
    let title = gfx::ui_font(px(13.), 600, false);
    let label = gfx::ui_font(px(11.5), 400, false);
    let b = back(l);
    if hover == Some(SettingControl::FontBack) {
        gfx::round_rect(dc, b, px(12.), p.hover, None);
    }
    gfx::icon(
        dc,
        gfx::IconKind::ChevronLeft,
        (b.left + b.right) / 2,
        (b.top + b.bottom) / 2,
        px(16.),
        p.ink_faint,
    );
    gfx::text(
        dc,
        picker.role.label(),
        rect(b.right + px(4.), b.top, d.right - px(48.), b.bottom),
        p.ink_soft,
        &title,
        0,
        true,
    );
    let r = search(l);
    gfx::round_rect(dc, r, px(14.), search_bg(st.is_dark), Some((1, p.border)));
    gfx::icon(
        dc,
        gfx::IconKind::Search,
        r.left + px(16.),
        (r.top + r.bottom) / 2,
        px(14.),
        p.ink_faint,
    );
    let count = format!("{}   ·   {}", tr("已安装字体"), picker.matches.len());
    gfx::text(
        dc,
        &count,
        rect(r.left, r.bottom + px(3.), r.right, list_top(l)),
        p.ink_faint,
        &label,
        0,
        true,
    );
    if picker.matches.is_empty() {
        gfx::text(
            dc,
            tr("没有匹配的字体"),
            rect(r.left, list_top(l), r.right, list_top(l) + px(80.)),
            p.ink_faint,
            &title,
            1,
            true,
        );
        return;
    }
    let sample = match picker.role {
        FontRole::Code => "let x = 42;  0O  1lI  { }",
        _ => tr("花笺笔记 · Aa Bb 0123"),
    };
    for (id, row) in picker.rows(l) {
        let name = &picker.names[id];
        let active = name.eq_ignore_ascii_case(selected);
        let hot = hover == Some(SettingControl::FontChoice(id))
            || picker.cursor.is_some_and(|i| picker.matches[i] == id);
        if hot || active {
            gfx::round_rect(
                dc,
                row,
                px(14.),
                if active { p.paper_warm } else { p.hover },
                active.then_some((1, p.bamboo)),
            );
        }
        let left = row.left + px(11.);
        let right = row.right - px(31.);
        let mid = row.top + px(23.);
        gfx::text(
            dc,
            name,
            rect(left, row.top + px(3.), right, mid),
            if active { p.bamboo } else { p.ink_faint },
            &label,
            0,
            true,
        );
        let face = Font::new(name, px(15.), 400, false);
        gfx::text(
            dc,
            sample,
            rect(left, mid, right, row.bottom - px(4.)),
            p.ink_soft,
            &face,
            0,
            true,
        );
        if active {
            gfx::icon(
                dc,
                gfx::IconKind::Check,
                row.right - px(17.),
                (row.top + row.bottom) / 2,
                px(16.),
                p.bamboo,
            );
        }
    }
    let max = picker.limit(l);
    if max > 0 {
        let track = d.bottom - list_top(l) - px(8.);
        let h = (track * Picker::visible(l) as i32 / picker.matches.len() as i32).max(px(22.));
        let y = list_top(l) + (track - h) * picker.first.min(max) as i32 / max as i32;
        gfx::round_rect(
            dc,
            rect(d.right - px(6.), y, d.right - px(3.), y + h),
            px(3.),
            p.paper_deep,
            None,
        );
    }
}
