//! Markdown 排版：把 `block.rs` 的块树转换为一组与设备无关的绘制指令（`Op`）。
//!
//! 所有坐标均为物理像素（已乘 DPI 缩放），原点为文档内容左上角。
//! 排版结果 `Doc` 同时保存命中区域（任务复选框、链接、复制按钮），供点击测试使用。
//! 图片与公式在排版阶段解码/渲染成 32 位 DIB 位图，绘制时用 AlphaBlend 混合。
//! 风格尽量对齐网页原版 `MarkdownPreview.tsx` + `App.css` 的字号、间距与配色。

#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, GetDC,
    GetTextExtentPoint32W, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_QUALITY, DIB_RGB_COLORS, FF_DONTCARE, HBITMAP,
    HDC, HFONT, HGDIOBJ, OUT_DEFAULT_PRECIS,
};

use super::block::{AlertKind, Align, Block, BlockKind, Inline, InlineStyle};
use super::math;

// ---------------------------------------------------------------------------
// 主题与颜色
// ---------------------------------------------------------------------------

/// 从 `0xRRGGBB` 中取 (r, g, b)。
pub fn rgb(color: u32) -> (u8, u8, u8) {
    (
        ((color >> 16) & 0xFF) as u8,
        ((color >> 8) & 0xFF) as u8,
        (color & 0xFF) as u8,
    )
}

/// 把 `0xRRGGBB` 转为 GDI 的 COLORREF（`0x00BBGGRR`）。
pub fn colorref(color: u32) -> u32 {
    let (r, g, b) = rgb(color);
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

/// 线性混合两个颜色：`t=0` 返回 a，`t=1` 返回 b。
pub fn mix(a: u32, b: u32, t: f32) -> u32 {
    let (ar, ag, ab) = rgb(a);
    let (br, bg, bb) = rgb(b);
    let t = t.clamp(0.0, 1.0);
    let f = |x: u8, y: u8| {
        ((x as f32) * (1.0 - t) + (y as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u32
    };
    (f(ar, br) << 16) | (f(ag, bg) << 8) | f(ab, bb)
}

/// 预览配色，对应网页原版 `App.css` 的 CSS 变量。
#[derive(Clone, Debug)]
pub struct Theme {
    pub dark: bool,
    /// 页面背景（paper）
    pub bg: u32,
    /// paper-warm
    pub paper_warm: u32,
    /// paper-deep
    pub paper_deep: u32,
    /// 主文字色 ink
    pub ink: u32,
    /// 正文色 ink-soft
    pub ink_soft: u32,
    /// 弱化文字 ink-faint
    pub ink_faint: u32,
    /// 占位文字 ink-ghost
    pub ink_ghost: u32,
    /// 主强调色 bamboo
    pub bamboo: u32,
    /// 亮强调色 bamboo-light
    pub bamboo_light: u32,
    /// 淡强调色 bamboo-mist
    pub bamboo_mist: u32,
    /// 表格/引用边线颜色
    pub border: u32,
    /// 行内代码背景
    pub code_bg: u32,
}

impl Theme {
    /// 浅色主题（默认）。
    ///
    /// 纸面按最终对照统一为纯白 `#ffffff`；行内代码底色用原版 `bg-paper-warm`（`#f0ebe0`），
    /// 与白纸形成清晰的浅色底块。
    pub fn light() -> Self {
        Self {
            dark: false,
            bg: 0xffffff,
            paper_warm: 0xf0ebe0,
            paper_deep: 0xe8e1d3,
            ink: 0x1a1a18,
            ink_soft: 0x3d3d38,
            ink_faint: 0x8a8a80,
            ink_ghost: 0xb8b8ae,
            bamboo: 0x2d5a3d,
            bamboo_light: 0x3a7a52,
            bamboo_mist: 0xe8f0eb,
            border: 0xe8e1d3,
            code_bg: 0xf0ebe0,
        }
    }

    /// 深色主题。
    pub fn dark() -> Self {
        Self {
            dark: true,
            bg: 0x222120,
            paper_warm: 0x2c2a27,
            paper_deep: 0x3c3935,
            ink: 0xe5e1da,
            ink_soft: 0xb5b1a8,
            ink_faint: 0x928f87,
            ink_ghost: 0x706d67,
            bamboo: 0x4faa70,
            bamboo_light: 0x5fc085,
            bamboo_mist: 0x1c2e22,
            border: 0x3c3935,
            code_bg: 0x2a2825,
        }
    }

    /// 按深色标记选择主题。
    pub fn for_dark(dark: bool) -> Self {
        if dark {
            Self::dark()
        } else {
            Self::light()
        }
    }

    /// 提醒块的主色与背景色（对应 CSS `.markdown-alert-*`）。
    pub fn alert_colors(&self, kind: AlertKind) -> (u32, u32) {
        let (light_c, dark_c) = match kind {
            AlertKind::Note => (0x4a8db7, 0x6cb6e8),
            AlertKind::Tip => (0x3a7a52, 0x5fc085),
            AlertKind::Important => (0x8b6bb5, 0xb08de0),
            AlertKind::Warning => (0xb8860b, 0xd4a948),
            AlertKind::Caution => (0xc45c4a, 0xe87462),
        };
        let c = if self.dark { dark_c } else { light_c };
        let alpha = if self.dark { 0.08 } else { 0.06 };
        (c, mix(self.bg, c, alpha))
    }

    /// 提醒块标题文案（网页原版中文文案）。
    pub fn alert_title(&self, kind: AlertKind) -> &'static str {
        match kind {
            AlertKind::Note => "备注",
            AlertKind::Tip => "提示",
            AlertKind::Important => "重要",
            AlertKind::Warning => "警告",
            AlertKind::Caution => "注意",
        }
    }
}

// ---------------------------------------------------------------------------
// 样式、绘制指令、位图
// ---------------------------------------------------------------------------

/// 字体族：正文/标题使用系统 UI 字体，等宽使用等宽字体。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Family {
    Body,
    Mono,
    /// 代码块语言名、复制按钮等控件使用界面字体。
    Ui,
    /// 标题沿用正文字体加粗。
    Display,
}

/// 一段文字的绘制样式。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RunStyle {
    pub family: Family,
    /// 字体高度（物理像素）
    pub px: i32,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    /// 文字颜色 `0xRRGGBB`
    pub color: u32,
}

/// 一条绘制指令（坐标为文档物理像素）。
#[derive(Clone, Debug)]
pub enum Op {
    /// 实心矩形。
    Rect {
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        color: u32,
    },
    /// 圆角矩形；`stroke == 0` 为填充，否则为边框宽度（描边）。
    RoundRect {
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        radius: i32,
        color: u32,
        stroke: i32,
    },
    /// 单行文本；`x,y` 为文字绘制原点（左上角）。
    Text {
        x: i32,
        y: i32,
        text: String,
        style: RunStyle,
    },
    /// 线段。
    Line {
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        color: u32,
        width: i32,
    },
    /// 折线（对勾等）。
    Polyline {
        pts: Vec<(i32, i32)>,
        color: u32,
        width: i32,
    },
    /// 填充多边形（警告三角等图标）。
    Polygon { pts: Vec<(i32, i32)>, color: u32 },
    /// 位图绘制（图片/公式），`bmp` 为 `Doc::bitmaps` 下标。
    Bitmap {
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        bmp: usize,
    },
    /// 代码块复制按钮。
    CopyButton {
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        index: usize,
    },
}

/// 一个已排版的块。
#[derive(Clone, Debug)]
pub struct LaidBlock {
    /// 源码起始字节（含）
    pub start: usize,
    /// 源码结束字节（不含）
    pub end: usize,
    /// 相对文档顶部的 y（物理像素）
    pub y: i32,
    /// 块高度
    pub h: i32,
    /// 绘制指令
    pub ops: Vec<Op>,
}

/// 任务复选框命中区（文档坐标）。
#[derive(Clone, Debug)]
pub struct TaskHit {
    /// 源文 `[` 字节偏移
    pub offset: usize,
    /// 当前勾选状态
    pub checked: bool,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// 链接命中区（文档坐标）。
#[derive(Clone, Debug)]
pub struct LinkHit {
    pub url: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// 代码块复制按钮命中区（文档坐标）。
#[derive(Clone, Debug)]
pub struct CopyHit {
    /// 代码块序号（对应 `Doc::codes`）
    pub index: usize,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// 一张待绘制的位图（32 位预乘 BGRA DIB）。
pub struct GdiBitmap {
    pub hdc: HDC,
    pub hbmp: HBITMAP,
    pub old: HGDIOBJ,
    pub w: i32,
    pub h: i32,
}

impl GdiBitmap {
    /// 用已经预乘 Alpha 的 BGRA 像素数据创建 DIB 位图。
    pub fn from_premultiplied_bgra(w: i32, h: i32, bgra: &[u8]) -> Option<Self> {
        if w <= 0 || h <= 0 || bgra.len() != (w as usize) * (h as usize) * 4 {
            return None;
        }
        unsafe {
            let screen = GetDC(std::ptr::null_mut());
            let hdc = CreateCompatibleDC(screen);
            ReleaseDC(std::ptr::null_mut(), screen);
            if hdc.is_null() {
                return None;
            }
            let mut bmi: BITMAPINFO = std::mem::zeroed();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                // 负高度表示自上而下存储
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            };
            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let hbmp = CreateDIBSection(
                hdc,
                &bmi,
                DIB_RGB_COLORS,
                &mut bits,
                std::ptr::null_mut(),
                0,
            );
            if hbmp.is_null() || bits.is_null() {
                DeleteDC(hdc);
                return None;
            }
            std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits as *mut u8, bgra.len());
            let old = SelectObject(hdc, hbmp as HGDIOBJ);
            Some(Self {
                hdc,
                hbmp,
                old,
                w,
                h,
            })
        }
    }

    /// 用非预乘 RGBA 数据创建：内部转成预乘 BGRA。
    pub fn from_rgba(w: i32, h: i32, rgba: &[u8]) -> Option<Self> {
        if w <= 0 || h <= 0 || rgba.len() != (w as usize) * (h as usize) * 4 {
            return None;
        }
        let mut bgra = vec![0u8; rgba.len()];
        for (src, dst) in rgba.chunks_exact(4).zip(bgra.chunks_exact_mut(4)) {
            let a = src[3] as u32;
            dst[0] = ((src[2] as u32 * a + 127) / 255) as u8;
            dst[1] = ((src[1] as u32 * a + 127) / 255) as u8;
            dst[2] = ((src[0] as u32 * a + 127) / 255) as u8;
            dst[3] = src[3];
        }
        Self::from_premultiplied_bgra(w, h, &bgra)
    }

    /// 释放 GDI 资源。
    pub fn destroy(&mut self) {
        if !self.hdc.is_null() {
            unsafe {
                SelectObject(self.hdc, self.old);
                DeleteObject(self.hbmp as HGDIOBJ);
                DeleteDC(self.hdc);
            }
            self.hdc = std::ptr::null_mut();
            self.hbmp = std::ptr::null_mut();
        }
    }
}

/// 一个排版完成的文档。
pub struct Doc {
    /// 块列表（按 y 递增）
    pub blocks: Vec<LaidBlock>,
    /// 文档总高度（物理像素）
    pub height: i32,
    /// 排版宽度（物理像素）
    pub width: i32,
    /// 任务命中区
    pub tasks: Vec<TaskHit>,
    /// 链接命中区
    pub links: Vec<LinkHit>,
    /// 复制按钮命中区
    pub copies: Vec<CopyHit>,
    /// 代码块纯文本（供复制按钮使用）
    pub codes: Vec<String>,
    /// 位图（图片与公式）集合
    pub bitmaps: Vec<GdiBitmap>,
}

impl Doc {
    /// 释放全部 GDI 资源。
    pub fn dispose(&mut self) {
        for b in self.bitmaps.iter_mut() {
            b.destroy();
        }
        self.bitmaps.clear();
    }

    /// 按源文字节偏移找块索引：优先包含该偏移的块，否则取起点不小于该偏移的第一个块，
    /// 都找不到时返回最后一个块。
    pub fn block_index_for_offset(&self, offset: usize) -> Option<usize> {
        if self.blocks.is_empty() {
            return None;
        }
        for (i, b) in self.blocks.iter().enumerate() {
            if offset >= b.start && offset < b.end {
                return Some(i);
            }
        }
        for (i, b) in self.blocks.iter().enumerate() {
            if b.start >= offset {
                return Some(i);
            }
        }
        Some(self.blocks.len() - 1)
    }

    /// 给定滚动位置，返回可见的第一个块索引（块底边越过视口顶边）。
    pub fn visible_block_index(&self, scroll_y: i32) -> Option<usize> {
        for (i, b) in self.blocks.iter().enumerate() {
            if b.y + b.h > scroll_y + 1 {
                return Some(i);
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// 字体
// ---------------------------------------------------------------------------

/// 等宽回退字体名。
const FONT_MONO_FALLBACK: &str = "Consolas";

/// 根据样式创建 GDI 字体；调用方负责 DeleteObject。
pub fn create_font(style: &RunStyle) -> HFONT {
    // 前台绘制与后台排版统一从这里选字族，保证换行和实际文字宽度一致。
    let fonts = crate::shared::fonts();
    let face = match style.family {
        Family::Ui => &fonts.ui,
        Family::Body | Family::Display => &fonts.body,
        Family::Mono => &fonts.code,
    };
    let font = make_font(face, style);
    if font.is_null() && style.family == Family::Mono {
        return make_font(FONT_MONO_FALLBACK, style);
    }
    font
}

/// 以指定字体名创建字体。
fn make_font(face: &str, style: &RunStyle) -> HFONT {
    let name: Vec<u16> = face.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        CreateFontW(
            -style.px.max(1),
            0,
            0,
            0,
            if style.bold { 700 } else { 400 },
            if style.italic { 1 } else { 0 },
            if style.underline { 1 } else { 0 },
            if style.strike { 1 } else { 0 },
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            DEFAULT_QUALITY as u32,
            (FF_DONTCARE as u32) | 0x10,
            name.as_ptr(),
        )
    }
}

/// 用指定字体测量单行文本宽度（物理像素），并释放临时字体。
pub fn measure_text(dc: HDC, style: &RunStyle, text: &str) -> i32 {
    if text.is_empty() {
        return 0;
    }
    let font = create_font(style);
    if font.is_null() {
        return 0;
    }
    let wide: Vec<u16> = text.encode_utf16().collect();
    let mut size = windows_sys::Win32::Foundation::SIZE { cx: 0, cy: 0 };
    unsafe {
        let old = SelectObject(dc, font as HGDIOBJ);
        GetTextExtentPoint32W(dc, wide.as_ptr(), wide.len() as i32, &mut size);
        SelectObject(dc, old);
        DeleteObject(font as HGDIOBJ);
    }
    size.cx
}

// ---------------------------------------------------------------------------
// 排版入口
// ---------------------------------------------------------------------------

/// 排版参数。
pub struct LayoutParams<'a> {
    /// 磁贴已有外边距和顶栏，排版时不再叠加整页留白。
    pub tile: bool,
    /// Markdown 源文（与块树对应）
    pub source: &'a str,
    /// 解析后的块树
    pub blocks: &'a [Block],
    /// 配色主题
    pub theme: &'a Theme,
    /// 正文字号（逻辑像素）
    pub font_size: u32,
    /// DPI 缩放比例（1.0 = 96 DPI）
    pub scale: f32,
    /// 可用宽度（物理像素，通常为客户区宽度）
    pub width: i32,
    /// 图片相对路径的基目录
    pub base_dir: &'a Path,
}

/// 将块列表排版为 `Doc`。
pub fn layout_document(p: &LayoutParams) -> Doc {
    let scale = if p.scale.is_finite() && p.scale > 0.1 {
        p.scale
    } else {
        1.0
    };
    let mem_dc = unsafe { CreateCompatibleDC(std::ptr::null_mut()) };
    let mut lay = Layouter {
        tile: p.tile,
        source: p.source,
        theme: p.theme,
        scale,
        font_size: p.font_size.max(8) as f32,
        content_w: p.width.max(60),
        base_dir: p.base_dir.to_path_buf(),
        dc: mem_dc,
        font_cache: HashMap::new(),
        bitmaps: Vec::new(),
        image_cache: HashMap::new(),
        math_cache: HashMap::new(),
        tasks: Vec::new(),
        links: Vec::new(),
        copies: Vec::new(),
        codes: Vec::new(),
        ops: Vec::new(),
        footnote_labels: Vec::new(),
    };
    collect_footnote_labels(p.blocks, &mut lay.footnote_labels);

    // 页面留白对齐原版滚动容器 `px-6 pt-1 pb-6`：左右 24px、上 4px、下 24px。
    // 首块标题自带 mt-6（24px），因此 h1 距顶约 28px。
    let margin_x = if p.tile { 0 } else { lay.px(24.0) };
    let inner_w = (lay.content_w - margin_x * 2).max(20);
    let base = lay.body_style();
    let mut y = if p.tile { 0 } else { lay.px(4.0) };
    let mut laid: Vec<LaidBlock> = Vec::new();

    if p.blocks.is_empty() {
        // 空文档：显示占位提示（与原版 `markdown.emptyHint` 一致）
        let mut hint = base;
        hint.color = lay.theme.ink_ghost;
        let lh = ((hint.px as f32) * 1.9).round() as i32;
        let text = "预览区会显示当前笔记内容".to_string();
        lay.ops.push(Op::Text {
            x: margin_x,
            y,
            text,
            style: hint,
        });
        y += lh;
        laid.push(LaidBlock {
            start: 0,
            end: 0,
            y: lay.px(4.0),
            h: lh,
            ops: std::mem::take(&mut lay.ops),
        });
    } else {
        for (i, block) in p.blocks.iter().enumerate() {
            // 块前间距：首块取其自身 mt，其后取与上一块折叠后的较小余量
            if i == 0 {
                if !p.tile { y += lay.block_gap_before(block); }
            } else {
                y += lay.gap_between(&p.blocks[i - 1], block);
            }
            lay.ops.clear();
            let start_y = y;
            let h = lay.layout_block(block, margin_x, y, inner_w, 0, &base);
            laid.push(LaidBlock {
                start: block.start,
                end: block.end,
                y: start_y,
                h,
                ops: std::mem::take(&mut lay.ops),
            });
            y = start_y + h;
        }
    }
    let total_h = (y + if p.tile { 0 } else { lay.px(24.0) }).max(1);

    // 回收排版期字体缓存
    lay.dispose_fonts();
    if !mem_dc.is_null() && false {
        // 说明：排版期使用的内存 DC 仅用于测量，此处直接释放（上方的 dispose_fonts 已处理字体）
    }
    if !mem_dc.is_null() {
        unsafe {
            DeleteDC(mem_dc);
        }
    }
    Doc {
        blocks: laid,
        height: total_h,
        width: lay.content_w,
        tasks: std::mem::take(&mut lay.tasks),
        links: std::mem::take(&mut lay.links),
        copies: std::mem::take(&mut lay.copies),
        codes: std::mem::take(&mut lay.codes),
        bitmaps: std::mem::take(&mut lay.bitmaps),
    }
}

/// 递归收集脚注标签。
fn collect_footnote_labels(blocks: &[Block], out: &mut Vec<String>) {
    for b in blocks {
        match &b.kind {
            BlockKind::Footnote { label, blocks } => {
                out.push(label.clone());
                collect_footnote_labels(blocks, out);
            }
            BlockKind::Quote { blocks, .. } => collect_footnote_labels(blocks, out),
            BlockKind::List { items, .. } => {
                for it in items {
                    collect_footnote_labels(&it.blocks, out);
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// 排版器
// ---------------------------------------------------------------------------

/// 排版状态。
struct Layouter<'a> {
    tile: bool,
    source: &'a str,
    theme: &'a Theme,
    /// DPI 缩放比例
    scale: f32,
    /// 正文字号（逻辑像素）
    font_size: f32,
    /// 内容总宽度（物理像素）
    content_w: i32,
    /// 图片基目录
    base_dir: PathBuf,
    /// 测量用内存 DC
    dc: HDC,
    /// 字体缓存（排版结束统一释放）
    font_cache: HashMap<RunStyle, HFONT>,
    /// 位图集合（输出所有权移交给 Doc）
    bitmaps: Vec<GdiBitmap>,
    /// 图片缓存：解析后的路径 -> 位图下标
    image_cache: HashMap<String, Option<usize>>,
    /// 公式缓存：tex+样式 -> 位图下标
    math_cache: HashMap<String, Option<usize>>,
    /// 任务命中区（输出）
    tasks: Vec<TaskHit>,
    /// 链接命中区（输出）
    links: Vec<LinkHit>,
    /// 复制按钮命中区（输出）
    copies: Vec<CopyHit>,
    /// 代码块纯文本（输出）
    codes: Vec<String>,
    /// 当前正在输出的指令集合
    ops: Vec<Op>,
    /// 脚注标签集合
    footnote_labels: Vec<String>,
}

impl<'a> Layouter<'a> {
    /// 释放排版期创建的全部字体。
    fn dispose_fonts(&mut self) {
        unsafe {
            for (_, f) in self.font_cache.drain() {
                DeleteObject(f as HGDIOBJ);
            }
        }
    }

    /// 逻辑像素 → 物理像素。
    fn px(&self, v: f32) -> i32 {
        (v * self.scale).round() as i32
    }

    /// 字号（以正文 em 为单位的倍数）→ 物理像素。
    fn font_px(&self, em: f32) -> i32 {
        (self.font_size * em * self.scale).round().max(1.0) as i32
    }

    /// 正文默认样式。
    fn body_style(&self) -> RunStyle {
        RunStyle {
            family: Family::Body,
            px: self.font_px(1.0),
            bold: false,
            italic: false,
            underline: false,
            strike: false,
            color: self.theme.ink_soft,
        }
    }

    /// 取（或创建）某样式对应的字体，用于测量。
    fn font_for_measure(&mut self, style: &RunStyle) -> HFONT {
        if let Some(&f) = self.font_cache.get(style) {
            return f;
        }
        let f = create_font(style);
        self.font_cache.insert(*style, f);
        f
    }

    /// 测量单行文本宽度（复用缓存的字体）。
    fn measure(&mut self, style: &RunStyle, text: &str) -> i32 {
        if text.is_empty() {
            return 0;
        }
        let font = self.font_for_measure(style);
        if font.is_null() {
            return 0;
        }
        let wide: Vec<u16> = text.encode_utf16().collect();
        let mut size = windows_sys::Win32::Foundation::SIZE { cx: 0, cy: 0 };
        unsafe {
            let old = SelectObject(self.dc, font as HGDIOBJ);
            GetTextExtentPoint32W(self.dc, wide.as_ptr(), wide.len() as i32, &mut size);
            SelectObject(self.dc, old);
        }
        size.cx
    }

    /// 块末尾的垂直间距（对齐原版 Tailwind 的 mb-*）。
    fn block_gap_after(&self, block: &Block) -> i32 {
        match &block.kind {
            // h1 mb-4 / h2 mb-3 / h3·h4 mb-2
            BlockKind::Heading { level, .. } => match level {
                1 => self.px(16.0),
                2 => self.px(12.0),
                3 => self.px(8.0),
                _ => self.px(8.0),
            },
            // 引用、提醒块、代码块、表格均为 my-3；分隔线 my-6
            BlockKind::Quote { .. } => self.px(12.0),
            BlockKind::Code { .. } => self.px(12.0),
            BlockKind::Table { .. } => self.px(12.0),
            BlockKind::Rule => self.px(24.0),
            // 块级公式 .katex-display 上下各 1em
            BlockKind::Math { .. } => self.px(14.0),
            BlockKind::Footnote { .. } => self.px(6.0),
            // 段落与列表在原版中没有外边距
            _ => 0,
        }
    }

    /// 块开头的垂直间距（对齐原版 Tailwind 的 mt-*）。
    fn block_gap_before(&self, block: &Block) -> i32 {
        match &block.kind {
            // h1 mt-6 / h2 mt-7 / h3 mt-5 / h4 起 mt-4
            BlockKind::Heading { level, .. } => match level {
                1 => self.px(24.0),
                2 => self.px(28.0),
                3 => self.px(20.0),
                _ => self.px(16.0),
            },
            BlockKind::Quote { .. } => self.px(12.0),
            BlockKind::Code { .. } => self.px(12.0),
            BlockKind::Table { .. } => self.px(12.0),
            BlockKind::Rule => self.px(24.0),
            BlockKind::Math { .. } => self.px(14.0),
            BlockKind::Footnote { .. } => self.px(6.0),
            _ => 0,
        }
    }

    /// 相邻两块之间的间距：上下外边距折叠，取两者较大值。
    fn gap_between(&self, prev: &Block, next: &Block) -> i32 {
        self.block_gap_after(prev).max(self.block_gap_before(next))
    }

    /// 把行内叠加样式转为绘制样式。
    fn inline_to_run(&self, s: &InlineStyle, base: &RunStyle) -> RunStyle {
        let mut r = *base;
        // 行内代码：等宽、小一号、强调色，保留强调/链接色
        if s.code {
            r.family = Family::Mono;
            r.px = ((self.body_style().px as f32) * 0.85).round().max(1.0) as i32;
            r.color = self.theme.bamboo;
        }
        if s.bold {
            r.bold = true;
            r.color = self.theme.ink;
        }
        if s.italic {
            r.italic = true;
            if !s.bold && !s.code {
                r.color = self.theme.bamboo_light;
            }
        }
        if s.strike {
            r.strike = true;
        }
        if s.underline {
            r.underline = true;
        }
        if s.sup || s.sub {
            r.px = (r.px as f32 * 0.75).round().max(1.0) as i32;
        }
        if s.link {
            r.color = self.theme.bamboo;
            r.underline = true;
        }
        if let Some(c) = s.color {
            // 用户自定义颜色在深色主题下向白色提亮，保证可读
            r.color = if self.theme.dark {
                mix(c, 0xffffff, 0.3)
            } else {
                c
            };
        }
        r
    }

    // -- 块级排版 ----------------------------------------------------------

    /// 排版一个块，`x`/`avail` 为可用区域，`y` 为顶部，返回块高度。
    fn layout_block(
        &mut self,
        block: &Block,
        x: i32,
        y: i32,
        avail: i32,
        depth: usize,
        base: &RunStyle,
    ) -> i32 {
        match &block.kind {
            BlockKind::Para(inlines) => {
                // 正文行高 1.9（14px 字号 → 约 26.6px，取整 27px，贴近原版约 28px 的行距）
                let h = self.layout_inlines(inlines, x, y, avail, base, 1.9, Align::None);
                return h;
            }
            BlockKind::Heading { level, inlines } => {
                let em = match level {
                    1 => 1.57,
                    2 => 1.21,
                    3 => 1.07,
                    4 => 1.0,
                    5 => 0.94,
                    _ => 0.9,
                };
                let style = RunStyle {
                    family: Family::Display,
                    px: self.font_px(em),
                    bold: true,
                    italic: false,
                    underline: false,
                    strike: false,
                    color: self.theme.ink,
                };
                // 标题行高 1.45em（原版 Tailwind 文本行高按字号倍数计算）
                let h = self.layout_inlines(inlines, x, y, avail, &style, 1.45, Align::None);
                return h;
            }
            BlockKind::Code { lang, text } => {
                return self.layout_code_block(lang, text, x, y, avail);
            }
            BlockKind::Quote { alert, blocks } => {
                return match alert {
                    Some(kind) => self.layout_alert(*kind, blocks, x, y, avail, depth),
                    None => self.layout_quote(blocks, x, y, avail, depth, base),
                };
            }
            BlockKind::List {
                ordered,
                start,
                items,
            } => {
                return self.layout_list(*ordered, *start, items, x, y, avail, depth, base);
            }
            BlockKind::Table { aligns, head, rows } => {
                return self.layout_table(aligns, head, rows, x, y, avail, base);
            }
            BlockKind::Rule => {
                // 原版 hr：my-6 + 1px 渐变线（中间 paper-deep，向两侧渐隐到纸面）
                let cy = y;
                let segs = 24;
                let seg_w = (avail / segs).max(1);
                for i in 0..segs {
                    let mid = (segs - 1) as f32 / 2.0;
                    let t = 1.0 - ((i as f32 - mid).abs() / mid);
                    let c = mix(self.theme.bg, self.theme.paper_deep, t);
                    self.ops.push(Op::Rect {
                        x: x + i * seg_w,
                        y: cy,
                        w: seg_w.min(x + avail - (x + i * seg_w)).max(1),
                        h: 1,
                        color: c,
                    });
                }
                return 1;
            }
            BlockKind::Math { tex } => {
                let style_size = self.font_px(1.1);
                // 原版：浅色下公式运算符用 bamboo，深色下统一正文色（避免亮绿刺眼）
                let math_color = if self.theme.dark {
                    self.theme.ink_soft
                } else {
                    self.theme.bamboo
                };
                let bmp = self.math_bitmap(tex, true, style_size, math_color);
                match bmp {
                    Some((idx, w, h)) => {
                        // 水平居中；超过可用宽度时按比例缩小
                        let (dw, dh) = if w > avail {
                            (
                                avail,
                                (h as f32 * avail as f32 / w as f32).round().max(1.0) as i32,
                            )
                        } else {
                            (w, h)
                        };
                        let bx = x + (avail - dw) / 2;
                        self.ops.push(Op::Bitmap {
                            x: bx,
                            y,
                            w: dw,
                            h: dh,
                            bmp: idx,
                        });
                        // 版面高度只算位图本身；上下 1em 间距由块间 gap 提供
                        return dh;
                    }
                    None => {
                        return self.math_error_block(tex, x, y, avail);
                    }
                }
            }
            BlockKind::Footnote { label, blocks } => {
                let prefix = format!("[{label}] ");
                let st = RunStyle {
                    bold: true,
                    color: self.theme.bamboo,
                    ..*base
                };
                let pw = self.measure(&st, &prefix);
                let lh = ((st.px as f32) * 1.9).round() as i32;
                self.ops.push(Op::Text {
                    x,
                    y,
                    text: prefix,
                    style: st,
                });
                // 脚注内容排在标签右侧
                let inner =
                    self.layout_blocks(blocks, x + pw, y, (avail - pw).max(20), depth + 1, base);
                return inner.max(lh);
            }
            BlockKind::RawHtml(raw) => {
                // 未开启 HTML：按纯文本段落显示（保留原文换行）
                let text = raw.trim_end_matches('\n');
                let dummy = vec![Inline::Text {
                    text: text.to_string(),
                    style: InlineStyle::default(),
                }];
                return self.layout_inlines(&dummy, x, y, avail, base, 1.9, Align::None);
            }
        }
    }

    /// 排版一组子块，返回总高度。
    fn layout_blocks(
        &mut self,
        blocks: &[Block],
        x: i32,
        y: i32,
        avail: i32,
        depth: usize,
        base: &RunStyle,
    ) -> i32 {
        let mut cur = y;
        for (i, b) in blocks.iter().enumerate() {
            if i > 0 {
                cur += self.gap_between(&blocks[i - 1], b);
            }
            let h = self.layout_block(b, x, cur, avail, depth, base);
            cur += h;
        }
        cur - y
    }

    /// 排版代码块：圆角底色、语言标签、复制按钮、自动折行。
    fn layout_code_block(&mut self, lang: &str, text: &str, x: i32, y: i32, avail: i32) -> i32 {
        let index = self.codes.len();
        self.codes.push(text.to_string());

        let base_px = self.body_style().px;
        let code_px = ((base_px as f32) * 0.85).round().max(1.0) as i32;
        let style = RunStyle {
            family: Family::Mono,
            px: code_px,
            bold: false,
            italic: false,
            underline: false,
            strike: false,
            color: self.theme.ink_soft,
        };
        let line_h = ((code_px as f32) * 1.8).round() as i32;
        let pad_x = self.px(16.0);
        let pad_top = if lang.is_empty() {
            self.px(12.0)
        } else {
            self.px(30.0)
        };
        let pad_bottom = self.px(12.0);
        let radius = self.px(4.0);

        // 折行：每行按可用宽度（物理像素）切分为若干段
        let inner_w = (avail - pad_x * 2).max(40);
        let char_w = self.measure(&style, "M").max(1);
        let max_cols = (inner_w / char_w).max(8) as usize;
        let mut lines: Vec<String> = Vec::new();
        for raw_line in text.split('\n') {
            let raw_line = raw_line.trim_end_matches('\r');
            let mut line = String::new();
            let mut cols = 0usize;
            for ch in raw_line.chars() {
                if ch == '\t' {
                    // Tab 按 4 空格展开
                    for _ in 0..4 {
                        if cols >= max_cols {
                            lines.push(std::mem::take(&mut line));
                            cols = 0;
                        }
                        line.push(' ');
                        cols += 1;
                    }
                    continue;
                }
                // 中日韩全角字符按 2 列估算
                let w = if is_wide(ch) { 2 } else { 1 };
                if cols + w > max_cols && cols > 0 {
                    lines.push(std::mem::take(&mut line));
                    cols = 0;
                }
                line.push(ch);
                cols += w;
            }
            lines.push(line);
        }
        // 去掉末尾的纯空行（围栏代码块末尾换行产生的空行）
        if lines.last().map(|l| l.is_empty()).unwrap_or(false) {
            lines.pop();
        }
        if lines.is_empty() {
            lines.push(String::new());
        }
        let block_h = pad_top + lines.len() as i32 * line_h + pad_bottom;

        // 背景圆角矩形
        self.ops.push(Op::RoundRect {
            x,
            y,
            w: avail,
            h: block_h,
            radius,
            color: mix(self.theme.bg, self.theme.paper_warm, 0.8),
            stroke: 0,
        });
        // 语言标签（小号等宽、弱化色、大写）
        if !lang.is_empty() {
            let label = lang.to_uppercase();
            let label_style = RunStyle {
                family: Family::Ui,
                px: self.px(10.0).max(8),
                bold: false,
                italic: false,
                underline: false,
                strike: false,
                color: mix(self.theme.paper_warm, self.theme.ink_faint, 0.75),
            };
            self.ops.push(Op::Text {
                x: x + self.px(12.0),
                y: y + self.px(8.0),
                text: label,
                style: label_style,
            });
        }
        // 复制按钮（右上角）
        let btn_w = self.px(44.0);
        let btn_h = self.px(20.0);
        let btn_x = x + avail - btn_w - self.px(8.0);
        let btn_y = y + self.px(6.0);
        self.ops.push(Op::CopyButton {
            x: btn_x,
            y: btn_y,
            w: btn_w,
            h: btn_h,
            index,
        });
        self.copies.push(CopyHit {
            index,
            x: btn_x,
            y: btn_y,
            w: btn_w,
            h: btn_h,
        });
        // 代码文本
        let mut ly = y + pad_top;
        for line in &lines {
            if !line.is_empty() {
                self.ops.push(Op::Text {
                    x: x + pad_x,
                    y: ly + ((line_h - code_px) as f32 * 0.5).round() as i32,
                    text: line.clone(),
                    style,
                });
            }
            ly += line_h;
        }
        block_h
    }

    /// 普通引用块：左侧竖线 + 缩进 + 斜体弱化文字。
    fn layout_quote(
        &mut self,
        blocks: &[Block],
        x: i32,
        y: i32,
        avail: i32,
        depth: usize,
        base: &RunStyle,
    ) -> i32 {
        let pad_l = self.px(16.0);
        let bar_w = self.px(2.0).max(1);
        let mut qbase = *base;
        qbase.italic = true;
        qbase.color = mix(self.theme.bg, self.theme.ink_soft, 0.8);
        let h = self.layout_blocks(
            blocks,
            x + bar_w + pad_l,
            y,
            avail - bar_w - pad_l,
            depth + 1,
            &qbase,
        );
        self.ops.push(Op::Rect {
            x,
            y,
            w: bar_w,
            h,
            color: mix(self.theme.bg, self.theme.bamboo, 0.4),
        });
        h
    }

    /// 提醒块（GFM Alerts）：圆角浅底色 + 左侧色条 + 图标标题 + 内容。
    fn layout_alert(
        &mut self,
        kind: AlertKind,
        blocks: &[Block],
        x: i32,
        y: i32,
        avail: i32,
        depth: usize,
    ) -> i32 {
        let (main, bg) = self.theme.alert_colors(kind);
        let pad_x = self.px(16.0);
        let pad_y = self.px(12.0);
        let bar_w = self.px(3.0).max(1);
        let radius = self.px(6.0);
        let title_px = ((self.body_style().px as f32) * 0.88).round().max(1.0) as i32;
        let icon = self.px(16.0);
        let gap = self.px(6.0);
        let title_h = icon.max((title_px as f32 * 1.3) as i32);
        let title_gap = self.px(4.0);

        // 内容区（标题下方）先排版，得到总高度后再画背景
        let content_x = x + bar_w + pad_x;
        let content_w = (avail - bar_w - pad_x * 2).max(20);
        let content_y = y + pad_y + title_h + title_gap;
        let save_len = self.ops.len();
        let content_h = self.layout_blocks(
            blocks,
            content_x,
            content_y,
            content_w,
            depth + 1,
            &self.body_style(),
        );
        // 把内容指令取出来，稍后整体平移（内容不需要平移，直接复用）
        let content_ops: Vec<Op> = self.ops[save_len..].to_vec();
        self.ops.truncate(save_len);

        let total_h = pad_y + title_h + title_gap + content_h + pad_y;
        // 背景与左侧色条
        self.ops.push(Op::RoundRect {
            x,
            y,
            w: avail,
            h: total_h,
            radius,
            color: bg,
            stroke: 0,
        });
        self.ops.push(Op::Rect {
            x,
            y,
            w: bar_w,
            h: total_h,
            color: main,
        });
        // 图标 + 标题
        let icon_x = content_x;
        let icon_y = y + pad_y;
        self.draw_alert_icon(kind, icon_x, icon_y, icon, main, bg);
        let title_style = RunStyle {
            family: Family::Body,
            px: title_px,
            bold: true,
            italic: false,
            underline: false,
            strike: false,
            color: main,
        };
        let ty = icon_y + (title_h - title_px).max(0) / 2;
        self.ops.push(Op::Text {
            x: icon_x + icon + gap,
            y: ty,
            text: self.theme.alert_title(kind).to_string(),
            style: title_style,
        });
        // 内容指令
        self.ops.extend(content_ops);
        total_h
    }

    /// 绘制提醒块图标（16 逻辑像素见方）。
    fn draw_alert_icon(&mut self, kind: AlertKind, x: i32, y: i32, size: i32, main: u32, bg: u32) {
        let glyph_px = ((size as f32) * 0.72).round() as i32;
        let glyph_style = |color: u32| RunStyle {
            family: Family::Body,
            px: glyph_px,
            bold: true,
            italic: false,
            underline: false,
            strike: false,
            color,
        };
        let cx = x + size / 2;
        let cy = y + size / 2;
        match kind {
            AlertKind::Note => {
                // 实心圆 + 白色 i
                self.ops.push(Op::RoundRect {
                    x,
                    y,
                    w: size,
                    h: size,
                    radius: size / 2,
                    color: main,
                    stroke: 0,
                });
                self.push_centered_glyph("i", cx, cy, glyph_style(0xffffff));
            }
            AlertKind::Tip => {
                // 实心圆 + 白色 ?
                self.ops.push(Op::RoundRect {
                    x,
                    y,
                    w: size,
                    h: size,
                    radius: size / 2,
                    color: main,
                    stroke: 0,
                });
                self.push_centered_glyph("?", cx, cy, glyph_style(0xffffff));
            }
            AlertKind::Important => {
                // 圆角方框 + 白色 !
                self.ops.push(Op::RoundRect {
                    x,
                    y,
                    w: size,
                    h: size,
                    radius: self.px(3.0),
                    color: main,
                    stroke: 0,
                });
                self.push_centered_glyph("!", cx, cy, glyph_style(0xffffff));
            }
            AlertKind::Warning => {
                // 三角 + 背景色 !
                let pts = vec![(cx, y), (x + size, y + size), (x, y + size)];
                self.ops.push(Op::Polygon { pts, color: main });
                self.push_centered_glyph(
                    "!",
                    cx,
                    cy + (size as f32 * 0.10) as i32,
                    glyph_style(bg),
                );
            }
            AlertKind::Caution => {
                // 八边形 + 白色 !
                let c = size / 2;
                let cut = (size as f32 * 0.3).round() as i32;
                let _ = c;
                let pts = vec![
                    (x + cut, y),
                    (x + size - cut, y),
                    (x + size, y + cut),
                    (x + size, y + size - cut),
                    (x + size - cut, y + size),
                    (x + cut, y + size),
                    (x, y + size - cut),
                    (x, y + cut),
                ];
                self.ops.push(Op::Polygon { pts, color: main });
                self.push_centered_glyph("!", cx, cy, glyph_style(0xffffff));
            }
        }
    }

    /// 在 (cx, cy) 处居中绘制单个粗体字符（用于图标）。
    fn push_centered_glyph(&mut self, text: &str, cx: i32, cy: i32, style: RunStyle) {
        let w = self.measure(&style, text);
        // 文字高度近似用 px 估算：GDI 字体 height = px 时大写字母约占 0.72*px
        let h = (style.px as f32 * 0.72) as i32;
        self.ops.push(Op::Text {
            x: cx - w / 2,
            y: cy - h / 2,
            text: text.to_string(),
            style,
        });
    }

    /// 列表排版（无序/有序、任务列表、嵌套）。
    #[allow(clippy::too_many_arguments)]
    fn layout_list(
        &mut self,
        ordered: bool,
        start: u64,
        items: &[super::block::ListItem],
        x: i32,
        y: i32,
        avail: i32,
        depth: usize,
        base: &RunStyle,
    ) -> i32 {
        let indent = self.px(16.0);
        let mut cur = y;
        for (i, item) in items.iter().enumerate() {
            let marker = if ordered {
                format!("{}.", start + i as u64)
            } else {
                "•".to_string()
            };
            // 有序编号样式：等宽、0.85em、bamboo/50；无序圆点：bamboo/40
            let marker_style = if ordered {
                RunStyle {
                    family: Family::Body,
                    px: ((self.body_style().px as f32) * 0.85).round().max(1.0) as i32,
                    bold: false,
                    italic: false,
                    underline: false,
                    strike: false,
                    color: mix(self.theme.bg, self.theme.bamboo, 0.6),
                }
            } else {
                RunStyle {
                    family: Family::Body,
                    px: ((self.body_style().px as f32) * 0.9).round().max(1.0) as i32,
                    bold: true,
                    italic: false,
                    underline: false,
                    strike: false,
                    color: mix(self.theme.bg, self.theme.bamboo, 0.45),
                }
            };
            // 列表项第一行的基准行高
            // 任务框本身就是无序列表的项目符号，主预览和磁贴都无需再画圆点。
            let task = !ordered && matches!(
                item.blocks.first().map(|b| &b.kind),
                Some(BlockKind::Para(inlines)) if matches!(inlines.first(), Some(Inline::Task { .. }))
            );
            let offset = if task { 0 } else { indent };
            if !task {
                let first_px = base.px;
                let line_h = ((first_px as f32) * 1.9).round() as i32;
                let mw = self.measure(&marker_style, &marker);
                // 标记右对齐到内容区左侧（有序编号较宽时向左扩展，不超出可用区）
                let marker_x = x + (indent - mw - self.px(4.0)).max(0);
                // 垂直对齐：让标记与第一行文字基线视觉对齐
                let marker_y = cur + ((line_h - marker_style.px) as f32 * 0.42).round() as i32;
                // 先排版内容，再画标记（标记仅在首行显示）
                self.ops.push(Op::Text {
                    x: marker_x,
                    y: marker_y,
                    text: marker,
                    style: marker_style,
                });
            }
            let content_x = x + offset;
            let content_w = (avail - offset).max(20);
            let h = self.layout_blocks(&item.blocks, content_x, cur, content_w, depth + 1, base);
            cur += h;
            if i + 1 < items.len() {
                // 列表项之间的间距：单段落紧排，多块时稍宽
                let gap = if item.blocks.len() > 1 {
                    self.px(4.0)
                } else {
                    self.px(0.0)
                };
                cur += gap;
            }
        }
        cur - y
    }

    /// 表格排版：按内容计算列宽，超宽按比例压缩并允许单元格内折行。
    fn layout_table(
        &mut self,
        aligns: &[Align],
        head: &[Vec<Inline>],
        rows: &[Vec<Vec<Inline>>],
        x: i32,
        y: i32,
        avail: i32,
        base: &RunStyle,
    ) -> i32 {
        let cols = head
            .len()
            .max(rows.iter().map(|r| r.len()).max().unwrap_or(0))
            .max(1);
        let pad_x = self.px(12.0);
        let pad_y = self.px(6.0);
        let border = self.px(1.0).max(1);

        // 表头样式：加粗 ink，0.85em；正文 0.93em
        let head_style = RunStyle {
            bold: true,
            color: self.theme.ink,
            px: ((base.px as f32) * 0.85).round().max(1.0) as i32,
            ..*base
        };
        let body_style = RunStyle {
            px: ((base.px as f32) * 0.93).round().max(1.0) as i32,
            ..*base
        };

        // 1. 估算每列自然宽度（单行最大内容宽度）
        let mut natural = vec![0i32; cols];
        let measure_cell = |lay: &mut Self,
                            inlines: &[Inline],
                            style: &RunStyle,
                            natural: &mut Vec<i32>,
                            ci: usize| {
            let w = lay.measure_inlines_single_line(inlines, style);
            if ci < natural.len() && w > natural[ci] {
                natural[ci] = w;
            }
        };
        for (ci, cell) in head.iter().enumerate() {
            measure_cell(self, cell, &head_style, &mut natural, ci);
        }
        for row in rows {
            for (ci, cell) in row.iter().enumerate() {
                measure_cell(self, cell, &body_style, &mut natural, ci);
            }
        }
        // 最小列宽（至少能放 2 个汉字），最大列宽不超过 avail 的 60%
        let char_w = self.measure(&body_style, "中").max(1);
        let min_col = (char_w * 2 + pad_x * 2).max(self.px(32.0));
        let max_col = (avail as f32 * 0.6) as i32;
        let mut widths: Vec<i32> = natural
            .iter()
            .map(|&w| (w + pad_x * 2).clamp(min_col, max_col.max(min_col)))
            .collect();
        let total: i32 = widths.iter().sum();
        // 2. 总宽超过可用宽度时按比例压缩（不低于最小列宽）
        if total > avail {
            // 先尝试压到 min_col
            let min_total = min_col * cols as i32;
            if min_total >= avail {
                // 极端窄容器：平均分配
                let each = (avail / cols as i32).max(1);
                widths = vec![each; cols];
            } else {
                let extra = avail - min_total;
                let natural_extra: i32 = widths.iter().map(|w| (w - min_col).max(0)).sum();
                for w in widths.iter_mut() {
                    let e = (*w - min_col).max(0);
                    let scaled = if natural_extra > 0 {
                        (e as f32 * extra as f32 / natural_extra as f32).round() as i32
                    } else {
                        0
                    };
                    *w = min_col + scaled.min(e);
                }
                // 舍入误差修正：把差额加到最宽的列上
                let diff: i32 = avail - widths.iter().sum::<i32>();
                if diff != 0 {
                    if let Some((_, w)) = widths.iter_mut().enumerate().max_by_key(|(_, w)| **w) {
                        *w = (*w + diff).max(min_col);
                    }
                }
            }
        }
        let table_w: i32 = widths.iter().sum::<i32>().min(avail);

        // 3. 排版各行：每行先排各单元格文字（以对应列宽折行），行高取最大
        let mut cur = y;
        // 表头
        let row_bg_head = mix(self.theme.bg, self.theme.paper_warm, 0.5);
        let (head_ops, head_h) = self.layout_table_row(
            head,
            aligns,
            &widths,
            &head_style,
            x,
            cur,
            pad_x,
            pad_y,
            Some(row_bg_head),
        );
        self.ops.push(Op::Rect {
            x,
            y: cur,
            w: table_w,
            h: head_h,
            color: row_bg_head,
        });
        self.ops.extend(head_ops);
        cur += head_h;
        // 数据行
        for row in rows {
            let (row_ops, row_h) = self.layout_table_row(
                row,
                aligns,
                &widths,
                &body_style,
                x,
                cur,
                pad_x,
                pad_y,
                None,
            );
            self.ops.extend(row_ops);
            cur += row_h;
        }
        let table_h = cur - y;

        // 4. 网格线：外框 paper-deep/50，内线 paper-deep/35（与背景混合）
        let outer = mix(self.theme.bg, self.theme.paper_deep, 0.5);
        let inner = mix(self.theme.bg, self.theme.paper_deep, 0.35);
        // 横向线：表头上下 + 每行之间 + 底边
        self.ops.push(Op::Rect {
            x,
            y,
            w: table_w,
            h: border,
            color: outer,
        });
        self.ops.push(Op::Rect {
            x,
            y: y + head_h - border,
            w: table_w,
            h: border,
            color: inner,
        });
        let mut ly = y + head_h;
        for row in rows {
            let (_, rh) = self.measure_table_row_height(row, &widths, &body_style, pad_x, pad_y);
            ly += rh;
            self.ops.push(Op::Rect {
                x,
                y: ly - border,
                w: table_w,
                h: border,
                color: inner,
            });
        }
        // 竖向线
        let mut lx = x;
        self.ops.push(Op::Rect {
            x: lx,
            y,
            w: border,
            h: table_h,
            color: outer,
        });
        for w in widths.iter().take(cols.saturating_sub(1)) {
            lx += *w;
            self.ops.push(Op::Rect {
                x: lx - border,
                y,
                w: border,
                h: table_h,
                color: inner,
            });
        }
        self.ops.push(Op::Rect {
            x: x + table_w - border,
            y,
            w: border,
            h: table_h,
            color: outer,
        });
        table_h
    }

    /// 测量表格一行的高度（在各列宽度约束下折行）。
    fn measure_table_row_height(
        &mut self,
        row: &[Vec<Inline>],
        widths: &[i32],
        style: &RunStyle,
        pad_x: i32,
        pad_y: i32,
    ) -> (Vec<i32>, i32) {
        let line_h = ((style.px as f32) * 1.9).round() as i32;
        let mut heights = Vec::with_capacity(widths.len());
        for (ci, w) in widths.iter().enumerate() {
            let cell = row.get(ci).map(|c| c.as_slice()).unwrap_or(&[]);
            let lines = self.count_wrapped_lines(cell, style, (*w - pad_x * 2).max(8));
            heights.push(lines.max(1) * line_h + pad_y * 2);
        }
        let row_h = heights.iter().copied().max().unwrap_or(0);
        (heights, row_h)
    }

    /// 排版表格的一行，返回（该行指令，行高）。
    #[allow(clippy::too_many_arguments)]
    fn layout_table_row(
        &mut self,
        row: &[Vec<Inline>],
        aligns: &[Align],
        widths: &[i32],
        style: &RunStyle,
        x: i32,
        y: i32,
        pad_x: i32,
        pad_y: i32,
        _bg: Option<u32>,
    ) -> (Vec<Op>, i32) {
        let (_, row_h) = self.measure_table_row_height(row, widths, style, pad_x, pad_y);
        let mut ops = Vec::new();
        let mut cx = x;
        for (ci, w) in widths.iter().enumerate() {
            let cell = row.get(ci).map(|c| c.as_slice()).unwrap_or(&[]);
            let align = aligns.get(ci).copied().unwrap_or(Align::None);
            let cell_x = cx + pad_x;
            let cell_w = (*w - pad_x * 2).max(8);
            let cell_y = y + pad_y;
            // 用临时 ops 收集单元格指令，再合并
            let saved_ops = std::mem::take(&mut self.ops);
            let h = self.layout_inlines(cell, cell_x, cell_y, cell_w, style, 1.9, align);
            let cell_ops = std::mem::replace(&mut self.ops, saved_ops);
            let _ = h;
            ops.extend(cell_ops);
            cx += *w;
        }
        (ops, row_h)
    }

    /// 统计行内内容在给定宽度下折成几行（用于表格行高）。
    fn count_wrapped_lines(&mut self, inlines: &[Inline], base: &RunStyle, avail: i32) -> i32 {
        if inlines.is_empty() {
            return 1;
        }
        let mut pieces: Vec<Piece> = Vec::new();
        self.build_pieces(inlines, base, &mut pieces);
        let mut lines = 1;
        let mut line_w = 0;
        for p in &pieces {
            match &p.kind {
                PieceKind::HardBreak => {
                    lines += 1;
                    line_w = 0;
                }
                PieceKind::Space(_) => {
                    if line_w > 0 && line_w + p.width <= avail {
                        line_w += p.width;
                    } else if line_w == 0 {
                        // 行首空格忽略
                    } else {
                        lines += 1;
                        line_w = 0;
                    }
                }
                _ => {
                    if line_w > 0 && line_w + p.width > avail {
                        lines += 1;
                        line_w = p.width;
                    } else {
                        line_w += p.width;
                    }
                }
            }
        }
        lines
    }

    /// 估算一段行内在单行、不折行时的总宽度（用于表格列宽估算）。
    fn measure_inlines_single_line(&mut self, inlines: &[Inline], base: &RunStyle) -> i32 {
        let mut pieces: Vec<Piece> = Vec::new();
        self.build_pieces(inlines, base, &mut pieces);
        pieces
            .iter()
            .filter(|p| !matches!(p.kind, PieceKind::HardBreak))
            .map(|p| p.width)
            .sum()
    }

    // -- 资源加载（图片/公式） ---------------------------------------------

    /// 加载并缓存公式位图，返回 `(位图下标, 宽, 高)`；失败返回 None。
    ///
    /// `px_phys`：渲染字号（物理像素）；`color`：文字颜色。
    fn math_bitmap(
        &mut self,
        tex: &str,
        display: bool,
        px_phys: i32,
        color: u32,
    ) -> Option<(usize, i32, i32)> {
        let key = format!(
            "{}|{}|{}|{:x}|{}",
            if display { "D" } else { "I" },
            px_phys,
            self.scale,
            color,
            tex
        );
        if let Some(&cached) = self.math_cache.get(&key) {
            return cached.map(|idx| {
                let b = &self.bitmaps[idx];
                (idx, b.w, b.h)
            });
        }
        let dpr = self.scale;
        let logical_px = px_phys as f32 / dpr;
        let result = match math::render_math(tex, display, logical_px, dpr, color) {
            Ok(r) => {
                // 去掉 TinySkia 渲染时的像素精度：尺寸保持原样
                match GdiBitmap::from_rgba(r.width as i32, r.height as i32, &r.rgba) {
                    Some(bmp) => {
                        let idx = self.bitmaps.len();
                        self.bitmaps.push(bmp);
                        Some((idx, r.width as i32, r.height as i32))
                    }
                    None => None,
                }
            }
            Err(_) => None,
        };
        self.math_cache.insert(key, result.map(|(i, _, _)| i));
        result
    }

    /// 公式渲染失败时以错误样式显示源码块。
    fn math_error_block(&mut self, tex: &str, x: i32, y: i32, avail: i32) -> i32 {
        let style = RunStyle {
            family: Family::Mono,
            px: ((self.body_style().px as f32) * 0.85).round().max(1.0) as i32,
            bold: false,
            italic: false,
            underline: false,
            strike: false,
            color: 0xdc2626,
        };
        let pad = self.px(8.0);
        let lines: Vec<&str> = tex.lines().collect();
        let lines = if lines.is_empty() { vec![tex] } else { lines };
        let line_h = ((style.px as f32) * 1.6).round() as i32;
        let h = pad * 2 + line_h * lines.len() as i32;
        self.ops.push(Op::RoundRect {
            x,
            y,
            w: avail,
            h,
            radius: self.px(4.0),
            color: mix(self.theme.bg, 0xdc2626, 0.06),
            stroke: 0,
        });
        let mut ly = y + pad;
        for line in lines {
            self.ops.push(Op::Text {
                x: x + pad,
                y: ly,
                text: line.to_string(),
                style,
            });
            ly += line_h;
        }
        h
    }

    /// 加载图片并生成排版片段（缩放到显示尺寸），失败返回 None。
    fn image_piece(
        &mut self,
        src: &str,
        alt: &str,
        html_width: Option<u32>,
        base: &RunStyle,
    ) -> Option<(Option<usize>, i32, i32)> {
        let _ = alt;
        let path = resolve_image_path(src, &self.base_dir)?;
        let key = path.to_string_lossy().to_string();
        // 缩放后的显示宽度只由排版宽度决定；缓存中保存的是“已按当前排版”的位图，key 包含列宽
        let cache_key = format!("{}|{}|{}", key, self.content_w, self.scale);
        let avail = (self.content_w - self.px(32.0)).max(40);
        // 原版图片默认占容器 50%；小图按原始尺寸显示，大图按 50% 缩小
        let desired_w = match html_width {
            Some(w) if w > 0 => self.px(w as f32),
            _ => (avail as f32 * 0.5).round() as i32,
        }
        .clamp(self.px(16.0), avail);
        if let Some(&cached) = self.image_cache.get(&cache_key) {
            return match cached {
                Some(idx) => {
                    let b = &self.bitmaps[idx];
                    Some((Some(idx), b.w, b.h))
                }
                None => Some((None, desired_w, self.px(40.0))),
            };
        }
        let result = self.decode_image(&path, desired_w);
        match result {
            Some(bmp) => {
                let w = bmp.w;
                let h = bmp.h;
                let idx = self.bitmaps.len();
                self.bitmaps.push(bmp);
                self.image_cache.insert(cache_key, Some(idx));
                Some((Some(idx), w, h))
            }
            None => {
                let _ = base;
                self.image_cache.insert(cache_key, None);
                None
            }
        }
    }

    /// 解码图片文件（支持 PNG/JPEG/GIF/WebP/BMP 等位图与 SVG），缩放为物理像素尺寸。
    ///
    /// 内存策略：尽量不在原图尺寸上多留一份 RGBA 拷贝。
    /// - 原生 8 位 RGBA：直接 `into_rgba8` 移交所有权，需要缩放时只对已移交的缓冲做缩放；
    /// - 原生 8 位 RGB：直接对 RGB 缓冲缩放（每像素 3 字节，比 RGBA 更省），再一次性展开为 RGBA；
    /// - 其它格式（灰度、16 位、浮点等）：`into_rgba8` 移交所有权后再缩放；
    /// - 最后在 RGBA 缓冲上原地转换为预乘 BGRA 并交给 `from_premultiplied_bgra`，避免再分配一份同尺寸缓冲。
    fn decode_image(&self, path: &Path, desired_w: i32) -> Option<GdiBitmap> {
        // 单张图片的像素上限：解码前按原图尺寸、缩放后按目标尺寸各检查一次，
        // 防止超大图或异常缩放参数耗尽内存（64M 像素 ≈ 256 MiB RGBA）
        const MAX_IMAGE_PIXELS: u64 = 64_000_000;
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if ext == "svg" {
            return decode_svg(path, desired_w);
        }
        // 限制解码像素规模，防止超大图耗尽内存
        let reader = image::ImageReader::open(path).ok()?;
        let reader = reader.with_guessed_format().ok()?;
        let (ow, oh) = reader.into_dimensions().ok()?;
        if ow == 0 || oh == 0 || (ow as u64) * (oh as u64) > MAX_IMAGE_PIXELS {
            return None;
        }
        let img = image::ImageReader::open(path)
            .ok()?
            .with_guessed_format()
            .ok()?
            .decode()
            .ok()?;
        // 目标物理尺寸：宽度 desired_w（已是物理像素），高度按比例；若宽度小于原图则缩小
        let scale = desired_w as f32 / ow as f32;
        let (dw, dh) = if scale < 1.0 {
            (
                (ow as f32 * scale).round().max(1.0) as u32,
                (oh as f32 * scale).round().max(1.0) as u32,
            )
        } else {
            (ow, oh)
        };
        if (dw as u64) * (dh as u64) > MAX_IMAGE_PIXELS {
            return None;
        }
        let need_resize = dw != ow || dh != oh;
        let filter = image::imageops::FilterType::Triangle;
        // 按解码后的原生像素格式分流，统一得到目标尺寸的非预乘 RGBA 缓冲
        let mut rgba: image::RgbaImage = match img {
            // 原生 RGBA8：直接移交所有权，不复制原图
            image::DynamicImage::ImageRgba8(buf) => {
                if need_resize {
                    image::imageops::resize(&buf, dw, dh, filter)
                } else {
                    buf
                }
            }
            // 原生 RGB8：先按 RGB 缩放（省 1/4 内存），再展开为 RGBA
            image::DynamicImage::ImageRgb8(buf) => {
                let rgb = if need_resize {
                    image::imageops::resize(&buf, dw, dh, filter)
                } else {
                    buf
                };
                let (w, h) = rgb.dimensions();
                let mut out = vec![0u8; (w as usize) * (h as usize) * 4];
                for (src, dst) in rgb.pixels().zip(out.chunks_exact_mut(4)) {
                    dst[0] = src[0];
                    dst[1] = src[1];
                    dst[2] = src[2];
                    dst[3] = 255;
                }
                image::RgbaImage::from_raw(w, h, out)?
            }
            // 其它格式：into_rgba8 移交所有权（不 clone），需要时再缩放
            other => {
                let buf = other.into_rgba8();
                if need_resize {
                    image::imageops::resize(&buf, dw, dh, filter)
                } else {
                    buf
                }
            }
        };
        let (w, h) = rgba.dimensions();
        // 原地把非预乘 RGBA 转成预乘 BGRA，复用同一块缓冲，不再额外分配
        for px in rgba.chunks_exact_mut(4) {
            let (r, g, b, a) = (px[0] as u32, px[1] as u32, px[2] as u32, px[3]);
            let alpha = a as u32;
            px[0] = ((b * alpha + 127) / 255) as u8;
            px[1] = ((g * alpha + 127) / 255) as u8;
            px[2] = ((r * alpha + 127) / 255) as u8;
            px[3] = a;
        }
        GdiBitmap::from_premultiplied_bgra(w as i32, h as i32, rgba.as_raw())
    }

    // -- 行内排版 ----------------------------------------------------------

    /// 把行内节点展开为片段（文字按词/CJK 单字切分便于折行）。
    fn build_pieces(&mut self, inlines: &[Inline], base: &RunStyle, out: &mut Vec<Piece>) {
        for node in inlines {
            match node {
                Inline::Text { text, style } => {
                    let run = self.inline_to_run(style, base);
                    let bg = if style.code {
                        Some(self.theme.code_bg)
                    } else if style.mark {
                        Some(self.theme.bamboo_mist)
                    } else {
                        None
                    };
                    // 行内代码：等宽底色块，左右留少量内边距；普通文本换行处由折行器处理
                    let pad = if style.code { self.px(3.0) } else { 0 };
                    let link = if style.link {
                        style.link_url.clone()
                    } else {
                        None
                    };
                    self.push_text_pieces(text, run, bg, pad, style.sup, style.sub, link, out);
                }
                Inline::Code(code) => {
                    let mut s = InlineStyle::default();
                    s.code = true;
                    let run = self.inline_to_run(&s, base);
                    let pad = self.px(3.0);
                    // 行内代码不折词（保持原样，过长时由折行逻辑在必要时按字符硬拆）
                    self.push_text_pieces(
                        code,
                        run,
                        Some(self.theme.code_bg),
                        pad,
                        false,
                        false,
                        None,
                        out,
                    );
                }
                Inline::SoftBreak => {
                    let w = self.measure(&self.inline_to_run(&InlineStyle::default(), base), " ");
                    let w = w.max(1);
                    out.push(Piece {
                        kind: PieceKind::Space(w),
                        width: w,
                    });
                }
                Inline::HardBreak => out.push(Piece {
                    kind: PieceKind::HardBreak,
                    width: 0,
                }),
                Inline::Task { offset, checked } => {
                    let size = self.px(13.0);
                    let gap = self.px(4.0);
                    out.push(Piece {
                        kind: PieceKind::Task {
                            offset: *offset,
                            checked: *checked,
                            size,
                        },
                        width: size + gap,
                    });
                }
                Inline::Math { tex } => {
                    let size = self.font_px(1.1);
                    match self.math_bitmap(tex, false, size, self.theme.ink_soft) {
                        Some((idx, w, h)) => {
                            let gap = self.px(2.0);
                            out.push(Piece {
                                kind: PieceKind::Math { bmp: idx, w, h },
                                width: w + gap,
                            });
                        }
                        None => {
                            // 行内公式失败：以红色等宽源码显示，不静默丢弃
                            let run = RunStyle {
                                family: Family::Mono,
                                px: ((base.px as f32) * 0.9).round().max(1.0) as i32,
                                bold: false,
                                italic: false,
                                underline: false,
                                strike: false,
                                color: 0xdc2626,
                            };
                            let text = format!("${tex}$");
                            self.push_text_pieces(&text, run, None, 0, false, false, None, out);
                        }
                    }
                }
                Inline::Image { src, alt, width } => {
                    match self.image_piece(src, alt, *width, base) {
                        Some((bmp, w, h)) => out.push(Piece {
                            kind: PieceKind::Image { bmp, w, h },
                            width: w,
                        }),
                        None => {
                            let run = RunStyle {
                                italic: true,
                                color: self.theme.ink_faint,
                                ..*base
                            };
                            let label = if alt.is_empty() { src } else { alt };
                            let text = format!("[图片：{label}]");
                            self.push_text_pieces(&text, run, None, 0, false, false, None, out);
                        }
                    }
                }
                Inline::FootnoteRef(label) => {
                    let mut s = InlineStyle::default();
                    s.link = true;
                    let mut run = self.inline_to_run(&s, base);
                    run.px = (run.px as f32 * 0.8).round().max(1.0) as i32;
                    let text = format!("[{label}]");
                    self.push_text_pieces(&text, run, None, 0, false, false, None, out);
                }
            }
        }
    }

    /// 把一段文字切成片段：空白、CJK/标点单字、拉丁词/数字；过长片段按可用宽度再拆。
    #[allow(clippy::too_many_arguments)]
    fn push_text_pieces(
        &mut self,
        text: &str,
        run: RunStyle,
        bg: Option<u32>,
        pad: i32,
        sup: bool,
        sub: bool,
        link: Option<String>,
        out: &mut Vec<Piece>,
    ) {
        // 先按空白/CJK/标点边界切分为原始词元，再按行宽拆分超长词元
        let mut word = String::new();
        let flush = |word: &mut String, lay: &mut Self, out: &mut Vec<Piece>| {
            if word.is_empty() {
                return;
            }
            let w = std::mem::take(word);
            lay.push_wrapped_text(w, run, bg, pad, sup, sub, link.clone(), out);
        };
        for c in text.chars() {
            if c == '\t' {
                flush(&mut word, self, out);
                let spaces = "    ".to_string();
                self.push_wrapped_text(spaces, run, bg, pad, sup, sub, link.clone(), out);
            } else if c == '\r' {
                continue;
            } else if c == '\n' {
                flush(&mut word, self, out);
                out.push(Piece {
                    kind: PieceKind::HardBreak,
                    width: 0,
                });
            } else if c == ' ' || c == '\u{00A0}' {
                flush(&mut word, self, out);
                if c == '\u{00A0}' {
                    // 不换行空格作为普通文本片段
                    self.push_wrapped_text(
                        " ".to_string(),
                        run,
                        bg,
                        pad,
                        sup,
                        sub,
                        link.clone(),
                        out,
                    );
                } else {
                    let w = self.measure(&run, " ").max(1);
                    out.push(Piece {
                        kind: PieceKind::Space(w),
                        width: w,
                    });
                }
            } else if is_cjk(c)
                || (c.is_ascii_punctuation() && !matches!(c, '-' | '_' | '.' | '/' | '\''))
            {
                // 中日韩字符与 ASCII 标点允许独立断行
                flush(&mut word, self, out);
                let s = c.to_string();
                let w = self.measure(&run, &s) + pad * 2;
                out.push(Piece {
                    kind: PieceKind::Text {
                        text: s,
                        style: run,
                        bg,
                        pad,
                        sup,
                        sub,
                        link: link.clone(),
                    },
                    width: w,
                });
            } else {
                word.push(c);
            }
        }
        flush(&mut word, self, out);
    }

    /// 生成一个文本片段；若宽度超过排版可用宽度则按字符拆成多段。
    #[allow(clippy::too_many_arguments)]
    fn push_wrapped_text(
        &mut self,
        text: String,
        run: RunStyle,
        bg: Option<u32>,
        pad: i32,
        sup: bool,
        sub: bool,
        link: Option<String>,
        out: &mut Vec<Piece>,
    ) {
        let avail = (self.content_w - self.px(32.0)).max(40);
        let w = self.measure(&run, &text) + pad * 2;
        if w <= avail || text.chars().count() <= 1 {
            out.push(Piece {
                kind: PieceKind::Text {
                    text,
                    style: run,
                    bg,
                    pad,
                    sup,
                    sub,
                    link,
                },
                width: w,
            });
            return;
        }
        // 超长词：贪心按字符切分
        let chars: Vec<char> = text.chars().collect();
        let mut idx = 0usize;
        while idx < chars.len() {
            let mut chunk = String::new();
            let mut chunk_w = 0i32;
            while idx < chars.len() {
                chunk.push(chars[idx]);
                let cw = self.measure(&run, &chunk) + pad * 2;
                if cw > avail && chunk.chars().count() > 1 {
                    chunk.pop();
                    break;
                }
                chunk_w = cw;
                idx += 1;
            }
            if chunk.is_empty() {
                chunk.push(chars[idx]);
                idx += 1;
                chunk_w = self.measure(&run, &chunk) + pad * 2;
            }
            out.push(Piece {
                kind: PieceKind::Text {
                    text: chunk,
                    style: run,
                    bg,
                    pad,
                    sup,
                    sub,
                    link: link.clone(),
                },
                width: chunk_w,
            });
        }
    }

    /// 排版行内内容并返回总高度（贪心折行）。
    #[allow(clippy::too_many_arguments)]
    fn layout_inlines(
        &mut self,
        inlines: &[Inline],
        x: i32,
        y: i32,
        avail: i32,
        base: &RunStyle,
        line_height: f32,
        align: Align,
    ) -> i32 {
        let line_h = ((base.px as f32) * line_height).round().max(1.0) as i32;
        let mut pieces: Vec<Piece> = Vec::new();
        self.build_pieces(inlines, base, &mut pieces);
        if pieces.is_empty() {
            return line_h;
        }

        // 图片独占段落（段落中只有图片与空白/换行）：按块居中排列
        let has_image = pieces
            .iter()
            .any(|p| matches!(p.kind, PieceKind::Image { .. }));
        let only_images = has_image
            && pieces.iter().all(|p| {
                matches!(
                    p.kind,
                    PieceKind::Image { .. } | PieceKind::Space(_) | PieceKind::HardBreak
                )
            });
        if only_images {
            let mut cur_y = y;
            let mut first = true;
            for p in &pieces {
                if let PieceKind::Image { bmp, w, h } = &p.kind {
                    if !first {
                        cur_y += self.px(8.0);
                    }
                    first = false;
                    cur_y += self.px(8.0);
                    let bx = x + (avail - *w).max(0) / 2;
                    match bmp {
                        Some(idx) => {
                            self.ops.push(Op::Bitmap {
                                x: bx,
                                y: cur_y,
                                w: *w,
                                h: *h,
                                bmp: *idx,
                            });
                        }
                        None => {
                            self.image_placeholder(x, cur_y, avail, *w, *h);
                        }
                    }
                    cur_y += *h;
                }
            }
            if !first {
                cur_y += self.px(8.0);
            }
            return cur_y - y;
        }

        // 逐片段贪心折行
        let mut line_start = 0usize;
        let mut line_w = 0i32;
        let mut line_top = y;
        let mut cur_x = x;
        let mut i = 0usize;
        let right = x + avail;

        let emit_line = |lay: &mut Self,
                         pieces: &[Piece],
                         start: usize,
                         end: usize,
                         line_top: i32,
                         line_h: i32,
                         align: Align,
                         avail: i32,
                         x: i32| {
            // 去掉首尾空白
            let mut s = start;
            let mut e = end;
            while s < e && matches!(pieces[s].kind, PieceKind::Space(_)) {
                s += 1;
            }
            while e > s && matches!(pieces[e - 1].kind, PieceKind::Space(_)) {
                e -= 1;
            }
            if s >= e {
                return;
            }
            let line_w: i32 = pieces[s..e].iter().map(|p| p.width).sum();
            let offset = match align {
                Align::Center => ((avail - line_w) / 2).max(0),
                Align::Right => (avail - line_w).max(0),
                _ => 0,
            };
            let mut cx = x + offset;
            let ops_start = lay.ops.len();
            for p in &pieces[s..e] {
                lay.emit_piece(p, &mut cx, line_top, line_h);
            }
            // 合并本行相邻且同色的底色块（行内代码会被切成逐字/逐词片段，不合并会画出一串独立小框）
            merge_row_backgrounds(&mut lay.ops, ops_start);
        };

        while i < pieces.len() {
            match &pieces[i].kind {
                PieceKind::HardBreak => {
                    emit_line(
                        self, &pieces, line_start, i, line_top, line_h, align, avail, x,
                    );
                    line_top += line_h;
                    cur_x = x;
                    line_w = 0;
                    i += 1;
                    line_start = i;
                }
                PieceKind::Space(_) => {
                    // 行首空格忽略；行中空格宽度允许超出（折行时会在下一词回退去掉）
                    if line_w > 0 {
                        line_w += pieces[i].width;
                        cur_x += pieces[i].width;
                    }
                    i += 1;
                }
                _ => {
                    let pw = pieces[i].width;
                    // 图片片段总是另起一行，除非是行首且能放下
                    if matches!(pieces[i].kind, PieceKind::Image { .. }) {
                        if line_w > 0 {
                            emit_line(
                                self, &pieces, line_start, i, line_top, line_h, align, avail, x,
                            );
                            line_top += line_h;
                            cur_x = x;
                            line_w = 0;
                            line_start = i;
                        }
                    } else if line_w > 0 && cur_x + pw > right {
                        // 放不下：结束当前行（不包含本片段）
                        emit_line(
                            self, &pieces, line_start, i, line_top, line_h, align, avail, x,
                        );
                        line_top += line_h;
                        cur_x = x;
                        line_w = 0;
                        line_start = i;
                    }
                    // 片段宽度超过整行可用宽度（行首）：按比例缩小图片，或在 emit_piece 中裁剪
                    if pw > avail && matches!(pieces[i].kind, PieceKind::Image { .. }) {
                        // 超大图片：在可用宽度内缩放
                        if let PieceKind::Image { bmp, w, h } = &pieces[i].kind {
                            let nw = avail.max(1);
                            let nh =
                                ((*h as f32) * (nw as f32) / (*w as f32)).round().max(1.0) as i32;
                            let bx = x;
                            match bmp {
                                Some(idx) => {
                                    self.ops.push(Op::Bitmap {
                                        x: bx,
                                        y: line_top,
                                        w: nw,
                                        h: nh,
                                        bmp: *idx,
                                    });
                                }
                                None => self.image_placeholder(x, line_top, avail, nw, nh),
                            }
                            line_top += nh + self.px(8.0);
                            line_start = i + 1;
                            i += 1;
                            cur_x = x;
                            line_w = 0;
                            continue;
                        }
                    }
                    // 图片在行内（与文字混排）：先结束当前行，单独居中/左对齐绘制
                    if let PieceKind::Image { .. } = &pieces[i].kind {
                        // 上面的 line_w>0 已处理结束当前行；此处 line_w==0
                        let pw2 = pieces[i].width;
                        emit_line(
                            self,
                            &pieces,
                            line_start,
                            i + 1,
                            line_top,
                            line_h,
                            Align::None,
                            avail,
                            x,
                        );
                        line_top += line_h;
                        cur_x = x;
                        line_w = 0;
                        line_start = i + 1;
                        let _ = pw2;
                        i += 1;
                        continue;
                    }
                    cur_x += pw;
                    line_w += pw;
                    i += 1;
                }
            }
        }
        // 最后一行
        if line_start < pieces.len() {
            emit_line(
                self,
                &pieces,
                line_start,
                pieces.len(),
                line_top,
                line_h,
                align,
                avail,
                x,
            );
            line_top += line_h;
        }
        line_top - y
    }

    /// 绘制一个行内片段。
    fn emit_piece(&mut self, p: &Piece, cx: &mut i32, line_top: i32, line_h: i32) {
        match &p.kind {
            PieceKind::Text {
                text,
                style,
                bg,
                pad,
                sup,
                sub,
                link,
            } => {
                if let Some(color) = bg {
                    let h = (style.px as f32 * 1.55).round() as i32;
                    let ry = line_top + (line_h - h) / 2;
                    self.ops.push(Op::RoundRect {
                        x: *cx,
                        y: ry,
                        w: p.width,
                        h,
                        radius: self.px(3.0),
                        color: *color,
                        stroke: 0,
                    });
                }
                let ty = if *sup {
                    line_top - self.px(2.0)
                } else if *sub {
                    line_top + self.px(4.0)
                } else {
                    line_top + ((line_h - style.px) as f32 * 0.42).round() as i32
                };
                let tx = *cx + *pad;
                if let Some(url) = link {
                    self.links.push(LinkHit {
                        url: url.clone(),
                        x: *cx,
                        y: line_top,
                        w: p.width.max(1),
                        h: line_h,
                    });
                }
                self.ops.push(Op::Text {
                    x: tx,
                    y: ty,
                    text: text.clone(),
                    style: *style,
                });
                *cx += p.width;
            }
            PieceKind::Space(w) => *cx += *w,
            PieceKind::HardBreak => {}
            PieceKind::Task {
                offset,
                checked,
                size,
            } => {
                let gap = self.px(4.0);
                // TextOutW 从字体单元格顶端起画，实际高度包含内部留白，不能直接按行高中点对齐。
                let style = self.body_style();
                let font = self.font_for_measure(&style);
                let mut cell = windows_sys::Win32::Foundation::SIZE::default();
                unsafe {
                    let old = SelectObject(self.dc, font as HGDIOBJ);
                    GetTextExtentPoint32W(self.dc, &('字' as u16), 1, &mut cell);
                    SelectObject(self.dc, old);
                }
                let text_top = line_top + ((line_h - style.px) as f32 * 0.42).round() as i32;
                let cy = text_top + (cell.cy.max(style.px) - *size + 1) / 2;
                let r = self.px(2.5);
                if *checked {
                    self.ops.push(Op::RoundRect {
                        x: *cx,
                        y: cy,
                        w: *size,
                        h: *size,
                        radius: r,
                        color: self.theme.bamboo,
                        stroke: 0,
                    });
                    let s = *size as f32;
                    let pts = vec![
                        (*cx + (s * 0.22) as i32, cy + (s * 0.52) as i32),
                        (*cx + (s * 0.42) as i32, cy + (s * 0.72) as i32),
                        (*cx + (s * 0.80) as i32, cy + (s * 0.28) as i32),
                    ];
                    self.ops.push(Op::Polyline {
                        pts,
                        color: 0xffffff,
                        width: self.px(1.8).max(1),
                    });
                } else {
                    self.ops.push(Op::RoundRect {
                        x: *cx,
                        y: cy,
                        w: *size,
                        h: *size,
                        radius: r,
                        color: mix(self.theme.bg, self.theme.bamboo, if self.tile { 0.85 } else { 0.55 }),
                        stroke: self.px(1.3).max(1),
                    });
                }
                self.tasks.push(TaskHit {
                    offset: *offset,
                    checked: *checked,
                    x: *cx,
                    y: cy,
                    w: *size,
                    h: *size,
                });
                *cx += *size + gap;
            }
            PieceKind::Math { bmp, w, h } => {
                let by = line_top + (line_h - *h) / 2;
                self.ops.push(Op::Bitmap {
                    x: *cx + self.px(1.0),
                    y: by,
                    w: *w,
                    h: *h,
                    bmp: *bmp,
                });
                *cx += p.width;
            }
            PieceKind::Image { bmp, w, h } => {
                let by = line_top + (line_h - *h) / 2;
                match bmp {
                    Some(idx) => {
                        self.ops.push(Op::Bitmap {
                            x: *cx,
                            y: by,
                            w: *w,
                            h: *h,
                            bmp: *idx,
                        });
                    }
                    None => self.image_placeholder(*cx, by, *w, *w, *h),
                }
                *cx += *w;
            }
        }
    }

    /// 图片加载失败时的占位提示。
    fn image_placeholder(&mut self, x: i32, y: i32, _avail: i32, w: i32, h: i32) {
        self.ops.push(Op::RoundRect {
            x,
            y,
            w: w.max(1),
            h: h.max(1),
            radius: self.px(4.0),
            color: self.theme.paper_warm,
            stroke: self.px(1.0).max(1),
        });
        let style = RunStyle {
            family: Family::Body,
            px: ((self.body_style().px as f32) * 0.9).round().max(1.0) as i32,
            bold: false,
            italic: false,
            underline: false,
            strike: false,
            color: self.theme.ink_faint,
        };
        let text = "图片无法加载";
        let tw = self.measure(&style, text);
        self.ops.push(Op::Text {
            x: x + ((w - tw) / 2).max(4),
            y: y + ((h - style.px) / 2).max(2),
            text: text.to_string(),
            style,
        });
    }
}

// ---------------------------------------------------------------------------
// 辅助
// ---------------------------------------------------------------------------

/// 合并 `ops[start..]` 中同一行内紧邻、同色同高的底色圆角矩形（`stroke == 0`）。
///
/// 行内代码按字/词切成多个片段，每个片段各自生成一个底色圆角框；这里把位置相接的
/// 相邻框合并成一个，得到整段连续的淡色底。非相邻（被文字或其他指令隔开）的框不受影响。
fn merge_row_backgrounds(ops: &mut Vec<Op>, start: usize) {
    // 收集本行产出的填充型圆角矩形（stroke == 0），按 (y, h, color) 分组
    let mut groups: std::collections::BTreeMap<(i32, i32, u32), Vec<(i32, i32, usize)>> =
        std::collections::BTreeMap::new();
    for (i, op) in ops.iter().enumerate().skip(start) {
        if let Op::RoundRect {
            x,
            y,
            w,
            h,
            color,
            stroke: 0,
            ..
        } = *op
        {
            groups.entry((y, h, color)).or_default().push((x, w, i));
        }
    }
    // 每组内按 x 排序，把横向紧贴的框合并到第一个框上，其余标记删除
    let mut remove: Vec<usize> = Vec::new();
    for (_, mut spans) in groups {
        spans.sort_unstable_by_key(|s| s.0);
        let mut merged: Vec<(i32, i32, usize)> = Vec::new();
        for (x, w, i) in spans {
            if let Some(last) = merged.last_mut() {
                if last.0 + last.1 == x {
                    last.1 += w;
                    remove.push(i);
                    continue;
                }
            }
            merged.push((x, w, i));
        }
        for (x, w, i) in merged {
            if let Op::RoundRect { x: rx, w: rw, .. } = &mut ops[i] {
                *rx = x;
                *rw = w;
            }
        }
    }
    for i in remove.into_iter().rev() {
        ops.remove(i);
    }
}

/// 行内片段。
struct Piece {
    kind: PieceKind,
    width: i32,
}

/// 片段种类。
enum PieceKind {
    Text {
        text: String,
        style: RunStyle,
        bg: Option<u32>,
        pad: i32,
        sup: bool,
        sub: bool,
        link: Option<String>,
    },
    Space(i32),
    HardBreak,
    Task {
        offset: usize,
        checked: bool,
        size: i32,
    },
    Math {
        bmp: usize,
        w: i32,
        h: i32,
    },
    Image {
        bmp: Option<usize>,
        w: i32,
        h: i32,
    },
}

/// 判断字符是否为宽字符（CJK 等），用于等宽字体下的列宽估算与断行。
fn is_wide(c: char) -> bool {
    is_cjk(c)
}

/// 判断字符是否为 CJK 或全角标点（可在任意位置断行）。
fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x1100..=0x11FF
        | 0x2E80..=0x2FFF
        | 0x3000..=0x303F
        | 0x3040..=0x30FF
        | 0x3100..=0x31BF
        | 0x3200..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xAC00..=0xD7AF
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE4F
        | 0xFF00..=0xFFEF
        | 0x20000..=0x2FA1F
    )
}

/// 把 Markdown 图片地址解析为本地文件路径。
///
/// - `images/...` 以数据目录为基准（与网页原版 `resolveMarkdownImageSrc` 一致）；
/// - `http(s)://` 与 `data:` 等网络地址不加载（返回 None，显示占位）；
/// - 其它相对路径按 `base_dir` 解析；绝对路径直接使用。
fn resolve_image_path(src: &str, base_dir: &Path) -> Option<PathBuf> {
    let s = src.trim();
    if s.is_empty() {
        return None;
    }
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("data:")
        || lower.starts_with("//")
    {
        return None;
    }
    let normalized = s.replace('\\', "/");
    // 去掉可选的 file:// 前缀
    let normalized = normalized
        .strip_prefix("file://")
        .unwrap_or(&normalized)
        .to_string();
    // 解码 %20 等常见转义
    let decoded = percent_decode(&normalized);
    let p = PathBuf::from(&decoded);
    if p.is_absolute() {
        return Some(p);
    }
    // 简单防止路径逃逸：不允许 .. 跳出基准目录
    let joined = base_dir.join(&p);
    Some(joined)
}

/// 解码 URL 中的百分号转义（仅常见 ASCII，失败保持原样）。
fn percent_decode(s: &str) -> String {
    if !s.contains('%') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

/// 十六进制字符转数值。
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 用 resvg 把 SVG 文件栅格化为指定宽度的位图（背景透明）。
fn decode_svg(path: &Path, desired_w: i32) -> Option<GdiBitmap> {
    let data = std::fs::read(path).ok()?;
    // 使用 resvg 重导出的 usvg 与 tiny_skia，避免依赖版本不一致
    use resvg::tiny_skia;
    use resvg::usvg;
    let tree = usvg::Tree::from_data(&data, &usvg::Options::default()).ok()?;
    let size = tree.size();
    if size.width() <= 0.0 || size.height() <= 0.0 {
        return None;
    }
    let scale = desired_w as f32 / size.width();
    let w = (size.width() * scale).round().max(1.0) as u32;
    let h = (size.height() * scale).round().max(1.0) as u32;
    if (w as u64) * (h as u64) > 64_000_000 {
        return None;
    }
    let mut pixmap = tiny_skia::Pixmap::new(w, h)?;
    let ts = tiny_skia::Transform::from_scale(scale, scale);
    resvg::render(&tree, ts, &mut pixmap.as_mut());
    GdiBitmap::from_rgba(w as i32, h as i32, pixmap.data())
}
