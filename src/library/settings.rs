//! 设置面板与关于面板（自绘 + 系统对话框）。
//!
//! 打开时把当前配置复制成草稿，用户每次顶换控件即修改草稿并尝试保存；
//! 保存前校验快捷键等约束，失败时保留原值并提示。

use std::cell::RefCell;

use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::HDC;
use crate::icons::Dib as BgDib;

use crate::locale::tr;
use crate::storage::{AppConfig, FontFamilies};

use super::gfx;
use super::layout::Layout;
use super::model::MainState;
use super::util::{rect, rect_contains};


/// 字体选择器只替换字族，已有的字号、粗细和斜体仍由各控件负责。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontRole {
    Ui,
    Body,
    Code,
}

impl FontRole {
    fn label(self) -> &'static str {
        tr(match self {
            Self::Ui => "界面字体",
            Self::Body => "正文与磁贴字体",
            Self::Code => "代码字体",
        })
    }

    fn name(self, fonts: &FontFamilies) -> &str {
        match self {
            Self::Ui => &fonts.ui,
            Self::Body => &fonts.body,
            Self::Code => &fonts.code,
        }
    }

    fn set(self, cfg: &mut AppConfig, name: String) {
        let fonts = std::sync::Arc::make_mut(&mut cfg.fonts);
        match self {
            Self::Ui => fonts.ui = name,
            Self::Body => fonts.body = name,
            Self::Code => fonts.code = name,
        }
    }
}

pub(super) mod fonts;
pub(super) mod transfer;

/// 设置面板里的可交互控件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingControl {
    Close,
    LangCn, LangEn, LangHk,
    AutoSavePad, RememberPad, TileMarkdown, TileDoubleClick, ReturnToTile, CtrlClose,
    ThemeLight,
    ThemeDark,
    ThemeSystem,
    ViewEdit,
    ViewSplit,
    ViewPreview,
    AutoSaveNote,
    AutoSaveExternal,
    SplitScrollSync,
    RenderHtml,
    TabIndentMinus,
    TabIndentPlus,
    PickFont(FontRole),
    FontBack,
    FontChoice(usize),
    ResetFont(FontRole),
    FontMinus,
    FontPlus,
    /// 便签 / 磁贴字号减一
    SurfaceFontMinus,
    /// 便签 / 磁贴字号加一
    SurfaceFontPlus,
    ParagraphGapMinus,
    ParagraphGapPlus,
    /// 磁贴纸色：跟随主题
    TileColorSystem,
    /// 磁贴纸色：自定义（点色块弹系统取色）
    TileColorCustom,
    /// 打开系统取色对话框选择自定义纸色
    TileColorPick,
    /// 磁贴纸色恢复默认米白
    TileColorReset,
    ShortcutRecord,
    ShortcutClear,
    /// 显隐快捷键录制
    ToggleShortcutRecord,
    /// 显隐快捷键清除
    ToggleShortcutClear,
    ChooseDataDir,
    ExportData,
    ImportData,
    OpenDataDir,
    Autostart,
    CloseToTray,
    OpenAtCursor,
    /// 选择背景图片
    ChooseBackground,
    /// 清除背景图片
    ClearBackground,
    /// 背景适配：填充（cover）
    FitCover,
    /// 背景适配：完整（contain）
    FitContain,
    /// 背景适配：平铺（repeat）
    FitRepeat,
    /// 背景明暗：变亮（降低遮罩）
    DimMinus,
    /// 背景明暗：变暗（提高遮罩）
    DimPlus,
}



/// 设置面板状态（悬停控件、快捷键录制）。
pub struct SettingsUi {
    pub picker: Option<fonts::Picker>,
    pub hover: Option<SettingControl>,
    /// 是否正在录制快捷键（任一快捷键；与既有 input.rs 判断兼容）
    pub recording: bool,
    /// 录制目标是否为显隐窗口快捷键（仅在 recording 为 true 时有意义）
    pub recording_toggle: bool,
    /// 最近一次快捷键校验的提示
    pub shortcut_message: Option<String>,
    pub scroll: i32,
    /// 面板内容最大滚动距离（由 setting_hits 按当前窗口高度更新）
    /// 背景图缓存（解码结果与缩放后的 DIB），窗口销毁时随本结构一起释放
    bg: RefCell<BgCache>,
}

impl SettingsUi {
    pub fn new() -> Self {
        SettingsUi {
            picker: None,
            hover: None,
            recording: false,
            recording_toggle: false,
            shortcut_message: None,
            scroll: 0,
            bg: RefCell::new(BgCache::default()),
        }
    }
}

/// 保存设置草稿；失败时保留旧配置并给出中文提示。
fn apply_draft(state: &mut MainState, cfg: AppConfig) {
    match crate::shared::save_config(cfg) {
        Ok(()) => {
            state.config = crate::shared::config();
            state.settings_draft = Some(state.config.clone());
            crate::locale::set_from_locale(&state.config.locale);
            state.apply_theme();
            state.settings_ui.shortcut_message = None;
        }
        Err(err) => {
            // 保存失败（例如快捷键冲突）：恢复为当前生效配置，避免界面显示错误值
            state.config = crate::shared::config();
            state.settings_draft = Some(state.config.clone());
            state.settings_ui.shortcut_message = Some(err);
        }
    }
}

/// 弹出“选择背景图片”对话框（GetOpenFileNameW），返回所选图片路径。
fn pick_image(owner: HWND) -> Option<std::path::PathBuf> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OPENFILENAMEW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_PATHMUSTEXIST,
    };
    let mut file = vec![0u16; 260];
    let filter: Vec<u16> = "图片文件 (*.png;*.jpg;*.jpeg;*.webp;*.bmp;*.gif)\0*.png;*.jpg;*.jpeg;*.webp;*.bmp;*.gif\0所有文件 (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect();
    let title: Vec<u16> = tr("选择背景图片").encode_utf16().chain(std::iter::once(0)).collect();
    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.hwndOwner = owner;
    ofn.lpstrFilter = filter.as_ptr();
    ofn.nFilterIndex = 1;
    ofn.lpstrFile = file.as_mut_ptr();
    ofn.nMaxFile = file.len() as u32;
    ofn.lpstrTitle = title.as_ptr();
    ofn.Flags = OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST;
    let ok = unsafe { GetOpenFileNameW(&mut ofn) };
    if ok == 0 {
        return None;
    }
    let len = file.iter().position(|c| *c == 0).unwrap_or(file.len());
    Some(std::path::PathBuf::from(String::from_utf16_lossy(&file[..len])))
}

/// 弹出系统“选择颜色”对话框（ChooseColorW），返回 `#rrggbb` 小写字符串。
/// `initial` 为当前自定义纸色（如 "#f6f3ec"），非法时按默认米白打开。
fn pick_color(owner: HWND, initial: &str) -> Option<String> {
    use windows_sys::Win32::UI::Controls::Dialogs::{ChooseColorW, CHOOSECOLORW, CC_FULLOPEN, CC_RGBINIT};
    // 把 "#rrggbb" 转成 COLORREF（0x00BBGGRR），与原版纸色格式互转
    let hex = initial.trim().trim_start_matches('#');
    let colorref = if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        let r = u8::from_str_radix(&hex[0..2], 16).unwrap_or(0xf6) as u32;
        let g = u8::from_str_radix(&hex[2..4], 16).unwrap_or(0xf3) as u32;
        let b = u8::from_str_radix(&hex[4..6], 16).unwrap_or(0xec) as u32;
        r | (g << 8) | (b << 16)
    } else {
        // 默认 #f6f3ec → COLORREF 0x00ECF3F6
        0x00ec_f3f6
    };
    // 对话框的“自定义颜色”调色板槽位（16 个），保留在本线程静态数组里
    let mut custom: [u32; 16] = [0; 16];
    let mut cc: CHOOSECOLORW = unsafe { std::mem::zeroed() };
    cc.lStructSize = std::mem::size_of::<CHOOSECOLORW>() as u32;
    cc.hwndOwner = owner;
    cc.rgbResult = colorref;
    cc.lpCustColors = custom.as_mut_ptr();
    cc.Flags = CC_FULLOPEN | CC_RGBINIT;
    let ok = unsafe { ChooseColorW(&mut cc) };
    if ok == 0 {
        return None;
    }
    let c = cc.rgbResult;
    Some(format!("#{:02x}{:02x}{:02x}", c & 0xff, (c >> 8) & 0xff, (c >> 16) & 0xff))
}



/// 背景图缓存：按路径缓存解码后的源像素，再按目标尺寸缓存缩放后的 DIB，避免每帧重复解码。
#[derive(Default)]
struct BgCache {
    /// 当前缓存对应的图片路径（空表示无背景；解码失败也记录路径，避免反复重试）
    path: String,
    /// 解码并限幅后的源像素（非预乘 RGBA）
    source: Option<image::RgbaImage>,
    /// 按（宽, 高, 淡化 alpha）缓存的缩放结果
    target: Option<((i32, i32, u32), BgDib)>,
}

impl BgCache {
    /// 清空缓存并释放位图资源。
    fn clear(&mut self) {
        self.path.clear();
        self.source = None;
        self.target = None;
    }
}

/// 解码背景图片为 RGBA 源图：限制原始像素规模与长边尺寸，防止超大图常驻内存。
fn decode_background_source(path: &str) -> Option<image::RgbaImage> {
    // 原图像素上限（约 64M 像素）
    const MAX_SOURCE_PIXELS: u64 = 64_000_000;
    // 缓存源图长边上限：背景会按窗口尺寸缩小显示，无需保留原始分辨率
    const MAX_SOURCE_SIDE: u32 = 2048;
    let reader = image::ImageReader::open(path).ok()?;
    let reader = reader.with_guessed_format().ok()?;
    let (w, h) = reader.into_dimensions().ok()?;
    if w == 0 || h == 0 || (w as u64) * (h as u64) > MAX_SOURCE_PIXELS {
        return None;
    }
    let img = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?;
    let rgba = img.into_rgba8();
    let (w, h) = rgba.dimensions();
    let long = w.max(h);
    if long > MAX_SOURCE_SIDE {
        let scale = MAX_SOURCE_SIDE as f32 / long as f32;
        let nw = ((w as f32 * scale).round() as u32).max(1);
        let nh = ((h as f32 * scale).round() as u32).max(1);
        Some(image::imageops::resize(&rgba, nw, nh, image::imageops::FilterType::Triangle))
    } else {
        Some(rgba)
    }
}

/// 把源图按 cover 方式缩放到目标矩形并居中裁剪，同时按 alpha 淡化，生成可直接 AlphaBlend 的 DIB。
fn build_background_dib(src: &image::RgbaImage, tw: i32, th: i32, alpha: u32) -> Option<BgDib> {
    if tw <= 0 || th <= 0 {
        return None;
    }
    let (sw, sh) = src.dimensions();
    if sw == 0 || sh == 0 {
        return None;
    }
    // cover：等比放大到刚好覆盖目标矩形
    let scale = (tw as f32 / sw as f32).max(th as f32 / sh as f32);
    let nw = ((sw as f32 * scale).ceil() as u32).max(tw as u32);
    let nh = ((sh as f32 * scale).ceil() as u32).max(th as u32);
    // 目标像素上限，防止极端窗口尺寸造成异常分配
    if (nw as u64) * (nh as u64) > 64_000_000 {
        return None;
    }
    let resized;
    let pixels: &image::RgbaImage = if nw != sw || nh != sh {
        resized = image::imageops::resize(src, nw, nh, image::imageops::FilterType::Triangle);
        &resized
    } else {
        src
    };
    let ox = (nw - tw as u32) / 2;
    let oy = (nh - th as u32) / 2;
    let mut bgra = vec![0u8; (tw as usize) * (th as usize) * 4];
    for y in 0..th as u32 {
        for x in 0..tw as u32 {
            let p = pixels.get_pixel(ox + x, oy + y);
            // 预乘 BGRA：先乘像素自身透明度，再整体乘以淡化 alpha，叠在纸色底上后文字仍清晰
            let a = p[3] as u32 * alpha / 255;
            let i = ((y * tw as u32 + x) as usize) * 4;
            bgra[i] = (p[2] as u32 * a / 255) as u8;
            bgra[i + 1] = (p[1] as u32 * a / 255) as u8;
            bgra[i + 2] = (p[0] as u32 * a / 255) as u8;
            bgra[i + 3] = a as u8;
        }
    }
    BgDib::new(tw, th, &bgra)
}

/// 在指定矩形底层绘制背景图片（侧栏纸色底之上、列表与文字之下）。
///
/// 路径为空时直接返回，不分配任何资源；同一路径只解码一次，缩放结果按目标尺寸缓存；
/// 位图资源在清除背景或窗口销毁（`SettingsUi` 随 `MainState` 释放）时回收。
pub fn draw_background(hdc: HDC, state: &MainState, rc: RECT) {
    if rc.right <= rc.left || rc.bottom <= rc.top {
        return;
    }
    let cfg = state.settings_draft.as_ref().unwrap_or(&state.config);
    let path = cfg.background_image_path.trim();
    if path.is_empty() {
        return;
    }
    // 淡化程度：取配置的 background_dim（默认 0.25），限制上限保证前景文字可读
    let alpha = ((cfg.background_dim.clamp(0.0, 0.8) * 255.0).round() as u32).clamp(0, 255);
    if alpha == 0 {
        return;
    }
    let Ok(mut cache) = state.settings_ui.bg.try_borrow_mut() else {
        return;
    };
    if cache.path != path {
        cache.path = path.to_string();
        cache.source = decode_background_source(path);
        cache.target = None;
    }
    let key = (rc.right - rc.left, rc.bottom - rc.top, alpha);
    if cache.target.as_ref().map(|(k, _)| *k) != Some(key) {
        let dib = cache
            .source
            .as_ref()
            .and_then(|src| build_background_dib(src, key.0, key.1, alpha));
        cache.target = dib.map(|d| (key, d));
    }
    if let Some((_, dib)) = &cache.target {
        dib.draw(hdc, rc.left, rc.top);
    }
}

/// 打开设置面板：复制配置草稿并停止快捷键录制。
pub fn open(state: &mut MainState) {
    state.settings_open = true;
    state.about_open = false;
    state.settings_draft = Some(state.config.clone());
    state.settings_ui.recording = false;
    state.settings_ui.recording_toggle = false;
    state.settings_ui.shortcut_message = None;
    state.settings_ui.scroll = 0;
}

/// 关闭设置面板（放弃未保存的草稿）。
pub fn close(state: &mut MainState) {
    state.settings_ui.picker = None;
    state.settings_open = false;
    state.settings_draft = None;
    state.settings_ui.recording = false;
    state.settings_ui.recording_toggle = false;
    state.settings_ui.shortcut_message = None;
}

/// 设置面板内容当前是否处于快捷键录制状态（任一快捷键）。
pub fn is_recording(state: &MainState) -> bool {
    state.settings_ui.recording
}

fn current_cfg(state: &mut MainState) -> AppConfig {
    if state.settings_draft.is_none() {
        state.settings_draft = Some(state.config.clone());
    }
    state.settings_draft.clone().unwrap()
}

/// 切换一个开关/分段控件；`control` 决定修改哪个字段。
pub fn toggle(state: &mut MainState, control: SettingControl) {
    let mut cfg = current_cfg(state);
    match control {
        SettingControl::LangCn => cfg.locale = "zh-CN".into(),
        SettingControl::LangEn => cfg.locale = "en-US".into(),
        SettingControl::LangHk => cfg.locale = "zh-HK".into(),
        SettingControl::AutoSavePad => cfg.note_surface_auto_save = !cfg.note_surface_auto_save,
        SettingControl::RememberPad => cfg.remember_surface_size = !cfg.remember_surface_size,
        SettingControl::TileMarkdown => cfg.tile_render_markdown = !cfg.tile_render_markdown,
        SettingControl::TileDoubleClick => cfg.tile_double_click_to_edit = !cfg.tile_double_click_to_edit,
        SettingControl::ReturnToTile => cfg.tile_save_returns_to_pin = !cfg.tile_save_returns_to_pin,
        SettingControl::CtrlClose => cfg.tile_ctrl_close = !cfg.tile_ctrl_close,
        SettingControl::ThemeLight => cfg.theme = "light".into(),
        SettingControl::ThemeDark => cfg.theme = "dark".into(),
        SettingControl::ThemeSystem => cfg.theme = "system".into(),
        SettingControl::ViewEdit => cfg.default_view_mode = "edit".into(),
        SettingControl::ViewSplit => cfg.default_view_mode = "split".into(),
        SettingControl::ViewPreview => cfg.default_view_mode = "preview".into(),
        SettingControl::AutoSaveNote => cfg.note_auto_save = !cfg.note_auto_save,
        SettingControl::AutoSaveExternal => cfg.external_file_auto_save = !cfg.external_file_auto_save,
        SettingControl::SplitScrollSync => cfg.split_scroll_sync = !cfg.split_scroll_sync,
        SettingControl::RenderHtml => cfg.render_html_markdown = !cfg.render_html_markdown,
        SettingControl::TabIndentMinus => cfg.tab_indent_size = cfg.tab_indent_size.saturating_sub(1).clamp(1, 8),
        SettingControl::TabIndentPlus => cfg.tab_indent_size = (cfg.tab_indent_size + 1).clamp(1, 8),
        SettingControl::PickFont(role) => {
            state.settings_ui.picker = Some(fonts::Picker::new(role, role.name(&cfg.fonts)));
            state.settings_ui.recording = false;
            state.settings_ui.hover = None;
            return;
        }
        SettingControl::FontBack => {
            state.settings_ui.picker = None;
            state.settings_ui.hover = None;
            return;
        }
        SettingControl::FontChoice(id) => {
            let Some(picker) = state.settings_ui.picker.take() else { return };
            state.settings_ui.hover = None;
            let Some(name) = picker.names.get(id) else { return };
            if name == picker.role.name(&cfg.fonts) { return; }
            picker.role.set(&mut cfg, name.clone());
        }
        SettingControl::ResetFont(role) => role.set(&mut cfg, role.name(&FontFamilies::default()).to_owned()),
        SettingControl::FontMinus => cfg.font_size = cfg.font_size.saturating_sub(1).clamp(10, 32),
        SettingControl::FontPlus => cfg.font_size = (cfg.font_size + 1).clamp(10, 32),
        SettingControl::ParagraphGapMinus => cfg.paragraph_gap = cfg.paragraph_gap.min(32).saturating_sub(1),
        SettingControl::ParagraphGapPlus => cfg.paragraph_gap = cfg.paragraph_gap.saturating_add(1).min(32),
        SettingControl::SurfaceFontMinus => cfg.surface_font_size = cfg.surface_font_size.saturating_sub(1).clamp(10, 32),
        SettingControl::SurfaceFontPlus => cfg.surface_font_size = (cfg.surface_font_size + 1).clamp(10, 32),
        // 纸色：跟随主题直接改 mode；自定义只切模式，真正选色走 TileColorPick
        SettingControl::TileColorSystem => cfg.tile_color_mode = "system".into(),
        SettingControl::TileColorCustom => cfg.tile_color_mode = "custom".into(),
        SettingControl::TileColorPick => {
            match pick_color(state.hwnd, &cfg.tile_color) {
                Some(hex) => {
                    cfg.tile_color_mode = "custom".into();
                    cfg.tile_color = hex;
                }
                None => return,
            }
        }
        SettingControl::TileColorReset => {
            cfg.tile_color_mode = "custom".into();
            // 默认米白纸色（与原版 DEFAULT_TILE_COLOR 一致，不依赖 pad 模块私有常量）
            cfg.tile_color = "#f6f3ec".to_string();
        }
        // 背景适配：三选一
        SettingControl::FitCover => cfg.background_fit = "cover".into(),
        SettingControl::FitContain => cfg.background_fit = "contain".into(),
        SettingControl::FitRepeat => cfg.background_fit = "repeat".into(),
        // 背景明暗：按 5% 步进调节遮罩强度（0.00 ~ 0.80）
        SettingControl::DimMinus => {
            cfg.background_dim = ((cfg.background_dim - 0.05).clamp(0.0, 0.8) * 100.0).round() / 100.0;
        }
        SettingControl::DimPlus => {
            cfg.background_dim = ((cfg.background_dim + 0.05).clamp(0.0, 0.8) * 100.0).round() / 100.0;
        }
        SettingControl::ToggleShortcutRecord => {
            // recording 表示“正在录制”，recording_toggle 标记录制目标为显隐快捷键
            state.settings_ui.recording = true;
            state.settings_ui.recording_toggle = true;
            state.settings_ui.shortcut_message = Some(tr("请按下显示/隐藏窗口快捷键（需要包含 Ctrl/Alt/Win），按 Esc 取消，按 Delete 清空").into());
            return;
        }
        SettingControl::ToggleShortcutClear => {
            cfg.toggle_visibility_shortcut.clear();
            apply_draft(state, cfg);
            state.settings_ui.shortcut_message = Some(tr("显隐快捷键已清空").into());
            return;
        }
        SettingControl::Autostart => {
            cfg.autostart = !cfg.autostart;
            if let Err(err) = crate::host::apply_autostart(cfg.autostart) {
                state.settings_ui.shortcut_message = Some(err);
                return;
            }
        }
        SettingControl::CloseToTray => cfg.close_to_tray = !cfg.close_to_tray,
        SettingControl::OpenAtCursor => cfg.open_at_cursor = !cfg.open_at_cursor,
        SettingControl::ShortcutClear => {
            cfg.global_shortcut.clear();
            apply_draft(state, cfg);
            let state_msg = state.settings_ui.shortcut_message.take();
            state.settings_ui.shortcut_message = match state_msg {
                Some(m) if !m.is_empty() && !m.contains("冲突") && !m.contains("无效") => Some(tr("快捷键已清空").into()),
                Some(m) => Some(m),
                None => Some(tr("快捷键已清空").into()),
            };
            return;
        }
        SettingControl::ShortcutRecord => {
            state.settings_ui.recording = true;
            state.settings_ui.recording_toggle = false;
            state.settings_ui.shortcut_message = Some(tr("请按下快捷键（需要包含 Ctrl），按 Esc 取消，按 Delete 清空").into());
            return;
        }
        SettingControl::OpenDataDir => {
            {
                let dir = state.store().data_dir().to_string_lossy();
                let mut wide: Vec<u16> = dir.encode_utf16().chain(std::iter::once(0)).collect();
                let op: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
                unsafe {
                    windows_sys::Win32::UI::Shell::ShellExecuteW(
                        std::ptr::null_mut(),
                        op.as_ptr(),
                        wide.as_mut_ptr(),
                        std::ptr::null(),
                        std::ptr::null(),
                        1,
                    );
                }
            }
            return;
        }
        SettingControl::ChooseDataDir | SettingControl::ImportData | SettingControl::ExportData => return,
        SettingControl::ChooseBackground => {
            match pick_image(state.hwnd) {
                Some(path) => {
                    cfg.background_image_path = path.to_string_lossy().to_string();
                    // 换图后释放旧缓存，下次绘制按新路径重新解码
                    state.settings_ui.bg.borrow_mut().clear();
                }
                None => return,
            }
        }
        SettingControl::ClearBackground => {
            cfg.background_image_path.clear();
            state.settings_ui.bg.borrow_mut().clear();
        }
        SettingControl::Close => {
            close(state);
            return;
        }
    }
    apply_draft(state, cfg);
    // 默认视图变化时立即应用主窗视图
    if matches!(
        control,
        SettingControl::ViewEdit | SettingControl::ViewSplit | SettingControl::ViewPreview
    ) {
        state.view_mode = super::model::ViewMode::from_config(&state.config.default_view_mode);
    }
}

/// 把用户按下的组合键转成配置字符串（如 "Ctrl+Alt+N"），仅接受含 Ctrl/Alt/Win 组合。
pub fn shortcut_from_key(vk: u32, ctrl: bool, alt: bool, shift: bool, win: bool) -> Option<String> {
    let modifier = ctrl || alt || win;
    if !modifier {
        return None;
    }
    let key = match vk {
        0x41..=0x5A => ((vk as u8) as char).to_string(),
        0x30..=0x39 => ((vk as u8) as char).to_string(),
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        0x20 => "Space".to_string(),
        0x0D => "Enter".to_string(),
        0x09 => "Tab".to_string(),
        _ => return None,
    };
    let mut parts = Vec::new();
    if ctrl { parts.push("Ctrl"); }
    if alt { parts.push("Alt"); }
    if shift { parts.push("Shift"); }
    if win { parts.push("Win"); }
    parts.push(&key);
    Some(parts.join("+"))
}

/// 录制快捷键时收到按键：返回 true 表示已处理。
/// 快捷记录与显隐窗口两路录制共用此入口，按 `recording_toggle` 区分目标字段。
pub fn record_key(state: &mut MainState, vk: u32) -> bool {
    if !state.settings_open || !(state.settings_ui.recording || state.settings_ui.recording_toggle) {
        return false;
    }
    let target_toggle = state.settings_ui.recording_toggle;
    // Esc 取消录制
    if vk == 0x1B {
        state.settings_ui.recording = false;
        state.settings_ui.recording_toggle = false;
        state.settings_ui.shortcut_message = None;
        return true;
    }
    // Delete 清空对应快捷键
    if vk == 0x2E {
        state.settings_ui.recording = false;
        state.settings_ui.recording_toggle = false;
        toggle(
            state,
            if target_toggle { SettingControl::ToggleShortcutClear } else { SettingControl::ShortcutClear },
        );
        return true;
    }
    let (ctrl, alt, shift, win) = key_modifiers();
    let Some(combo) = shortcut_from_key(vk, ctrl, alt, shift, win) else {
        state.settings_ui.shortcut_message = Some(tr("快捷键需要包含 Ctrl、Alt 或 Win 中的至少一个").into());
        return true;
    };
    let mut cfg = current_cfg(state);
    if target_toggle {
        // 预检与快捷记录重复（其余冲突与占用由 host::apply_config 统一校验）
        if !cfg.global_shortcut.is_empty() && cfg.global_shortcut.eq_ignore_ascii_case(&combo) {
            state.settings_ui.shortcut_message = Some(tr("不能与快捷记录快捷键重复").into());
            return true;
        }
        cfg.toggle_visibility_shortcut = combo.clone();
    } else {
        if !cfg.toggle_visibility_shortcut.is_empty() && cfg.toggle_visibility_shortcut.eq_ignore_ascii_case(&combo) {
            state.settings_ui.shortcut_message = Some(tr("不能与显示/隐藏窗口快捷键重复").into());
            return true;
        }
        cfg.global_shortcut = combo.clone();
    }
    state.settings_ui.recording = false;
    state.settings_ui.recording_toggle = false;
    apply_draft(state, cfg);
    if state.settings_ui.shortcut_message.is_none() {
        state.settings_ui.shortcut_message = Some(format!("{} {combo}", tr("快捷键已设为")));
    }
    true
}

/// 读取当前按键修饰状态（GetKeyState 高位置位表示按下）。
fn key_modifiers() -> (bool, bool, bool, bool) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT};
    let down = |vk: u16| -> bool {
        let s = unsafe { GetKeyState(vk as i32) };
        (s as u32 & 0x8000) != 0
    };
    let ctrl = down(VK_CONTROL);
    let alt = down(VK_MENU);
    let shift = down(VK_SHIFT);
    let win = down(VK_LWIN) || down(VK_RWIN);
    (ctrl, alt, shift, win)
}

/// 通过系统文件夹选择对话框选择新的数据目录，并交给共享层执行迁移。
/// 主窗不自行复制库、不改写配置：迁移成功后 `shared::request_migration`
/// 会负责保存配置并广播配置变更消息，本窗收到后刷新内存快照。
pub fn choose_data_dir(state: &mut MainState) {
    // 使用 Shell 的 IFileOpenDialog（FOS_PICKFOLDERS）选择文件夹。
    let Some(path) = pick_folder(state.hwnd) else {
        return;
    };
    // 原版行为：在用户选择的目录下建立 floral 子目录保存数据
    let target = if path.file_name().and_then(|n| n.to_str()) == Some("floral") {
        path
    } else {
        path.join("floral")
    };
    match crate::shared::request_migration(target) {
        Ok(()) => {
            state.config = crate::shared::config();
            state.settings_draft = Some(state.config.clone());
            super::ops::push_toast(state, tr("数据目录已迁移并切换"), false);
        }
        Err(err) => {
            state.settings_ui.shortcut_message = Some(format!("{}{err}", tr("迁移失败：")));
        }
    }
}

/// 弹出文件夹选择对话框（SHBrowseForFolderW），返回选中的路径。
fn pick_folder(owner: HWND) -> Option<std::path::PathBuf> {
    use windows_sys::Win32::System::Com::{
        CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED,
    };
    use windows_sys::Win32::UI::Shell::{SHBrowseForFolderW, SHGetPathFromIDListW, BROWSEINFOW, BIF_EDITBOX, BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS};
    unsafe {
        let hr = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
        let need_uninit = hr == 0 || hr == 1;
        let title: Vec<u16> = tr("选择数据目录").encode_utf16().chain(std::iter::once(0)).collect();
        let mut bi: BROWSEINFOW = std::mem::zeroed();
        bi.hwndOwner = owner;
        bi.lpszTitle = title.as_ptr();
        bi.ulFlags = BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE | BIF_EDITBOX;
        let pidl = SHBrowseForFolderW(&bi);
        let mut result = None;
        if !pidl.is_null() {
            let mut buf = [0u16; 260];
            if SHGetPathFromIDListW(pidl, buf.as_mut_ptr()) != 0 {
                let len = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
                result = Some(std::path::PathBuf::from(String::from_utf16_lossy(&buf[..len])));
            }
            CoTaskMemFree(pidl as *const _);
        }
        if need_uninit {
            CoUninitialize();
        }
        result
    }
}

/// 同一份控件几何同时用于绘制、点击和计算滚动边界。标题固定，内容区单独裁剪。
#[derive(Clone, Copy)]
enum Face {
    Label,
    Group,
    Segment(bool),
    Button,
    Step(bool),
    Switch(bool),
    Path,
    Value,
    Swatch(u32),
}

struct Item {
    area: RECT,
    control: Option<SettingControl>,
    face: Face,
    text: String,
}

fn drawer_items(layout: &Layout, state: &MainState) -> (Vec<Item>, i32) {
    use SettingControl::*;
    let p = layout.drawer;
    let px = |n: f64| layout.px(n);
    let cfg = state.settings_draft.as_ref().unwrap_or(&state.config);
    let mut items = Vec::with_capacity(65);
    let mut add = |x: f64, y: f64, w: f64, h: f64, face, control, text: &str| {
        items.push(Item {
            area: rect(
                p.left + px(x),
                p.top + px(y),
                p.left + px(x + w),
                p.top + px(y + h),
            ),
            face,
            control,
            text: text.to_owned(),
        });
    };

    let mut segments = |y: f64, name: &str, choices: &[(SettingControl, &str)], selected: usize| {
        add(17., y - 28., 327., 20., Face::Label, None, name);
        add(17., y, 327., 34., Face::Group, None, "");
        let width = 323. / choices.len() as f64;
        for (i, &(cmd, label)) in choices.iter().enumerate() {
            add(
                19. + width * i as f64,
                y + 2.,
                width,
                30.,
                Face::Segment(i == selected),
                Some(cmd),
                label,
            );
        }
    };
    segments(
        86.,
        tr("主题"),
        &[
            (ThemeLight, tr("浅色")),
            (ThemeDark, tr("深色")),
            (ThemeSystem, tr("跟随系统")),
        ],
        match cfg.theme.as_str() {
            "light" => 0,
            "dark" => 1,
            _ => 2,
        },
    );
    segments(
        285.,
        tr("语言"),
        &[(LangCn, "简体中文"), (LangEn, "English"), (LangHk, "繁體中文")],
        match crate::locale::Lang::from_locale(&cfg.locale) {
            crate::locale::Lang::ZhCn => 0,
            crate::locale::Lang::EnUs => 1,
            crate::locale::Lang::ZhHk => 2,
        },
    );
    let toggles = [
        (CloseToTray, "关闭到托盘", cfg.close_to_tray),
        (Autostart, "开机自启", cfg.autostart),
        (AutoSaveNote, "自动保存笔记", cfg.note_auto_save),
        (AutoSavePad, "小窗笔记自动保存", cfg.note_surface_auto_save),
        (AutoSaveExternal, "外部文件自动保存", cfg.external_file_auto_save),
        (RememberPad, "记住小窗尺寸", cfg.remember_surface_size),
        (TileMarkdown, "磁贴渲染 Markdown", cfg.tile_render_markdown),
        (TileDoubleClick, "双击磁贴进入编辑", cfg.tile_double_click_to_edit),
        (ReturnToTile, "保存后回到磁贴", cfg.tile_save_returns_to_pin),
        (RenderHtml, "允许 HTML 标签渲染", cfg.render_html_markdown),
        (CtrlClose, "Ctrl+右键快速关闭磁贴", cfg.tile_ctrl_close),
        (SplitScrollSync, "分栏同步滚动", cfg.split_scroll_sync),
        (OpenAtCursor, "快捷键打开时跟随鼠标位置", cfg.open_at_cursor),
    ];
    let families = [FontRole::Ui, FontRole::Body, FontRole::Code];
    let fonts_y = 339.;
    let toggles_y = fonts_y + 44. * families.len() as f64;
    let mut y = toggles_y + 44. * toggles.len() as f64 + 28.;
    segments(
        y,
        tr("默认视图"),
        &[
            (ViewEdit, tr("编辑")),
            (ViewSplit, tr("分栏")),
            (ViewPreview, tr("预览")),
        ],
        match cfg.default_view_mode.as_str() {
            "edit" => 0,
            "preview" => 2,
            _ => 1,
        },
    );
    y += 76.;
    segments(
        y,
        tr("磁贴纸色"),
        &[(TileColorSystem, tr("跟随主题")), (TileColorCustom, tr("自定义"))],
        usize::from(cfg.tile_color_mode == "custom"),
    );
    y += 76.;
    segments(
        y,
        tr("背景适配"),
        &[
            (FitCover, tr("填充")),
            (FitContain, tr("完整")),
            (FitRepeat, tr("平铺")),
        ],
        match cfg.background_fit.as_str() {
            "contain" => 1,
            "repeat" => 2,
            _ => 0,
        },
    );
    add(17., 137., 326., 20., Face::Label, None, tr("数据目录"));
    add(
        17.,
        164.,
        239.,
        32.,
        Face::Path,
        Some(OpenDataDir),
        &state.store().data_dir().to_string_lossy(),
    );
    add(
        263.,
        164.,
        81.,
        32.,
        Face::Button,
        Some(ChooseDataDir),
        tr("选择文件夹"),
    );
    add(17., 204., 159., 32., Face::Button, Some(ExportData), tr("导出数据"));
    add(184., 204., 160., 32., Face::Button, Some(ImportData), tr("导入数据"));
    for (i, role) in families.into_iter().enumerate() {
        let top = fonts_y + 44. * i as f64;
        add(17., top, 104., 32., Face::Label, None, role.label());
        add(121., top, 161., 32., Face::Button, Some(PickFont(role)), role.name(&cfg.fonts));
        add(289., top, 55., 32., Face::Button, Some(ResetFont(role)), tr("重置"));
    }
    for (i, (cmd, name, on)) in toggles.into_iter().enumerate() {
        add(
            17.,
            toggles_y + 44. * i as f64,
            327.,
            36.,
            Face::Switch(on),
            Some(cmd),
            tr(name),
        );
    }
    y += 46.;
    add(17., y, 140., 32., Face::Label, None, tr("背景图片"));
    add(155., y, 62., 32., Face::Button, Some(ClearBackground), tr("清除"));
    add(
        225.,
        y,
        119.,
        32.,
        Face::Button,
        Some(ChooseBackground),
        tr("选择图片"),
    );
    y += 44.;
    add(17., y, 140., 32., Face::Label, None, tr("磁贴颜色"));
    add(155., y, 62., 32., Face::Button, Some(TileColorReset), tr("重置"));
    add(
        225.,
        y,
        119.,
        32.,
        Face::Swatch(parse_hex_color(&cfg.tile_color).unwrap_or(state.theme.paper)),
        Some(TileColorPick),
        &cfg.tile_color,
    );
    y += 44.;
    for (name, value, minus, plus) in [
        (
            "Tab 缩进宽度",
            cfg.tab_indent_size.to_string(),
            TabIndentMinus,
            TabIndentPlus,
        ),
        ("编辑器字号", format!("{} px", cfg.font_size), FontMinus, FontPlus),
        (
            "便签 / 磁贴字号",
            format!("{} px", cfg.surface_font_size),
            SurfaceFontMinus,
            SurfaceFontPlus,
        ),
        (
            "预览段间距",
            format!("{} px", cfg.paragraph_gap.min(32)),
            ParagraphGapMinus,
            ParagraphGapPlus,
        ),
        (
            "背景透明度",
            format!("{:.0}%", cfg.background_dim * 100.),
            DimMinus,
            DimPlus,
        ),
    ] {
        add(17., y, 180., 32., Face::Label, None, tr(name));
        add(218., y, 32., 32., Face::Step(false), Some(minus), "");
        add(250., y, 62., 32., Face::Value, None, &value);
        add(312., y, 32., 32., Face::Step(true), Some(plus), "");
        y += 42.;
    }
    for (name, value, record, clear) in [
        (
            "快捷记录快捷键",
            &cfg.global_shortcut,
            ShortcutRecord,
            ShortcutClear,
        ),
        (
            "显示/隐藏窗口快捷键",
            &cfg.toggle_visibility_shortcut,
            ToggleShortcutRecord,
            ToggleShortcutClear,
        ),
    ] {
        let recording = state.settings_ui.recording
            && state.settings_ui.recording_toggle == (record == ToggleShortcutRecord);
        let key = if recording {
            tr("请按下快捷键…")
        } else if value.is_empty() {
            tr("未设置")
        } else {
            value
        };
        add(17., y, 327., 24., Face::Label, None, tr(name));
        add(17., y + 26., 248., 32., Face::Button, Some(record), key);
        add(273., y + 26., 71., 32., Face::Button, Some(clear), tr("清除"));
        y += 68.;
    }
    let max_scroll = (p.top + px(y + 12.) - p.bottom).max(0);
    let offset = state.settings_ui.scroll.clamp(0, max_scroll);
    for item in &mut items {
        item.area.top -= offset;
        item.area.bottom -= offset;
    }
    (items, max_scroll)
}

pub fn scroll_by(state: &mut MainState, delta: i32) -> bool {
    let (w, h) = super::input::client_size(state.hwnd);
    let layout = Layout::compute(state, w, h);
    if let Some(picker) = state.settings_ui.picker.as_mut() {
        state.settings_ui.hover = None;
        return picker.scroll(&layout, delta);
    }
    let (_, max) = drawer_items(&layout, state);
    let ui = &mut state.settings_ui;
    let old = ui.scroll;
    ui.scroll = (old.min(max) - layout.px(68.) * delta / 120).clamp(0, max);
    ui.hover = None;
    old != ui.scroll
}

fn close_button(l: &Layout) -> RECT {
    let d = l.drawer;
    rect(
        d.right - l.px(46.),
        d.top + l.px(6.),
        d.right - l.px(14.),
        d.top + l.px(38.),
    )
}

pub fn hit_test(l: &Layout, state: &MainState, x: i32, y: i32) -> Option<SettingControl> {
    if rect_contains(&close_button(l), x, y) {
        return Some(SettingControl::Close);
    }
    if let Some(picker) = &state.settings_ui.picker {
        return picker.hit(l, x, y);
    }
    if y < l.drawer.top + l.px(45.) {
        return None;
    }
    drawer_items(l, state).0.into_iter().find_map(|item| {
        if rect_contains(&item.area, x, y) {
            item.control
        } else {
            None
        }
    })
}

pub fn paint_settings(hdc: HDC, state: &MainState, l: &Layout) {
    use windows_sys::Win32::Graphics::Gdi::{IntersectClipRect, RestoreDC, SaveDC};
    let d = l.drawer;
    let p = state.theme;
    let px = |v| l.px(v);
    let bg = if state.is_dark { p.paper } else { p.cloud };
    let group = if state.is_dark { p.paper_warm } else { 0xf6f3ed };
    let card = if state.is_dark { p.paper_warm } else { 0xf9f7f3 };
    let rule = super::util::mix(p.border, bg, 0.43);
    let header = d.top + px(44.);
    gfx::fill(hdc, d, bg);
    gfx::line(hdc, d.left, d.top, d.left, d.bottom, rule, 1);
    gfx::line(hdc, d.left, header, d.right, header, rule, 1);
    let title = gfx::ui_font(px(13.), 600, false);
    let label = gfx::ui_font(px(11.), 400, false);
    let normal = gfx::ui_font(px(12.), 400, false);
    let close = close_button(l);
    if state.settings_ui.hover == Some(SettingControl::Close) {
        gfx::round_rect(hdc, close, px(12.), p.hover, None);
    }
    gfx::icon(
        hdc,
        gfx::IconKind::Close,
        (close.left + close.right) / 2,
        (close.top + close.bottom) / 2,
        px(16.),
        p.ink_ghost,
    );

    if let Some(picker) = &state.settings_ui.picker {
        fonts::paint(hdc, state, l, picker);
        return;
    }
    let message = state.settings_ui.shortcut_message.as_deref();
    gfx::text(
        hdc,
        message.unwrap_or(tr("应用设置")),
        rect(d.left + px(17.), d.top, close.left, header),
        p.ink_soft,
        if message.is_some() { &label } else { &title },
        0,
        true,
    );
    let saved = unsafe { SaveDC(hdc) };
    unsafe {
        IntersectClipRect(hdc, d.left + 1, header + 1, d.right, d.bottom);
    }
    let (items, max) = drawer_items(l, state);
    for item in items {
        let r = item.area;
        if r.bottom <= header || r.top >= d.bottom {
            continue;
        }
        let hot = item.control.is_some() && state.settings_ui.hover == item.control;
        let mut text_rc = r;
        let (color, font, align) = match item.face {
            Face::Label => (p.ink_faint, &label, 0),
            Face::Value => (p.ink_soft, &normal, 1),
            Face::Path => {
                text_rc.left += px(9.);
                (if hot { p.bamboo } else { p.ink_faint }, &label, 0)
            }
            Face::Group => {
                gfx::round_rect(hdc, r, px(16.), group, Some((1, p.border)));
                continue;
            }
            Face::Segment(selected) => {
                if selected || hot {
                    gfx::round_rect(
                        hdc,
                        r,
                        px(12.),
                        if selected {
                            if state.is_dark {
                                p.paper_deep
                            } else {
                                p.cloud
                            }
                        } else {
                            p.hover
                        },
                        None,
                    );
                }
                (
                    if selected {
                        p.bamboo
                    } else if hot {
                        p.ink_soft
                    } else {
                        p.ink_ghost
                    },
                    &label,
                    1,
                )
            }
            Face::Button | Face::Step(_) | Face::Swatch(_) => {
                gfx::round_rect(
                    hdc,
                    r,
                    px(14.),
                    if hot { p.hover } else { bg },
                    Some((1, p.border)),
                );
                if let Face::Step(add) = item.face {
                    let icon = if add { gfx::IconKind::Plus } else { gfx::IconKind::Minimize };
                    let color = if hot { p.bamboo } else { p.ink_faint };
                    gfx::icon(hdc, icon, (r.left + r.right) / 2, (r.top + r.bottom) / 2, px(16.), color);
                    continue;
                }
                if matches!(item.control, Some(SettingControl::PickFont(_))) {
                    gfx::icon(hdc, gfx::IconKind::ChevronRight, r.right - px(14.), (r.top + r.bottom)/2, px(13.), p.ink_faint);
                    text_rc.left += px(6.);
                    text_rc.right -= px(21.);
                }
                if let Face::Swatch(c) = item.face {
                    gfx::round_rect(
                        hdc,
                        rect(
                            r.left + px(8.),
                            r.top + px(7.),
                            r.left + px(26.),
                            r.bottom - px(7.),
                        ),
                        px(9.),
                        c,
                        Some((1, p.border)),
                    );
                    text_rc.left += px(26.);
                }
                (if hot { p.bamboo } else { p.ink_faint }, &label, 1)
            }
            Face::Switch(on) => {
                gfx::round_rect(hdc, r, px(16.), if hot { p.hover } else { card }, Some((1, rule)));
                let cy = (r.top + r.bottom) / 2;
                let right = r.right - px(11.);
                let width = px(32.);
                let track = if on {
                    p.bamboo
                } else if state.is_dark {
                    p.paper_deep
                } else {
                    0xf0ece4
                };
                gfx::icon(
                    hdc,
                    gfx::IconKind::Switch(on),
                    right - width / 2,
                    cy,
                    width,
                    track,
                );
                text_rc.left += px(11.);
                text_rc.right = right - width - px(6.);
                (p.ink_soft, &normal, 0)
            }
        };
        gfx::text(hdc, &item.text, text_rc, color, font, align, true);
    }
    if max > 0 && rect_contains(&d, state.mouse_x, state.mouse_y) {
        let h = d.bottom - header;
        let thumb = (h * h / (h + max)).max(px(20.));
        let top = header + (h - thumb) * state.settings_ui.scroll.min(max) / max;
        gfx::round_rect(
            hdc,
            rect(d.right - px(5.), top, d.right - px(2.), top + thumb),
            px(3.),
            p.paper_deep,
            None,
        );
    }
    unsafe {
        RestoreDC(hdc, saved);
    }
}

/// 把 "#rrggbb" 或 "#rgb" 解析为 0xRRGGBB；非法返回 None（回退由调用方决定）。
fn parse_hex_color(value: &str) -> Option<u32> {
    let trimmed = value.trim();
    let hex = trimmed.strip_prefix('#').unwrap_or(trimmed);
    let bytes = hex.as_bytes();
    if bytes.len() == 6 && bytes.iter().all(|b| b.is_ascii_hexdigit()) {
        return u32::from_str_radix(hex, 16).ok();
    }
    if bytes.len() == 3 && bytes.iter().all(|b| b.is_ascii_hexdigit()) {
        let mut out = String::with_capacity(6);
        for ch in hex.chars() {
            let lower = ch.to_ascii_lowercase();
            out.push(lower);
            out.push(lower);
        }
        return u32::from_str_radix(&out, 16).ok();
    }
    None
}

/// 关于面板的关闭命中矩形（供 input 使用）。
pub fn about_close_hit(layout: &Layout, state: &MainState) -> Option<SettingControl> {
    if !state.about_open {
        return None;
    }
    let panel = layout.panel;
    let top = panel.top + layout.px(90.0);
    let close = rect(panel.right - layout.px(70.0), top - layout.px(10.0), panel.right - layout.px(30.0), top + layout.px(26.0));
    Some(SettingControl::Close).filter(|_| rect_contains(&close, state.mouse_x, state.mouse_y))
}
