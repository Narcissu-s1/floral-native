//! 预览绘制：把 `layout::Doc` 的绘制指令输出到窗口 DC。
//!
//! 使用双缓冲：先在内存位图上填满主题背景并绘制可见区域内的指令，再按脏矩形
//! `BitBlt` 到窗口，避免滚动时闪烁。只绘制与访存区域相交的块，长文档滚动时
//! 不重绘视口外的内容。

use windows_sys::Win32::Foundation::{POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    AlphaBlend, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreatePen, CreateSolidBrush,
    DeleteDC, DeleteObject, FillRect, GetStockObject, IntersectClipRect, OffsetWindowOrgEx, LineTo, MoveToEx, Polyline,
    RestoreDC, RoundRect, SaveDC, SelectObject, SetBkMode, SetTextColor, SetWindowOrgEx,
    AC_SRC_ALPHA, AC_SRC_OVER, BLENDFUNCTION, HDC, HGDIOBJ, NULL_BRUSH, NULL_PEN, PS_SOLID, SRCCOPY,
    TRANSPARENT,
};

use super::doc::PreviewState;
use super::layout::{colorref, create_font, measure_text, Doc, Op, RunStyle};

// ---------------------------------------------------------------------------
// 绘制入口
// ---------------------------------------------------------------------------

/// 把预览内容绘制到窗口 DC。`rc_paint` 为需要重绘的矩形（窗口客户区坐标）。
pub fn paint(state: &PreviewState, hdc: HDC, rc_paint: &RECT) {
    let Some(doc) = &state.doc else {
        paint_empty(state, hdc, rc_paint);
        return;
    };
    let theme = state.theme();
    // 滚动条切换后的首帧也要完全覆盖无效区域，避免从过小的位图取像素。
    let w = state.viewport_w.max(rc_paint.right).max(1);
    let h = state.viewport_h.max(rc_paint.bottom).max(1);
    unsafe {
        let mem = CreateCompatibleDC(hdc);
        if mem.is_null() {
            // 内存 DC 创建失败：退化为直接绘制（此时不做脏矩形裁剪）
            fill_rect(
                hdc,
                rc_paint.left,
                rc_paint.top,
                rc_paint.right - rc_paint.left,
                rc_paint.bottom - rc_paint.top,
                theme.bg,
            );
            let saved = SaveDC(hdc);
            SetWindowOrgEx(hdc, 0, state.scroll_y, std::ptr::null_mut());
            draw_doc(state, doc, hdc, state.scroll_y, state.scroll_y + h + 1);
            RestoreDC(hdc, saved);
            return;
        }
        let bmp = CreateCompatibleBitmap(hdc, w, h);
        if bmp.is_null() {
            DeleteDC(mem);
            return;
        }
        let old = SelectObject(mem, bmp as HGDIOBJ);
        // 背景填满整个客户区
        fill_rect(mem, 0, 0, w, h, theme.bg);
        // 文档原点平移：窗口原点 y = 滚动偏移，使文档 y 落在窗口 y - scroll_y
        SetWindowOrgEx(mem, 0, state.scroll_y, std::ptr::null_mut());
        let view_top = state.scroll_y;
        let view_bottom = state.scroll_y + h + 1;
        draw_doc(state, doc, mem, view_top, view_bottom);
        // 复制前把内存 DC 的窗口原点恢复为 (0, 0)：
        // 此前 SetWindowOrgEx(mem, 0, scroll_y) 让绘图坐标平移，但 BitBlt 的源坐标同样受窗口原点影响，
        // 不恢复会从位图外（负 y 或错位）复制，表现为顶部黑条或空白。
        SetWindowOrgEx(mem, 0, 0, std::ptr::null_mut());
        // 复制到窗口（仅脏矩形区域）
        let cw = (rc_paint.right - rc_paint.left).max(0);
        let ch = (rc_paint.bottom - rc_paint.top).max(0);
        if cw > 0 && ch > 0 {
            BitBlt(
                hdc,
                rc_paint.left,
                rc_paint.top,
                cw,
                ch,
                mem,
                rc_paint.left,
                rc_paint.top,
                SRCCOPY,
            );
        }
        SelectObject(mem, old);
        DeleteObject(bmp as HGDIOBJ);
        DeleteDC(mem);
    }
}

/// 未设置内容时绘制空白背景。
fn paint_empty(state: &PreviewState, hdc: HDC, rc: &RECT) {
    let theme = state.theme();
    unsafe {
        fill_rect(
            hdc,
            rc.left,
            rc.top,
            rc.right - rc.left,
            rc.bottom - rc.top,
            theme.bg,
        );
    }
}

/// 绘制文档中与 `[view_top, view_bottom)` 相交的块。
pub(super) fn draw_doc(state: &PreviewState, doc: &Doc, hdc: HDC, view_top: i32, view_bottom: i32) {
    for block in &doc.blocks {
        if block.y + block.h < view_top || block.y > view_bottom {
            continue;
        }
        for op in &block.ops {
            draw_op(state, doc, hdc, op, view_top, view_bottom);
        }
    }
}

// ---------------------------------------------------------------------------
// 单条指令绘制
// ---------------------------------------------------------------------------

/// 绘制一条指令；Y 方向完全在视口之外的跳过。
fn draw_op(state: &PreviewState, doc: &Doc, hdc: HDC, op: &Op, view_top: i32, view_bottom: i32) {
    match op {
        Op::Clip { x, y, w, h, ops } => {
            if *y + h >= view_top && *y <= view_bottom {
                unsafe {
                    let saved = SaveDC(hdc);
                    if saved != 0 {
                        IntersectClipRect(hdc, *x, *y, x + w, y + h);
                        for op in ops {
                            draw_op(state, doc, hdc, op, view_top, view_bottom);
                        }
                        RestoreDC(hdc, saved);
                    }
                }
            }
        }
        Op::Strip { index, ops } => {
            use crate::icons::{icon, IconKind};
            let strip = &doc.strips[*index];
            let (x, y, w, bar) = (strip.x, strip.y, strip.w, strip.bar);
            let top = y + bar;
            if top + strip.h < view_top || y > view_bottom {
                return;
            }
            let theme = state.theme();
            let cy = y + bar / 2;
            let size = (bar * 2 / 3).max(1);
            let start = if strip.fit.is_some() {
                let kind = if strip.scaled { IconKind::ZoomIn } else { IconKind::ZoomOut };
                icon(hdc, kind, x + bar / 2, cy, size, theme.bamboo);
                x + bar
            } else { x };
            let end = x + w;
            if !strip.scaled {
                icon(hdc, IconKind::ChevronLeft, start + bar / 2, cy, size,
                    if strip.offset > 0 { theme.bamboo } else { theme.ink_faint });
                icon(hdc, IconKind::ChevronRight, end - bar / 2, cy, size,
                    if strip.offset + w < strip.full { theme.bamboo } else { theme.ink_faint });
            }
            let track = (end - start - 2 * bar).max(0);
            if !strip.scaled && track > 0 {
                let thumb = ((track as i64 * w as i64 / strip.full as i64) as i32).max(2);
                let shift = (strip.offset as i64 * (track - thumb) as i64 / (strip.full - w) as i64) as i32;
                unsafe {
                    fill_rect(hdc, start + bar, cy, track, 1, theme.paper_deep);
                    fill_rect(hdc, start + bar + shift, cy, thumb, 2, theme.bamboo_light);
                }
            }
            if let Some(bmp) = strip.fit.filter(|_| strip.scaled) {
                let h = ((strip.h as f32 * w as f32 / strip.full as f32).round() as i32).max(1);
                let op = Op::Bitmap { x, y: top + (strip.h - h) / 2, w, h, bmp };
                draw_op(state, doc, hdc, &op, view_top, view_bottom);
                return;
            }
            unsafe {
                let saved = SaveDC(hdc);
                if saved != 0 {
                    IntersectClipRect(hdc, x, top, end, top + strip.h);
                    OffsetWindowOrgEx(hdc, strip.offset, 0, std::ptr::null_mut());
                    for op in ops {
                        draw_op(state, doc, hdc, op, view_top, view_bottom);
                    }
                    RestoreDC(hdc, saved);
                }
            }
        }
        Op::Rect { x, y, w, h, color } => {
            if *y + *h < view_top || *y > view_bottom {
                return;
            }
            unsafe {
                fill_rect(hdc, *x, *y, *w, *h, *color);
            }
        }
        Op::RoundRect {
            x,
            y,
            w,
            h,
            radius,
            color,
            stroke,
        } => {
            if *y + *h < view_top || *y > view_bottom {
                return;
            }
            unsafe {
                draw_round_rect(hdc, *x, *y, *w, *h, *radius, *color, *stroke);
            }
        }
        Op::Text { x, y, text, style } => {
            if *y + style.px * 2 < view_top || *y > view_bottom {
                return;
            }
            unsafe {
                draw_text(hdc, *x, *y, text, style);
            }
        }
        Op::Line {
            x1,
            y1,
            x2,
            y2,
            color,
            width,
        } => {
            if (*y1).min(*y2) > view_bottom || (*y1).max(*y2) < view_top {
                return;
            }
            unsafe {
                let pen = CreatePen(PS_SOLID, (*width).max(1), colorref(*color));
                let old = SelectObject(hdc, pen as HGDIOBJ);
                MoveToEx(hdc, *x1, *y1, std::ptr::null_mut());
                LineTo(hdc, *x2, *y2);
                SelectObject(hdc, old);
                DeleteObject(pen as HGDIOBJ);
            }
        }
        Op::Polyline { pts, color, width } => {
            if pts.len() < 2 {
                return;
            }
            let min_y = pts.iter().map(|p| p.1).min().unwrap_or(0);
            let max_y = pts.iter().map(|p| p.1).max().unwrap_or(0);
            if max_y < view_top || min_y > view_bottom {
                return;
            }
            unsafe {
                draw_polyline(hdc, pts, *color, *width);
            }
        }
        Op::Icon { x, y, size, kind, color } => {
            if *y + *size >= view_top && *y <= view_bottom {
                crate::icons::icon(hdc, *kind, x + size / 2, y + size / 2, *size, *color);
            }
        }
        Op::Bitmap { x, y, w, h, bmp } => {
            if *y + *h < view_top || *y > view_bottom {
                return;
            }
            let Some(b) = doc.bitmaps.get(*bmp) else {
                return;
            };
            unsafe {
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                AlphaBlend(hdc, *x, *y, *w, *h, b.hdc, 0, 0, b.w, b.h, blend);
            }
        }
        Op::CopyButton { x, y, w, h, index } => {
            if *y + *h < view_top || *y > view_bottom {
                return;
            }
            draw_copy_button(state, hdc, *x, *y, *w, *h, *index);
        }
    }
}

// ---------------------------------------------------------------------------
// 基础图形
// ---------------------------------------------------------------------------

/// 用指定颜色填充矩形。
unsafe fn fill_rect(hdc: HDC, x: i32, y: i32, w: i32, h: i32, color: u32) {
    if w <= 0 || h <= 0 {
        return;
    }
    let rect = RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    };
    let brush = CreateSolidBrush(colorref(color));
    FillRect(hdc, &rect, brush);
    DeleteObject(brush as HGDIOBJ);
}

/// 画圆角矩形：`stroke == 0` 为填充；否则只描边。
unsafe fn draw_round_rect(
    hdc: HDC,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    color: u32,
    stroke: i32,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = radius.clamp(0, w.min(h) / 2);
    if stroke <= 0 {
        let brush = CreateSolidBrush(colorref(color));
        let old_brush = SelectObject(hdc, brush as HGDIOBJ);
        let old_pen = SelectObject(hdc, GetStockObject(NULL_PEN));
        // RoundRect 后两个参数是圆角椭圆的宽高（直径）
        RoundRect(hdc, x, y, x + w, y + h, r * 2, r * 2);
        SelectObject(hdc, old_pen);
        SelectObject(hdc, old_brush);
        DeleteObject(brush as HGDIOBJ);
    } else {
        let pen = CreatePen(PS_SOLID, stroke.max(1), colorref(color));
        let old_pen = SelectObject(hdc, pen as HGDIOBJ);
        let old_brush = SelectObject(hdc, GetStockObject(NULL_BRUSH));
        RoundRect(hdc, x, y, x + w, y + h, r * 2, r * 2);
        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
        DeleteObject(pen as HGDIOBJ);
    }
}

/// 绘制多段线（对勾等）。
unsafe fn draw_polyline(hdc: HDC, pts: &[(i32, i32)], color: u32, width: i32) {
    let pen = CreatePen(PS_SOLID, width.max(1), colorref(color));
    let old = SelectObject(hdc, pen as HGDIOBJ);
    let points: Vec<POINT> = pts.iter().map(|&(x, y)| POINT { x, y }).collect();
    Polyline(hdc, points.as_ptr(), points.len() as i32);
    SelectObject(hdc, old);
    DeleteObject(pen as HGDIOBJ);
}

/// 绘制单行文字（透明背景，由调用方先画好底色）。
unsafe fn draw_text(hdc: HDC, x: i32, y: i32, text: &str, style: &RunStyle) {
    if text.is_empty() {
        return;
    }
    let font = create_font(style);
    if font.is_null() {
        return;
    }
    let old_font = SelectObject(hdc, font as HGDIOBJ);
    let old_bk = SetBkMode(hdc, TRANSPARENT as i32);
    let old_color = SetTextColor(hdc, colorref(style.color));
    let wide: Vec<u16> = text.encode_utf16().collect();
    crate::text::draw(hdc, &wide, x, y, None);
    SetTextColor(hdc, old_color);
    SetBkMode(hdc, old_bk);
    SelectObject(hdc, old_font);
    DeleteObject(font as HGDIOBJ);
}

// ---------------------------------------------------------------------------
// 代码块复制按钮
// ---------------------------------------------------------------------------

/// 绘制代码块右上角的复制按钮；点击后 1.6 秒内显示“已复制”。
fn draw_copy_button(state: &PreviewState, hdc: HDC, x: i32, y: i32, w: i32, h: i32, index: usize) {
    let theme = state.theme();
    let copied = state.copied_index == Some(index)
        && state
            .copied_at
            .map(|t| t.elapsed().as_secs_f32() < 1.5)
            .unwrap_or(false);
    let label = if copied { "已复制" } else { "复制" };
    // 悬停时底色略深（对应网页原版 `hover:bg-paper-deep/50` 的反馈）
    let hovered = state.hover_copy == Some(index);
    let bg = if copied {
        super::layout::mix(theme.paper_deep, theme.bamboo, 0.25)
    } else if hovered {
        super::layout::mix(theme.paper_warm, theme.paper_deep, 0.85)
    } else {
        super::layout::mix(theme.paper_warm, theme.paper_deep, 0.55)
    };
    let fg = if copied {
        theme.bamboo
    } else {
        theme.ink_faint
    };
    let style = RunStyle {
        family: super::layout::Family::Ui,
        px: ((state.font_size as f32) * state.scale() * 0.72)
            .round()
            .max(8.0) as i32,
        bold: false,
        italic: false,
        underline: false,
        strike: false,
        color: fg,
    };
    unsafe {
        draw_round_rect(hdc, x, y, w, h, (3.0 * state.scale()) as i32, bg, 0);
        let tw = measure_text(hdc, &style, label);
        draw_text(
            hdc,
            x + (w - tw) / 2,
            y + (h - style.px) / 2 - 1,
            label,
            &style,
        );
    }
}
