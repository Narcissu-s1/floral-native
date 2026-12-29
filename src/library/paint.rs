//! 主窗自绘：标题栏、侧栏搜索与列表、工具栏、标题区、格式工具条、
//! 编辑/预览分隔线、状态栏、空状态提示与提示条。
//!
//! 绘制全部在离屏画布 `Canvas` 上完成；RichEdit 子控件与预览子窗口由系统
//! 分别绘制自身区域，父窗只负责它们周围的纸色背景与装饰线。

use windows_sys::Win32::Foundation::{RECT, SIZE};
use windows_sys::Win32::Graphics::Gdi::{
    CreateFontW, DeleteObject, GetTextExtentPoint32W, IntersectClipRect, SelectObject, HDC,
};
use windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect;

use crate::locale::tr;
use super::gfx::{self, Canvas, IconKind};
use super::layout::{Layout, LIST_ITEM_H};
use super::model::{
    FormatAction, HoverId, MainState, SaveState, Selection, ViewMode, WindowButton,
};
use super::ops::{self, ListRow};
use super::util::{rect, rect_contains, rgb, Font};

/// 列表行标记：把内部 ListRow 重新导出给 input 使用（避免 input 直接依赖 ops 细节）。
pub type ListRowRef<'a> = ListRow;

/// 侧栏列表每行的（顶部, 高度），单位物理像素。分类标题行 30，笔记行固定高度。
pub fn row_boxes(rows: &[ListRow], scale: f64) -> Vec<(i32, i32)> {
    let mut out = Vec::with_capacity(rows.len());
    let mut y = 0i32;
    for row in rows {
        let h = match row {
            // 分类标题行高 42，左右内缩 24，内部画 31 高细圆角描边框
            ListRow::Category { .. } => (42.0 * scale).round() as i32,
            ListRow::External { .. } => (58.0 * scale).round() as i32,
            ListRow::Note { .. } => (LIST_ITEM_H * scale).round() as i32,
        };
        out.push((y, h));
        y += h;
    }
    out
}

/// 列表总内容高度。
pub fn list_content_height(rows: &[ListRow], scale: f64) -> i32 {
    row_boxes(rows, scale).last().map(|(top, h)| top + h).unwrap_or(0)
}

/// 一段带格式的文字测量宽度。
fn text_width(hdc: HDC, font: &Font, text: &str) -> i32 {
    unsafe {
        let old = SelectObject(hdc, font.0);
        let units: Vec<u16> = text.encode_utf16().collect();
        let mut size = SIZE { cx: 0, cy: 0 };
        GetTextExtentPoint32W(hdc, units.as_ptr(), units.len() as i32, &mut size);
        SelectObject(hdc, old);
        size.cx
    }
}

/// 按最大宽度把文本折行，最多 `max_lines` 行；超出部分最后一行加省略号。
fn wrap_lines(hdc: HDC, font: &Font, text: &str, max_width: i32, max_lines: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_w = 0i32;
    let single = text.replace(['\n', '\r'], " ");
    // 逐字符测量（在 276px 宽的侧栏中每行约 20 个汉字，性能足够）
    for ch in single.chars() {
        let mut candidate = current.clone();
        candidate.push(ch);
        let w = text_width(hdc, font, &candidate);
        if w > max_width && !current.is_empty() {
            lines.push(std::mem::take(&mut current));
            current.push(ch);
            current_w = text_width(hdc, font, &current);
            if lines.len() >= max_lines {
                break;
            }
        } else {
            current = candidate;
            current_w = w;
        }
    }
    let _ = current_w;
    if lines.len() < max_lines && !current.is_empty() {
        lines.push(current);
    }
    // 文本还有剩余且行数已满时，在最后一行末尾补省略号
    if lines.len() == max_lines {
        let consumed: usize = lines.iter().map(|l| l.chars().count()).sum();
        if consumed < single.chars().count() {
            let last = lines.last_mut().unwrap();
            while text_width(hdc, font, &format!("{last}…")) > max_width && last.chars().count() > 1 {
                last.pop();
            }
            last.push('…');
        }
    }
    lines
}

/// 标题栏：应用图标文字 + 笔记标题，右侧快捷便签/设置/最小化/最大化/关闭。
fn paint_titlebar(hdc: HDC, state: &MainState, layout: &Layout) {
    let p = state.theme;
    let s = layout.scale;
    let t = &layout.titlebar;
    // 标题栏背景：亮色主题为暖白 #fbfaf7，深色主题沿用纸色
    gfx::fill(hdc, *t, if state.is_dark { p.paper } else { 0xfbfaf7 });
    // 底部细分隔线
    gfx::line(hdc, 0, t.bottom - 1, t.right, t.bottom - 1, p.border, 1);

    let brand_font = gfx::ui_font(layout.px(15.0), 600, false);
    let title_font = gfx::ui_font(layout.px(11.0), 400, false);
    let cy = (t.top + t.bottom) / 2;
    let brand = tr("花笺");
    let brand_rc = rect(
        layout.px(21.0),
        t.top,
        layout.px(if brand.is_ascii() { 146.0 } else { 56.0 }),
        t.bottom,
    );
    gfx::text(hdc, brand, brand_rc, p.ink_soft, &brand_font, 0, false);
    let mut title = state.current_title();
    if title.trim().is_empty() {
        title = tr("无标题笔记").to_owned();
    }
    let dash_x = brand_rc.right + layout.px(8.0);
    gfx::text(
        hdc,
        "—",
        rect(dash_x, t.top, dash_x + layout.px(20.0), t.bottom),
        p.ink_ghost,
        &title_font,
        0,
        false,
    );
    let name_left = dash_x + layout.px(24.0);
    let name_right = layout.btn_quicknote.left - layout.px(12.0);
    if name_right > name_left {
        gfx::text(
            hdc,
            &title,
            rect(name_left, t.top, name_right, t.bottom),
            p.ink_faint,
            &title_font,
            0,
            true,
        );
    }
    let _ = cy;

    // 窗口按钮
    let hovered = |id: WindowButton| state.hover == HoverId::WindowButton(id);
    // 快捷便签与设置：小图标按钮，悬停有浅底
    let draw_icon_btn = |rc: RECT, kind: IconKind, active: bool, bg: Option<u32>| {
        if active {
            gfx::round_rect(hdc, rc, layout.px(6.0), bg.unwrap_or(p.hover), None);
        }
        gfx::icon(
            hdc,
            kind,
            (rc.left + rc.right) / 2,
            (rc.top + rc.bottom) / 2,
            layout.px(15.0),
            if active { p.ink_soft } else { p.ink_ghost },
        );
    };
    draw_icon_btn(
        layout.btn_quicknote,
        IconKind::Note,
        hovered(WindowButton::QuickNote),
        Some(p.hover),
    );
    draw_icon_btn(
        layout.btn_settings,
        IconKind::Settings,
        hovered(WindowButton::Settings),
        Some(p.hover),
    );
    draw_icon_btn(
        layout.btn_about,
        IconKind::Info,
        state.about_open || super::util::rect_contains(&layout.btn_about, state.mouse_x, state.mouse_y),
        None,
    );
    let divider = layout.btn_minimize.left - layout.px(4.);
    gfx::line(
        hdc,
        divider,
        cy - layout.px(7.),
        divider,
        cy + layout.px(7.),
        p.border,
        1,
    );

    // 最小化/最大化/关闭：窗口按钮常见悬停底
    let win_btn = |rc: RECT, kind: IconKind, hov: bool, close: bool| {
        if hov {
            let bg = if close { 0xd9534f } else { p.hover };
            gfx::fill(hdc, rc, bg);
        }
        let color = if close && hov {
            0xffffff
        } else if hov {
            p.ink_soft
        } else {
            p.ink_ghost
        };
        gfx::icon(
            hdc,
            kind,
            (rc.left + rc.right) / 2,
            (rc.top + rc.bottom) / 2,
            layout.px(15.0),
            color,
        );
    };
    win_btn(
        layout.btn_minimize,
        IconKind::Minimize,
        hovered(WindowButton::Minimize),
        false,
    );
    let max_kind = if state.maximized {
        IconKind::Restore
    } else {
        IconKind::Maximize
    };
    win_btn(
        layout.btn_maximize,
        max_kind,
        hovered(WindowButton::Maximize),
        false,
    );
    win_btn(
        layout.btn_close,
        IconKind::Close,
        hovered(WindowButton::Close),
        true,
    );
    let _ = s;
}

/// 侧栏：搜索框、新建/导入操作、计数行、可滚动笔记列表。
fn paint_sidebar(hdc: HDC, state: &MainState, layout: &Layout) {
    let p = state.theme;
    let sb = layout.sidebar;
    // 亮色侧栏底色 #fbfaf7，深色沿用纸色
    gfx::fill(hdc, sb, if state.is_dark { p.paper } else { 0xfbfaf7 });
    // 背景图片画在纸色底之上、搜索框与列表之下；未设置背景时不分配资源
    super::settings::draw_background(hdc, state, sb);
    // 侧栏右边与主区域之间是颜色差，无硬边线

    // ---- 搜索框 ----
    let search = layout.search;
    let radius = layout.px(16.0);
    gfx::round_rect(
        hdc,
        search,
        radius,
        if state.is_dark { 0x2c2a27 } else { 0xf1ede4 },
        None,
    );
    let icon_cx = search.left + layout.px(18.0);
    let icon_cy = (search.top + search.bottom) / 2;
    gfx::icon(
        hdc,
        IconKind::Search,
        icon_cx,
        icon_cy,
        layout.px(15.0),
        p.ink_ghost,
    );
    let _ = layout;
    let _ = search;
    // 搜索框文字由 RichEdit 子控件（ID_SEARCH）自绘
}

/// 侧栏列表（在绘制入口里调用；此处绘制操作行与列表本体，需要 HDC）。
pub fn paint_sidebar_full(hdc: HDC, state: &MainState, layout: &Layout) {
    paint_sidebar(hdc, state, layout);
    let p = state.theme;
    let sb = layout.sidebar;

    // ---- 操作行：新建笔记 / 导入 Markdown ----
    // 原版无常驻边框：仅悬停时显示浅底，图标统一淡灰
    let draw_action = |rc: RECT, kind: IconKind, label: &str, hov: bool| {
        if hov {
            gfx::round_rect(hdc, rc, layout.px(8.0), p.hover, None);
        }
        let cy = (rc.top + rc.bottom) / 2;
        gfx::icon(
            hdc,
            kind,
            rc.left + layout.px(17.0),
            cy,
            layout.px(14.0),
            if kind == IconKind::Plus {
                p.bamboo
            } else {
                p.ink_faint
            },
        );
        let rc_text = rect(rc.left + layout.px(32.0), rc.top, rc.right, rc.bottom);
        let font = gfx::ui_font(layout.px(12.0), 500, false);
        gfx::text(
            hdc,
            label,
            rc_text,
            if kind == IconKind::Plus {
                p.ink
            } else {
                p.ink_faint
            },
            &font,
            0,
            true,
        );
    };
    let hover_new = state.hover == HoverId::SidebarAction(super::model::SidebarAction::NewNote);
    let hover_import = state.hover == HoverId::SidebarAction(super::model::SidebarAction::ImportMarkdown);
    draw_action(layout.act_new_note, IconKind::Plus, tr("新建笔记"), hover_new);
    draw_action(
        layout.act_import,
        IconKind::Import,
        tr("导入 Markdown"),
        hover_import,
    );

    // ---- 计数行：“N 篇笔记” / 外部文件数 ----
    let count_text = if state.external_files.is_empty() {
        format!("{} {}", state.notes.len(), tr("篇笔记"))
    } else {
        format!(
            "{} {} · {} {}",
            state.notes.len(),
            tr("篇笔记"),
            state.external_files.len(),
            tr("个外部文件")
        )
    };
    let count_rc = rect(
        layout.act_import.left + layout.px(9.0),
        layout.act_import.bottom + layout.px(6.0),
        layout.list_inner_right,
        layout.list.top,
    );
    let count_font = gfx::ui_font(layout.px(11.0), 400, false);
    gfx::text(hdc, &count_text, count_rc, p.ink_ghost, &count_font, 0, true);

    // ---- 新建分类：小加号（矩形由 Layout 提供，空矩形不绘） ----
    let new_cat_rc = layout.btn_new_category();
    if new_cat_rc.right > new_cat_rc.left && new_cat_rc.bottom > new_cat_rc.top {
        gfx::icon(
            hdc,
            IconKind::Plus,
            (new_cat_rc.left + new_cat_rc.right) / 2,
            (new_cat_rc.top + new_cat_rc.bottom) / 2,
            layout.px(12.0),
            p.ink_faint,
        );
    }

    // ---- 列表（裁剪 + 滚动） ----
    let list = layout.list;
    unsafe {
        let saved = windows_sys::Win32::Graphics::Gdi::SaveDC(hdc);
        IntersectClipRect(hdc, list.left, list.top, list.right, list.bottom);
        let rows = ops::build_rows(state);
        let boxes = row_boxes(&rows, layout.scale);
        let scroll = state.list_scroll;
        // 笔记卡片标题：常规 13px 字重 400（选中时由下方竹青色覆盖）
        let text_font = gfx::ui_font(layout.px(13.0), 400, false);
        let date_font = gfx::ui_font(layout.px(11.0), 400, false);
        let preview_font = gfx::ui_font(layout.px(12.0), 400, false);
        let small_font = gfx::ui_font(layout.px(10.5), 400, false);
        for (i, row) in rows.iter().enumerate() {
            let (top, height) = boxes[i];
            let y0 = list.top + top - scroll;
            let y1 = y0 + height;
            if y1 < list.top || y0 > list.bottom {
                continue;
            }
            match row {
                ListRow::Category {
                    name,
                    count,
                    collapsed,
                } => {
                    // 分类行：行高 42，左右各内缩 24，顶部紧贴列表顶边 y190；框高 31、细圆角描边，
                    // 亮色底接近侧栏底色、边线偏灰绿；框内依次为箭头、文件夹图标、12px 类别名与右侧计数
                    let box_h = layout.px(31.0);
                    let category_box = rect(
                        list.left + layout.px(24.0),
                        y0,
                        (list.right - layout.px(24.0)).min(layout.list_inner_right - layout.px(2.0)),
                        y0 + box_h,
                    );
                    let cy = (category_box.top + category_box.bottom) / 2;
                    let box_bg = if state.is_dark { p.paper_warm } else { 0xf6f5f0 };
                    let box_border = if state.is_dark { p.border } else { 0xd9e0d6 };
                    gfx::round_rect(hdc, category_box, layout.px(8.0), box_bg, Some((1, box_border)));
                    let chev = if *collapsed {
                        IconKind::ChevronRight
                    } else {
                        IconKind::ChevronDown
                    };
                    let chev_cx = category_box.left + layout.px(14.0);
                    gfx::icon(hdc, chev, chev_cx, cy, layout.px(12.0), p.ink_faint);
                    let folder_cx = chev_cx + layout.px(16.0);
                    gfx::icon(hdc, IconKind::Folder, folder_cx, cy, layout.px(14.0), p.ink_faint);
                    let label = if name.is_empty() {
                        tr("未分类").to_string()
                    } else {
                        name.clone()
                    };
                    let f = gfx::ui_font(layout.px(12.0), 400, false);
                    let lr = rect(
                        folder_cx + layout.px(12.0),
                        category_box.top,
                        category_box.right - layout.px(30.0),
                        category_box.bottom,
                    );
                    gfx::text(hdc, &label, lr, p.ink_soft, &f, 0, true);
                    let cnt = format!("{count}");
                    let cr = rect(
                        category_box.right - layout.px(34.0),
                        category_box.top,
                        category_box.right - layout.px(10.0),
                        category_box.bottom,
                    );
                    gfx::text(hdc, &cnt, cr, p.ink_ghost, &count_font, 2, false);
                }
                ListRow::External { index } => {
                    let file = &state.external_files[*index];
                    let selected = matches!(&state.selection, Selection::External(id) if id == &file.id());
                    let card = rect(
                        list.left + layout.px(16.0),
                        y0 + layout.px(2.0),
                        layout.list_inner_right - layout.px(2.0),
                        y1 - layout.px(2.0),
                    );
                    if selected {
                        // 选中：浅绿底、无描边；左侧短竖条靠卡片左缘、垂直居中、约 20 高、粗 3
                        gfx::round_rect(hdc, card, layout.px(10.0), p.selected, None);
                        let bar_h = layout.px(20.0);
                        let cy = (card.top + card.bottom) / 2;
                        let bar = rect(
                            card.left,
                            cy - bar_h / 2,
                            card.left + layout.px(3.0),
                            cy + bar_h / 2,
                        );
                        gfx::round_rect(hdc, bar, layout.px(1.0), p.bamboo, None);
                    }
                    let inner_l = card.left + layout.px(16.0);
                    let inner_r = card.right - layout.px(12.0);
                    let cy = (y0 + y1) / 2;
                    gfx::icon(
                        hdc,
                        IconKind::External,
                        inner_l + layout.px(8.0),
                        cy,
                        layout.px(15.0),
                        p.bamboo,
                    );
                    let name_rc = rect(
                        inner_l + layout.px(22.0),
                        y0 + layout.px(8.0),
                        inner_r,
                        y0 + layout.px(28.0),
                    );
                    gfx::text(hdc, &file.title, name_rc, p.ink, &text_font, 0, true);
                    let path_rc = rect(
                        inner_l + layout.px(22.0),
                        y0 + layout.px(28.0),
                        inner_r,
                        y0 + layout.px(46.0),
                    );
                    gfx::text(hdc, tr("外部文件"), path_rc, p.ink_faint, &small_font, 0, true);
                }
                ListRow::Note { index } => {
                    let meta = &state.notes[*index];
                    let selected = matches!(&state.selection, Selection::Note(id) if id == &meta.id);
                    let hovered = state.hover == HoverId::ListItem(i);
                    let card = rect(
                        list.left + layout.px(16.0),
                        y0 + layout.px(2.0),
                        layout.list_inner_right - layout.px(2.0),
                        y1 - layout.px(2.0),
                    );
                    if selected {
                        // 选中：浅绿底、无描边；左侧短竖条靠卡片左缘、垂直居中、约 20 高、粗 3
                        gfx::round_rect(hdc, card, layout.px(10.0), p.selected, None);
                        let bar_h = layout.px(20.0);
                        let cy = (card.top + card.bottom) / 2;
                        let bar = rect(
                            card.left,
                            cy - bar_h / 2,
                            card.left + layout.px(3.0),
                            cy + bar_h / 2,
                        );
                        gfx::round_rect(hdc, bar, layout.px(1.0), p.bamboo, None);
                    } else if hovered {
                        gfx::round_rect(hdc, card, layout.px(10.0), p.hover, None);
                    }
                    let inner_l = card.left + layout.px(16.0);
                    let inner_r = card.right - layout.px(12.0);
                    // 第一行：标题 + 右侧日期
                    let title_text = if meta.title.is_empty() {
                        tr("无标题笔记")
                    } else {
                        meta.title.as_str()
                    };
                    let date_text = meta
                        .updated_at
                        .with_timezone(&chrono::Local)
                        .format("%m-%d")
                        .to_string();
                    let date_rc = rect(
                        inner_r - layout.px(40.0),
                        y0 + layout.px(12.0),
                        inner_r,
                        y0 + layout.px(30.0),
                    );
                    gfx::text(hdc, &date_text, date_rc, p.ink_ghost, &date_font, 2, false);
                    let title_rc = rect(
                        inner_l,
                        y0 + layout.px(10.0),
                        date_rc.left - layout.px(6.0),
                        y0 + layout.px(30.0),
                    );
                    // 选中笔记标题用竹青色，未选为正文色
                    let title_color = if selected { p.bamboo } else { p.ink };
                    gfx::text(hdc, title_text, title_rc, title_color, &text_font, 0, true);
                    // 预览摘要：两行折行
                    let preview_text: String = if meta.preview.is_empty() {
                        tr("（空白笔记）").to_string()
                    } else {
                        meta.preview.replace('\n', " ")
                    };
                    let lines = wrap_lines(hdc, &preview_font, &preview_text, inner_r - inner_l, 2);
                    for (li, line) in lines.iter().enumerate() {
                        let ly = y0 + layout.px(34.0 + 17.0 * li as f64);
                        let lrc = rect(inner_l, ly, inner_r, ly + layout.px(17.0));
                        gfx::text(
                            hdc,
                            line,
                            lrc,
                            if meta.preview.is_empty() {
                                p.ink_ghost
                            } else {
                                p.ink_faint
                            },
                            &preview_font,
                            0,
                            false,
                        );
                    }
                    // 底部：时间 · 字数
                    let time_text = meta
                        .updated_at
                        .with_timezone(&chrono::Local)
                        .format("%H:%M")
                        .to_string();
                    let foot = format!("{}  ·  {} {}", time_text, meta.word_count, tr("字"));
                    let foot_rc = rect(inner_l, y1 - layout.px(28.0), inner_r, y1 - layout.px(12.0));
                    gfx::text(hdc, &foot, foot_rc, p.ink_ghost, &small_font, 0, false);
                    let _ = small_font;
                }
            }
        }
        // 空状态
        if state.notes.is_empty() && state.filter.is_empty() && state.external_files.is_empty() {
            let f = gfx::ui_font(layout.px(12.0), 400, false);
            let erc = rect(
                list.left,
                list.top + layout.px(25.0),
                list.right,
                list.top + layout.px(55.0),
            );
            gfx::text(hdc, tr("还没有笔记"), erc, p.ink_ghost, &f, 1, false);
        } else if state.notes.is_empty() && !state.filter.is_empty() {
            let f = gfx::ui_font(layout.px(13.0), 400, false);
            let erc = rect(
                list.left,
                list.top + layout.px(40.0),
                list.right,
                list.top + layout.px(70.0),
            );
            gfx::text(hdc, tr("没有匹配的笔记"), erc, p.ink_faint, &f, 1, false);
        }
        // 细滚动条（内容超出时）
        if state.list_max_scroll > 0 {
            let track_h = list.bottom - list.top;
            let content_h = state.list_content_height.max(1);
            let thumb_h =
                ((track_h as f64 / content_h as f64) * track_h as f64).max(layout.px(36.0) as f64) as i32;
            let travel = (track_h - thumb_h).max(1);
            let ratio = state.list_scroll as f64 / state.list_max_scroll as f64;
            let thumb_top = list.top + (travel as f64 * ratio) as i32;
            let bar = rect(
                layout.list_inner_right - layout.px(4.0),
                thumb_top,
                layout.list_inner_right,
                thumb_top + thumb_h,
            );
            gfx::round_rect(hdc, bar, layout.px(3.0), p.shadow_deep, None);
        }
        let _ = sb;
        windows_sys::Win32::Graphics::Gdi::RestoreDC(hdc, saved);
    }
}

/// 右侧主区域：工具栏、标题区、格式条、分隔线、状态栏与空状态。
fn paint_main(hdc: HDC, state: &MainState, layout: &Layout) {
    let p = state.theme;
    let main = layout.main;
    let s = layout.scale;
    // 主编辑区底色：亮色纯白，深色沿用纸色
    gfx::fill(hdc, main, if state.is_dark { p.paper } else { 0xffffff });
    // ---- 工具栏 ----
    let tb = layout.toolbar;
    let has_doc = !matches!(state.selection, Selection::None);
    let disabled = if state.is_dark { 0x484744 } else { 0xe6e5e1 };
    let rule = if state.is_dark { p.border } else { 0xf4f1eb };
    gfx::fill(hdc, tb, if state.is_dark { p.paper } else { 0xfdfcfb });
    gfx::line(hdc, tb.left, tb.bottom - 1, tb.right, tb.bottom - 1, rule, 1);
    let separator = tb.left + layout.px(57.);
    gfx::line(
        hdc,
        separator,
        tb.top + layout.px(13.),
        separator,
        tb.bottom - layout.px(13.),
        rule,
        1,
    );
    let tool = |rc: RECT, kind: IconKind, enabled: bool| {
        let hot = enabled && super::util::rect_contains(&rc, state.mouse_x, state.mouse_y);
        if hot {
            gfx::round_rect(
                hdc,
                rc,
                layout.px(12.),
                if kind == IconKind::Trash {
                    p.danger_bg
                } else {
                    p.hover
                },
                None,
            );
        }
        let ink = if !enabled {
            disabled
        } else if hot && kind == IconKind::Trash {
            p.danger
        } else if hot {
            p.ink_soft
        } else if kind == IconKind::Sidebar {
            p.ink_ghost
        } else {
            p.ink_faint
        };
        gfx::icon(
            hdc,
            kind,
            (rc.left + rc.right) / 2,
            (rc.top + rc.bottom) / 2,
            layout.px(14.),
            ink,
        );
    };
    tool(layout.btn_sidebar_toggle, IconKind::Sidebar, true);
    tool(layout.btn_pin, IconKind::Pin, has_doc);
    tool(layout.btn_undo, IconKind::Undo, has_doc);
    tool(layout.btn_redo, IconKind::Redo, has_doc);
    tool(layout.btn_delete, IconKind::Trash, has_doc);
    if has_doc && state.hover == HoverId::Toolbar(super::model::ToolButton::Save) {
        gfx::round_rect(hdc, layout.btn_save, layout.px(12.), p.hover, None);
    }
    let save_font = gfx::ui_font(layout.px(11.5), 400, false);
    gfx::text(
        hdc,
        tr("保存"),
        layout.btn_save,
        if has_doc { p.ink_soft } else { disabled },
        &save_font,
        1,
        false,
    );

    // 视图切换分段控件
    let seg_total = rect(
        layout.view_segments[0].left,
        layout.view_segments[0].top,
        layout.view_segments[2].right,
        layout.view_segments[2].bottom,
    );
    let seg_bg = if state.is_dark { 0x2c2a27 } else { 0xf6f3ed };
    gfx::round_rect(hdc, seg_total, layout.px(16.0), seg_bg, None);
    let seg_font = gfx::ui_font(layout.px(11.0), 500, false);
    let labels = [tr("编辑"), tr("分栏"), tr("预览")];
    let current = match state.view_mode {
        ViewMode::Edit => 0,
        ViewMode::Split => 1,
        ViewMode::Preview => 2,
    };
    for i in 0..3 {
        let rc = layout.view_segments[i];
        if i == current || state.hover == HoverId::ViewSegment(i) {
            let inner = rect(
                rc.left + layout.px(2.0),
                rc.top + layout.px(2.0),
                rc.right - layout.px(2.0),
                rc.bottom - layout.px(2.0),
            );
            let fill = if i == current {
                if state.is_dark {
                    0x3c3935
                } else {
                    0xffffff
                }
            } else {
                p.hover
            };
            gfx::round_rect(hdc, inner, layout.px(12.0), fill, None);
        }
        // 亮色：选中为绿色字白底，未选为浅灰；深色保持原配色
        let color = if state.is_dark {
            if i == current {
                p.ink
            } else {
                p.ink_faint
            }
        } else if i == current {
            p.bamboo
        } else {
            p.ink_ghost
        };
        gfx::text(hdc, labels[i], rc, color, &seg_font, 1, false);
    }

    // ---- 空状态（未选择笔记）----
    if !has_doc {
        let title = gfx::body_font(layout.px(19.), 700);
        let tiny = gfx::ui_font(layout.px(11.), 400, false);
        let hint = gfx::ui_font(layout.px(13.), 400, false);
        let x = layout.title_edit.left;
        let muted = if state.is_dark { p.ink_ghost } else { 0xd5d4ce };
        gfx::text(
            hdc,
            tr("无标题笔记"),
            rect(x, layout.px(98.), main.right, layout.px(132.)),
            muted,
            &title,
            0,
            true,
        );
        let meta = |left, right| {
            rect(
                x + layout.px(left),
                layout.px(132.),
                x + layout.px(right),
                layout.px(156.),
            )
        };
        gfx::text(
            hdc,
            &format!("--    ·    0 {}    ·", tr("字")),
            meta(0., 84.),
            p.ink_ghost,
            &tiny,
            0,
            true,
        );
        gfx::text(
            hdc,
            tr("未选择"),
            meta(87., 220.),
            super::util::mix(p.bamboo, p.cloud, 0.4),
            &tiny,
            0,
            true,
        );
        gfx::line(
            hdc,
            main.left,
            layout.header.bottom,
            main.right,
            layout.header.bottom,
            rule,
            1,
        );
        let area = rect(main.left, layout.header.bottom, main.right, layout.statusbar.top);
        gfx::text(hdc, tr("选择或新建一篇笔记"), area, p.ink_ghost, &hint, 1, true);
        paint_statusbar(hdc, state, layout);
        return;
    }

    // ---- 标题区装饰 ----
    let _header = layout.header;
    // 标题文字由 RichEdit 标题子控件覆盖，这里只画元信息行
    let meta_font = gfx::ui_font(layout.px(11.5), 400, false);
    let meta_text = if state.is_external_selected() {
        if let Some(idx) = state.selected_external_index() {
            format!(
                "{} · {}",
                tr("外部文件"),
                state.external_files[idx].path.display()
            )
        } else {
            String::new()
        }
    } else if let Some(meta) = state.selected_meta() {
        let cat = if meta.category.is_empty() {
            tr("未分类").to_string()
        } else {
            meta.category.clone()
        };
        // 时间按本地时区显示；不再展示内部文件名（含 UUID 前缀，对用户无意义）
        let local = meta.updated_at.with_timezone(&chrono::Local);
        format!(
            "{}  ·  {}  ·  {} {}  ·  {}",
            local.format("%m-%d %H:%M"),
            cat,
            meta.word_count,
            tr("字"),
            state.save_state.label(),
        )
    } else {
        String::new()
    };
    gfx::text(hdc, &meta_text, layout.meta, p.ink_faint, &meta_font, 0, true);
    // 头部下方分隔线
    gfx::line(
        hdc,
        layout.formatbar.left,
        layout.formatbar.top - 1,
        layout.formatbar.right,
        layout.formatbar.top - 1,
        p.border,
        1,
    );

    // ---- 格式工具条 ----
    if state.view_mode != ViewMode::Preview {
        // 字号略小：13px 加粗
        let glyph_font = gfx::ui_font(layout.px(13.0), 600, false);
        for (i, action) in super::model::FORMAT_BUTTONS.iter().enumerate() {
            let rc = layout.format_buttons[i];
            if state.hover == HoverId::FormatButton(i) {
                gfx::round_rect(hdc, rc, layout.px(7.0), p.hover, None);
            }
            let glyph = action.glyph();
            // 亮色：格式工具统一淡灰；深色保持原配色（公式为竹绿）
            let color = if state.is_dark {
                match action {
                    FormatAction::InlineMath | FormatAction::BlockMath => p.bamboo,
                    _ => p.ink_soft,
                }
            } else {
                p.ink_faint
            };
            let font = if *action == FormatAction::Italic {
                gfx::ui_font(layout.px(13.0), 600, true)
            } else {
                let _ = &glyph_font;
                gfx::ui_font(layout.px(13.0), 600, false)
            };
            gfx::text(hdc, glyph, rc, color, &font, 1, false);
        }
    }

    // ---- 预览标题小字：位于格式栏右半区左侧 ----
    if state.view_mode == ViewMode::Split {
        let label_font = gfx::ui_font(layout.px(11.0), 400, false);
        let mid_x = (layout.formatbar.left + layout.formatbar.right) / 2;
        let after_buttons = layout.format_buttons.last().map_or(mid_x, |r| r.right);
        let lrc = rect(
            mid_x.max(after_buttons) + layout.px(8.0),
            layout.formatbar.top,
            layout.formatbar.right - layout.px(12.0),
            layout.formatbar.bottom,
        );
        gfx::text(
            hdc,
            tr("预览"),
            lrc,
            if state.is_dark { p.ink_ghost } else { p.ink_faint },
            &label_font,
            0,
            false,
        );
    }

    // ---- 分隔线（分栏模式）：细灰线 ----
    if state.view_mode == ViewMode::Split {
        let x = layout.divider_x;
        let divider_color = if state.is_dark { p.border } else { 0xe6e2d8 };
        gfx::line(
            hdc,
            x,
            layout.editor.top + layout.px(2.0),
            x,
            layout.editor.bottom - layout.px(4.0),
            divider_color,
            1,
        );
    }
    // 格式栏与编辑/预览区之间的浅色细线（亮色主题明确分隔，深色保留原样）
    if !state.is_dark && state.view_mode != ViewMode::Preview {
        gfx::line(
            hdc,
            layout.formatbar.left,
            layout.formatbar.bottom,
            layout.formatbar.right,
            layout.formatbar.bottom,
            0xe6e2d8,
            1,
        );
    }
    let _ = (main, s, tb, &[0]);

    paint_statusbar(hdc, state, layout);
}

/// 底部状态栏：左侧 Ln 行号 + Markdown，右侧编码与字节大小。
fn paint_statusbar(hdc: HDC, state: &MainState, layout: &Layout) {
    let p = state.theme;
    let sb = layout.statusbar;
    let empty = matches!(state.selection, Selection::None);
    gfx::fill(hdc, sb, if state.is_dark { p.paper } else { 0xfdfcfb });
    gfx::line(hdc, sb.left, sb.top, sb.right, sb.top, p.border, 1);
    let font = gfx::ui_font(layout.px(10.5), 400, false);
    let left_rc = rect(
        sb.left + layout.px(20.),
        sb.top,
        sb.left + layout.px(65.),
        sb.bottom,
    );
    let line = if empty { 1 } else { state.cursor_line.max(1) };
    gfx::text(hdc, &format!("Ln {line}"), left_rc, p.ink_ghost, &font, 0, true);
    let split = sb.left + layout.px(53.);
    gfx::line(
        hdc,
        split,
        sb.top + layout.px(9.),
        split,
        sb.bottom - layout.px(9.),
        p.border,
        1,
    );
    // 编码区（右侧 UTF-8 文字）先算出来，供格式文字右边界避让，防止两者重叠
    let sep_x = sb.right - layout.px(60.0);
    let enc_rc = rect(
        sb.right - layout.px(210.0),
        sb.top,
        sep_x - layout.px(9.0),
        sb.bottom,
    );
    let fmt_right = (sb.left + layout.px(320.0)).min(enc_rc.left - layout.px(8.0));
    let fmt_rc = rect(sb.left + layout.px(66.0), sb.top, fmt_right, sb.bottom);
    let fmt = if state.is_external_selected() {
        let ext = state
            .external_files
            .get(state.selected_external_index().unwrap_or(0))
            .and_then(|f| f.path.extension())
            .and_then(|e| e.to_str())
            .unwrap_or("txt")
            .to_uppercase();
        ext
    } else {
        "Markdown + LaTeX".to_string()
    };
    gfx::text(hdc, &fmt, fmt_rc, p.ink_ghost, &font, 0, true);
    // 右侧：UTF-8 | x.x KB（大小文字右缘距窗口右侧 15px）
    let right_rc = rect(
        sb.right - layout.px(150.0),
        sb.top,
        sb.right - layout.px(15.0),
        sb.bottom,
    );
    let kb = if empty {
        0.0
    } else {
        state.byte_size as f64 / 1024.0
    };
    let size_text = if kb < 10.0 {
        format!("{kb:.1} KB")
    } else {
        format!("{kb:.0} KB")
    };
    gfx::text(hdc, &size_text, right_rc, p.ink_ghost, &font, 2, false);
    gfx::line(
        hdc,
        sep_x,
        sb.top + layout.px(8.0),
        sep_x,
        sb.bottom - layout.px(8.0),
        p.border,
        1,
    );
    gfx::text(hdc, "UTF-8", enc_rc, p.ink_faint, &font, 2, false);
    // ---- 清理未使用图片：仅笔记库选中笔记时显示，空矩形不绘；左对齐并左移 8px，与编码文字留出间隙 ----
    if matches!(state.selection, Selection::Note(_)) {
        let clean_rc = layout.btn_clean_images();
        if clean_rc.right > clean_rc.left && clean_rc.bottom > clean_rc.top {
            let clean_font = gfx::ui_font(layout.px(11.0), 400, false);
            let clean_text_rc = rect(
                clean_rc.left + layout.px(8.0),
                clean_rc.top,
                clean_rc.right + layout.px(8.0),
                clean_rc.bottom,
            );
            gfx::text(
                hdc,
                tr("清理未使用图片"),
                clean_text_rc,
                p.ink_faint,
                &clean_font,
                0,
                false,
            );
        }
    }
}

/// 提示条：底部居中的深色圆角胶囊。
fn paint_toast(hdc: HDC, state: &MainState, layout: &Layout) {
    let Some(toast) = &state.toast else { return };
    let font = gfx::ui_font(layout.px(12.5), 500, false);
    let tw = text_width(hdc, &font, &toast.text);
    let pad_x = layout.px(18.0);
    let w = tw + pad_x * 2;
    let h = layout.px(36.0);
    let max_w = layout.width - layout.px(60.0);
    let w = w.min(max_w);
    let cx = layout.width / 2;
    let bottom = layout.height - layout.px(52.0);
    let rc = rect(cx - w / 2, bottom - h, cx + w / 2, bottom);
    let bg = if toast.warning { 0x9c3b3b } else if state.is_dark { 0x4a4741 } else { 0x2f2d29 };
    gfx::round_rect(hdc, rc, layout.px(10.0), bg, None);
    gfx::text(hdc, &toast.text, rc, 0xffffff, &font, 1, true);
}

/// 关于面板（简洁版）。
fn paint_about(hdc: HDC, state: &MainState, layout: &Layout) {
    let p = state.theme;
    let panel = layout.panel;
    gfx::fill(hdc, panel, p.paper);
    let cx = (panel.left + layout.px(276.0) + panel.right) / 2;
    let top = panel.top + layout.px(90.0);
    let title_font = gfx::ui_font(layout.px(26.0), 700, false);
    let body_font = gfx::ui_font(layout.px(13.5), 400, false);
    let small_font = gfx::ui_font(layout.px(12.0), 400, false);
    gfx::text(hdc, tr("花笺 Native"), rect(panel.left, top, panel.right, top + layout.px(40.0)), p.ink, &title_font, 1, false);
    gfx::text(hdc, tr("轻量、优雅、现代化的本地便签工具"), rect(panel.left, top + layout.px(46.0), panel.right, top + layout.px(70.0)), p.ink_soft, &body_font, 1, false);
    gfx::text(hdc, &format!("{}v{}", tr("版本："), env!("CARGO_PKG_VERSION")), rect(panel.left, top + layout.px(78.0), panel.right, top + layout.px(100.0)), p.ink_faint, &small_font, 1, false);
    gfx::text(hdc, tr("全原生 Windows 版 · Rust + Win32"), rect(panel.left, top + layout.px(100.0), panel.right, top + layout.px(122.0)), p.ink_ghost, &small_font, 1, false);
    // 关闭提示
    let foot = rect(panel.left, panel.bottom - layout.px(60.0), panel.right, panel.bottom - layout.px(36.0));
    gfx::text(hdc, tr("点击右上角关闭按钮或按 Esc 返回"), foot, p.ink_ghost, &small_font, 1, false);
    let _ = cx;
}

/// 供外部分模块引用的矩形辅助（统一小工具走 util）。
pub fn rect_helper(l: i32, t: i32, r: i32, b: i32) -> RECT {
    rect(l, t, r, b)
}

/// 判断点是否落在悬浮提示条上（供点击吞掉事件）。
pub fn is_toast_hit(state: &MainState) -> bool {
    state.toast.is_some()
}

/// 主绘制调用：包装 paint_all 同时绘制侧栏完整内容（操作行 + 列表）。
/// 由于 paint_all 内部先画背景与标题栏，这里在 paint_all 之后追加侧栏前景绘制，
/// 为保持单次离屏提交，实际实现合并到 `paint_main_frame`。
pub fn paint_frame(state: &MainState, hdc: HDC, dirty: &RECT) {
    let mut rc = rect(0,0,0,0);
    unsafe { GetClientRect(state.hwnd, &mut rc); }
    let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
    let layout = Layout::compute(state, w, h);
    let canvas = Canvas::new(state.hwnd, w, h);
    let dc = canvas.hdc;
    let p = state.theme;
    gfx::fill(dc, rect(0, 0, w, h), p.paper);
    gfx::fill(dc, rect(layout.main.left, layout.sidebar.top, w, h), if state.is_dark { p.paper } else { 0xfbfaf6 });
    paint_titlebar(dc, state, &layout);
    if layout.sidebar.right > 0 {
        paint_sidebar_full(dc,state,&layout);
        gfx::line(dc,layout.sidebar.right-1,layout.sidebar.top,layout.sidebar.right-1,h,p.border,1);
    }
    if state.about_open {
        paint_about(dc,state,&layout);
    } else if !super::model::prompt_open() {
        paint_main(dc,state,&layout);
        if state.settings_open {
            super::settings::paint_settings(dc,state,&layout);
        }
    }
    paint_prompt(dc, state, &layout);
    paint_toast(dc, state, &layout);
    canvas.flush(hdc, dirty);
}

/// 输入框浮层的几何：返回（面板矩形, 编辑框矩形）供绘制、定位子控件与命中测试共用。
pub fn prompt_geometry(layout: &Layout) -> (RECT, RECT) {
    let panel = layout.panel;
    let w = layout.px(380.0);
    let h = layout.px(168.0);
    let cx = (panel.left + panel.right) / 2;
    let cy = panel.top + (panel.bottom - panel.top) / 2;
    let outer = rect(cx - w / 2, cy - h / 2, cx + w / 2, cy + h / 2);
    let edit = rect(outer.left + layout.px(24.0), outer.top + layout.px(72.0), outer.right - layout.px(24.0), outer.top + layout.px(106.0));
    (outer, edit)
}

/// 绘制内嵌输入框浮层（半透明遮罩 + 居中白色卡片 + 标题、提示、输入框、确定/取消按钮）。
fn paint_prompt(hdc: HDC, state: &MainState, layout: &Layout) {
    let Some(prompt) = super::model::PROMPT_UI.lock().ok().and_then(|g| g.clone()) else { return };
    let p = state.theme;
    let _ = &prompt;
    let (outer, edit) = prompt_geometry(layout);
    // 半透明感遮罩（纸色压暗），保留标题栏
    gfx::fill(hdc, rect(0, layout.titlebar.bottom, layout.width, layout.height), if state.is_dark { 0x141312 } else { 0xe7e2d7 });
    // 阴影层 + 卡片
    let shadow = rect(outer.left - layout.px(4.0), outer.top + layout.px(4.0), outer.right + layout.px(4.0), outer.bottom + layout.px(10.0));
    gfx::round_rect(hdc, shadow, layout.px(14.0), if state.is_dark { 0x181716 } else { 0xd9d3c6 }, None);
    gfx::round_rect(hdc, outer, layout.px(14.0), if state.is_dark { 0x2c2a27 } else { 0xffffff }, Some((1, p.border)));
    let title_font = gfx::ui_font(layout.px(15.0), 700, false);
    let hint_font = gfx::ui_font(layout.px(12.0), 400, false);
    let btn_font = gfx::ui_font(layout.px(12.5), 500, false);
    gfx::text(hdc, &prompt.title, rect(outer.left + layout.px(24.0), outer.top + layout.px(18.0), outer.right - layout.px(24.0), outer.top + layout.px(42.0)), p.ink, &title_font, 0, true);
    if !prompt.hint.is_empty() {
        gfx::text(hdc, &prompt.hint, rect(outer.left + layout.px(24.0), outer.top + layout.px(44.0), outer.right - layout.px(24.0), outer.top + layout.px(64.0)), p.ink_faint, &hint_font, 0, true);
    }
    // 编辑框底（文本由子控件绘制）
    let edit_bg = rect(edit.left - layout.px(8.0), edit.top, edit.right + layout.px(8.0), edit.bottom);
    gfx::round_rect(hdc, edit_bg, layout.px(8.0), if state.is_dark { 0x222120 } else { 0xf6f3ec }, Some((1, p.border)));
    let _ = edit;
    // 按钮
    let (ok_rc, cancel_rc) = prompt_buttons(layout, &outer);
    gfx::round_rect(hdc, ok_rc, layout.px(8.0), p.bamboo, None);
    gfx::text(hdc, tr("确定"), ok_rc, 0xffffff, &btn_font, 1, false);
    gfx::round_rect(hdc, cancel_rc, layout.px(8.0), if state.is_dark { 0x3c3935 } else { 0xefeae0 }, None);
    gfx::text(hdc, tr("取消"), cancel_rc, p.ink_soft, &btn_font, 1, false);
}

/// 输入框浮层按钮位置：返回（确定, 取消）。
pub fn prompt_buttons(layout: &Layout, outer: &RECT) -> (RECT, RECT) {
    let bw = layout.px(78.0);
    let bh = layout.px(32.0);
    let bottom = outer.bottom - layout.px(18.0);
    let ok = rect(outer.right - layout.px(24.0) - bw, bottom - bh, outer.right - layout.px(24.0), bottom);
    let cancel = rect(ok.left - layout.px(10.0) - bw, ok.top, ok.left - layout.px(10.0), ok.bottom);
    (ok, cancel)
}

/// 简化命中辅助：判断是否位于矩形（保留导出供 input 复用）。
pub fn hit(rc: &RECT, x: i32, y: i32) -> bool {
    rect_contains(rc, x, y)
}

// 保留未使用的导入提示
#[allow(dead_code)]
fn _unused(rc: &RECT) -> i32 {
    let _ = CreateFontW;
    let _ = DeleteObject;
    let _ = rgb(0);
    let _ = FormatAction::Bold;
    let _ = WindowButton::Close;
    let _ = SaveState::Idle;
    rc.left
}
