//! 主窗与小窗共用的细线图标。按实际 DPI 栅格化，用预乘透明度合成到任意纸色。
use std::cell::RefCell;
use windows_sys::Win32::Graphics::Gdi::{
    AlphaBlend, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject,
    AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP,
    HDC, HGDIOBJ,
};

/// 图标与背景共用的位图（32 位预乘 BGRA DIB，附带独立内存 DC 供 AlphaBlend 使用）。
pub(crate) struct Dib {
    hdc: HDC,
    hbmp: HBITMAP,
    old: HGDIOBJ,
    w: i32,
    h: i32,
}

impl Dib {
    /// 用预乘 BGRA 像素创建 DIB 位图。
    pub(crate) fn new(w: i32, h: i32, bgra: &[u8]) -> Option<Self> {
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
            let hbmp = CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
            if hbmp.is_null() || bits.is_null() {
                DeleteDC(hdc);
                return None;
            }
            std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits as *mut u8, bgra.len());
            let old = SelectObject(hdc, hbmp as HGDIOBJ);
            Some(Self { hdc, hbmp, old, w, h })
        }
    }
}

impl Drop for Dib {
    /// 释放 GDI 位图与内存 DC（清除背景或窗口销毁时触发）。
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.hdc, self.old);
            DeleteObject(self.hbmp as HGDIOBJ);
            DeleteDC(self.hdc);
        }
    }
}

impl Dib {
    pub(crate) fn draw(&self, hdc: HDC, x: i32, y: i32) {
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        unsafe {
            AlphaBlend(hdc, x, y, self.w, self.h, self.hdc, 0, 0, self.w, self.h, blend);
        }
    }
}

/// 图标种类枚举。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconKind {
    Bold,
    Italic,
    Heading,
    ListBullet,
    ListNumber,
    Code,
    Quote,
    Sum,
    Integral,
    Tip,
    Important,
    Warning,
    Caution,
    ZoomIn,
    ZoomOut,
    Search,
    Plus,
    Import,
    ChevronLeft,
    Check,
    ChevronRight,
    ChevronDown,
    Sidebar,
    Undo,
    Redo,
    Pin,
    Topmost,
    Trash,
    Settings,
    Minimize,
    Maximize,
    Restore,
    Close,
    Folder,
    Note,
    Info,
    External,
    Switch(bool),
    TileClose,
    Grip,
}

impl IconKind {
    // 统一使用 24 单位画布。用圆弧和贝塞尔曲线保留小尺寸下的弧度。
    fn svg(self, color: u32) -> String {
        let path=match self {
            // 两个图形复用主题色，用透明度在自定义纸色上保持柔和的层次。
            Self::TileClose => return format!(r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24"><circle cx="12" cy="12" r="10.5" fill="#{color:06x}" fill-opacity=".14"/><path d="M8.6 8.6l6.8 6.8m0-6.8-6.8 6.8" fill="none" stroke="#{color:06x}" stroke-width="1.55" stroke-linecap="round"/></svg>"##),
            Self::Grip => return format!(r##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><rect x="1" y="14.5" width="30" height="3" rx="1.5" fill="#{color:06x}"/></svg>"##),
            Self::Switch(on) => {
                // 轨道与滑块共用一张位图，用透明留白保持 32×18 的有效高度。
                let cx = if on {23} else {9};
                return format!(r##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><rect x="0" y="7" width="32" height="18" rx="9" fill="#{color:06x}"/><circle cx="{cx}" cy="16" r="7" fill="white"/></svg>"##);
            }
            Self::Bold => "M6 4h7a4 4 0 0 1 0 8H6m7 0h1a4 4 0 0 1 0 8H6V4",
            Self::Italic => "M10 4h9M5 20h9M15 4 9 20",
            Self::Heading => "M5 4v16M19 4v16M5 12h14",
            Self::ListBullet => "M9 6h12M9 12h12M9 18h12M3 6h1M3 12h1M3 18h1",
            Self::ListNumber => "M10 6h11M10 12h11M10 18h11M3 5l2-1v5M3 9h4M3 15a2 2 0 1 1 3 1.7L3 20h4",
            Self::Code => "M7 6l-5 6 5 6M17 6l5 6-5 6M14 3l-4 18",
            Self::Quote => "M4 6h6v7q0 4-6 5 4-2 4-6H4ZM14 6h6v7q0 4-6 5 4-2 4-6h-4Z",
            Self::Sum => "M19 7V4H5l8 8-8 8h14v-3",
            Self::Integral => "M18 5c-2-3-5-2-5.5 1l-1 12c-.5 3-3.5 4-5.5 1",
            Self::Tip => "M9 17c0-4-4-4-4-8a7 7 0 1 1 14 0c0 4-4 4-4 8ZM10 21h4",
            Self::Important => "M3 3h18v14H9l-6 4ZM12 6v4m0 3v.3",
            Self::Warning => "M12 2 1.5 21h21ZM12 9v5m0 3v.2",
            Self::Caution => "M8 2h8l6 6v8l-6 6H8l-6-6V8ZM12 7v6m0 4v.2",
            Self::ZoomIn => "M18 10.5a7.5 7.5 0 1 1-15 0 7.5 7.5 0 0 1 15 0ZM16 16l5 5M7 10.5h7M10.5 7v7",
            Self::ZoomOut => "M18 10.5a7.5 7.5 0 1 1-15 0 7.5 7.5 0 0 1 15 0ZM16 16l5 5M7 10.5h7",
            Self::Search => "M18 10.5a7.5 7.5 0 1 1-15 0 7.5 7.5 0 0 1 15 0ZM16 16l5 5",
            Self::Plus => "M5 12h14M12 5v14",
            Self::Import => "M12 3v12m-5-5 5 5 5-5M4 17v3h16v-3",
            Self::ChevronLeft => "m15 6-6 6 6 6",
            Self::Check => "m5 12 4 4 10-10",
            Self::ChevronRight => "m9 6 6 6-6 6",
            Self::ChevronDown => "m6 9 6 6 6-6",
            Self::Sidebar => "M5 3.5h14q2.5 0 2.5 2.5v12q0 2.5-2.5 2.5H5q-2.5 0-2.5-2.5V6q0-2.5 2.5-2.5ZM9.5 4v16",
            Self::Undo => "M9 4 3 10l6 6M3.5 10H13c5 0 8 3 8 8v2",
            Self::Redo => "m15 4 6 6-6 6M20.5 10H11c-5 0-8 3-8 8v2",
            Self::Pin => "M12 17v5M9 7a1 1 0 0 0-1-1Q7 6 7 5V4q0-1 1-1h8q1 0 1 1v1q0 1-1 1a1 1 0 0 0-1 1v4c0 2 4 2 4 5q0 1-1 1H6q-1 0-1-1c0-3 4-3 4-5Z",
            Self::Trash => "M3 6h18M9 6V3h6v3M5 6l1 13q0 2 2 2h8q2 0 2-2l1-13M10 10v7m4-7v7",
            Self::Settings => "M10 2h4l.8 2.6 2.3 1.3 2.6-.5 2 3.5-1.8 2v2.2l1.8 2-2 3.5-2.6-.5-2.3 1.3L14 22h-4l-.8-2.6-2.3-1.3-2.6.5-2-3.5 1.8-2v-2.2l-1.8-2 2-3.5 2.6.5 2.3-1.3ZM15.2 12a3.2 3.2 0 1 1-6.4 0 3.2 3.2 0 0 1 6.4 0Z",
            Self::Minimize => "M5 12h14",
            Self::Maximize => "M6 5h12q1 0 1 1v12q0 1-1 1H6q-1 0-1-1V6q0-1 1-1Z",
            Self::Restore => "M5 8h11v11H5ZM8 8V5h11v11h-3",
            Self::Topmost => "M3 4h18M12 20V8m-6 6 6-6 6 6",
            Self::Close => "M5.5 5.5l13 13m0-13-13 13",
            Self::Folder => "M2 7V5q0-1 2-1h5l3 3h8q2 0 2 2v9q0 2-2 2H4q-2 0-2-2Z",
            Self::Note => "M3.5 21V4h17v13H8Zm4-13h9m-9 4H13",
            Self::Info => "M22 12a10 10 0 1 1-20 0 10 10 0 0 1 20 0ZM12 11.5v5m0-9v.2",
            Self::External => "M12 5H4v15h15v-8M14 3h7v7M21 3 10 14",
        };
        let stroke = if self == Self::Bold {
            3.2
        } else if matches!(self, Self::Plus | Self::Close) {
            2.1
        } else {
            1.85
        };
        format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24"><path d="{path}" fill="none" stroke="#{color:06x}" stroke-width="{stroke}" stroke-linecap="round" stroke-linejoin="round"/></svg>"##
        )
    }
    fn rasterize(self, size: i32, color: u32) -> Option<Dib> {
        let svg = self.svg(color);
        let tree = usvg::Tree::from_str(&svg, &usvg::Options::default()).ok()?;
        let mut pixels = tiny_skia::Pixmap::new(size as u32, size as u32)?;
        let scale = size as f32 / tree.size().width();
        resvg::render(
            &tree,
            tiny_skia::Transform::from_scale(scale, scale),
            &mut pixels.as_mut(),
        );
        for pixel in pixels.data_mut().chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        Dib::new(size, size, pixels.data())
    }
}

/// 小尺寸图标按造型、像素和颜色复用。限制缓存，避免在切换 DPI 或主题时累积 GDI 对象。
pub fn icon(hdc: HDC, kind: IconKind, cx: i32, cy: i32, size: i32, color: u32) {
    type Entry = ((IconKind, i32, u32), Dib);
    thread_local! { static CACHE: RefCell<Vec<Entry>> = const { RefCell::new(Vec::new()) }; }
    CACHE.with(|cache| {
        let key = (kind, size, color);
        let mut cache = cache.borrow_mut();
        if let Some((_, image)) = cache.iter().find(|(k, _)| *k == key) {
            image.draw(hdc, cx - size / 2, cy - size / 2);
        } else if let Some(image) = kind.rasterize(size, color) {
            image.draw(hdc, cx - size / 2, cy - size / 2);
            if cache.len() >= 48 {
                cache.remove(0);
            }
            cache.push((key, image));
        }
    });
}
