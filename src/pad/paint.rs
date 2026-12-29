//! 快记 / 钉屏的自绘绘制：纸色表面、圆角细边、顶栏、打开面板与磁贴。
//!
//! 全部使用 GDI 绘制。字体与画刷在状态创建时按 DPI 建好，绘制时只选入设备上下文，
//! 用完恢复原对象；只有少量临时画笔 / 画刷按次创建并立即释放。
//!
//! 视觉取值对齐原版 `NotePad.tsx`、`Tile.tsx`、`NotepadOpenPanel.tsx` 与 `App.css`：
//! - 快记表面为 `bg-cloud`（浅色纯白 / 深色 `#1a1917`），叠加 2.5% 纸纹噪点（对应 `noise-bg`）；
//! - 外框圆角 14px，1px 细边为 `paper-deep/70`（对应 `app-surface-frame border-paper-deep/70`）；
//! - 页签选中态竹青色 + 中等字重 + 底部 2px 圆角指示条，未选中态 `ink-ghost`，悬停 `ink-faint`；
//! - 工具图标使用共享矢量缓存，磁贴独立绘制，正文不再覆盖窗口装饰。

use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{RECT};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePatternBrush,
    CreatePen,
    CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect,
    GetDC, GetStockObject, ReleaseDC, RoundRect, SelectObject,
    SetBkMode, SetTextColor, CLEARTYPE_NATURAL_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
    DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_TOP, DT_VCENTER,
    FF_SWISS, FW_MEDIUM, FW_NORMAL, FW_SEMIBOLD, HBRUSH, HDC, HFONT, NULL_BRUSH, NULL_PEN,
    OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID,
    SRCCOPY, TRANSPARENT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect;

use crate::pad::model::{count_chars, display_title, filter_notes, format_short_date};
use crate::pad::state::{
    get_state, layout, mix_color, rect, rgb, tile_palette, Color, Hot, Layout, Mode, PadState,
    Status, Surface, Theme,
};

/// 快记窗口类名（供宿主 / 验收工具识别）。
pub const PAD_CLASS: &str = "FloralNativePad";

// ── 窗口过程：绘制与擦除 ────────────────────────────────────────────

/// 处理 `WM_PAINT`：按当前表面形态分派到快记或钉屏绘制。
pub fn on_paint(hwnd: windows_sys::Win32::Foundation::HWND) {
    let mut ps: PAINTSTRUCT = unsafe { std::mem::zeroed() };
    let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
    if hdc.is_null() {
        return;
    }
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetClientRect(hwnd, &mut rc) };

    if get_state(hwnd, |st| st.surface == Surface::Tile).unwrap_or(false) {
        // 整张磁贴在内存里画完再提交。移动、切换和滚动都不会露出上一帧的底栏。
        let canvas = crate::library::gfx::Canvas::new(hwnd, rc.right, rc.bottom);
        super::state::with_state(hwnd, |st| paint_tile(canvas.hdc, st, rc));
        canvas.flush(hdc, &ps.rcPaint);
    } else if let Some(info) = get_state(hwnd, |st| PaintInfo::from_state(st, rc.right, rc.bottom)) {
        paint_pad(hdc, &info);
    }
    unsafe { EndPaint(hwnd, &ps) };
}

/// 处理 `WM_ERASEBKGND`：整窗自绘，直接返回 1 防止闪烁。
pub fn on_erase_background() -> isize {
    1
}

/// 绘制所需的全部只读数据（在借用状态期间克隆出来）。
struct PaintInfo {
    mode: Mode,
    status: Status,
    hot: Hot,
    topmost: bool,
    dark: bool,
    theme: Theme,

    count: usize,
    notes: Vec<crate::storage::NoteMetadata>,
    query: String,
    list_scroll: i32,
    hover_row: Option<usize>,
    layout: Layout,
    font_ui: HFONT,
    font_ui_strong: HFONT,
    font_small: HFONT,
    font_search: HFONT,
    brush_bg: HBRUSH,
    w: i32,
    h: i32,
}

impl PaintInfo {
    fn from_state(st: &PadState, w: i32, h: i32) -> Self {
        PaintInfo {
            mode: st.mode,
            status: st.status,
            hot: st.hot,
            topmost: st.topmost,
            dark: st.dark,
            theme: st.theme,

            count: count_chars(&st.content_cache),
            notes: st.notes.clone(),
            query: st.query.clone(),
            list_scroll: st.list_scroll,
            hover_row: st.hover_row,
            layout: layout(st, w, h),
            font_ui: st.font_ui,
            font_ui_strong: st.font_ui_strong,
            font_small: st.font_small,
            font_search: st.font_search,
            brush_bg: st.brush_bg,
            w,
            h,
        }
    }
}

// ── 快记绘制 ────────────────────────────────────────────────────────

/// 绘制快记编辑窗（含打开面板）。
fn paint_pad(hdc: HDC, info: &PaintInfo) {
    let l = &info.layout;
    let t = &info.theme;
    let s = l.s;

    // 整窗表面底色（对应原版 bg-cloud）：填充后叠加极淡的纸纹噪点（noise-bg 2.5%）
    let full = rect(0, 0, info.w, info.h);
    unsafe { FillRect(hdc, &full, info.brush_bg) };
    paint_paper_grain(hdc, &full, info.dark, 0.03);
    unsafe { SetBkMode(hdc, TRANSPARENT as i32) };

    // 1px 外边框（圆角 14px，对应 app-surface-frame + border-paper-deep/70）
    let border = rect(0, 0, info.w, info.h);
    let border_color = mix_color(t.surface, t.paper_deep, 0.7);
    draw_round_outline(hdc, &border, (14.0 * s).round() as i32, border_color);

    if info.mode == Mode::OpenPanel {
        paint_open_panel(hdc, info);
        return;
    }

    // 顶部页签与按钮
    paint_tabs(hdc, info);
    paint_toolbar_buttons(hdc, info);

    // 顶部分隔线：原版 mx-4 mt-1 h-px bg-paper-deep/50，左右各缩进 16px
    draw_hline_inset(hdc, (16.0 * s) as i32, info.w - (16.0 * s) as i32, l.divider_y, mix_color(t.surface, t.paper_deep, 0.5), s);

    // 标题 / 正文占位符由子控件子类在自己的 WM_PAINT 中绘制（见 paint_placeholder），
    // 因为编辑框以不透明表面底色覆盖了父窗同一区域，画在父窗上会被遮住。
    paint_edit_actions(hdc, info);
}

/// 叠加纸纹噪点：用预先缓存好的平铺位图画刷平铺整个客户区。
///
/// 原版 `noise-bg` 使用 SVG 分形噪声以 2.5% 不透明度铺在表面底色上；这里用确定性伪随机
/// 在 96×96 的位图上逐像素微调明暗，等效出同样的「纸面颗粒」质感。画刷按深浅色各缓存一份，
/// 切换主题时释放旧的一刻，不随每次重绘创建，避免 GDI 句柄增长。
fn paint_paper_grain(hdc: HDC, full: &RECT, dark: bool, strength: f32) {
    thread_local! {
        /// (深色标记, 平铺画刷)；None 表示当前主题尚未创建。
        static GRAIN: std::cell::RefCell<Option<(bool, HBRUSH)>> = const { std::cell::RefCell::new(None) };
    }
    GRAIN.with(|cell| {
        let mut slot = cell.borrow_mut();
        let stale = match &*slot {
            Some((is_dark, brush)) => *is_dark != dark || brush.is_null(),
            None => true,
        };
        if stale {
            if let Some((_, old)) = slot.take() {
                if !old.is_null() {
                    unsafe { DeleteObject(old) };
                }
            }
            if let Some(brush) = build_grain_brush(dark, strength) {
                *slot = Some((dark, brush));
            }
        }
        if let Some((_, brush)) = &*slot {
            if !brush.is_null() {
                unsafe { FillRect(hdc, full, *brush) };
            }
        }
    });
}

/// 生成一张 96×96 的纸纹位图并封装为平铺画刷。
fn build_grain_brush(dark: bool, strength: f32) -> Option<HBRUSH> {
    const SIZE: i32 = 96;
    let base: Color = if dark { rgb(0x1a, 0x19, 0x17) } else { rgb(0xff, 0xff, 0xff) };
    // 亮色纸面用暖灰颗粒，深色纸面用浅色颗粒
    let grain_target: Color = if dark { rgb(0xff, 0xff, 0xff) } else { rgb(0x1a, 0x1a, 0x18) };
    unsafe {
        let screen = GetDC(null_mut());
        let mem = CreateCompatibleDC(screen);
        let bmp = CreateCompatibleBitmap(screen, SIZE, SIZE);
        ReleaseDC(null_mut(), screen);
        if mem.is_null() || bmp.is_null() {
            if !mem.is_null() {
                DeleteDC(mem);
            }
            if !bmp.is_null() {
                DeleteObject(bmp);
            }
            return None;
        }
        let old_bmp = SelectObject(mem, bmp);
        let base_brush = CreateSolidBrush(base);
        let whole = rect(0, 0, SIZE, SIZE);
        FillRect(mem, &whole, base_brush);
        DeleteObject(base_brush);

        // 确定性伪随机（xorshift32），保证每次生成同一张纹理
        let mut seed: u32 = 0x9E37_79B9;
        for y in 0..SIZE {
            for x in 0..SIZE {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                let r = (seed & 0xff) as f32 / 255.0;
                // 约 60% 像素保持不变，其余按 0～strength 的比例轻微偏向颗粒色
                if r < 0.6 {
                    continue;
                }
                let amount = strength * (r - 0.6) / 0.4;
                let color = mix_color(base, grain_target, amount);
                let dot = rect(x, y, x + 1, y + 1);
                let dot_brush = CreateSolidBrush(color);
                FillRect(mem, &dot, dot_brush);
                DeleteObject(dot_brush);
            }
        }
        // 把位图内容拷入自身以便 CreatePatternBrush 使用其像素（兼容位图即可）
        BitBlt(mem, 0, 0, SIZE, SIZE, mem, 0, 0, SRCCOPY);
        SelectObject(mem, old_bmp);
        DeleteDC(mem);
        let brush = CreatePatternBrush(bmp);
        DeleteObject(bmp);
        if brush.is_null() {
            None
        } else {
            Some(brush)
        }
    }
}

/// 绘制顶部「新建 / 编辑」与「打开」页签及选中下划线。
fn paint_tabs(hdc: HDC, info: &PaintInfo) {
    let l = &info.layout;
    // 第一个页签：已有笔记显示「编辑」，否则「新建」
    let new_label = crate::locale::tr("编辑");
    let edit_active = info.mode == Mode::Edit;
    paint_tab(hdc, info, &l.tab_new, new_label, edit_active, info.hot == Hot::TabNew);
    paint_tab(hdc, info, &l.tab_open, crate::locale::tr("打开"), !edit_active, info.hot == Hot::TabOpen);
}

/// 绘制单个页签：选中态竹青色 + 中等字重 + 底部 2px 圆角指示条；
/// 未选中态 `ink-ghost`，悬停时变为 `ink-faint`（对应原版页签按钮的文本色过渡）。
fn paint_tab(hdc: HDC, info: &PaintInfo, r: &RECT, label: &str, active: bool, hovered: bool) {
    let t = &info.theme;
    let s = info.layout.s;
    let font = if active { info.font_ui_strong } else { info.font_ui };
    let old_font = unsafe { SelectObject(hdc, font) };
    unsafe {
        SetTextColor(
            hdc,
            if active { t.bamboo } else if hovered { t.ink_faint } else { t.ink_ghost },
        );
    }
    let mut text_rc = *r;
    text_rc.bottom -= (2.0 * s) as i32;
    draw_text(hdc, label, &mut text_rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
    unsafe { SelectObject(hdc, old_font) };
    if active {
        // 紧凑页签也保持与文字宽度相近的指示条。
        let inset = ((r.right - r.left) - (28.0 * s) as i32).max(0) / 2;
        let bar_h = ((2.0 * s).round() as i32).max(1);
        let bar = rect(r.left + inset, r.bottom - bar_h, r.right - inset, r.bottom);
        fill_round(hdc, &bar, bar_h, t.bamboo);
    }
}

/// 绘制右上角的图钉与关闭按钮（原版 28×28、圆角 8px，悬停浅暖底 / 浅红底）。
fn paint_toolbar_buttons(hdc: HDC, info: &PaintInfo) {
    let l = &info.layout;
    let t = &info.theme;
    let s = l.s;
    let radius = (8.0 * s) as i32;

    // 图钉按钮：hover 时暖色底，图标由 ink-ghost 变为 ink-faint
    let pin_hot = info.hot == Hot::Pin;
    if pin_hot {
        fill_round(hdc, &l.pin, radius, t.paper_warm);
    }
    let pin_color = if pin_hot { t.ink_faint } else { t.ink_ghost };
    draw_icon(hdc, &l.pin, s, pin_color, crate::icons::IconKind::Pin);
    draw_topmost(hdc, l, info.topmost, info.hot, t.paper, t.bamboo, t.ink_faint);

    // 关闭按钮：hover 时浅红底 + 红色叉
    let color = if info.hot == Hot::Close { t.danger } else { t.ink_faint };
    draw_close(hdc, l.close, s, color);
}

/// 正常保存时只显示字数。改动待保存时加圆点，失败时优先展示原因。
fn paint_edit_actions(hdc: HDC, info: &PaintInfo) {
    let l = &info.layout;
    let t = &info.theme;
    let hot = info.hot == Hot::Clear;
    if hot {
        fill_round(hdc, &l.clear, (8.0 * l.s) as i32, t.danger_bg);
    }
    let ink = if hot { t.danger } else { t.ink_faint };
    draw_icon(hdc, &l.clear, l.s, ink, crate::icons::IconKind::Trash);

    let count = format!("{} {}", info.count, crate::locale::tr("字"));
    let (text, color) = match info.status {
        Status::SaveFailed => (crate::locale::tr(info.status.label()).to_owned(), t.danger),
        _ if info.hot == Hot::Topmost && l.count.right - l.count.left >= (50.0 * l.s) as i32 => {
            let label = if info.topmost { "取消置顶" } else { "置顶" };
            (crate::locale::tr(label).to_owned(), t.bamboo)
        }
        Status::Copied => (crate::locale::tr(info.status.label()).to_owned(), t.bamboo),
        Status::Dirty => (format!("· {count}"), t.ink_faint),
        _ => (count, t.ink_faint),
    };
    let old = unsafe { SelectObject(hdc, info.font_small) };
    unsafe { SetTextColor(hdc, color) };
    let mut area = l.count;
    draw_text(hdc, &text, &mut area, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS);
    unsafe { SelectObject(hdc, old) };
}

/// 绘制「打开」面板：搜索框背景、提示文字、笔记列表行与空状态。
fn paint_open_panel(hdc: HDC, info: &PaintInfo) {
    let l = &info.layout;
    let t = &info.theme;
    let s = l.s;

    // 顶部页签与按钮照常绘制
    paint_tabs(hdc, info);
    paint_toolbar_buttons(hdc, info);
    draw_hline_inset(hdc, (16.0 * s) as i32, info.w - (16.0 * s) as i32, l.divider_y, mix_color(t.surface, t.paper_deep, 0.5), s);

    // 搜索框：bg-paper-warm/60 + border-paper-deep/30 + 圆角 8px，放大镜图标在左
    let search_bg = mix_color(t.surface, t.paper_warm, 0.6);
    fill_round(hdc, &l.search, (8.0 * s) as i32, search_bg);
    draw_round_outline(hdc, &l.search, (8.0 * s) as i32, mix_color(t.surface, t.paper_deep, 0.3));
    draw_search_icon(hdc, &l.search, s, t.ink_ghost);

    // 过滤后的列表
    let filtered = filter_notes(&info.notes, &info.query);
    let row_h = l.row_h;

    // 裁剪到列表区域，避免行绘制溢出到搜索框或窗口外
    let saved_dc = unsafe {
        windows_sys::Win32::Graphics::Gdi::SaveDC(hdc)
    };
    unsafe {
        windows_sys::Win32::Graphics::Gdi::IntersectClipRect(hdc, l.list.left, l.list.top, l.list.right, l.list.bottom);
    }

    if filtered.is_empty() {
        let old = unsafe { SelectObject(hdc, info.font_search) };
        unsafe { SetTextColor(hdc, t.ink_ghost) };
        let message = if info.notes.is_empty() {
            "还没有可打开的笔记"
        } else {
            "没有匹配的笔记"
        };
        let mut empty_rc = rect(l.list.left, l.list.top + (24.0 * s) as i32, l.list.right, l.list.top + (60.0 * s) as i32);
        draw_text(hdc, message, &mut empty_rc, DT_CENTER | DT_SINGLELINE | DT_NOPREFIX);
        unsafe { SelectObject(hdc, old) };
    } else {
        let start = info.list_scroll;
        for (index, note) in filtered.iter().enumerate() {
            let top = l.list.top + index as i32 * row_h - start;
            if top + row_h < l.list.top {
                continue;
            }
            if top > l.list.bottom {
                break;
            }
            let row = rect(l.list.left + (2.0 * s) as i32, top + (2.0 * s) as i32, l.list.right - (2.0 * s) as i32, top + row_h - (2.0 * s) as i32);
            let hovered = info.hover_row == Some(index);
            if hovered {
                let hover_bg = mix_color(t.surface, t.paper_warm, 0.7);
                fill_round(hdc, &row, (12.0 * s) as i32, hover_bg);
            }

            // 标题行：左侧标题（13px 中等字重，截断），右侧日期与「在编辑器中打开」图标
            let date = format_short_date(&note.updated_at);
            let old_ui = unsafe { SelectObject(hdc, info.font_ui_strong) };
            unsafe { SetTextColor(hdc, if hovered { t.ink } else { t.ink_soft }) };
            let mut title_rc = rect(row.left + (12.0 * s) as i32, row.top + (8.0 * s) as i32, row.right - (64.0 * s) as i32, row.top + (26.0 * s) as i32);
            draw_text(hdc, &display_title(note), &mut title_rc, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS);

            let old_small = unsafe { SelectObject(hdc, info.font_small) };
            unsafe { SetTextColor(hdc, t.ink_ghost) };
            let mut date_rc = rect(row.right - (56.0 * s) as i32, row.top + (8.0 * s) as i32, row.right - (12.0 * s) as i32, row.top + (26.0 * s) as i32);
            draw_text(hdc, &date, &mut date_rc, DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);

            // 预览摘要（12px，单行截断；悬停时颜色加深一档）
            let preview_font = unsafe { SelectObject(hdc, info.font_search) };
            unsafe { SetTextColor(hdc, if hovered { t.ink_faint } else { t.ink_ghost }) };
            let preview = if note.preview.trim().is_empty() { "空白笔记" } else { note.preview.trim() };
            let mut preview_rc = rect(row.left + (12.0 * s) as i32, row.top + (28.0 * s) as i32, row.right - (12.0 * s) as i32, row.bottom - (6.0 * s) as i32);
            draw_text(hdc, preview, &mut preview_rc, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS);
            unsafe { SelectObject(hdc, preview_font) };

            // 悬停时在行底画一条极淡的竹青分隔线（对应 hover 时的 bg-bamboo/10）
            if hovered {
                draw_hline_inset(hdc, row.left + (12.0 * s) as i32, row.right - (12.0 * s) as i32, row.bottom - (1.0 * s) as i32, mix_color(t.surface, t.bamboo, 0.1), s);
            }

            // 悬停时在日期左侧绘制「在编辑器中打开」图标（外链箭头）
            if hovered {
                let icon_box = rect(row.right - (78.0 * s) as i32, row.top + (6.0 * s) as i32, row.right - (58.0 * s) as i32, row.top + (26.0 * s) as i32);
                let icon_hot = matches!(info.hot, Hot::OpenInEditor(i) if i == index);
                if icon_hot {
                    fill_round(hdc, &icon_box, (6.0 * s) as i32, mix_color(t.surface, t.bamboo, 0.12));
                }
                draw_icon(hdc, &icon_box, s, if icon_hot { t.bamboo } else { t.ink_ghost }, crate::icons::IconKind::External);
            }
            unsafe { SelectObject(hdc, old_small) };
            unsafe { SelectObject(hdc, old_ui) };
        }
    }
    unsafe { windows_sys::Win32::Graphics::Gdi::RestoreDC(hdc, saved_dc) };
}

/// 在空编辑控件上绘制占位文字（由子控件子类在 `WM_PAINT` 默认处理之后调用）。
///
/// `kind`：0 = 标题框「标题（可选）」；1 = 正文框「写点什么……」；2 = 搜索框「搜索笔记…」。
/// 颜色按原版 Tailwind 写法：`placeholder:text-ink-ghost/60`（标题、搜索）与 `/50`（正文）。
pub fn paint_placeholder(parent: windows_sys::Win32::Foundation::HWND, control: windows_sys::Win32::Foundation::HWND, kind: usize) {
    use windows_sys::Win32::Graphics::Gdi::{GetDC, ReleaseDC};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetClientRect, SendMessageW};
    if control.is_null() {
        return;
    }
    // 控件有文本时不画占位符
    let len = unsafe { SendMessageW(control, 0x000E /* WM_GETTEXTLENGTH */, 0, 0) };
    if len > 0 {
        return;
    }
    let Some((theme, font)) = get_state(parent, |st| {
        let font = match kind {
            0 => st.font_title,
            1 => st.font_body,
            _ => st.font_search,
        };
        (st.theme, font)
    }) else {
        return;
    };
    let search_bg = mix_color(theme.surface, theme.paper_warm, 0.6);
    let (label, color, top_align) = match kind {
        0 => ("标题（可选）", theme.ink_ghost, false),
        1 => ("写点什么……", mix_color(theme.surface, theme.ink_ghost, 0.5), true),
        _ => ("搜索笔记…", mix_color(search_bg, theme.ink_ghost, 0.6), false),
    };
    let mut client: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetClientRect(control, &mut client) };
    let hdc = unsafe { GetDC(control) };
    if hdc.is_null() {
        return;
    }
    unsafe {
        let old_font = SelectObject(hdc, font);
        SetBkMode(hdc, TRANSPARENT as i32);
        SetTextColor(hdc, color);
        // 标题与正文左侧留 1px，与原版输入光标起点一致；搜索框控件已自行右移 26px
        let pad_left = if kind == 2 { 0 } else { 1 };
        let mut rc = rect(client.left + pad_left, client.top, client.right, client.bottom);
        let flags = if top_align {
            DT_LEFT | DT_TOP | DT_SINGLELINE | DT_NOPREFIX
        } else {
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX
        };
        draw_text(hdc, label, &mut rc, flags);
        SelectObject(hdc, old_font);
        ReleaseDC(control, hdc);
    }
}

// ── 钉屏绘制 ────────────────────────────────────────────────────────

/// 编辑与磁贴共用同一枚圆形关闭键，视觉大小与命中区域分开。
fn draw_close(dc: HDC, button: RECT, scale: f32, color: Color) {
    let (r, g, b) = super::state::split_color(color);
    crate::icons::icon(
        dc,
        crate::icons::IconKind::TileClose,
        (button.left + button.right) / 2,
        (button.top + button.bottom) / 2,
        (24.0 * scale).round() as i32,
        ((r << 16) | (g << 8) | b) as u32,
    );
}

/// 顶缘轻微提亮，自然过渡到用户选择的纸色。不创建持久位图，也不需要动画刷新。
fn paint_tile_paper(dc: HDC, area: RECT, paper: Color, dark: bool) {
    use windows_sys::Win32::Graphics::Gdi::{
        GdiGradientFill, GRADIENT_FILL_RECT_V, GRADIENT_RECT, TRIVERTEX,
    };
    let top = if dark {
        mix_color(paper, rgb(179, 203, 185), 0.057)
    } else {
        mix_color(paper, rgb(255, 255, 255), 0.45)
    };
    let vertex = |x, y, color| {
        let (r, g, b) = super::state::split_color(color);
        TRIVERTEX {
            x,
            y,
            Red: (r << 8) as u16,
            Green: (g << 8) as u16,
            Blue: (b << 8) as u16,
            Alpha: 0,
        }
    };
    let corners = [vertex(0, 0, top), vertex(area.right, area.bottom, paper)];
    let gradient = GRADIENT_RECT {
        UpperLeft: 0,
        LowerRight: 1,
    };
    unsafe {
        if GdiGradientFill(
            dc,
            corners.as_ptr(),
            2,
            (&gradient as *const GRADIENT_RECT).cast(),
            1,
            GRADIENT_FILL_RECT_V,
        ) == 0
        {
            let brush = CreateSolidBrush(paper);
            FillRect(dc, &area, brush);
            DeleteObject(brush);
        }
    }
}

fn draw_topmost(dc: HDC, l: &Layout, enabled: bool, hot: Hot, paper: Color, accent: Color, muted: Color) {
    let hovered = hot == Hot::Topmost;
    let ink = if enabled || hovered { accent } else { muted };
    if enabled || hovered {
        let tint = if hovered { 0.23 } else { 0.12 };
        fill_round(dc, &l.topmost, (12.0 * l.s) as i32, mix_color(paper, accent, tint));
    }
    draw_icon(dc, &l.topmost, l.s, ink, crate::icons::IconKind::Topmost);
}

/// 独立的磁贴画面。标题、正文和拖动条共用一张纸，Markdown 不填充额外底色。
fn paint_tile(dc: HDC, st: &mut PadState, area: RECT) {
    use crate::icons::IconKind;
    let l = layout(st, area.right, area.bottom);
    let px = |v: f32| (l.s * v).round() as i32;
    let colors = tile_palette(st.tile_bg);
    let dark = super::state::luminance(st.tile_bg) <= 0.18;
    let accent = if dark {
        rgb(143, 192, 165)
    } else {
        rgb(55, 104, 77)
    };
    if let Some(handle) = st.handle {
        let cx = (handle.left + handle.right) / 2;
        let cy = (handle.top + handle.bottom) / 2;
        let (dx, dy) = if handle.right - handle.left < handle.bottom - handle.top {
            (px(1.5), px(16.))
        } else {
            (px(16.), px(1.5))
        };
        let brush = unsafe { CreateSolidBrush(mix_color(st.tile_bg, accent, 0.25)) };
        unsafe {
            FillRect(dc, &handle, brush);
            DeleteObject(brush);
        }
        fill_round(dc, &rect(cx - dx, cy - dy, cx + dx, cy + dy), px(2.), accent);
        return;
    }
    paint_tile_paper(dc, area, st.tile_bg, dark);
    unsafe { SetBkMode(dc, TRANSPARENT as i32) };
    draw_round_outline(dc, &area, px(14.), colors.border);
    let grip = mix_color(st.tile_bg, accent, if st.dragging { 0.96 } else { 0.52 });
    let close = if st.hot == Hot::TileClose || st.pressed == Hot::TileClose {
        if dark {
            rgb(255, 152, 140)
        } else {
            rgb(179, 64, 54)
        }
    } else {
        mix_color(st.tile_bg, colors.title, 0.68)
    };
    if st.hot == Hot::Topmost {
        let label = if st.topmost { "取消置顶" } else { "置顶" };
        let mut hint = rect(px(12.), px(8.), l.topmost.left - px(6.), px(32.));
        let old = unsafe { SelectObject(dc, st.font_small) };
        unsafe { SetTextColor(dc, accent) };
        draw_text(dc, crate::locale::tr(label), &mut hint, DT_RIGHT | DT_SINGLELINE | DT_VCENTER);
        unsafe { SelectObject(dc, old) };
    } else {
        let (r, g, b) = super::state::split_color(grip);
        crate::icons::icon(
            dc,
            IconKind::Grip,
            area.right / 2,
            px(16.),
            px(32.),
            ((r << 16) | (g << 8) | b) as u32,
        );
    }
    draw_topmost(dc, &l, st.topmost, st.hot, st.tile_bg, accent, colors.content);
    draw_close(dc, l.tile_close, l.s, close);

    let body = l.tile_content;
    if !st.title_cache.trim().is_empty() {
        let mut title = rect(body.left, px(34.), body.right, body.top - px(8.));
        let old = unsafe { SelectObject(dc, st.font_title) };
        unsafe { SetTextColor(dc, colors.title) };
        draw_text(
            dc,
            st.title_cache.trim(),
            &mut title,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
        unsafe { SelectObject(dc, old) };
    }
    if let Some(doc) = st.tile_doc.as_mut() {
        doc.paint(dc, &mut st.tile_follow_end);
        return;
    }
    let old = unsafe { SelectObject(dc, st.font_body) };
    if st.content_cache.trim().is_empty() {
        unsafe { SetTextColor(dc, colors.empty) };
        let mut empty = body;
        draw_text(
            dc,
            crate::locale::tr("空"),
            &mut empty,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
    } else {
        st.tile_scroll_limit = draw_tile_text(dc, st, &body, colors.content);
        let follow = std::mem::take(&mut st.tile_follow_end);
        if (follow && st.tile_scroll != st.tile_scroll_limit) || st.tile_scroll > st.tile_scroll_limit {
            st.tile_scroll = st.tile_scroll_limit;
            unsafe {
                windows_sys::Win32::Graphics::Gdi::InvalidateRect(st.hwnd, null_mut(), 0);
            }
        }
    }
    unsafe { SelectObject(dc, old) };
}

/// 在磁贴正文区域内逐行绘制纯文本（自动折行 + 垂直滚动偏移）。
fn draw_tile_text(hdc: HDC, st: &PadState, clip: &RECT, color: Color) -> i32 {
    use windows_sys::Win32::Graphics::Gdi::{
        GetTextExtentPoint32W, IntersectClipRect, RestoreDC, SaveDC,
    };
    let s = st.dpi as f32 / 96.0;
    let line_h = ((st.font_size as f32) * 1.8 * s).round() as i32;
    let saved = unsafe { SaveDC(hdc) };
    unsafe {
        IntersectClipRect(hdc, clip.left, clip.top, clip.right, clip.bottom);
        SetTextColor(hdc, color);
    }

    let scroll = st.tile_scroll;
    let mut y = clip.top + (2.0 * s) as i32 - scroll;
    // 按段落（换行）拆分，再对每段按像素宽度贪心折行；逐行输出以便只画可见行
    // 仅追加后首帧量到文末，其余滚动仍只预量三行。
    let measure_to = if st.tile_follow_end { i32::MAX } else { clip.bottom + 3 * line_h };
    let max_width = (clip.right - clip.left).max(1);
    for paragraph in st.content_cache.split('\n') {
        if y > measure_to {
            break;
        }
        if paragraph.is_empty() {
            y += line_h;
            continue;
        }
        // 贪心折行：逐个字符累积，超宽就换行（兼容中英文混排，英文单词可能被拆开，
        // 与原版 textarea/whitespace-pre-wrap 的自动折行表现一致）
        let mut line = String::new();
        let mut line_width = 0i32;
        for ch in paragraph.chars() {
            let mut buf = [0u16; 2];
            let units = ch.encode_utf16(&mut buf);
            let mut size = windows_sys::Win32::Foundation::SIZE { cx: 0, cy: 0 };
            unsafe { GetTextExtentPoint32W(hdc, units.as_ptr(), units.len() as i32, &mut size) };
            if line_width + size.cx > max_width && !line.is_empty() {
                if y + line_h >= clip.top {
                    draw_line(hdc, &line, clip.left, y, line_h);
                }
                y += line_h;
                line.clear();
                line_width = 0;
                if y > measure_to {
                    break;
                }
            }
            line.push(ch);
            line_width += size.cx;
        }
        if !line.is_empty() && y + line_h >= clip.top && y <= clip.bottom {
            draw_line(hdc, &line, clip.left, y, line_h);
        }
        y += line_h;
    }
    unsafe { RestoreDC(hdc, saved) };
    (y + scroll - clip.bottom).max(0)
}

/// 在指定行位置输出一行文本（左对齐、单行）。
fn draw_line(hdc: HDC, line: &str, x: i32, y: i32, line_h: i32) {
    let wide: Vec<u16> = line.encode_utf16().collect();
    if wide.is_empty() {
        return;
    }
    let mut rc = rect(x, y, x + 4000, y + line_h);
    unsafe {
        DrawTextW(
            hdc,
            wide.as_ptr(),
            wide.len() as i32,
            &mut rc,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
    }
}

// ── 通用绘图工具 ────────────────────────────────────────────────────

/// 包装 `DrawTextW`：接收 &str 并自动转 UTF-16。
fn draw_text(hdc: HDC, text: &str, rc: &mut RECT, flags: u32) {
    let wide: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        DrawTextW(hdc, wide.as_ptr(), wide.len() as i32, rc, flags);
    }
}

/// 填充圆角矩形（无边框）。
fn fill_round(hdc: HDC, r: &RECT, radius: i32, color: Color) {
    let brush = unsafe { CreateSolidBrush(color) };
    unsafe {
        let old_brush = SelectObject(hdc, brush);
        // 这里选入的必须是 NULL_PEN（无轮廓画笔）：选 NULL_BRUSH 会顶掉刚选入的画刷，
        // 导致圆角矩形只剩黑色默认画笔的轮廓、内部不填充。
        let old_pen = SelectObject(hdc, GetStockObject(NULL_PEN));
        RoundRect(hdc, r.left, r.top, r.right, r.bottom, radius * 2, radius * 2);
        SelectObject(hdc, old_pen);
        SelectObject(hdc, old_brush);
        DeleteObject(brush);
    }
}

/// 绘制圆角矩形描边（透明内部，1px 细线）。
fn draw_round_outline(hdc: HDC, r: &RECT, radius: i32, color: Color) {
    unsafe {
        let pen = CreatePen(PS_SOLID, 1, color);
        let old_pen = SelectObject(hdc, pen);
        let old_brush = SelectObject(hdc, GetStockObject(NULL_BRUSH));
        RoundRect(hdc, r.left, r.top, r.right, r.bottom, radius * 2, radius * 2);
        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
        DeleteObject(pen);
    }
}

/// 绘制水平分隔线（左右缩进由调用方给出）。
fn draw_hline_inset(hdc: HDC, left: i32, right: i32, y: i32, color: Color, s: f32) {
    let h = ((1.0 * s).round() as i32).max(1);
    let line = rect(left, y, right, y + h);
    let brush = unsafe { CreateSolidBrush(color) };
    unsafe {
        FillRect(hdc, &line, brush);
        DeleteObject(brush);
    }
}

/// 不透明混合：把 `fg` 以 `alpha`（0..=1）叠在 `bg` 上，得到等效实色。
fn mix_alpha(bg: Color, fg: Color, alpha: f32) -> Color {
    mix_color(bg, fg, alpha)
}

// 小窗颜色为 COLORREF，转换为主窗图标使用的 RGB 顺序。
fn draw_icon(hdc: HDC, r: &RECT, s: f32, color: Color, kind: crate::icons::IconKind) {
    let (red, green, blue) = super::state::split_color(color);
    let ink = ((red << 16) | (green << 8) | blue) as u32;
    crate::icons::icon(hdc, kind, (r.left+r.right)/2, (r.top+r.bottom)/2, (14.0*s).round() as i32, ink);
}

fn draw_search_icon(hdc: HDC, r: &RECT, s: f32, color: Color) {
    let icon = rect(r.left,r.top,r.left+(28.0*s) as i32,r.bottom);
    draw_icon(hdc,&icon,s,color,crate::icons::IconKind::Search);
}

// ── 字体创建 ────────────────────────────────────────────────────────

/// 创建字体（按 DPI 缩放后的像素高度）。`weight` 用 400/500/600。
fn create_font(name: &str, height_px: i32, weight: i32) -> HFONT {
    let face: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        CreateFontW(
            -height_px,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_NATURAL_QUALITY as u32,
            FF_SWISS as u32,
            face.as_ptr(),
        )
    }
}

/// 按当前 DPI 与表面字号建好的字体与画刷集合（由 `PadState` 持有并负责释放）。
pub struct PadGdi {
    /// 界面字体（13px / 400）：页签未选中态、列表日期等
    pub ui: HFONT,
    /// 界面强调字体（13px / 500）：页签选中态、列表标题
    pub strong: HFONT,
    /// 小号字体（11px / 400）：字数状态、日期
    pub small: HFONT,
    /// 搜索框与摘要字体（12px / 400）
    pub search: HFONT,
    /// 标题字体（表面字号，半粗）
    pub title: HFONT,
    /// 正文字体（表面字号，常规）
    pub body: HFONT,
    /// 表面底色画刷（与 Entry 控件的 WM_CTLCOLOREDIT 返回同一画刷，消除白色矩形拼贴）
    pub brush_surface: HBRUSH,
    /// 搜索框底色画刷（表面底色与 paper-warm 的 60% 混合）
    pub brush_search: HBRUSH,
}

/// 按当前 DPI、表面字号与主题创建全部字体与画刷。
pub fn build_fonts(dpi: u32, font_size: u32, theme: &Theme, fonts: &crate::storage::FontFamilies) -> PadGdi {
    let s = dpi as f32 / 96.0;
    let px = |v: f32| -> i32 { (v * s).round().max(9.0) as i32 };
    let surface_text_px = px(font_size as f32);
    let brush_surface = unsafe { CreateSolidBrush(theme.surface) };
    let brush_search = unsafe { CreateSolidBrush(mix_alpha(theme.surface, theme.paper_warm, 0.6)) };
    PadGdi {
        ui: create_font(&fonts.ui, px(13.0), FW_NORMAL as i32),
        strong: create_font(&fonts.ui, px(13.0), FW_MEDIUM as i32),
        small: create_font(&fonts.ui, px(11.0), FW_NORMAL as i32),
        search: create_font(&fonts.ui, px(12.0), FW_NORMAL as i32),
        title: create_font(&fonts.body, surface_text_px, FW_SEMIBOLD as i32),
        body: create_font(&fonts.body, surface_text_px, FW_NORMAL as i32),
        brush_surface,
        brush_search,
    }
}
