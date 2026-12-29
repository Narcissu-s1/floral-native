//! 主窗自绘工具：双缓冲绘制、圆角矩形、渐变式卡片底、简单矢量图标。
//!
//! 所有窗口内容都通过 `Canvas` 在内存 DC 上完成绘制后再一次性 BitBlt 到屏幕，
//! 避免闪烁，也让圆角、细边框这类细节可控。图标全部用线段和几何形状画出，
//! 不依赖外部资源文件。

use windows_sys::Win32::Foundation::{POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreatePen, CreateSolidBrush,
    DeleteDC, DeleteObject, Ellipse, FillRect, GetStockObject, LineTo, MoveToEx, Polyline,
    RoundRect, SelectObject, SetBkMode, SetTextColor, HDC, HGDIOBJ,
    NULL_BRUSH, NULL_PEN, PS_SOLID, SRCCOPY, TRANSPARENT,
};
use super::theme::Palette;
use super::util::{rgb, Font};

/// 画布：目标窗口的客户区尺寸与内存位图。
pub struct Canvas {
    pub hdc: HDC,
    pub hbmp: windows_sys::Win32::Graphics::Gdi::HBITMAP,
    pub old_bmp: HGDIOBJ,
    pub width: i32,
    pub height: i32,
}

impl Canvas {
    /// 为窗口 hwnd 创建离屏画布（尺寸取客户区）。
    pub fn new(hwnd: windows_sys::Win32::Foundation::HWND, width: i32, height: i32) -> Self {
        let w = width.max(1);
        let h = height.max(1);
        unsafe {
            let screen = windows_sys::Win32::Graphics::Gdi::GetDC(hwnd);
            let hdc = CreateCompatibleDC(screen);
            let hbmp = CreateCompatibleBitmap(screen, w, h);
            let old_bmp = SelectObject(hdc, hbmp);
            windows_sys::Win32::Graphics::Gdi::ReleaseDC(hwnd, screen);
            Canvas { hdc, hbmp, old_bmp, width: w, height: h }
        }
    }

    /// 把离屏位图提交到目标 DC。
    pub fn flush(&self, target: HDC, rect: &RECT) {
        unsafe {
            BitBlt(
                target,
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                self.hdc,
                rect.left,
                rect.top,
                SRCCOPY,
            );
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.hdc, self.old_bmp);
            DeleteObject(self.hbmp as HGDIOBJ);
            DeleteDC(self.hdc);
        }
    }
}

/// 用纯色填充整个矩形。
pub fn fill(hdc: HDC, rc: RECT, hex: u32) {
    unsafe {
        let brush = CreateSolidBrush(rgb(hex));
        FillRect(hdc, &rc, brush);
        DeleteObject(brush as HGDIOBJ);
    }
}

/// 画圆角矩形（半径 radius，逻辑像素已按 DPI 缩放后传入）。
/// - 无边框：实心画刷 + NULL_PEN（只填充，不描边）
/// - 有边框：实心画刷 + 对应颜色与宽度的画笔（先填充再描边）
pub fn round_rect(hdc: HDC, rc: RECT, radius: i32, fill: u32, border: Option<(i32, u32)>) {
    unsafe {
        let brush = CreateSolidBrush(rgb(fill));
        let old_brush = SelectObject(hdc, brush);
        if let Some((pen_w, pen_color)) = border {
            let pen = CreatePen(PS_SOLID, pen_w.max(1), rgb(pen_color));
            let old_pen = SelectObject(hdc, pen);
            RoundRect(hdc, rc.left, rc.top, rc.right, rc.bottom, radius, radius);
            SelectObject(hdc, old_pen);
            DeleteObject(pen as HGDIOBJ);
        } else {
            // 关键：必须选 NULL_PEN，否则默认黑色画笔会把选中卡片/圆角底描成黑框
            let old_pen = SelectObject(hdc, GetStockObject(NULL_PEN));
            RoundRect(hdc, rc.left, rc.top, rc.right, rc.bottom, radius, radius);
            SelectObject(hdc, old_pen);
        }
        SelectObject(hdc, old_brush);
        DeleteObject(brush as HGDIOBJ);
    }
}

/// 画纯色填充椭圆（不描边）。
pub fn fill_ellipse(hdc: HDC, rc: RECT, color: u32) {
    unsafe {
        let brush = CreateSolidBrush(rgb(color));
        let old_brush = SelectObject(hdc, brush);
        let old_pen = SelectObject(hdc, GetStockObject(NULL_PEN));
        Ellipse(hdc, rc.left, rc.top, rc.right, rc.bottom);
        SelectObject(hdc, old_pen);
        SelectObject(hdc, old_brush);
        DeleteObject(brush as HGDIOBJ);
    }
}

/// 画一条折线（points 为绝对坐标序列）。
pub fn polyline(hdc: HDC, points: &[POINT], color: u32, width: i32) {
    if points.len() < 2 {
        return;
    }
    unsafe {
        let pen = CreatePen(PS_SOLID, width.max(1), rgb(color));
        let old = SelectObject(hdc, pen);
        Polyline(hdc, points.as_ptr(), points.len() as i32);
        SelectObject(hdc, old);
        DeleteObject(pen as HGDIOBJ);
    }
}

/// 画直线。
pub fn line(hdc: HDC, x1: i32, y1: i32, x2: i32, y2: i32, color: u32, width: i32) {
    unsafe {
        let pen = CreatePen(PS_SOLID, width.max(1), rgb(color));
        let old = SelectObject(hdc, pen);
        MoveToEx(hdc, x1, y1, std::ptr::null_mut());
        LineTo(hdc, x2, y2);
        SelectObject(hdc, old);
        DeleteObject(pen as HGDIOBJ);
    }
}

/// 在矩形中绘制一行文字；`align`：0 左、1 居中、2 右。
/// 返回绘制文字的估算宽度。字体由调用方提供，便于不同层级共用。
pub fn text(
    hdc: HDC,
    value: &str,
    rc: RECT,
    color: u32,
    font: &Font,
    align: i32,
    ellipsis: bool,
) {
    use windows_sys::Win32::Graphics::Gdi::{
        DrawTextW, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE,
        DT_VCENTER,
    };
    if value.is_empty() || rc.right <= rc.left {
        return;
    }
    unsafe {
        let old = SelectObject(hdc, font.0);
        SetBkMode(hdc, TRANSPARENT as i32);
        SetTextColor(hdc, rgb(color));
        let mut wide: Vec<u16> = value.encode_utf16().collect();
        let mut r = rc;
        let mut flags = DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX;
        flags |= match align {
            1 => DT_CENTER,
            2 => DT_RIGHT,
            _ => DT_LEFT,
        };
        if ellipsis {
            flags |= DT_END_ELLIPSIS;
        }
        DrawTextW(hdc, wide.as_mut_ptr(), wide.len() as i32, &mut r, flags);
        SelectObject(hdc, old);
    }
}

/// 主窗、设置与弹出菜单共用界面字体。
pub fn ui_font(size_px: i32, weight: i32, italic: bool) -> Font {
    Font::new(&crate::shared::fonts().ui, size_px, weight, italic)
}

/// 笔记标题与正文提示使用和编辑器相同的字族。
pub fn body_font(size_px: i32, weight: i32) -> Font {
    Font::new(&crate::shared::fonts().body, size_px, weight, false)
}

pub use crate::icons::{icon, IconKind};

/// 画描边矩形（空心）。
pub fn stroke_rect(hdc: HDC, l: i32, t: i32, r: i32, b: i32, color: u32, width: i32) {
    unsafe {
        let brush = SelectObject(hdc, GetStockObject(NULL_BRUSH));
        let pen = CreatePen(PS_SOLID, width.max(1), rgb(color));
        let old_pen = SelectObject(hdc, pen);
        windows_sys::Win32::Graphics::Gdi::Rectangle(hdc, l, t, r, b);
        SelectObject(hdc, old_pen);
        SelectObject(hdc, brush);
        DeleteObject(pen as HGDIOBJ);
    }
}

/// 画描边椭圆（空心）。
pub fn stroke_ellipse(hdc: HDC, l: i32, t: i32, r: i32, b: i32, color: u32, width: i32) {
    unsafe {
        let brush = SelectObject(hdc, GetStockObject(NULL_BRUSH));
        let pen = CreatePen(PS_SOLID, width.max(1), rgb(color));
        let old_pen = SelectObject(hdc, pen);
        Ellipse(hdc, l, t, r, b);
        SelectObject(hdc, old_pen);
        SelectObject(hdc, brush);
        DeleteObject(pen as HGDIOBJ);
    }
}

/// 自绘窗口保留系统的缩放命中测试，禁止 DWM 另绘一圈非客户区边框。
pub fn disable_system_frame(hwnd: windows_sys::Win32::Foundation::HWND) {
    unsafe {
        use windows_sys::Win32::Graphics::Dwm::{
            DwmSetWindowAttribute, DWMNCRP_DISABLED, DWMWA_NCRENDERING_POLICY,
        };
        let policy = DWMNCRP_DISABLED;
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_NCRENDERING_POLICY as u32,
            (&policy as *const i32).cast(),
            std::mem::size_of_val(&policy) as u32,
        );
    }
}

/// 以 4 个圆角（像素半径 r）裁剪窗口为圆角矩形，用于无边框窗的圆角外观。
/// 当窗口最大化时调用方应跳过裁剪。
pub fn apply_round_region(hwnd: windows_sys::Win32::Foundation::HWND, w: i32, h: i32, r: i32) {
    use windows_sys::Win32::Graphics::Gdi::{CreateRoundRectRgn, SetWindowRgn};
    if w <= 0 || h <= 0 {
        return;
    }
    unsafe {
        let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, r * 2, r * 2);
        if !rgn.is_null() {
            // SetWindowRgn 接管 region 所有权，无需删除
            SetWindowRgn(hwnd, rgn, 1);
        }
    }
}

/// 创建仅用于测量的字体（当前 Canvas::text 直接接收 Font，保留占位方便后续替换）。
pub fn default_font_size(dpi: u32) -> i32 {
    (13.0 * dpi as f64 / 96.0).round() as i32
}

/// 供布局使用的圆角底色条：先填充整体，再加圆角。
pub fn pill(hdc: HDC, l: i32, t: i32, r: i32, b: i32, color: u32) {
    let radius = (b - t).min(r - l).clamp(4, 999);
    round_rect(hdc, super::util::rect(l, t, r, b), radius, color, None);
}

/// 从调色板取色的小助手（方便 Panel 绘制调用，减少重复传参）。
pub fn palette_ink(theme: bool) -> u32 {
    if theme {
        Palette::dark().ink
    } else {
        Palette::light().ink
    }
}
