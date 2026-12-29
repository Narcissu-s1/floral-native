//! 公式排版：用 RaTeX 把 LaTeX 公式排版并渲染为透明 PNG，再解码成 RGBA 像素。
//!
//! 流程：`ratex_parser::parse` → `ratex_layout::layout` → `to_display_list`
//! → `ratex_render::render_to_png`（启用 `embed-fonts`，内嵌 KaTeX 字体与系统字体回退）。
//! 渲染失败时返回 Err，调用方会把公式源码以错误样式显示，而不是静默丢弃。

/// 公式渲染结果：RGBA8 像素（非预乘）与尺寸。
pub struct MathRaster {
    /// 宽（像素）
    pub width: u32,
    /// 高（像素）
    pub height: u32,
    /// RGBA8 像素，长度为 width * height * 4
    pub rgba: Vec<u8>,
}

/// 把 LaTeX 公式渲染为 RGBA8 位图。
///
/// - `display`：true 为块级（Display 样式），false 为行内（Text 样式）；
/// - `font_px`：字号（逻辑像素，em 大小，未乘 dpr）；
/// - `dpr`：设备像素比（例如 1.5），渲染分辨率为 `font_px * dpr`；
/// - `color`：文字颜色 `0xRRGGBB`。
pub fn render_math(
    tex: &str,
    display: bool,
    font_px: f32,
    dpr: f32,
    color: u32,
) -> Result<MathRaster, String> {
    use ratex_layout::{layout, to_display_list, LayoutOptions};
    use ratex_render::{render_to_png, RenderOptions};
    use ratex_types::color::Color;
    use ratex_types::math_style::MathStyle;

    let nodes = ratex_parser::parse(tex).map_err(|e| format!("公式语法错误: {e}"))?;
    let style = if display {
        MathStyle::Display
    } else {
        MathStyle::Text
    };
    let r = ((color >> 16) & 0xFF) as f32 / 255.0;
    let g = ((color >> 8) & 0xFF) as f32 / 255.0;
    let b = (color & 0xFF) as f32 / 255.0;
    let opts = LayoutOptions::default()
        .with_style(style)
        .with_color(Color::new(r, g, b, 1.0));
    let layout_box = layout(&nodes, &opts);
    let display_list = to_display_list(&layout_box);

    // 限制单张公式位图尺寸，避免异常公式耗尽内存
    let est_w = (display_list.width * font_px as f64 * dpr as f64).ceil();
    let est_h = ((display_list.height + display_list.depth) * font_px as f64 * dpr as f64).ceil();
    if !est_w.is_finite() || !est_h.is_finite() || est_w > 8192.0 || est_h > 4096.0 {
        return Err(format!("公式尺寸过大: {est_w}x{est_h}"));
    }

    let render_opts = RenderOptions {
        font_size: font_px,
        padding: 2.0,
        // 透明背景
        background_color: Color::new(0.0, 0.0, 0.0, 0.0),
        font_dir: String::new(),
        device_pixel_ratio: dpr.clamp(0.5, 4.0),
    };
    let png = render_to_png(&display_list, &render_opts)?;

    use image::ImageFormat;
    let img = image::load_from_memory_with_format(&png, ImageFormat::Png)
        .map_err(|e| format!("公式位图解码失败: {e}"))?;
    let rgba = img.to_rgba8();
    let (width, height) = rgba.dimensions();
    Ok(MathRaster {
        width,
        height,
        rgba: rgba.into_raw(),
    })
}
