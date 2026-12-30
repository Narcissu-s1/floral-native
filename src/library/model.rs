//! 主窗的数据模型：窗口状态、选择项、视图模式、保存状态、外部文件与请求队列。
//!
//! 所有可变状态集中在 `MainState` 中，通过窗口的 GWLP_USERDATA 关联；
//! 窗口过程用 `with_state` 短暂借用，禁止在借用期间调用可能重入的 Win32 接口。

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Instant;

use windows_sys::Win32::Foundation::{HWND, RECT};

use crate::storage::{AppConfig, Note, NoteMetadata, NoteStore};

use super::theme::Palette;

/// 主窗类名（供其它模块与验收工具识别）。
pub const MAIN_CLASS: &str = "FloralNativeMainWindow";

// ---- 主窗私有消息号（避开 shared 的 +10..+13 与 preview 的 +40/+41） ----
/// 唤醒主窗处理待办请求（由 open 在其它调用点 PostMessage 触发）
pub const WM_APP_OPEN_REQ: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 60;
/// 延迟界面动作（例如弹出菜单、刷新选择），lParam 为动作编号
pub const WM_APP_DEFERRED: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 61;
/// 预览任务复选框点击（与 preview 模块约定一致）
pub const WM_PREVIEW_TASK: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 40;
/// 预览用户滚动（与 preview 模块约定一致）
pub const WM_PREVIEW_SCROLL: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 41;

// ---- 计时器 ID ----
/// 自动保存防抖计时器（900ms）
pub const TIMER_AUTOSAVE: usize = 1;
/// 外部文件修改时间轮询计时器（1000ms）
pub const TIMER_EXTERNAL_POLL: usize = 2;
/// 提示条（toast）自动消失计时器
pub const TIMER_TOAST: usize = 3;
/// 预览刷新防抖计时器
pub const TIMER_PREVIEW: usize = 4;

// ---- 编辑子控件 ID ----
pub const ID_TITLE: usize = 101;
pub const ID_BODY: usize = 102;
pub const ID_SEARCH: usize = 103;
pub const ID_PREVIEW: usize = 104;

/// 从 open() 传入、等待主窗在 UI 线程消费的打开请求。
#[derive(Debug, Clone)]
pub struct OpenRequest {
    pub note_id: Option<String>,
    pub external: Option<PathBuf>,
}

/// 全局待处理请求队列（由 crate::library::open 写入，窗口过程消费）。
pub static PENDING: Mutex<VecDeque<OpenRequest>> = Mutex::new(VecDeque::new());

/// 视图模式：仅编辑 / 分栏 / 仅预览。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    Edit,
    Split,
    Preview,
}

impl ViewMode {
    pub fn from_config(value: &str) -> Self {
        match value {
            "edit" => ViewMode::Edit,
            "preview" => ViewMode::Preview,
            _ => ViewMode::Split,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            ViewMode::Edit => "edit",
            ViewMode::Split => "split",
            ViewMode::Preview => "preview",
        }
    }
}

/// 保存状态（对应原版 SaveState）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveState {
    Idle,
    Dirty,
    Saving,
    Saved,
    Error,
}

impl SaveState {
    pub fn label(&self) -> &'static str {
        match self {
            SaveState::Idle => "未选择",
            SaveState::Dirty => "未保存",
            SaveState::Saving => "保存中",
            SaveState::Saved => "已保存",
            SaveState::Error => "保存失败",
        }
    }
}

/// 当前选中的条目：库内笔记或外部文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    None,
    Note(String),
    /// 外部文件用绝对路径字符串作为 ID
    External(String),
}

/// 已打开的外部文件。
#[derive(Debug, Clone)]
pub struct ExternalFile {
    pub path: PathBuf,
    pub title: String,
    pub content: String,
    /// 最近一次已知的磁盘修改时间（Unix 毫秒）
    pub mtime: i64,
    /// 最近一次已知的磁盘原文快照：保存前用来判断磁盘是否被其他程序改动，
    /// 与 mtime 不同，内容比对不受时间戳精度影响。
    pub disk_content: String,
    pub dirty: bool,
}

impl ExternalFile {
    pub fn id(&self) -> String {
        self.path.to_string_lossy().to_string()
    }
}

/// 提示条信息。
#[derive(Debug, Clone)]
pub struct Toast {
    pub text: String,
    pub warning: bool,
}

/// 主窗全部可变状态。
pub struct MainState {
    pub hwnd: HWND,
    pub dpi: u32,

    // 存储与配置
    pub config: AppConfig,
    pub theme: Palette,
    pub is_dark: bool,

    // 列表与分类
    pub notes: Vec<NoteMetadata>,
    pub categories: Vec<String>,
    /// 已折叠的分类名
    pub collapsed: HashSet<String>,
    pub filter: String,
    /// 新建笔记时归入的分类（空串为未分类）
    pub active_category: String,
    /// 列表滚动偏移（像素）
    pub list_scroll: i32,
    /// 列表区域上一次计算的矩形（供滚轮与滚动条命中）
    pub list_rect: RECT,
    pub list_content_height: i32,
    pub list_max_scroll: i32,

    // 当前编辑对象
    pub selection: Selection,
    pub title_text: String,
    pub content_text: String,
    pub base: Option<Note>,
    /// 当前编辑笔记所属分类（保存时带回，避免覆盖移动后的分类）
    pub current_category: String,
    pub save_state: SaveState,
    /// 程序内部装载/设置文本或格式的嵌套计数：大于 0 期间忽略 EN_CHANGE，
    /// 避免 RichEdit 在 SetWindowText / EM_SETCHARFORMAT / 布局同步时同步回调把库内笔记误标脏甚至写空。
    pub suppress_change: u32,
    /// 外部文件列表
    pub external_files: Vec<ExternalFile>,
    /// 最近一次保存外部文件的时间（用于暂停轮询）
    pub last_external_save: Option<Instant>,
    /// 当前编辑内容的最近一次字数与字节数（状态栏）
    pub char_count: usize,
    pub byte_size: usize,
    /// 光标所在行（1 起）
    pub cursor_line: usize,

    // 视图
    pub view_mode: ViewMode,
    pub sidebar_visible: bool,
    pub preview_hwnd: HWND,
    pub body_hwnd: HWND,
    pub title_hwnd: HWND,
    pub search_hwnd: HWND,
    /// 预览是否已按当前内容刷新
    pub preview_dirty: bool,
    /// 最近一次由编辑器发起预览滚动的时间（防抖）
    pub last_editor_scroll: Option<Instant>,

    // 浮层
    pub settings_open: bool,
    pub about_open: bool,
    /// 设置页的数据目录输入草稿
    pub settings_draft: Option<AppConfig>,
    pub toast: Option<Toast>,
    /// 当前悬停的区域标识与上次鼠标位置（避免频繁重绘）
    pub hover: HoverId,
    pub mouse_x: i32,
    pub mouse_y: i32,
    /// 是否正在拖动列表滚动条
    pub dragging_scrollbar: bool,
    pub drag_start_y: i32,
    pub drag_start_scroll: i32,

    // 窗口尺寸记忆
    pub maximized: bool,
    pub normal_rect: RECT,
    /// 分栏视图左右分割比例（0.0~1.0，0.5 即 20%~80% 的中点），供布局层读取
    pub split_ratio: f64,
    /// 是否正在拖动分栏分割线（供输入层判断与绘制高亮）
    pub dragging_split: bool,
    /// 预览反向定位正文期间，忽略 RichEdit 同步发回的滚动通知，防止吸回段首。
    pub scroll_from_preview: bool,
    /// 累积高精度滚轮不足一行的增量。
    pub body_wheel_remainder: i32,
    /// 退出流程中：用户拒绝退出时阻止销毁
    pub allow_close: bool,
    /// 已离开但尚未保存的草稿（保存失败、拒绝退出或关闭自动保存时保留）
    pub pending_drafts: Vec<super::ops::PendingDraft>,
    /// 下一帧布局完成后把焦点放到搜索框
    pub pending_focus_search: bool,
    /// 当前无内嵌输入框（由 PROMPT_UI 静态槽保存，此字段恒为 false）
    pub prompt: bool,
    /// 分类右键菜单命中的分类名（输入层只负责记录，菜单由 ui 弹出）
    pub search_clear_hover: bool,
    /// 设置面板界面状态（悬停、快捷键录制）
    pub settings_ui: super::settings::SettingsUi,
    /// 标题栏最近一次点击的时间，用于区分单击拖动与双击最大化
    pub last_caption_click: Option<std::time::Instant>,
    /// 提示条计时器是否已启动
    pub toast_timer_armed: bool,
    /// 各 RichEdit 子控件上一次已应用的样式签名（字体/配色/边距），仅真正变化时才重设，
    /// 避免每次 relayout 都调用 EM_SETCHARFORMAT(SCF_ALL) 产生冗余操作
    pub style_sig: StyleSig,
    /// 外部文件轮询计时器是否已启动
    pub external_timer_armed: bool,
    /// 重建后待应用的正文滚动与光标恢复（首行, 光标 UTF-16 偏移）
    pub pending_restore: Option<(usize, usize)>,
    /// 窗口最近一次非最大化/移动结束时的矩形
    pub window_rect: Option<(i32, i32, i32, i32)>,
}

/// 内嵌输入框：用于分类命名，替代不可用的系统输入框。
#[derive(Debug, Clone)]
pub struct PromptState {
    pub title: String,
    pub prompt: String,
    pub value: String,
    pub target: PromptTarget,
}

/// 输入框确认后的动作目标（当前仅用于分类命名，保留扩展位）。
#[derive(Debug, Clone)]
pub enum PromptTarget {
    NewCategory,
    RenameCategory(String),
}

/// 关闭到托盘（或退出）时保存的会话：下次重建主窗时恢复选中、列表滚动、正文滚动与光标。
pub struct SavedSession {
    pub selection: Option<Selection>,
    pub list_scroll: i32,
    /// 正文第一个可见行
    pub body_first_line: usize,
    /// 正文光标（UTF-16 偏移）
    pub caret: usize,
    /// 尚未保存的草稿（自动保存关闭或保存失败/冲突时保留）
    pub drafts: Vec<super::ops::PendingDraft>,
    /// 已打开的外部文件列表（不含未保存草稿，仅路径与快照）
    pub external_paths: Vec<PathBuf>,
    /// 关闭前的窗口矩形（非最大化时），用于重开时恢复位置与尺寸
    pub window_rect: Option<(i32, i32, i32, i32)>,
}

/// 进程内会话存档：主窗销毁后仍驻留内存，重新唤起时恢复。
pub static SESSION: Mutex<Option<SavedSession>> = Mutex::new(None);

/// 模态输入框的结果（由子控件子类化回调写入，模态循环读取）。
#[derive(Debug, Clone)]
pub struct PromptResult {
    pub value: String,
    pub confirmed: Option<bool>,
}

/// 提示框完成消息（PostMessage 给主窗，打断 GetMessage 循环）。
pub const WM_APP_PROMPT_DONE: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 62;

thread_local! {
    /// 提示框编辑子控件句柄（线程局部，UI 线程专用）
    pub static PROMPT_HWND: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// 取提示框编辑子控件句柄（动态查找）。
pub fn prompt_edit_child(hwnd: HWND) -> Option<HWND> {
    let stored = PROMPT_HWND.with(|c| c.get()) as HWND;
    if !stored.is_null() {
        return Some(stored);
    }
    if hwnd.is_null() {
        return None;
    }
    let h = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetDlgItem(hwnd, PROMPT_EDIT_ID as i32) };
    if h.is_null() { None } else { Some(h) }
}

/// 提示框编辑子控件 ID。
pub const PROMPT_EDIT_ID: usize = 105;

/// 悬停区域标识（用于按钮高亮）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoverId {
    None,
    WindowButton(WindowButton),
    Toolbar(ToolButton),
    ViewSegment(usize),
    ListItem(usize),
    Category(usize),
    SidebarAction(SidebarAction),
    NoteMenu,
    FormatButton(usize),
    SettingsAction(usize),
    AboutClose,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowButton {
    QuickNote,
    Settings,
    Minimize,
    Maximize,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolButton {
    SidebarToggle,
    Pin,
    Save,
    Delete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarAction {
    NewNote,
    ImportMarkdown,
    ClearSearch,
    DeleteCategory(usize),
}

/// 格式工具动作（对应原版 FormatAction）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatAction {
    Bold,
    Italic,
    Heading,
    Hr,
    Ul,
    Ol,
    Code,
    Quote,
    InlineMath,
    BlockMath,
}

/// 格式化按钮顺序（对应原版工具栏）。
pub const FORMAT_BUTTONS: [FormatAction; 10] = [
    FormatAction::Bold,
    FormatAction::Italic,
    FormatAction::Heading,
    FormatAction::Hr,
    FormatAction::Ul,
    FormatAction::Ol,
    FormatAction::Code,
    FormatAction::Quote,
    FormatAction::InlineMath,
    FormatAction::BlockMath,
];

impl FormatAction {
    pub fn icon(&self) -> crate::icons::IconKind {
        use crate::icons::IconKind;
        match self {
            Self::Bold => IconKind::Bold,
            Self::Italic => IconKind::Italic,
            Self::Heading => IconKind::Heading,
            Self::Hr => IconKind::Minimize,
            Self::Ul => IconKind::ListBullet,
            Self::Ol => IconKind::ListNumber,
            Self::Code => IconKind::Code,
            Self::Quote => IconKind::Quote,
            Self::InlineMath => IconKind::Sum,
            Self::BlockMath => IconKind::Integral,
        }
    }
    pub fn tip(&self) -> &'static str {
        match self {
            FormatAction::Bold => "粗体（Ctrl+B）",
            FormatAction::Italic => "斜体（Ctrl+I）",
            FormatAction::Heading => "标题",
            FormatAction::Hr => "分割线",
            FormatAction::Ul => "无序列表",
            FormatAction::Ol => "有序列表",
            FormatAction::Code => "代码",
            FormatAction::Quote => "引用",
            FormatAction::InlineMath => "行内公式",
            FormatAction::BlockMath => "块级公式",
        }
    }
}

/// 模态内嵌输入框的结果槽：`inline_prompt` 发起，模态消息循环读取并在确认/取消时清空。
pub static PROMPT: std::sync::Mutex<Option<PromptResult>> = std::sync::Mutex::new(None);

/// 输入浮层的显示文案（标题与提示），由 `inline_prompt` 设置、绘制函数读取。
#[derive(Debug, Clone, Default)]
pub struct PromptUi {
    pub title: String,
    pub hint: String,
}

/// 当前显示的输入浮层文案；None 表示浮层未打开。
pub static PROMPT_UI: std::sync::Mutex<Option<PromptUi>> = std::sync::Mutex::new(None);

/// 输入浮层当前是否打开。
pub fn prompt_open() -> bool {
    PROMPT_UI.lock().map(|g| g.is_some()).unwrap_or(false)
}

/// 子控件样式签名：与 style_children 的入参一一对应，用于跳过无变化的重复设置。
#[derive(Default, PartialEq, Eq, Clone)]
pub struct StyleSig {
    /// 按字族判断哪些控件需要刷新，避免仅调整代码字体也改写编辑器格式。
    pub fonts: std::sync::Arc<crate::storage::FontFamilies>,
    pub body: Option<(i32, u32, i32, i32)>,
    pub title: Option<(i32, u32)>,
    pub search: Option<(i32, u32)>,
}

impl MainState {
    pub fn new(hwnd: HWND) -> Self {
        let config = crate::shared::config();
        let is_dark = effective_dark(&config.theme);
        let theme = if is_dark { Palette::dark() } else { Palette::light() };
        let view_mode = ViewMode::from_config(&config.default_view_mode);
        MainState {
            hwnd,
            dpi: 96,
            config,
            theme,
            is_dark,
            notes: Vec::new(),
            categories: Vec::new(),
            collapsed: HashSet::new(),
            filter: String::new(),
            active_category: String::new(),
            list_scroll: 0,
            list_rect: RECT { left: 0, top: 0, right: 0, bottom: 0 },
            list_content_height: 0,
            list_max_scroll: 0,
            selection: Selection::None,
            title_text: String::new(),
            content_text: String::new(),
            base: None,
            current_category: String::new(),
            save_state: SaveState::Idle,
            suppress_change: 0,
            external_files: Vec::new(),
            last_external_save: None,
            char_count: 0,
            byte_size: 0,
            cursor_line: 1,
            view_mode,
            sidebar_visible: true,
            preview_hwnd: std::ptr::null_mut(),
            body_hwnd: std::ptr::null_mut(),
            title_hwnd: std::ptr::null_mut(),
            search_hwnd: std::ptr::null_mut(),
            preview_dirty: true,
            last_editor_scroll: None,
            settings_open: false,
            about_open: false,
            settings_draft: None,
            toast: None,
            hover: HoverId::None,
            mouse_x: -1,
            mouse_y: -1,
            dragging_scrollbar: false,
            drag_start_y: 0,
            drag_start_scroll: 0,
            maximized: false,
            normal_rect: RECT { left: 0, top: 0, right: 0, bottom: 0 },
            split_ratio: 0.5,
            dragging_split: false,
            scroll_from_preview: false,
            body_wheel_remainder: 0,
            allow_close: false,
            pending_drafts: Vec::new(),
            pending_focus_search: false,
            prompt: false,
            search_clear_hover: false,
            settings_ui: super::settings::SettingsUi::new(),
            last_caption_click: None,
            toast_timer_armed: false,
            style_sig: StyleSig::default(),
            external_timer_armed: false,
            pending_restore: None,
            window_rect: None,
        }
    }

    /// 重新读取共享配置并刷新主题（配置变更消息到达时调用）。
    pub fn reload_config(&mut self) {
        self.config = crate::shared::config();
        if self.settings_open {
            self.settings_draft = Some(self.config.clone());
        }
        self.apply_theme();
    }

    /// 按当前主题设置更新调色板。
    pub fn apply_theme(&mut self) {
        self.is_dark = effective_dark(&self.config.theme);
        self.theme = if self.is_dark { Palette::dark() } else { Palette::light() };
    }

    /// 进入内部装载保护区（返回时调用方必须配对调用 `end_suppress`）。
    pub fn begin_suppress(&mut self) {
        self.suppress_change = self.suppress_change.saturating_add(1);
    }
    /// 离开内部装载保护区。
    pub fn end_suppress(&mut self) {
        self.suppress_change = self.suppress_change.saturating_sub(1);
    }
    /// 当前是否处于内部装载保护区。
    pub fn is_suppressed(&self) -> bool {
        self.suppress_change > 0
    }

    /// 当前是否正在编辑外部文件。
    pub fn is_external_selected(&self) -> bool {
        matches!(self.selection, Selection::External(_))
    }

    /// 当前选中的外部文件下标。
    pub fn selected_external_index(&self) -> Option<usize> {
        match &self.selection {
            Selection::External(id) => self.external_files.iter().position(|f| &f.id() == id),
            _ => None,
        }
    }

    /// 当前选中的笔记元数据引用。
    pub fn selected_meta(&self) -> Option<&NoteMetadata> {
        match &self.selection {
            Selection::Note(id) => self.notes.iter().find(|n| &n.id == id),
            _ => None,
        }
    }

    /// 当前选中笔记在完整列表中的下标（用于更多菜单）。
    pub fn selected_note_index(&self) -> Option<usize> {
        match &self.selection {
            Selection::Note(id) => self.notes.iter().position(|n| &n.id == id),
            _ => None,
        }
    }

    /// 当前选中条目的显示标题（供窗口标题与提示）。
    pub fn current_title(&self) -> String {
        match &self.selection {
            Selection::External(_) => self
                .selected_external_index()
                .map(|i| self.external_files[i].title.clone())
                .unwrap_or_default(),
            _ => self.title_text.clone(),
        }
    }

    /// 取共享存储的只读引用。
    pub fn store(&self) -> &'static NoteStore {
        crate::shared::store()
    }
}

/// 主题字符串是否解析为深色（system 目前按浅色处理，配置变更时重算）。
pub fn effective_dark(theme: &str) -> bool {
    match theme {
        "dark" => true,
        "light" | "system" => false,
        _ => false,
    }
}

/// 窗口标题栏文字："花笺 — 笔记标题" 或 "花笺"。
pub fn window_title(state: &MainState) -> String {
    let title = state.current_title();
    if title.is_empty() {
        "花笺".to_string()
    } else {
        format!("花笺 — {title}")
    }
}
