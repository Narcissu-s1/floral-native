//! 界面多语言：静态界面标签的译文表与线程本地语言标志。
//!
//! 设计约定：
//! - 程序配置里 `cfg.locale` 是语言的唯一持久化来源，取值为 "zh-CN" / "zh-HK" / "en-US"。
//! - 语言标志存放在线程本地变量中，绘制与消息处理只读内存，**不读盘**；
//!   切换语言时由调用方（主入口初始化、托盘语言菜单）显式更新本线程标志。
//! - `tr(s)` 只翻译界面内置的静态标签；用户输入的标题、正文、列表、搜索词等
//!   一律不经过本模块，未收录的字符串原样返回。

use std::cell::Cell;

/// 支持的界面语言。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lang {
    /// 简体中文（默认）
    ZhCn,
    /// 繁体中文（香港）
    ZhHk,
    /// 英文（美国）
    EnUs,
}

impl Lang {
    /// 把配置中的 locale 字符串归一化为语言枚举。
    /// 未知或空值回退到简体中文，保证旧配置与非法值都能正常启动。
    pub fn from_locale(locale: &str) -> Lang {
        let normalized = locale.trim().to_ascii_lowercase().replace('_', "-");
        if normalized.starts_with("en") {
            Lang::EnUs
        } else if normalized.starts_with("zh-hk")
            || normalized.starts_with("zh-hant")
            || normalized.starts_with("zh-tw")
            || normalized.starts_with("zh-mo")
        {
            Lang::ZhHk
        } else {
            Lang::ZhCn
        }
    }

    /// 写回配置与托盘菜单使用的 locale 代码。
    pub fn code(self) -> &'static str {
        match self {
            Lang::ZhCn => "zh-CN",
            Lang::ZhHk => "zh-HK",
            Lang::EnUs => "en-US",
        }
    }

    /// 托盘语言菜单里显示的语言名称：始终用该语言自己的写法，不随当前语言变化。
    pub fn native_name(self) -> &'static str {
        match self {
            Lang::ZhCn => "简体中文",
            Lang::ZhHk => "繁體中文（香港）",
            Lang::EnUs => "English",
        }
    }
}

thread_local! {
    /// 当前线程使用的界面语言标志；只在 UI 线程读写，切换时由宿主显式设置。
    static CURRENT: Cell<Lang> = const { Cell::new(Lang::ZhCn) };
}

/// 读取当前线程的语言标志（纯内存读取，可在每帧绘制中调用）。
pub fn language() -> Lang {
    CURRENT.with(|cell| cell.get())
}

/// 设置当前线程的语言标志。
pub fn set_language(lang: Lang) {
    CURRENT.with(|cell| cell.set(lang));
}

/// 按配置中的 locale 字符串设置当前线程的语言标志。
pub fn set_from_locale(locale: &str) {
    set_language(Lang::from_locale(locale));
}

/// 翻译界面静态标签：以简体中文原文为键，按当前语言返回译文；
/// 未收录的字符串（包括用户输入内容）原样返回。
pub fn tr(s: &str) -> &str {
    match language() {
        Lang::ZhCn => s,
        Lang::ZhHk => tr_hk(s),
        Lang::EnUs => tr_en(s),
    }
}

/// 繁体中文（香港）译文表。
fn tr_hk(s: &str) -> &str {
    match s {
        // ---- 宿主：托盘菜单与子菜单 ----
        "打开主窗口" => "開啟主視窗",
        "快速记录" => "快速記錄",
        "关闭到托盘" => "關閉至系統匣",
        "开机自启动" => "開機自動啟動",
        "加入文件“打开方式”" => "加入檔案「開啟方式」",
        "便签与快捷键" => "便箋與快捷鍵",
        "退出" => "結束",
        "小窗笔记自动保存" => "小視窗筆記自動儲存",
        "Ctrl+右键快速关闭磁贴" => "Ctrl+右鍵快速關閉磁貼",
        "双击磁贴进入编辑" => "雙擊磁貼進入編輯",
        "保存后回到磁贴" => "儲存後回到磁貼",
        "磁贴渲染 Markdown" => "磁貼顯示 Markdown",
        "跟随主题" => "跟隨主題",
        "米白" => "米白",
        "暖黄" => "暖黃",
        "浅绿" => "淺綠",
        "淡蓝" => "淡藍",
        "樱粉" => "櫻粉",
        "磁贴颜色" => "磁貼顏色",
        "清空（不设置）" => "清除（不設定）",
        "显示/隐藏窗口快捷键" => "顯示/隱藏視窗快捷鍵",
        "语言" => "語言",
        // ---- 宿主：对话框与命令行提示 ----
        "花笺" => "花箋",
        "花笺 Native" => "花箋 Native",
        "置顶" => "置頂",
        "取消置顶" => "取消置頂",
        "花笺 · 注册失败" => "花箋 · 註冊失敗",
        "花笺 · 撤销失败" => "花箋 · 撤銷失敗",
        "已有花笺实例正在运行，但尚未响应。请稍后重试。" => {
            "已有花箋實例正在執行，但尚未回應。請稍後再試。"
        }
        "当前通过环境变量 FLORAL_NOTEPAPER_DATA_DIR 固定了数据目录，不支持迁移。" => {
            "目前透過環境變數 FLORAL_NOTEPAPER_DATA_DIR 固定了資料目錄，不支援遷移。"
        }
        "所选目录就是当前数据目录，无需迁移。" => "所選目錄就是目前資料目錄，無需遷移。",
        "所选目标不是文件夹，请选择其它位置。" => "所選目標不是資料夾，請選擇其他位置。",
        "目标目录非空，为避免覆盖已有文件，请选择一个空目录或新目录。" => {
            "目標目錄非空，為避免覆蓋已有檔案，請選擇一個空目錄或新目錄。"
        }
        "有窗口存在未保存的内容或正在处理，迁移已取消。" => {
            "有視窗存在未儲存的內容或正在處理，遷移已取消。"
        }
        "数据迁移完成。\n\n请重新打开花笺，程序将使用新的数据目录。" => {
            "資料遷移完成。\n\n請重新開啟花箋，程式將使用新的資料目錄。"
        }
        "撤销当前用户的文件“打开方式”注册？\n\n只会移除花笺写入的“打开方式”项，不影响其它程序和默认设置。" => {
            "撤銷目前使用者的檔案「開啟方式」註冊？\n\n只會移除花箋寫入的「開啟方式」項目，不影響其他程式與預設設定。"
        }
        "把“花笺”加入 .md / .markdown / .txt 的右键“打开方式”？\n\n这只写入当前用户自己的注册表项，不会修改默认打开程序。" => {
            "將「花箋」加入 .md / .markdown / .txt 的右鍵「開啟方式」？\n\n這只會寫入目前使用者自己的登錄項目，不會修改預設開啟程式。"
        }
        "已为当前用户注册“打开方式”：在 .md / .markdown / .txt 文件的右键“打开方式”中选择“花笺 Markdown 文档”即可。\n\n不会修改任何文件的默认打开程序。" => {
            "已為目前使用者註冊「開啟方式」：在 .md / .markdown / .txt 檔案的右鍵「開啟方式」中選擇「花箋 Markdown 文件」即可。\n\n不會修改任何檔案的預設開啟程式。"
        }
        "已撤销当前用户的“打开方式”注册，其它程序与默认设置未受影响。" => {
            "已撤銷目前使用者的「開啟方式」註冊，其他程式與預設設定未受影響。"
        }
        "已注册当前用户的“打开方式”。" => "已註冊目前使用者的「開啟方式」。",
        "尚未注册“打开方式”。" => "尚未註冊「開啟方式」。",
        // ---- 快记：绘制标签 ----
        "标题（可选）" => "標題（可選）",
        "写点什么……" => "寫點什麼……",
        "编辑" => "編輯",
        "新建" => "新增",
        "剪切" => "剪下", "复制" => "複製", "粘贴" => "貼上", "全选" => "全選",
        "取消钉屏" => "取消釘選", "转为小窗" => "轉成小視窗",
        "记住小窗尺寸" => "記住小視窗大小", "未选择" => "未選取",
        "打开" => "開啟",
        "清空" => "清空",
        "保存" => "儲存",
        "字" => "字",
        "还没有可打开的笔记" => "還沒有可開啟的筆記",
        "没有匹配的笔记" => "沒有符合的筆記",
        "空白笔记" => "空白筆記",
        "空" => "空",
        "已打开" => "已開啟",
        "已保存" => "已儲存",
        "未保存" => "未儲存",
        "保存失败" => "儲存失敗",
        "已复制" => "已複製",
        // ---- 主窗：绘制静态标签 ----
        "新建笔记" => "新增筆記",
        "导入 Markdown" => "匯入 Markdown",
        "篇笔记" => "篇筆記",
        "个外部文件" => "個外部檔案",
        "未分类" => "未分類",
        "外部文件" => "外部檔案",
        "无标题笔记" => "無標題筆記",
        "（空白笔记）" => "（空白筆記）",
        "还没有笔记" => "還沒有筆記",
        "分栏" => "分欄",
        "预览" => "預覽",
        "选择或新建一篇笔记" => "選擇或新增一篇筆記",
        "在左侧列表中挑选笔记，或点击「新建笔记」开始写作" => {
            "在左側清單中挑選筆記，或點擊「新增筆記」開始寫作"
        }
        "轻量、优雅、现代化的本地便签工具" => "輕巧、優雅、現代化的本機便箋工具",
        "版本：" => "版本：",
        "全原生 Windows 版 · Rust + Win32" => "全原生 Windows 版 · Rust + Win32",
        "点击右上角关闭按钮或按 Esc 返回" => "點擊右上角關閉按鈕或按 Esc 返回",
        "确定" => "確定",
        "取消" => "取消",
        "确定把花笺数据目录迁移到：\n{}\n\n当前目录：\n{}\n\n迁移会先复制数据再切换配置，期间所有窗口将被关闭。" => "確定將花箋資料目錄遷移至：\n{}\n\n目前目錄：\n{}\n\n遷移會先複製資料再切換設定，期間所有視窗將被關閉。",
        "数据迁移失败：{}\n\n原数据目录仍然有效，已恢复主窗口。" => "資料遷移失敗：{}\n\n原資料目錄仍然有效，已恢復主視窗。",
        // ---- 设置面板 ----
        "应用设置" => "應用程式設定",
        "主题" => "主題",
        "浅色" => "淺色",
        "深色" => "深色",
        "跟随系统" => "跟隨系統",
        "默认视图" => "預設檢視",
        "自动保存笔记" => "自動儲存筆記",
        "停止输入约 0.9 秒后写入库内笔记" => "停止輸入約 0.9 秒後寫入筆記庫",
        "外部文件自动保存" => "外部檔案自動儲存",
        "保存前会核对磁盘原文，不覆盖其他程序的修改" => {
            "儲存前會核對磁碟原文，不覆蓋其他程式的修改"
        }
        "分栏同步滚动" => "分欄同步捲動",
        "允许 HTML 标签渲染" => "允許 HTML 標籤渲染",
        "开机自启" => "開機自動啟動",
        "快捷键打开时跟随鼠标位置" => "快捷鍵開啟時跟隨滑鼠位置",
        "Tab 缩进宽度" => "Tab 縮排寬度",
        "搜索字体…" => "搜尋字型…",
        "没有匹配的字体" => "沒有符合的字型",
        "已安装字体" => "已安裝字型",
        "花笺笔记 · Aa Bb 0123" => "花箋筆記 · Aa Bb 0123",
        "界面字体" => "介面字型",
        "正文与磁贴字体" => "正文與磁貼字型",
        "代码字体" => "程式碼字型",
        "重置" => "重設",
        "编辑器字号" => "編輯器字級",
        "预览段间距" => "預覽段落間距",
        "快捷记录快捷键" => "快速記錄快捷鍵",
        "请按下快捷键…" => "請按下快捷鍵…",
        "未设置" => "未設定",
        "清除" => "清除",
        "数据目录" => "資料目錄",
        "导出数据" => "匯出資料",
        "导入数据" => "匯入資料",
        "无法打开文件选择窗口" => "無法開啟檔案選擇視窗",
        "请先保存主窗、快记和磁贴中的修改，再导入或导出数据。" => "請先儲存主視窗、快記和磁貼中的修改，再匯入或匯出資料。",
        "已导出 {} 条笔记、分类、图片和设置。" => "已匯出 {} 則筆記、分類、圖片和設定。",
        "导出失败" => "匯出失敗",
        "无法读取花笺备份，当前数据未更改。" => "無法讀取花箋備份，目前資料未更改。",
        "备份中有 {} 条笔记。导入将替换当前笔记库和偏好设置，不合并。花笺会先在数据目录备份当前库，导入后退出。是否继续？" => "備份中有 {} 則筆記。匯入將取代目前的筆記庫和偏好設定，不會合併。花箋會先在資料目錄備份目前的筆記庫，匯入後退出。是否繼續？",
        "导入完成。请重新打开花笺。导入前的备份保存在" => "匯入完成。請重新開啟花箋。匯入前的備份儲存在",
        "导入失败" => "匯入失敗",
        "选择文件夹" => "選擇資料夾",
        "打开目录" => "開啟目錄",
        _ => s,
    }
}

/// 英文（美国）译文表。
fn tr_en(s: &str) -> &str {
    match s {
        // ---- 宿主：托盘菜单与子菜单 ----
        "打开主窗口" => "Open Main Window",
        "快速记录" => "Quick Note",
        "关闭到托盘" => "Close to Tray",
        "开机自启动" => "Start on Boot",
        "加入文件“打开方式”" => "Add to \"Open With\"",
        "便签与快捷键" => "Notes & Shortcuts",
        "退出" => "Quit",
        "小窗笔记自动保存" => "Auto-save Quick Note",
        "Ctrl+右键快速关闭磁贴" => "Ctrl+Right-click Closes Tile",
        "双击磁贴进入编辑" => "Double-click Tile to Edit",
        "保存后回到磁贴" => "Return to Tile After Save",
        "磁贴渲染 Markdown" => "Render Markdown in Tile",
        "跟随主题" => "Follow Theme",
        "米白" => "Cream",
        "暖黄" => "Warm Yellow",
        "浅绿" => "Light Green",
        "淡蓝" => "Light Blue",
        "樱粉" => "Cherry Pink",
        "磁贴颜色" => "Tile Color",
        "清空（不设置）" => "None (Clear)",
        "显示/隐藏窗口快捷键" => "Show/Hide Window Shortcut",
        "语言" => "Language",
        // ---- 宿主：对话框与命令行提示 ----
        "花笺" => "Floral Note",
        "花笺 Native" => "Floral Native",
        "置顶" => "Always on top",
        "取消置顶" => "Disable always on top",
        "花笺 · 注册失败" => "Floral Note · Registration Failed",
        "花笺 · 撤销失败" => "Floral Note · Removal Failed",
        "已有花笺实例正在运行，但尚未响应。请稍后重试。" => {
            "Another Floral Note instance is running but not responding. Please try again later."
        }
        "当前通过环境变量 FLORAL_NOTEPAPER_DATA_DIR 固定了数据目录，不支持迁移。" => {
            "The data folder is fixed by the FLORAL_NOTEPAPER_DATA_DIR environment variable and cannot be moved."
        }
        "所选目录就是当前数据目录，无需迁移。" => {
            "The selected folder is already the current data folder. Nothing to move."
        }
        "所选目标不是文件夹，请选择其它位置。" => {
            "The selected target is not a folder. Please choose another location."
        }
        "目标目录非空，为避免覆盖已有文件，请选择一个空目录或新目录。" => {
            "The target folder is not empty. To avoid overwriting files, choose an empty or new folder."
        }
        "有窗口存在未保存的内容或正在处理，迁移已取消。" => {
            "A window has unsaved content or is busy. The move was cancelled."
        }
        "数据迁移完成。\n\n请重新打开花笺，程序将使用新的数据目录。" => {
            "Data migration complete.\n\nPlease reopen Floral Note; it will use the new data folder."
        }
        "撤销当前用户的文件“打开方式”注册？\n\n只会移除花笺写入的“打开方式”项，不影响其它程序和默认设置。" => {
            "Remove the current user's \"Open With\" registration?\n\nOnly entries written by Floral Note are removed; other programs and default settings are not affected."
        }
        "把“花笺”加入 .md / .markdown / .txt 的右键“打开方式”？\n\n这只写入当前用户自己的注册表项，不会修改默认打开程序。" => {
            "Add Floral Note to the \"Open With\" menu for .md / .markdown / .txt files?\n\nThis only writes registry entries for the current user and does not change the default program."
        }
        "已为当前用户注册“打开方式”：在 .md / .markdown / .txt 文件的右键“打开方式”中选择“花笺 Markdown 文档”即可。\n\n不会修改任何文件的默认打开程序。" => {
            "Registered \"Open With\" for the current user: right-click a .md / .markdown / .txt file and choose \"Floral Note Markdown Document\".\n\nNo default programs were changed."
        }
        "已撤销当前用户的“打开方式”注册，其它程序与默认设置未受影响。" => {
            "Removed the current user's \"Open With\" registration. Other programs and default settings are unaffected."
        }
        "已注册当前用户的“打开方式”。" => "\"Open With\" is registered for the current user.",
        "尚未注册“打开方式”。" => "\"Open With\" is not registered yet.",
        // ---- 快记：绘制标签 ----
        "标题（可选）" => "Title (optional)",
        "写点什么……" => "Write something…",
        "编辑" => "Edit",
        "新建" => "New",
        "剪切" => "Cut", "复制" => "Copy", "粘贴" => "Paste", "全选" => "Select All",
        "取消钉屏" => "Unpin", "转为小窗" => "Edit in Quick Note",
        "记住小窗尺寸" => "Remember Quick Note Size", "未选择" => "Not selected",
        "打开" => "Open",
        "清空" => "Clear",
        "保存" => "Save",
        "字" => "chars",
        "还没有可打开的笔记" => "No notes to open yet",
        "没有匹配的笔记" => "No matching notes",
        "空白笔记" => "Empty note",
        "空" => "Empty",
        "已打开" => "Opened",
        "已保存" => "Saved",
        "未保存" => "Unsaved",
        "保存失败" => "Save failed",
        "已复制" => "Copied",
        // ---- 主窗：绘制静态标签 ----
        "新建笔记" => "New Note",
        "导入 Markdown" => "Import Markdown",
        "篇笔记" => "notes",
        "个外部文件" => "external files",
        "未分类" => "Uncategorized",
        "外部文件" => "External File",
        "无标题笔记" => "Untitled Note",
        "（空白笔记）" => "(Empty note)",
        "还没有笔记" => "No notes yet",
        "分栏" => "Split",
        "预览" => "Preview",
        "选择或新建一篇笔记" => "Select or create a note",
        "在左侧列表中挑选笔记，或点击「新建笔记」开始写作" => {
            "Pick a note from the list on the left, or click \"New Note\" to start writing"
        }
        "轻量、优雅、现代化的本地便签工具" => "A light, elegant, modern local note tool",
        "版本：" => "Version: ",
        "全原生 Windows 版 · Rust + Win32" => "Native Windows · Rust + Win32",
        "点击右上角关闭按钮或按 Esc 返回" => "Click the close button at top right or press Esc to go back",
        "确定" => "OK",
        "取消" => "Cancel",
        "确定把花笺数据目录迁移到：\n{}\n\n当前目录：\n{}\n\n迁移会先复制数据再切换配置，期间所有窗口将被关闭。" => "Move the Floral Note data folder to:\n{}\n\nCurrent folder:\n{}\n\nData is copied first and the configuration is switched afterwards; all windows will be closed during the move.",
        "数据迁移失败：{}\n\n原数据目录仍然有效，已恢复主窗口。" => "Data migration failed: {}\n\nThe original data folder is still active; the main window has been restored.",
        // ---- 设置面板 ----
        "应用设置" => "Settings",
        "主题" => "Theme",
        "浅色" => "Light",
        "深色" => "Dark",
        "跟随系统" => "System",
        "默认视图" => "Default View",
        "自动保存笔记" => "Auto-save Notes",
        "停止输入约 0.9 秒后写入库内笔记" => "Saves to the library about 0.9 s after you stop typing",
        "外部文件自动保存" => "Auto-save External Files",
        "保存前会核对磁盘原文，不覆盖其他程序的修改" => {
            "Checks the file on disk before saving so edits from other programs are kept"
        }
        "分栏同步滚动" => "Sync Split Scrolling",
        "允许 HTML 标签渲染" => "Allow HTML Rendering",
        "开机自启" => "Start on Boot",
        "快捷键打开时跟随鼠标位置" => "Open at Mouse Position When Using Shortcut",
        "Tab 缩进宽度" => "Tab Indent Width",
        "搜索字体…" => "Search fonts…",
        "没有匹配的字体" => "No matching fonts",
        "已安装字体" => "Installed fonts",
        "花笺笔记 · Aa Bb 0123" => "Floral notes · Aa Bb 0123",
        "界面字体" => "Interface font",
        "正文与磁贴字体" => "Body & tiles",
        "代码字体" => "Code font",
        "重置" => "Reset",
        "编辑器字号" => "Editor Font Size",
        "预览段间距" => "Preview Paragraph Gap",
        "快捷记录快捷键" => "Quick Note Shortcut",
        "请按下快捷键…" => "Press a shortcut…",
        "未设置" => "Not set",
        "清除" => "Clear",
        "数据目录" => "Data Folder",
        "导出数据" => "Export data",
        "导入数据" => "Import data",
        "无法打开文件选择窗口" => "Could not open the file dialog.",
        "请先保存主窗、快记和磁贴中的修改，再导入或导出数据。" => "Save all edits in the library, quick notes and tiles before transferring data.",
        "已导出 {} 条笔记、分类、图片和设置。" => "Exported {} notes with categories, images and settings.",
        "导出失败" => "Export failed.",
        "无法读取花笺备份，当前数据未更改。" => "Could not read the Floral Note backup. Current data is unchanged.",
        "备份中有 {} 条笔记。导入将替换当前笔记库和偏好设置，不合并。花笺会先在数据目录备份当前库，导入后退出。是否继续？" => "This backup contains {} notes. Import replaces your library and preferences without merging. Floral Note will back up your current library in the data folder and exit after import. Continue?",
        "导入完成。请重新打开花笺。导入前的备份保存在" => "Import complete. Reopen Floral Note. Your previous library is backed up at",
        "导入失败" => "Import failed.",
        "选择文件夹" => "Choose Folder",
        "打开目录" => "Open Folder",
        _ => s,
    }
}
