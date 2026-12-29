//! 快记 / 钉屏窗口的状态、主题配色与布局度量。
//!
//! 设计约定：
//! - 所有窗口都生存在同一个 UI 线程上，状态表放在 `thread_local` 的 `RefCell` 里；
//! - `with_state` 闭包内**绝不**调用 `SendMessage` / `SetWindowTextW` 等可能引发
//!   同步重入的 Win32 接口，需要 Win32 交互时先取出所需句柄或字符串，结束借用后再调用，
//!   以免重入时二次借用 `RefCell` 触发 panic。

use std::cell::RefCell;
use std::collections::HashMap;

use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Foundation::COLORREF;
use windows_sys::Win32::Graphics::Gdi::{HBRUSH, HFONT};

use crate::storage::{Note, NoteMetadata};

/// 颜色统一使用 GDI 的 `COLORREF`（0x00BBGGRR）。
pub type Color = COLORREF;

/// 窗口表面形态：快记编辑窗（pad）或钉屏磁贴（tile）。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    Pad,
    Tile,
}

/// 快记内容区模式：正文编辑或「打开」面板。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Edit,
    OpenPanel,
}

/// 快记顶部的保存与操作状态。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Empty,
    Opened,
    Saved,
    Dirty,
    SaveFailed,
    Copied,
}

impl Status {
    /// 状态栏中文标签。
    pub fn label(self) -> &'static str {
        match self {
            Status::Empty => "空",
            Status::Opened => "已打开",
            Status::Saved => "已保存",
            Status::Dirty => "未保存",
            Status::SaveFailed => "保存失败",
            Status::Copied => "已复制",
        }
    }
}

/// 当前鼠标悬停的可交互区域（用于按钮高亮与手型光标）。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Hot {
    None,
    TabNew,
    TabOpen,
    Pin,
    Topmost,
    Close,
    Clear,
    /// 钉屏右上角的取消钉屏按钮
    TileClose,
    /// 打开面板中的第 n 行笔记
    Row(usize),
    /// 打开面板第 n 行上的「在编辑器中打开」图标
    OpenInEditor(usize),
}

/// 一套主题配色（浅色 / 深色），取值与原版 `App.css` 的 CSS 变量一致。
#[derive(Clone, Copy)]
pub struct Theme {
    /// 快记编辑窗的纸色底（保留给既有逻辑引用）
    pub paper: Color,
    /// 快记编辑窗表面底色（对应原版 `bg-cloud`：浅色为纯白，深色为近黑暖灰）
    pub surface: Color,
    /// 悬停暖色底
    pub paper_warm: Color,
    /// 分隔线 / 边框色
    pub paper_deep: Color,
    /// 主文字
    pub ink: Color,
    /// 正文文字
    pub ink_soft: Color,
    /// 次要文字
    pub ink_faint: Color,
    /// 占位符 / 更浅文字
    pub ink_ghost: Color,
    /// 主按钮与选中指示条（竹青）
    pub bamboo: Color,
    /// 危险按钮悬停文字
    pub danger: Color,
    /// 危险按钮悬停底色
    pub danger_bg: Color,
}

/// 把 RGB 分量组装成 `COLORREF`。
pub const fn rgb(r: u8, g: u8, b: u8) -> Color {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

/// 浅色主题（对应原版 `:root`）。
pub const THEME_LIGHT: Theme = Theme {
    paper: rgb(0xf6, 0xf3, 0xec),
    surface: rgb(0xff, 0xff, 0xff),
    paper_warm: rgb(0xf0, 0xeb, 0xe0),
    paper_deep: rgb(0xe8, 0xe1, 0xd3),
    ink: rgb(0x1a, 0x1a, 0x18),
    ink_soft: rgb(0x3d, 0x3d, 0x38),
    ink_faint: rgb(0x8a, 0x8a, 0x80),
    ink_ghost: rgb(0xb8, 0xb8, 0xae),
    bamboo: rgb(0x2d, 0x5a, 0x3d),
    danger: rgb(0xef, 0x44, 0x44),
    danger_bg: rgb(0xfe, 0xf2, 0xf2),
};

/// 深色主题（对应原版 `:root[data-theme="dark"]`）。
pub const THEME_DARK: Theme = Theme {
    paper: rgb(0x22, 0x21, 0x20),
    surface: rgb(0x1a, 0x19, 0x17),
    paper_warm: rgb(0x2c, 0x2a, 0x27),
    paper_deep: rgb(0x3c, 0x39, 0x35),
    ink: rgb(0xe5, 0xe1, 0xda),
    ink_soft: rgb(0xb5, 0xb1, 0xa8),
    ink_faint: rgb(0x92, 0x8f, 0x87),
    ink_ghost: rgb(0x70, 0x6d, 0x67),
    bamboo: rgb(0x4f, 0xaa, 0x70),
    danger: rgb(0xf8, 0x71, 0x71),
    danger_bg: rgb(0x3a, 0x22, 0x22),
};

/// 根据深浅色开关返回对应主题。
pub fn theme_for(dark: bool) -> Theme {
    if dark {
        THEME_DARK
    } else {
        THEME_LIGHT
    }
}

/// 系统默认磁贴纸色（浅色）。
pub const SYSTEM_TILE_LIGHT: &str = "#f6f3ec";
/// 系统默认磁贴纸色（深色）。
pub const SYSTEM_TILE_DARK: &str = "#191919";
/// 自定义纸色解析失败时的回退值（与原版 `DEFAULT_TILE_COLOR` 一致）。
pub const DEFAULT_TILE_COLOR: &str = "#f6f3ec";

/// 把 `#rrggbb` 或 `#rgb` 字符串规范化为 `#rrggbb` 小写形式；非法输入回退默认色。
/// 对应原版 `normalizeTileColor`。
pub fn normalize_tile_color(value: &str) -> String {
    let trimmed = value.trim();
    let hex = trimmed.strip_prefix('#').unwrap_or(trimmed);
    let bytes = hex.as_bytes();
    if bytes.len() == 6 && bytes.iter().all(|b| b.is_ascii_hexdigit()) {
        return format!("#{}", hex.to_ascii_lowercase());
    }
    if bytes.len() == 3 && bytes.iter().all(|b| b.is_ascii_hexdigit()) {
        let mut out = String::from("#");
        for ch in hex.chars() {
            let lower = ch.to_ascii_lowercase();
            out.push(lower);
            out.push(lower);
        }
        return out;
    }
    DEFAULT_TILE_COLOR.to_string()
}

/// 把 `#rrggbb` 字符串转成 `COLORREF`；非法输入回退为浅色纸色。
pub fn hex_to_color(value: &str) -> Color {
    let normalized = normalize_tile_color(value);
    let hex = &normalized[1..];
    let r = u8::from_str_radix(&hex[0..2], 16).unwrap_or(0xf6);
    let g = u8::from_str_radix(&hex[2..4], 16).unwrap_or(0xf3);
    let b = u8::from_str_radix(&hex[4..6], 16).unwrap_or(0xec);
    rgb(r, g, b)
}

/// 根据配置里的 `tile_color_mode` 与自定义色解析实际磁贴纸色。
/// `system` 模式跟随深浅色主题（对应原版 `resolveTileColor`）。
pub fn resolve_tile_color(mode: &str, custom: &str, dark: bool) -> Color {
    if mode == "system" {
        hex_to_color(if dark {
            SYSTEM_TILE_DARK
        } else {
            SYSTEM_TILE_LIGHT
        })
    } else {
        hex_to_color(custom)
    }
}

/// 拆出 `COLORREF` 的 (r, g, b)。
pub fn split_color(c: Color) -> (i32, i32, i32) {
    ((c & 0xff) as i32, ((c >> 8) & 0xff) as i32, ((c >> 16) & 0xff) as i32)
}

/// 按比例 `t`（0..=1）把颜色 a 线性混合到颜色 b（对应原版 `chroma.mix`）。
pub fn mix_color(a: Color, b: Color, t: f32) -> Color {
    let (ar, ag, ab) = split_color(a);
    let (br, bg, bb) = split_color(b);
    let t = t.clamp(0.0, 1.0);
    let ch = |x: i32, y: i32| -> u8 { (x as f32 + (y - x) as f32 * t).round().clamp(0.0, 255.0) as u8 };
    rgb(ch(ar, br), ch(ag, bg), ch(ab, bb))
}

/// 计算 sRGB 颜色的 WCAG 相对亮度（对应原版 `chroma(color).luminance()`）。
pub fn luminance(c: Color) -> f32 {
    let lin = |v: i32| -> f32 {
        let x = v as f32 / 255.0;
        if x <= 0.03928 {
            x / 12.92
        } else {
            ((x + 0.055) / 1.055).powf(2.4)
        }
    };
    let (r, g, b) = split_color(c);
    0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b)
}

/// 按纸色推导描边与文字，独立于编辑器主题。
#[derive(Clone, Copy)]
pub struct TilePalette {
    pub border: Color,
    pub title: Color,
    pub content: Color,
    pub empty: Color,
}

/// 根据磁贴底色推导全套文字与装饰色。
pub fn tile_palette(tile: Color) -> TilePalette {
    let target = if luminance(tile) > 0.18 {
        rgb(0x1a, 0x1a, 0x18)
    } else {
        rgb(0xff, 0xff, 0xff)
    };
    TilePalette {
        border: mix_color(tile, target, 0.13),
        title: mix_color(tile, target, 0.86),
        content: mix_color(tile, target, 0.75),
        empty: mix_color(tile, target, 0.46),
    }
}

/// 单张快记 / 磁贴窗口的全部运行时状态。
pub struct PadState {
    /// 本窗口句柄
    pub hwnd: HWND,
    /// 当前表面形态
    pub surface: Surface,
    /// 快记内容区模式（仅 pad 形态有效）
    pub mode: Mode,
    /// 当前草稿状态
    pub status: Status,
    /// 磁盘快照（用于乐观并发控制）；None 表示尚未入库的新草稿
    pub note: Option<Note>,
    /// 标题编辑控件
    pub title_edit: HWND,
    /// 正文编辑控件
    pub body_edit: HWND,
    /// 打开面板的搜索框控件
    pub search_edit: HWND,
    /// 仅在钉屏并启用 Markdown 时持有独立文档。退出磁贴即释放排版资源。
    pub tile_doc: Option<Box<crate::preview::tile::TileDocument>>,
    /// 高精度滚轮不足一个刻度的余量。
    pub wheel_remainder: i32,
    /// 是否有未保存的修改
    pub dirty: bool,
    /// 打开面板缓存的笔记索引（仅在打开面板时拉取）
    pub notes: Vec<NoteMetadata>,
    /// 打开面板搜索关键字
    pub query: String,
    /// 当前悬停区域
    pub hot: Hot,
    /// 打开面板列表的滚动偏移（像素）
    pub list_scroll: i32,
    /// 钉屏磁贴内容的滚动偏移（像素）
    pub tile_scroll: i32,
    /// 当前折行排版已确认的滚动范围，随视口逐步扩展。
    pub tile_scroll_limit: i32,
    /// 追加粘贴后，等新内容排版完成再滚到末尾。
    pub tile_follow_end: bool,
    /// 自动保存定时器是否已启动
    pub timer_armed: bool,
    /// 正在关闭流程中（防止重复进入）
    pub closing: bool,
    /// 鼠标按下时的客户区坐标。移动达到阈值后才开始拖动。
    pub drag_intent: Option<(i32, i32)>,
    pub dragging: bool,
    pub pressed: Hot,
    pub topmost: bool,
    pub dock: Option<super::dock::Edge>,
    pub handle: Option<RECT>,
    /// 是否处于深色主题
    pub dark: bool,
    /// 当前主题配色
    pub theme: Theme,
    /// 当前磁贴纸色
    pub tile_bg: Color,
    /// 窗口 DPI
    pub dpi: u32,
    /// 表面字号（逻辑像素）
    pub font_size: u32,
    fonts: std::sync::Arc<crate::storage::FontFamilies>,
    /// 钉屏是否渲染 Markdown
    pub markdown: bool,
    /// 钉屏是否双击进入编辑
    pub dbl_click_edit: bool,
    /// 手动保存后是否回到钉屏
    pub save_returns_pin: bool,
    /// 快记是否开启自动保存
    pub auto_save: bool,
    /// 钉屏 Ctrl+右键是否直接取消钉屏
    pub ctrl_close: bool,
    /// 新建快记是否在鼠标附近打开
    pub open_at_cursor: bool,
    /// 是否记住表面窗口尺寸
    pub remember_size: bool,
    /// Tab 缩进空格数
    pub tab_indent: u32,
    /// 程序正在装载文本（此期间的 EN_CHANGE 不置脏）
    pub loading: bool,
    /// 窗口创建时是否以钉屏形态启动（用于 pinned 开关判断）
    pub started_as_tile: bool,
    /// 各用途字体
    pub font_ui: HFONT,
    /// 页签选中态等需要中等字重的界面字体（13px / 500）
    pub font_ui_strong: HFONT,
    pub font_small: HFONT,
    /// 搜索框字体（12px / 400）
    pub font_search: HFONT,
    pub font_title: HFONT,
    pub font_body: HFONT,
    /// 背景画刷（与主题表面底色 `surface` 对应）
    pub brush_bg: HBRUSH,
    /// 搜索框底色画刷（表面底色与 paper-warm 的 60% 混合，对应 `bg-paper-warm/60`）
    pub brush_search: HBRUSH,
    /// 打开面板悬停行
    pub hover_row: Option<usize>,
    /// 标题文本缓存（由编辑控件同步而来，绘制时直接使用，避免绘制中回调控件）
    pub title_cache: String,
    /// 正文文本缓存（同上）
    pub content_cache: String,
}

impl PadState {
    /// 创建一个尚未装载任何笔记的空白状态。
    pub fn new(hwnd: HWND) -> Self {
        PadState {
            hwnd,
            surface: Surface::Pad,
            mode: Mode::Edit,
            status: Status::Empty,
            note: None,
            title_edit: std::ptr::null_mut(),
            body_edit: std::ptr::null_mut(),
            search_edit: std::ptr::null_mut(),
            tile_doc: None,
            wheel_remainder: 0,
            dirty: false,
            notes: Vec::new(),
            query: String::new(),
            hot: Hot::None,
            list_scroll: 0,
            tile_scroll: 0,
            tile_scroll_limit: 0,
            tile_follow_end: false,
            timer_armed: false,
            closing: false,
            drag_intent: None,
            dragging: false,
            pressed: Hot::None,
            topmost: true,
            dock: None,
            handle: None,
            dark: false,
            theme: THEME_LIGHT,
            tile_bg: hex_to_color(SYSTEM_TILE_LIGHT),
            dpi: 96,
            font_size: 14,
            fonts: crate::shared::fonts(),
            markdown: false,
            dbl_click_edit: false,
            save_returns_pin: false,
            auto_save: true,
            ctrl_close: true,
            open_at_cursor: true,
            remember_size: false,
            tab_indent: 2,
            loading: false,
            started_as_tile: false,
            font_ui: std::ptr::null_mut(),
            font_ui_strong: std::ptr::null_mut(),
            font_small: std::ptr::null_mut(),
            font_search: std::ptr::null_mut(),
            font_title: std::ptr::null_mut(),
            font_body: std::ptr::null_mut(),
            brush_bg: std::ptr::null_mut(),
            brush_search: std::ptr::null_mut(),
            hover_row: None,
            title_cache: String::new(),
            content_cache: String::new(),
        }
    }

    /// 按当前配置重新计算主题、磁贴纸色与配色，必要时重建字体与画刷。
    pub fn apply_prefs(&mut self, prefs: &PadPrefs) {
        let fonts = crate::shared::fonts();
        let theme_changed = self.dark != prefs.dark || self.font_size != prefs.font_size
            || self.dpi != 96 || self.fonts.ui != fonts.ui || self.fonts.body != fonts.body;
        self.fonts = fonts;
        self.dark = prefs.dark;
        self.font_size = prefs.font_size;
        self.theme = theme_for(prefs.dark);
        self.tile_bg = resolve_tile_color(&prefs.tile_color_mode, &prefs.tile_color, prefs.dark);
        self.markdown = prefs.markdown;
        self.dbl_click_edit = prefs.dbl_click_edit;
        self.save_returns_pin = prefs.save_returns_pin;
        self.auto_save = prefs.auto_save;
        self.ctrl_close = prefs.ctrl_close;
        self.open_at_cursor = prefs.open_at_cursor;
        self.remember_size = prefs.remember_size;
        self.tab_indent = prefs.tab_indent;
        if theme_changed || self.font_ui.is_null() {
            self.rebuild_gdi();
        }
    }

    /// 重建字体与背景画刷（字体大小、DPI 或主题变化时调用）。
    pub fn rebuild_gdi(&mut self) {
        self.release_gdi();
        let gdi = crate::pad::paint::build_fonts(self.dpi, self.font_size, &self.theme, &self.fonts);
        self.font_ui = gdi.ui;
        self.font_ui_strong = gdi.strong;
        self.font_small = gdi.small;
        self.font_search = gdi.search;
        self.font_title = gdi.title;
        self.font_body = gdi.body;
        self.brush_bg = gdi.brush_surface;
        self.brush_search = gdi.brush_search;
    }

    /// 释放本状态持有的 GDI 对象（窗口销毁时调用）。
    pub fn release_gdi(&mut self) {
        use windows_sys::Win32::Graphics::Gdi::DeleteObject;
        unsafe {
            for font in [
                self.font_ui,
                self.font_ui_strong,
                self.font_small,
                self.font_search,
                self.font_title,
                self.font_body,
            ] {
                if !font.is_null() {
                    DeleteObject(font);
                }
            }
            for brush in [self.brush_bg, self.brush_search] {
                if !brush.is_null() {
                    DeleteObject(brush);
                }
            }
        }
        self.font_ui = std::ptr::null_mut();
        self.font_ui_strong = std::ptr::null_mut();
        self.font_small = std::ptr::null_mut();
        self.font_search = std::ptr::null_mut();
        self.font_title = std::ptr::null_mut();
        self.font_body = std::ptr::null_mut();
        self.brush_bg = std::ptr::null_mut();
        self.brush_search = std::ptr::null_mut();
    }
}

thread_local! {
    /// 窗口句柄 -> 状态。只在 UI 线程访问。
    static STATES: RefCell<HashMap<isize, PadState>> = RefCell::new(HashMap::new());
}

/// 登记一张新窗口的状态。
pub fn insert_state(hwnd: HWND, state: PadState) {
    STATES.with(|cell| {
        cell.borrow_mut().insert(hwnd as isize, state);
    });
}

/// 取出并移除窗口状态（窗口销毁时调用）。
pub fn remove_state(hwnd: HWND) -> Option<PadState> {
    STATES.with(|cell| cell.borrow_mut().remove(&(hwnd as isize)))
}

/// 以可变借用访问窗口状态。闭包内禁止调用可能同步重入的 Win32 接口。
pub fn with_state<R>(hwnd: HWND, f: impl FnOnce(&mut PadState) -> R) -> Option<R> {
    STATES.with(|cell| {
        let mut map = cell.borrow_mut();
        map.get_mut(&(hwnd as isize)).map(|st| f(st))
    })
}

/// 以不可变借用读取窗口状态（克隆所需值后立刻释放借用）。
pub fn get_state<R>(hwnd: HWND, f: impl FnOnce(&PadState) -> R) -> Option<R> {
    STATES.with(|cell| {
        let map = cell.borrow();
        map.get(&(hwnd as isize)).map(|st| f(st))
    })
}

/// 是否存在指定状态。
pub fn has_state(hwnd: HWND) -> bool {
    STATES.with(|cell| cell.borrow().contains_key(&(hwnd as isize)))
}

/// 某窗口的界面布局（全部为物理像素，已按 DPI 缩放）。
/// 所有字段都是纯几何数据，绘制与命中测试共用同一份计算结果。
pub struct Layout {
    /// 客户区宽
    pub w: i32,
    /// 客户区高
    pub h: i32,
    /// DPI 缩放系数（96 DPI 时为 1.0）
    pub s: f32,
    /// 顶部「新建 / 编辑」标签
    pub tab_new: RECT,
    /// 顶部「打开」标签
    pub tab_open: RECT,
    /// 图钉按钮
    pub pin: RECT,
    pub topmost: RECT,
    /// 关闭按钮
    pub close: RECT,
    /// 顶部栏下方分隔线 y 坐标
    pub divider_y: i32,
    /// 标题编辑区
    pub title: RECT,
    /// 正文编辑区
    pub body: RECT,
    /// 顶栏的字数和清空图标。
    pub count: RECT,
    pub clear: RECT,
    /// 打开面板搜索框（编辑控件的位置）
    pub search: RECT,
    /// 打开面板列表区域
    pub list: RECT,
    /// 打开面板每行高度
    pub row_h: i32,
    /// 钉屏右上角取消钉屏按钮
    pub tile_close: RECT,
    /// 钉屏正文绘制区域
    pub tile_content: RECT,
}

/// 构造矩形的小工具。
pub fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT {
        left,
        top,
        right,
        bottom,
    }
}

/// 判断点是否落在矩形内。
pub fn rect_contains(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

/// 根据窗口状态与客户区尺寸计算布局。
pub fn layout(st: &PadState, w: i32, h: i32) -> Layout {
    let s = st.dpi as f32 / 96.0;
    let p = |v: f32| -> i32 { (v * s).round() as i32 };
    let font = st.font_size as i32;

    // 顶部标签：左侧两个等宽页签
    let tab_top = p(14.0);
    let tab_h = p(31.0);
    // 在最小宽度下压缩标签与图标间距，保证操作区和字数互不重叠。
    let compact = w < p(330.0);
    let inset = if compact { p(8.0) } else { p(16.0) };
    let tab_w = if compact { p(36.0) } else { p(58.0) };
    let tab_new = rect(inset, tab_top, inset + tab_w, tab_top + tab_h);
    let tab_open = rect(tab_new.right, tab_top, tab_new.right + tab_w, tab_top + tab_h);

    let btn = if compact { p(24.0) } else { p(28.0) };
    let gap = if compact { p(2.0) } else { p(7.0) };
    let button = |right| rect(right - btn, p(15.0), right, p(43.0));
    let close = button(w - inset);
    let pin = button(close.left - gap);
    let mut topmost = button(pin.left - gap);
    let clear = button(topmost.left - gap);
    let count = rect(tab_open.right, clear.top, clear.left - p(3.0), clear.bottom);

    let divider_y = p(49.0);

    // 标题区与正文区
    let title_h = p(font as f32 + 10.0);
    let title = rect(p(16.0), divider_y + p(10.0), w - p(16.0), divider_y + p(10.0) + title_h);

    let body_top = title.bottom + p(8.0);
    let body_bottom = (h - p(14.0)).max(body_top + p(24.0));
    let body = rect(p(16.0), body_top, w - p(16.0), body_bottom);

    // 打开面板
    let search = rect(p(12.0), p(50.0), w - p(12.0), p(50.0) + p(28.0));
    let list = rect(p(6.0), search.bottom + p(6.0), w - p(6.0), h - p(6.0));

    // 钉屏
    let tile_close = rect(w - p(8.0) - p(24.0), p(8.0), w - p(8.0), p(8.0) + p(24.0));
    if st.surface == Surface::Tile {
        topmost = rect(tile_close.left - p(29.0), p(8.0), tile_close.left - p(5.0), p(32.0));
    }
    // 顶部单独留出拖动提示与关闭按钮的位置，标题和正文永远不会遮住它们。
    let text_top = if st.title_cache.trim().is_empty() {
        p(34.0)
    } else {
        p(34.0 + (st.font_size as f32 + 1.0) * 1.5 + 8.0)
    };
    let tile_content = rect(p(18.0), text_top, w - p(18.0), h - p(16.0));

    Layout {
        w,
        h,
        s,
        tab_new,
        tab_open,
        pin,
        topmost,
        close,
        divider_y,
        title,
        body,
        count,
        clear,
        search,
        list,
        row_h: p(58.0),
        tile_close,
        tile_content,
    }
}

/// 全局配置快照中与快记 / 钉屏相关的字段。
#[derive(Clone)]
pub struct PadPrefs {
    /// 是否深色主题
    pub dark: bool,
    /// 表面字号
    pub font_size: u32,
    /// 磁贴配色模式（system / custom）
    pub tile_color_mode: String,
    /// 自定义磁贴纸色
    pub tile_color: String,
    /// 钉屏是否渲染 Markdown
    pub markdown: bool,
    /// 钉屏是否双击进入编辑
    pub dbl_click_edit: bool,
    /// 手动保存后是否回到钉屏
    pub save_returns_pin: bool,
    /// 快记是否自动保存
    pub auto_save: bool,
    /// 钉屏 Ctrl+右键直接取消钉屏
    pub ctrl_close: bool,
    /// 新建快记是否在鼠标附近打开
    pub open_at_cursor: bool,
    /// 是否记住表面窗口尺寸
    pub remember_size: bool,
    /// Tab 缩进空格数
    pub tab_indent: u32,
}

/// 从共享配置快照中提取本模块需要的字段。
pub fn prefs_from_config(cfg: &crate::storage::AppConfig) -> PadPrefs {
    PadPrefs {
        dark: cfg.theme == "dark",
        font_size: cfg.surface_font_size.max(10),
        tile_color_mode: cfg.tile_color_mode.clone(),
        tile_color: cfg.tile_color.clone(),
        markdown: cfg.tile_render_markdown,
        dbl_click_edit: cfg.tile_double_click_to_edit,
        save_returns_pin: cfg.tile_save_returns_to_pin,
        auto_save: cfg.note_surface_auto_save,
        ctrl_close: cfg.tile_ctrl_close,
        open_at_cursor: cfg.open_at_cursor,
        remember_size: cfg.remember_surface_size,
        tab_indent: cfg.tab_indent_size.max(1),
    }
}
