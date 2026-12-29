//! 主窗配色：纸色浅色主题与暖灰深色主题。
//!
//! 色值取自原版 App.css 的 @theme 变量，保证视觉与 React 版一致。

/// 颜色以 0xRRGGBB 表示，绘制时再由 util::rgb 转 COLORREF。
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub paper: u32,
    pub paper_warm: u32,
    pub paper_deep: u32,
    pub ink: u32,
    pub ink_soft: u32,
    pub ink_faint: u32,
    pub ink_ghost: u32,
    pub bamboo: u32,
    pub bamboo_light: u32,
    pub bamboo_mist: u32,
    pub bamboo_glow: u32,
    pub stone: u32,
    pub cloud: u32,
    pub shadow: u32,
    pub shadow_deep: u32,
    pub danger_bg: u32,
    pub danger: u32,
    pub selected: u32,
    pub border: u32,
    /// 预览区域使用的浅绿选中背景
    pub hover: u32,
}

impl Palette {
    pub fn light() -> Self {
        Palette {
            paper: 0xfbfaf7,
            paper_warm: 0xf1ede4,
            paper_deep: 0xe8e1d3,
            ink: 0x1a1a18,
            ink_soft: 0x3d3d38,
            ink_faint: 0x8a8a80,
            ink_ghost: 0xb8b8ae,
            bamboo: 0x2d5a3d,
            bamboo_light: 0x3a7a52,
            bamboo_mist: 0xe8f0eb,
            bamboo_glow: 0xd4e8da,
            stone: 0x6b6b62,
            cloud: 0xffffff,
            shadow: 0xd9d6cf,
            shadow_deep: 0xc9c5bc,
            danger_bg: 0xfef2f2,
            danger: 0xb43a3a,
            selected: 0xecf3ee,
            border: 0xede9e0,
            hover: 0xefebe2,
        }
    }

    pub fn dark() -> Self {
        Palette {
            paper: 0x222120,
            paper_warm: 0x2c2a27,
            paper_deep: 0x3c3935,
            ink: 0xe5e1da,
            ink_soft: 0xb5b1a8,
            ink_faint: 0x928f87,
            ink_ghost: 0x706d67,
            bamboo: 0x4faa70,
            bamboo_light: 0x5fc085,
            bamboo_mist: 0x1c2e22,
            bamboo_glow: 0x243a2c,
            stone: 0x8a8880,
            cloud: 0x1a1917,
            shadow: 0x151413,
            shadow_deep: 0x0e0d0c,
            danger_bg: 0x3a1e1e,
            danger: 0xe06c6c,
            selected: 0x243a2c,
            border: 0x383530,
            hover: 0x2f2c29,
        }
    }
}

/// 根据配置的 theme 字段与系统查询结果选择调色板。
/// `system_is_dark`：当 theme 为 "system" 时由调用方查询系统深色状态后传入。
pub fn resolve(theme: &str, system_is_dark: bool) -> Palette {
    match theme {
        "dark" => Palette::dark(),
        "light" => Palette::light(),
        _ => {
            if system_is_dark { Palette::dark() } else { Palette::light() }
        }
    }
}
