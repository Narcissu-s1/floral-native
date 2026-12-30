//! 预览窗口的文档状态：源文、解析结果、排版缓存、滚动与命中测试。
//!
//! 排版调度：
//! - 输入未变化时直接跳过解析与排版（去重）；
//! - 普通短文（低于后台阈值且不含图片）在 UI 线程同步排版，保持原有的即时响应；
//! - 大文档或多图改由 `bg.rs` 的单工作线程后台排版，旧排版继续显示直到新结果完成；
//! - 每次输入变化递增“代次”，仅最新代次的结果生效，过期的旧预览不会触发任务点击等命中操作。

use std::path::PathBuf;
use std::time::Instant;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;

use super::bg;
use super::block;
use super::layout::{self, Doc, LayoutParams, Theme};

/// 后台排版阈值：源文字节数达到该值，或源文含图片标记，则改由后台工作线程排版，
/// 避免 UI 线程在输入路径上同步完成整篇解析与布局。普通短文（低于该值且无图片）保持同步。
const BACKGROUND_TEXT_BYTES: usize = 16 * 1024;

/// 源文是否包含可能触发图片解码的图片标记（Markdown `![` 或 HTML `<img`）。
fn has_image_markup(text: &str) -> bool {
    text.contains("![") || text.contains("<img")
}

/// 当前可见块（块底边越过视口顶边）在源文中的起始字节，供后台排版完成后保持阅读位置。
fn visible_source_offset(doc: &Doc, scroll_y: i32) -> Option<usize> {
    let i = doc.positions.partition_point(|&(_, y)| y <= scroll_y);
    doc.positions.get(i.saturating_sub(1)).map(|&(offset, _)| offset)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Navigation {
    Anchor(usize),
    Strip { index: usize, pos: i32 },
}

#[derive(Clone, Debug)]
pub enum Hit {
    /// 任务复选框：`offset` 为源文 `[` 的字节位置，`checked` 为点击前的状态。
    Task { offset: usize, checked: bool },
    /// 链接。
    Link(String),
    Navigate(Navigation),
}

/// 单个预览窗口的全部状态（由 `window.rs` 持有一个 `RefCell<WindowState>`）。
pub struct PreviewState {
    /// 所属窗口句柄。
    pub hwnd: HWND,
    /// 当前排版结果；未设置内容时为 None。
    pub doc: Option<Doc>,
    /// 源文（Markdown 原文）。
    pub text: String,
    /// 图片基目录。
    pub base_dir: PathBuf,
    /// 正文字号（逻辑像素）。
    pub font_size: u32,
    paragraph_gap: u32,
    // 字号与文本不变时，切换字族仍须重新测量行宽及任务点击区域。
    fonts: std::sync::Arc<crate::storage::FontFamilies>,
    /// 是否深色主题。
    pub dark: bool,
    pub tile: bool,
    /// 是否渲染安全 HTML 子集。
    pub allow_html: bool,
    /// 当前滚动偏移（物理像素）。
    pub scroll_y: i32,
    /// 视口宽度（物理像素）。
    pub viewport_w: i32,
    /// 视口高度（物理像素）。
    pub viewport_h: i32,
    /// 窗口 DPI。
    pub dpi: u32,
    /// 最近一次 `scroll_to` 定位的源文字节（供调试/联调）。
    pub programmatic_anchor: Option<usize>,
    /// 鼠标悬停在复制按钮上的代码块序号（由 window.rs 更新）。
    pub hover_copy: Option<usize>,
    /// 最近一次点击复制的代码块序号（仅在剪贴板写入成功后设置）。
    pub copied_index: Option<usize>,
    /// 复制反馈开始时间。
    pub copied_at: Option<Instant>,
    /// 当前期望的排版代次：每次输入（源文/尺寸/DPI/主题等）变化时递增。
    generation: u64,
    /// 当前 `doc` 对应的排版代次；与 `generation` 不等表示排版尚未追上最新输入（后台排版中）。
    doc_generation: u64,
    /// 最近一次已接受排版（同步完成或已在后台提交）使用的 DPI，用于判断 DPI 变化后是否需要重排。
    doc_dpi: u32,
    /// 后台排版令牌（0 表示未注册或无法启动后台线程，只走同步排版）。
    bg_token: usize,
    /// 最近一次提交给后台的排版代次（避免同一代次重复提交）。
    bg_submitted: u64,
}

impl PreviewState {
    /// 创建默认状态。
    pub fn new() -> Self {
        Self {
            hwnd: std::ptr::null_mut(),
            doc: None,
            text: String::new(),
            base_dir: PathBuf::new(),
            font_size: 14,
            paragraph_gap: crate::shared::paragraph_gap(),
            fonts: crate::shared::fonts(),
            dark: false,
            tile: false,
            allow_html: false,
            scroll_y: 0,
            viewport_w: 320,
            viewport_h: 240,
            dpi: 96,
            programmatic_anchor: None,
            hover_copy: None,
            copied_index: None,
            copied_at: None,
            generation: 0,
            doc_generation: 0,
            doc_dpi: 0,
            bg_token: 0,
            bg_submitted: 0,
        }
    }

    /// 当前 DPI 缩放比例（96 DPI 为 1.0）。
    pub fn scale(&self) -> f32 {
        (self.dpi.max(48) as f32) / 96.0
    }

    /// 当前主题。
    pub fn theme(&self) -> Theme {
        Theme::for_dark(self.dark)
    }

    /// 当前排版是否已追平最新输入（无后台任务进行中）。
    pub fn is_current(&self) -> bool {
        self.doc.is_some() && self.doc_generation == self.generation
    }

    /// 当前是否适合把排版交给后台线程：大文档或多图。
    fn wants_background(&self) -> bool {
        self.text.len() >= BACKGROUND_TEXT_BYTES || has_image_markup(&self.text)
    }

    /// 设置内容并重新排版。滚动位置尽量保持不变（越界时夹取到新范围）。
    ///
    /// 去重：若已有排版结果，且源文、图片基目录、字号、主题、HTML 开关与 DPI 全部未变，
    /// 则直接跳过解析与排版，仅夹取滚动位置并返回，避免父窗周期性回灌相同内容时重复排版。
    pub fn set_content(
        &mut self,
        hwnd: HWND,
        text: String,
        base_dir: PathBuf,
        font_size: u32,
        dark: bool,
        allow_html: bool,
    ) {
        self.hwnd = hwnd;
        // DPI 以窗口实际值为准；窗口创建前（未显示）时退回 96
        if !hwnd.is_null() {
            let dpi = unsafe { GetDpiForWindow(hwnd) };
            if dpi >= 48 {
                self.dpi = dpi;
            }
        }
        let font_size = font_size.max(8);
        let fonts = crate::shared::fonts();
        let paragraph_gap = crate::shared::paragraph_gap();
        // 所有影响排版结果的输入都未变化，且当前排版已追平最新代次（或完全相同的输入已在后台排队）：
        // 无需重新解析与排版
        let layout_up_to_date =
            self.doc_dpi == self.dpi && (self.is_current() || self.bg_submitted == self.generation);
        if layout_up_to_date
            && self.text == text
            && self.base_dir == base_dir
            && self.font_size == font_size
            && self.fonts == fonts
            && self.paragraph_gap == paragraph_gap
            && self.dark == dark
            && self.allow_html == allow_html
        {
            self.clamp_scroll();
            return;
        }
        self.text = text;
        self.base_dir = base_dir;
        self.font_size = font_size;
        self.fonts = fonts;
        self.paragraph_gap = paragraph_gap;
        self.dark = dark;
        self.allow_html = allow_html;
        // 内容变化后复制反馈失效
        self.copied_index = None;
        self.copied_at = None;
        self.generation = self.generation.wrapping_add(1);
        self.reflow_for_generation();
        self.clamp_scroll();
    }

    /// 把滚动位置夹取到当前文档允许的范围内。
    fn clamp_scroll(&mut self) {
        let max = self.max_scroll();
        self.scroll_y = self.scroll_y.clamp(0, max.max(0));
    }

    /// 按最新输入选择排版路径：短文同步排版，大文档或多图交给后台线程。
    ///
    /// 后台排版期间保留旧 `doc` 继续显示（不截断文本、不空白化），待结果完成后由
    /// `apply_background_result` 替换；同一代次只提交一次，新输入会覆盖尚未执行的任务。
    fn reflow_for_generation(&mut self) {
        if self.wants_background() && self.bg_token != 0 && self.bg_submitted != self.generation {
            let submitted = bg::submit(
                self.bg_token,
                self.generation,
                &self.text,
                &self.base_dir,
                self.font_size,
                self.paragraph_gap,
                self.dark,
                self.allow_html,
                self.scale(),
                self.viewport_w.max(60),
            );
            if submitted {
                self.bg_submitted = self.generation;
                self.doc_dpi = self.dpi;
                return;
            }
        }
        // 同步排版（短文，或后台不可用/提交失败时退回）
        if self.bg_token != 0 {
            // 同步结果已追平最新输入：取消尚未执行的后台任务与旧结果，避免无谓工作
            if let Some(mut stale) = bg::cancel(self.bg_token) {
                stale.dispose();
            }
            self.bg_submitted = self.generation;
        }
        self.reflow();
    }

    /// 重新解析与排版（保留当前源文、主题、字号与宽度）。
    pub fn reflow(&mut self) {
        let blocks = block::parse_markdown(&self.text, self.allow_html);
        let theme = self.theme();
        let params = LayoutParams {
            source: &self.text,
            blocks: &blocks,
            theme: &theme,
            font_size: self.font_size,
            paragraph_gap: self.paragraph_gap,
            scale: self.scale(),
            width: self.viewport_w.max(60),
            base_dir: &self.base_dir,
            tile: self.tile,
        };
        let new_doc = layout::layout_document(&params);
        if let Some(mut old) = self.doc.take() {
            old.dispose();
        }
        self.doc = Some(new_doc);
        self.doc_generation = self.generation;
        self.doc_dpi = self.dpi;
    }

    /// 取走后台线程已完成且属于最新代次的排版结果并应用；返回是否有新文档生效。
    ///
    /// - 过期代次（期间又有新输入）的结果直接释放 GDI，不替换当前预览；
    /// - 应用新结果前记录当前可见块起点，应用后滚回同一块，避免后台排版期间滚动位置漂移。
    pub fn apply_background_result(&mut self) -> bool {
        if self.bg_token == 0 {
            return false;
        }
        let Some((generation, mut new_doc)) = bg::take_result(self.bg_token) else {
            return false;
        };
        if generation != self.generation {
            // 旧代次结果：直接释放，不影响当前预览
            new_doc.dispose();
            return false;
        }
        // 记录旧预览的阅读位置（源文字节），新文档应用后按同一块恢复
        let anchor = self
            .doc
            .as_ref()
            .and_then(|old| visible_source_offset(old, self.scroll_y));
        if let Some(mut old) = self.doc.take() {
            old.dispose();
        }
        self.doc = Some(new_doc);
        self.doc_generation = generation;
        self.doc_dpi = self.dpi;
        // 恢复阅读位置：可见块起点非 0 时按该块定位；起点为 0（可能正滚动在首块内部）时只夹取
        match anchor {
            Some(offset) if offset != 0 => {
                let target = self.target_scroll_for(offset) as i32;
                let max = self.max_scroll();
                self.scroll_y = target.clamp(0, max.max(0));
            }
            _ => self.clamp_scroll(),
        }
        true
    }

    /// 窗口尺寸变化：宽度/DPI 变化时重新排版，返回是否需要重绘。
    pub fn resize(&mut self, hwnd: HWND, w: i32, h: i32) {
        self.hwnd = hwnd;
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        let old_scale = self.dpi;
        if dpi >= 48 {
            self.dpi = dpi;
        }
        let new_w = w.max(1);
        let new_h = h.max(1);
        let width_changed = new_w != self.viewport_w;
        let dpi_changed = self.dpi != old_scale;
        self.viewport_w = new_w;
        self.viewport_h = new_h;
        // 已有排版，或已有源文但排版尚未完成（首个大型文档的 doc 仍为 None、后台任务在途）：
        // 尺寸/DPI 变化都要递增代次并以新尺寸重新排版/重新提交，旧排版与旧后台任务随之失效
        if (width_changed || dpi_changed) && (self.doc.is_some() || !self.text.is_empty()) {
            self.generation = self.generation.wrapping_add(1);
            self.reflow_for_generation();
        }
        self.clamp_scroll();
    }

    /// 最大滚动偏移。
    pub fn max_scroll(&self) -> i32 {
        match &self.doc {
            Some(d) => (d.height - self.viewport_h).max(0),
            None => 0,
        }
    }

    /// 单行滚动步长（物理像素）。
    pub fn line_step(&self) -> isize {
        ((self.font_size as f32) * self.scale() * 1.9)
            .round()
            .max(4.0) as isize
    }

    /// 主窗口与钉屏共用相同的键盘滚动距离，翻页后保留一行上下文。
    pub fn key_target(&self, key: u16) -> Option<isize> {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            VK_DOWN, VK_END, VK_HOME, VK_NEXT, VK_PRIOR, VK_UP,
        };
        let cur = self.scroll_y as isize;
        let line = self.line_step();
        let page = (self.viewport_h as isize - line).max(line);
        Some(match key {
            VK_UP => cur - line,
            VK_DOWN => cur + line,
            VK_PRIOR => cur - page,
            VK_NEXT => cur + page,
            VK_HOME => 0,
            VK_END => self.max_scroll() as isize,
            _ => return None,
        })
    }

    /// 把源文字节 `offset` 换算为滚动位置（目标块顶部位于视口上方留白处）。
    ///
    /// `offset == 0` 表示文档开头：直接返回 0，保留页面顶部留白，不做 `- pad` 偏移。
    pub fn target_scroll_for(&self, offset: usize) -> isize {
        if offset == 0 {
            return 0;
        }
        let Some(doc) = &self.doc else {
            return 0;
        };
        let i = doc.positions.partition_point(|&(start, _)| start <= offset);
        let Some(&(_, y)) = doc.positions.get(i.saturating_sub(1)) else {
            return 0;
        };
        let target = y.clamp(0, self.max_scroll());
        target as isize
    }

    /// 当前可见的第一个块在源文中的起始字节。
    pub fn visible_block_offset(&self) -> Option<usize> {
        let doc = self.doc.as_ref()?;
        visible_source_offset(doc, self.scroll_y)
    }

    /// 文档坐标命中测试（任务复选框优先，其次链接）。
    ///
    /// 后台排版尚未追上最新输入时，当前 `doc` 是过期预览：任务命中一律拒绝，
    /// 避免过期的旧复选框触发错误的源文偏移；链接不依赖源文偏移，仍可点击。
    pub fn navigate(&mut self, action: Navigation) {
        match action {
            Navigation::Anchor(offset) => self.scroll_y = self.target_scroll_for(offset) as i32,
            Navigation::Strip { index, pos } => {
                let Some(strip) = self.doc.as_mut().and_then(|doc| doc.strips.get_mut(index)) else {
                    return;
                };
                let left = if strip.fit.is_some() { strip.bar } else { 0 };
                let page = (strip.w - strip.bar).max(1);
                if pos < left || strip.scaled {
                    strip.scaled = !strip.scaled;
                    strip.offset = 0;
                } else if pos < left + strip.bar {
                    strip.offset = (strip.offset - page).max(0);
                } else if pos >= strip.w - strip.bar {
                    strip.offset = (strip.offset + page).min(strip.full - strip.w);
                } else {
                    let track = (strip.w - left - strip.bar * 2).max(1);
                    let ratio = (pos - left - strip.bar) as f32 / track as f32;
                    strip.offset = (ratio * (strip.full - strip.w) as f32).round() as i32;
                }
            }
        }
    }

    pub fn hit_test(&self, mut x: i32, y: i32) -> Option<Hit> {
        let doc = self.doc.as_ref()?;
        let dy = y + self.scroll_y;
        for (index, strip) in doc.strips.iter().enumerate() {
            if dy < strip.y || dy >= strip.y + strip.bar + strip.h {
                continue;
            }
            if x < strip.x || x >= strip.x + strip.w {
                return None;
            }
            if dy < strip.y + strip.bar || strip.scaled {
                return Some(Hit::Navigate(Navigation::Strip { index, pos: x - strip.x }));
            }
            x += strip.offset;
            break;
        }
        let stale = !self.is_current();
        if !stale {
            for t in &doc.tasks {
                if x >= t.x && x < t.x + t.w && dy >= t.y && dy < t.y + t.h {
                    return Some(Hit::Task {
                        offset: t.offset,
                        checked: t.checked,
                    });
                }
            }
        }
        for l in &doc.links {
            if x >= l.x && x < l.x + l.w && dy >= l.y && dy < l.y + l.h {
                if let Some(&offset) = doc.targets.get(&l.url) {
                    return Some(Hit::Navigate(Navigation::Anchor(offset)));
                }
                return Some(Hit::Link(l.url.clone()));
            }
        }
        None
    }

    /// 命中代码块复制按钮时返回代码块序号。
    ///
    /// 过期预览中的代码块文本与最新源文可能不一致，后台排版期间不响应复制按钮。
    pub fn hit_copy(&self, x: i32, y: i32) -> Option<usize> {
        if !self.is_current() {
            return None;
        }
        let doc = self.doc.as_ref()?;
        let dy = y + self.scroll_y;
        for c in &doc.copies {
            if x >= c.x && x < c.x + c.w && dy >= c.y && dy < c.y + c.h {
                return Some(c.index);
            }
        }
        None
    }

    /// 取代码块纯文本（供复制按钮使用）。
    pub fn code_text(&self, index: usize) -> Option<&str> {
        self.doc.as_ref()?.codes.get(index).map(|s| s.as_str())
    }

    /// 本地切换任务复选框：只修改源文中 `[ ]`/`[x]` 的标记字符，其余字节保持不变。
    ///
    /// `offset` 与 `WM_APP+40` 约定一致，是源文中 `[` 的 UTF-8 字节位置；
    /// 被替换的标记字符位于 `offset + 1`。替换前校验 `offset..offset+3` 正好是
    /// `[ ]`、`[x]` 或 `[X]`，否则拒绝修改。
    /// 父窗收到 `WM_APP+40` 并校验后会以权威内容再次 `set_content` 覆盖。
    pub fn toggle_task_local(&mut self, offset: usize, checked: bool) -> bool {
        let bytes = self.text.as_bytes();
        // 需要留出 `[`、标记字符、`]` 三个字节（先做防溢出的边界判断）
        if offset >= bytes.len().saturating_sub(2) {
            return false;
        }
        if bytes[offset] != b'[' || bytes[offset + 2] != b']' {
            return false;
        }
        let mark = match bytes[offset + 1] {
            b' ' => b' ',
            b'x' | b'X' => b'x',
            _ => return false,
        };
        let want = if checked { b'x' } else { b' ' };
        if mark == want {
            return false;
        }
        // 仅替换偏移 +1 处的一个 ASCII 字节，不改变其余字节的 UTF-8 偏移
        let mut new_text = self.text.clone().into_bytes();
        new_text[offset + 1] = want;
        if let Ok(s) = String::from_utf8(new_text) {
            self.text = s;
            self.generation = self.generation.wrapping_add(1);
            self.reflow_for_generation();
            self.clamp_scroll();
            true
        } else {
            false
        }
    }

    /// 注册后台排版令牌（窗口创建后调用；失败保持 0，之后只走同步排版）。
    pub fn attach_background(&mut self, token: usize) {
        self.bg_token = token;
    }

    /// 释放排版资源（窗口销毁时调用）：取回并释放尚未应用的后台结果，并注销令牌。
    pub fn dispose(&mut self, _hwnd: HWND) {
        if let Some(mut d) = self.doc.take() {
            d.dispose();
        }
        if self.bg_token != 0 {
            if let Some(mut pending) = bg::unregister(self.bg_token) {
                pending.dispose();
            }
            self.bg_token = 0;
        }
    }
}
