//! 主窗辅助工具：宽字符转换、UTF-16/字节互转、颜色与绘图封装、DPI 缩放。
//!
//! 这里只放无状态的小函数，避免各子模块重复实现同样的 Win32 细节。

use windows_sys::Win32::Foundation::{COLORREF, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    CreateFontW, CreatePen, CreateSolidBrush, DeleteObject, CLEARTYPE_NATURAL_QUALITY, CLIP_DEFAULT_PRECIS,
    FF_DONTCARE, HDC, HFONT, HGDIOBJ, OUT_DEFAULT_PRECIS, PS_SOLID,
};
use windows_sys::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow};

/// 把 Rust 字符串转成以 0 结尾的 UTF-16，供 Win32 宽字符接口使用。
pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// UTF-16 码元下标 → UTF-8 字节下标（越界时夹到字符串末尾）。
pub fn utf16_to_byte(text: &str, pos: usize) -> usize {
    if pos == 0 {
        return 0;
    }
    let mut units = 0usize;
    for (byte_idx, ch) in text.char_indices() {
        if units >= pos {
            return byte_idx;
        }
        units += ch.len_utf16();
    }
    text.len()
}

/// UTF-8 字节下标 → UTF-16 码元下标（越界或落在字符中间时夹到合法位置）。
pub fn byte_to_utf16(text: &str, byte: usize) -> usize {
    let mut target = byte.min(text.len());
    while target > 0 && !text.is_char_boundary(target) {
        target -= 1;
    }
    text[..target].encode_utf16().count()
}

/// 逻辑像素（96 DPI）× 缩放因子 → 物理像素。
pub fn scale(px: f64, dpi: u32) -> i32 {
    (px * dpi as f64 / 96.0).round() as i32
}

/// 取窗口当前 DPI；窗口无效时退回系统 DPI。
pub fn dpi_of(hwnd: windows_sys::Win32::Foundation::HWND) -> u32 {
    unsafe {
        let d = GetDpiForWindow(hwnd);
        if d == 0 {
            let s = GetDpiForSystem();
            if s == 0 { 96 } else { s }
        } else {
            d
        }
    }
}

/// 十六进制颜色 "#RRGGBB" → COLORREF（0x00BBGGRR）。
pub fn rgb(hex: u32) -> COLORREF {
    let r = (hex >> 16) & 0xFF;
    let g = (hex >> 8) & 0xFF;
    let b = hex & 0xFF;
    r | (g << 8) | (b << 16)
}

/// 颜色线性混合：t=0 取 a，t=1 取 b（t 取 0..=1）。
pub fn mix(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let ch = |shift: u32| -> u32 {
        let av = ((a >> shift) & 0xFF) as f32;
        let bv = ((b >> shift) & 0xFF) as f32;
        (av + (bv - av) * t).round() as u32
    };
    (ch(16) << 16) | (ch(8) << 8) | ch(0)
}

/// 两个矩形是否相交。
pub fn rect_intersect(a: &RECT, b: &RECT) -> bool {
    a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
}

/// 判断点是否在矩形内。
pub fn rect_contains(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

/// 构造矩形。
pub fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT { left, top, right, bottom }
}

/// 一个 GDI 画刷的 RAII 包装，离开作用域自动释放。
pub struct Brush(pub windows_sys::Win32::Graphics::Gdi::HBRUSH);

impl Brush {
    pub fn solid(hex: u32) -> Self {
        Brush(unsafe { CreateSolidBrush(rgb(hex)) })
    }
}

impl Drop for Brush {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { DeleteObject(self.0 as HGDIOBJ) };
        }
    }
}

/// 一支 GDI 画笔的 RAII 包装。
pub struct Pen(pub windows_sys::Win32::Graphics::Gdi::HPEN);

impl Pen {
    pub fn solid(width: i32, hex: u32) -> Self {
        Pen(unsafe { CreatePen(PS_SOLID, width.max(1), rgb(hex)) })
    }
}

impl Drop for Pen {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { DeleteObject(self.0 as HGDIOBJ) };
        }
    }
}

/// 一个 GDI 字体的 RAII 包装。
pub struct Font(pub HFONT);

impl Font {
    /// 创建字体：height 为逻辑像素（97 DPI 下），weight 为字重（400 常规 / 600 中等 / 700 粗）。
    pub fn new(family: &str, height_px: impl Into<i32>, weight: i32, italic: bool) -> Self {
        let h = height_px.into().max(1);
        let face = wide(family);
        let font = unsafe {
            CreateFontW(
                -h,
                0,
                0,
                0,
                weight,
                if italic { 1 } else { 0 },
                0,
                0,
                1,
                OUT_DEFAULT_PRECIS as u32,
                CLIP_DEFAULT_PRECIS as u32,
                CLEARTYPE_NATURAL_QUALITY as u32,
                FF_DONTCARE as u32,
                face.as_ptr(),
            )
        };
        Font(font)
    }
}

impl Drop for Font {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { DeleteObject(self.0 as HGDIOBJ) };
        }
    }
}

/// 绘制纯色填充矩形（不依赖 WM_CTLCOLOR 的整块擦除）。
pub fn fill_rect(hdc: HDC, rc: RECT, hex: u32) {
    use windows_sys::Win32::Graphics::Gdi::FillRect;
    let brush = Brush::solid(hex);
    unsafe {
        FillRect(hdc, &rc, brush.0);
    }
}
