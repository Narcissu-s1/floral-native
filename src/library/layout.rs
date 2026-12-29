//! 主窗布局计算：根据客户区尺寸与 DPI 算出各区域矩形。
//!
//! 所有尺寸先按 96 DPI 的逻辑像素设计，再统一乘以 dpi/96。
//! 布局是纯函数：绘制、命中测试、子控件定位都调用同一个 `Layout::compute`，
//! 保证画面与点击区域始终一致。
//!
//! 按 1182 × 762 的参考窗对齐，左右栏分别占 280 和 360 个逻辑像素。
//! 主区域工具按钮从左侧定位，视图切换和状态栏信息随可用右边界移动。

use windows_sys::Win32::Foundation::RECT;

use super::model::{MainState, ViewMode};

/// 逻辑尺寸常量（96 DPI 下的像素）。
pub const TITLEBAR_H: f64 = 44.0;
pub const SIDEBAR_W: f64 = 280.0;
pub const STATUS_H: f64 = 28.0;
pub const FORMATBAR_H: f64 = 37.0;
pub const LIST_ITEM_H: f64 = 106.0;
pub const WINDOW_RADIUS: f64 = 12.0;

/// 原版 1196×760、96 DPI 下的关键坐标（逻辑像素），各屏幕按 dpi 等比缩放。
const TITLE_BAR_BTN: f64 = 44.0; // 标题栏右端窗口按钮（最小化/最大化/关闭）边长
const TITLE_ICON: f64 = 40.0; // 标题栏小图标按钮（关于/设置/快捷便签）边长
const SETTINGS_CX: f64 = 998.0; // 设置按钮中心 x
const ABOUT_CX: f64 = 1038.0; // 关于按钮中心 x（设置右侧，中心 y22）
const ABOUT_CY: f64 = 22.0; // 关于按钮中心 y（标题栏 44 的中点）
const QUICKNOTE_CX: f64 = 958.0; // 快捷便签按钮中心 x（设置左侧，保持约 40px 间距）
const TOOLBAR_H: f64 = 40.0;
const TOOLBAR_CY: f64 = 64.0; // 工具栏按钮中心 y = 标题栏 44 + 工具栏高 40 / 2
const TOOLBAR_BTN: f64 = 28.0; // 工具栏按钮边长（原版 w-7 h-7）
// 工具栏和分隔线共用左侧基准，保存按钮的点击范围与撤销、删除互不重叠。
const ACTIONS_OFFSETS: [f64; 6] = [35.0, 80.0, 112.0, 144.0, 183.0, 222.0];
const SAVE_W: f64 = 46.0;
const SIDEBAR_PAD: f64 = 12.0;
const SEARCH_Y: f64 = 57.0; // 搜索框顶边（标题栏 44 + 13）
const SEARCH_H: f64 = 32.0;
const LIST_TOP: f64 = 190.0; // 侧栏列表顶边
const TITLE_TOP: f64 = 104.0; // 标题输入区顶边
const TITLE_H: f64 = 34.0;
const META_Y: f64 = 140.0; // 元信息行顶边
const META_H: f64 = 20.0;
const FORMATBAR_TOP: f64 = 160.0; // 格式栏顶边
const FORMATBAR_BOTTOM: f64 = FORMATBAR_TOP + FORMATBAR_H; // 格式栏底边（197，高 37）
const FORMAT_BTN: f64 = 24.0; // 格式按钮边长
const FORMAT_STEP: f64 = 26.0; // 格式按钮中心间距
const BODY_PAD: f64 = 28.0; // 正文 / 标题 / 元信息内容距主区域左边界（280+28=308）
const BODY_RIGHT_PAD: f64 = 34.0; // 正文右边界距窗口右边的留白
const BODY_TOP: f64 = 198.0; // 正文 RichEdit 顶边（格式栏下方 1px）

/// 主窗某一次布局结果（物理像素）。
#[derive(Clone)]
pub struct Layout {
    pub dpi: u32,
    pub width: i32,
    pub height: i32,
    pub scale: f64,

    /// 标题栏整体
    pub titlebar: RECT,
    pub btn_quicknote: RECT,
    pub btn_settings: RECT,
    /// 关于按钮（标题栏设置按钮右侧）
    pub btn_about: RECT,
    pub btn_minimize: RECT,
    pub btn_maximize: RECT,
    pub btn_close: RECT,

    /// 侧栏整体（不可见时宽为 0）
    pub sidebar: RECT,
    pub search: RECT,
    pub act_new_note: RECT,
    pub act_import: RECT,
    /// 列表区域（含滚动）
    pub list: RECT,
    /// 列表可视宽度减去滚动条所占宽度后的内容区
    pub list_inner_right: i32,

    /// 右侧主区域（编辑/预览）
    pub main: RECT,
    /// 顶部工具栏（侧栏切换、钉屏、撤销、重做、保存、删除 + 视图切换）
    pub toolbar: RECT,
    pub btn_sidebar_toggle: RECT,
    pub btn_pin: RECT,
    pub btn_undo: RECT,
    pub btn_redo: RECT,
    pub btn_save: RECT,
    pub btn_delete: RECT,
    pub view_segments: [RECT; 3],

    /// 标题输入区
    pub header: RECT,
    pub title_edit: RECT,
    pub meta: RECT,
    /// 格式工具条
    pub formatbar: RECT,
    pub format_buttons: Vec<RECT>,
    /// 编辑区（正文 RichEdit）与预览区
    pub editor: RECT,
    pub body_edit: RECT,
    pub preview: RECT,
    /// 编辑/预览分隔线中心 x
    pub divider_x: i32,
    /// 底部状态栏
    pub statusbar: RECT,
    /// 空状态提示区域
    pub empty_area: RECT,
    /// 设置/关于面板（覆盖右侧主区域的浮层面板）
    pub panel: RECT,
    /// 设置抽屉独占右侧区域，编辑器及其子窗口不覆盖该区域。
    pub drawer: RECT,
}

impl Layout {
    /// 计算布局。`state` 只读，用于判断侧栏是否显示、当前视图模式与面板状态。
    pub fn compute(state: &MainState, width: i32, height: i32) -> Self {
        let s = state.dpi.max(96) as f64 / 96.0;
        let px = |v: f64| -> i32 { (v * s).round() as i32 };

        let w = width.max(1);
        let h = height.max(1);

        // 以窗口右边缘为基准的 x：设计稿按 1196 宽给出绝对坐标，
        // 换算为距右边缘的偏移后随窗口宽度平移，保证小窗口下右侧按钮仍贴边可见。
        let from_right = |abs_x: f64| -> i32 { w - px(1196.0 - abs_x) };

        // ---- 标题栏（高 44）与窗口按钮 ----
        let titlebar = rect(0, 0, w, px(TITLEBAR_H));
        let btn = px(TITLE_BAR_BTN);
        let close = rect(w - btn, 0, w, px(TITLEBAR_H));
        let maximize = rect(w - btn * 2, 0, w - btn, px(TITLEBAR_H));
        let minimize = rect(w - btn * 3, 0, w - btn * 2, px(TITLEBAR_H));
        // 小图标按钮（关于、设置、快捷便签）：设置中心 x=991、关于中心 x=1031（1196 宽下），
        // 均以窗口右边缘为基准换算，窄窗口下保持贴边排列
        let icon = px(TITLE_ICON);
        let icon_cy = px(TITLEBAR_H) / 2;
        let icon_top = icon_cy - icon / 2;
        let icon_bottom = icon_top + icon;
        let settings_cx = from_right(SETTINGS_CX);
        let about_cx = from_right(ABOUT_CX);
        let about_cy = px(ABOUT_CY);
        let quick_cx = from_right(QUICKNOTE_CX);
        let btn_settings = rect(settings_cx - icon / 2, icon_top, settings_cx + icon / 2, icon_bottom);
        // 关于按钮同样为 40×40 图标按钮，中心 y 取 22（标题栏中点）
        let btn_about = rect(
            about_cx - icon / 2,
            about_cy - icon / 2,
            about_cx + icon / 2,
            about_cy + icon / 2,
        );
        let btn_quicknote = rect(quick_cx - icon / 2, icon_top, quick_cx + icon / 2, icon_bottom);
        let (btn_minimize, btn_maximize, btn_close) = (minimize, maximize, close);
        // 侧栏和设置使用独立矩形，编辑区使用剩余宽度。
        let right = if state.settings_open { (w - px(360.0)).max(0) } else { w };
        let drawer = rect(right, titlebar.bottom, w, h);
        // 窄窗暂时收起侧栏，关闭抽屉后恢复用户的显示偏好。
        let sidebar_w = if state.sidebar_visible && right >= px(SIDEBAR_W + 420.0) {
            px(SIDEBAR_W)
        } else { 0 };
        let sidebar = rect(0, titlebar.bottom, sidebar_w, h);
        let pad = px(SIDEBAR_PAD);
        let search = if sidebar_w > 0 {
            rect(pad, px(SEARCH_Y), sidebar_w - pad, px(SEARCH_Y + SEARCH_H))
        } else {
            rect(0, 0, 0, 0)
        };
        // 两个操作按钮紧凑排列（高 32、间距 4），其下到列表 y190 之间留给计数行
        let action_h = px(32.0);
        let act_new_note = if sidebar_w > 0 {
            let top = search.bottom + px(6.0);
            rect(search.left, top, search.right, top + action_h)
        } else {
            rect(0, 0, 0, 0)
        };
        let act_import = if sidebar_w > 0 {
            let top = act_new_note.bottom + px(2.0);
            rect(act_new_note.left, top, act_new_note.right, top + action_h)
        } else {
            rect(0, 0, 0, 0)
        };
        // 列表起点固定为 y190，与上方按钮之间留出的区域绘制“N 篇笔记”计数行
        let list = rect(0, px(LIST_TOP), sidebar_w, h);
        let list_inner_right = (sidebar_w - px(10.0)).max(0);

        // ---- 右侧主区域 ----
        let main = rect(sidebar_w, titlebar.bottom, right, h);
        let toolbar = rect(main.left, main.top, main.right, titlebar.bottom + px(TOOLBAR_H));
        let tcy = px(TOOLBAR_CY);
        let tsq = px(TOOLBAR_BTN);
        // 操作按钮相对编辑区定位，折叠侧栏时同步移动图标与命中区域。
        // 收起侧栏或缩窄窗口时随 main.left 左移，不会落到侧栏上。
        let toggle_cx = main.left + px(ACTIONS_OFFSETS[0]);
        let pin_cx = main.left + px(ACTIONS_OFFSETS[1]);
        let undo_cx = main.left + px(ACTIONS_OFFSETS[2]);
        let redo_cx = main.left + px(ACTIONS_OFFSETS[3]);
        let save_cx = main.left + px(ACTIONS_OFFSETS[4]);
        let delete_cx = main.left + px(ACTIONS_OFFSETS[5]);
        // 正方形按钮：按中心 x 对称展开
        let by_center = |cx: i32, half_w: i32| -> RECT {
            rect(cx - half_w, tcy - tsq / 2, cx + half_w, tcy - tsq / 2 + tsq)
        };
        let btn_sidebar_toggle = by_center(toggle_cx, tsq / 2);
        let btn_pin = by_center(pin_cx, tsq / 2);
        let btn_undo = by_center(undo_cx, tsq / 2);
        let btn_redo = by_center(redo_cx, tsq / 2);
        let btn_save = by_center(save_cx, px(SAVE_W) / 2);
        let btn_delete = by_center(delete_cx, tsq / 2);

        // 视图切换分段控件（编辑/分栏/预览）靠右
        let seg_w = px(50.5);
        let seg_h = px(30.0);
        let seg_right = main.right - px(17.0);
        let seg_bottom = tcy + seg_h / 2;
        let seg3 = rect(seg_right - seg_w, seg_bottom - seg_h, seg_right, seg_bottom);
        let seg2 = rect(seg3.left - seg_w, seg3.top, seg3.left, seg3.bottom);
        let seg1 = rect(seg2.left - seg_w, seg2.top, seg2.left, seg2.bottom);
        let view_segments = [seg1, seg2, seg3];

        // 状态栏贴在窗口底部（仅主区域下方）
        let statusbar = rect(main.left, h - px(STATUS_H), right, h);

        // ---- 编辑区头部（标题 y104、元信息 y140） ----
        let header_top = toolbar.bottom;
        // 标题、格式与正文使用统一的左侧缩进。
        let content_left = main.left + px(BODY_PAD);
        let content_right = (right - px(BODY_RIGHT_PAD)).max(content_left + px(40.0));
        let title_edit = rect(content_left, px(TITLE_TOP), content_right, px(TITLE_TOP) + px(TITLE_H));
        let meta = rect(content_left, px(META_Y), content_right, px(META_Y) + px(META_H));
        let header = rect(main.left, header_top, main.right, px(FORMATBAR_TOP));

        // ---- 格式工具条（y160–197） ----
        let formatbar = rect(main.left, px(FORMATBAR_TOP), main.right, px(FORMATBAR_BOTTOM));
        let fbtn = px(FORMAT_BTN);
        let fcy = (formatbar.top + formatbar.bottom) / 2;
        let mut format_buttons = Vec::new();
        for i in 0..super::model::FORMAT_BUTTONS.len() {
            // 按钮中心按 26px 间距排列，首按钮中心对齐正文左边界
            let cx = content_left + px(FORMAT_STEP) * i as i32;
            format_buttons.push(rect(cx - fbtn / 2, fcy - fbtn / 2, cx - fbtn / 2 + fbtn, fcy - fbtn / 2 + fbtn));
        }

        // ---- 编辑正文（y198 起）与预览 ----
        // 仅预览时没有格式工具条，正文从标题信息下方开始。
        let content_top = if state.view_mode == ViewMode::Preview { formatbar.top } else { px(BODY_TOP) };
        let content_bottom = statusbar.top.max(content_top + 1);
        let editor_area = rect(main.left, content_top, main.right, content_bottom);
        // 分栏分割位置由 state.split_ratio 决定，钳制在 20%~80%，避免任一侧被拖没
        let half = editor_area.left
            + ((editor_area.right - editor_area.left) as f64 * state.split_ratio.clamp(0.2, 0.8)).round() as i32;
        let divider_x = half;
        // 中缝两侧各留 4px，编辑区和预览区在分割线两侧对称让出空隙
        let seam = px(4.0);
        let (editor, preview) = match state.view_mode {
            ViewMode::Edit => (editor_area, rect(0, 0, 0, 0)),
            ViewMode::Preview => (rect(0, 0, 0, 0), editor_area),
            ViewMode::Split => (
                rect(editor_area.left, editor_area.top, half - seam, editor_area.bottom),
                rect(half + seam, editor_area.top, editor_area.right, editor_area.bottom),
            ),
        };
        // 预览模式隐藏正文输入控件。
        let body_edit = if state.view_mode == ViewMode::Preview {
            rect(0, 0, 0, 0)
        } else {
            rect(
                content_left,
                editor.top + px(2.0),
                (editor.right - px(14.0)).max(content_left + px(40.0)),
                editor.bottom - px(8.0),
            )
        };

        // ---- 浮层面板（设置/关于）覆盖在右侧主区域上 ----
        let panel = rect(main.left, titlebar.bottom, right, h);

        Layout {
            dpi: state.dpi,
            width: w,
            height: h,
            scale: s,
            titlebar,
            btn_quicknote,
            btn_settings,
            btn_about,
            btn_minimize,
            btn_maximize,
            btn_close,
            sidebar,
            search,
            act_new_note,
            act_import,
            list,
            list_inner_right,
            main,
            toolbar,
            btn_sidebar_toggle,
            btn_pin,
            btn_undo,
            btn_redo,
            btn_save,
            btn_delete,
            view_segments,
            header,
            title_edit,
            meta,
            formatbar,
            format_buttons,
            editor,
            body_edit,
            preview,
            divider_x,
            statusbar,
            empty_area: editor_area,
            panel,
            drawer,
        }
    }

    /// 把逻辑像素转为物理像素（按本次布局的缩放）。
    pub fn px(&self, logical: f64) -> i32 {
        (logical * self.scale).round() as i32
    }

    /// 侧栏计数行右端的「新建分类」按钮（加号）：
    /// x = sidebar.right - 34 到 sidebar.right - 10，y = list.top - 26 到 list.top - 2（逻辑像素，按 DPI 缩放）。
    /// 侧栏隐藏（宽度为 0）时返回空矩形，绘制与命中均跳过。
    pub fn btn_new_category(&self) -> RECT {
        if self.sidebar.right <= self.sidebar.left {
            return rect(0, 0, 0, 0);
        }
        rect(
            self.sidebar.right - self.px(34.0),
            self.list.top - self.px(26.0),
            self.sidebar.right - self.px(10.0),
            self.list.top - self.px(2.0),
        )
    }

    /// 状态栏右侧的「清理未使用图片」按钮：
    /// x = statusbar.right - 220 到 statusbar.right - 123，纵向占满状态栏（逻辑像素，按 DPI 缩放）。
    /// 主区域宽度不足（main 宽 < 500 逻辑像素）时返回空矩形，避免与右侧编码/字节信息挤在一起。
    pub fn btn_clean_images(&self) -> RECT {
        if self.main.right - self.main.left < self.px(500.0) {
            return rect(0, 0, 0, 0);
        }
        rect(
            self.statusbar.right - self.px(220.0),
            self.statusbar.top,
            self.statusbar.right - self.px(123.0),
            self.statusbar.bottom,
        )
    }
}

fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT { left, top, right, bottom }
}
