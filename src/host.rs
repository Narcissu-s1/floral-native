//! 宿主系统集成：单实例、托盘、全局热键、开机自启动、显隐切换与退出流程。
//!
//! 这里维护一个隐藏的宿主窗口（类名 `FloralNativeHost`），它只负责接收
//! 托盘回调、WM_HOTKEY、WM_COPYDATA 与退出请求，不计入 shared 的注册窗口。
//! 所有 Win32 调用都在 UI 主线程完成，锁不跨越 SendMessage 等可重入调用。

use crate::locale::{self, Lang};
use crate::shared;
use crate::storage::AppConfig;
use std::path::PathBuf;
use std::sync::Mutex;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM,
    WAIT_OBJECT_0,
};
use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
};
use windows_sys::Win32::System::Threading::{
    CreateMutexW, OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyMenu, DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos, GetMessageW,
    GetSystemMetrics, GetWindowThreadProcessId,
    IsWindow, IsWindowVisible, LoadIconW, LoadImageW, MessageBoxW, PostMessageW,
    PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SendMessageTimeoutW,
    SendMessageW, SetForegroundWindow, ShowWindow, TrackPopupMenu, TranslateMessage, HICON,
    IDI_APPLICATION, IDYES, IMAGE_ICON, LR_DEFAULTCOLOR, LR_SHARED, MB_ICONINFORMATION,
    MB_ICONQUESTION, MB_ICONWARNING, MB_OK, MB_YESNO,
    MF_CHECKED, MF_POPUP, MF_SEPARATOR, MF_STRING, MSG, SMTO_ABORTIFHUNG, SM_CXICON, SM_CXSMICON,
    SM_CYICON, SM_CYSMICON, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    WNDCLASSEXW, WM_COPYDATA, WM_DESTROY, WM_HOTKEY, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP,
    WS_POPUP,
};

/// 宿主隐藏窗口类名（各模块必须使用不同类名，避免注册冲突）
pub const HOST_CLASS: &str = "FloralNativeHost";
/// 宿主隐藏窗口标题（默认用户；隔离验收时会追加配置目录标识）
const HOST_TITLE: &str = "花笺宿主";
/// 第二实例等待宿主就绪的最长时间（毫秒）：超时即放弃转发并提示，不无限期阻塞
const READY_TIMEOUT_MS: u64 = 5000;
/// 宿主尚未就绪时的短轮询间隔（毫秒）
const HOST_POLL_INTERVAL_MS: u64 = 30;
/// WM_COPYDATA 转发载荷上限（字节）：防止异常长度导致越界读取
const COPYDATA_MAX_BYTES: u32 = 64 * 1024;
/// 单实例互斥体名称
const INSTANCE_MUTEX: &str = "Local\\FloralNative.SingleInstance";
/// 托盘回调消息
const WM_TRAY_CALLBACK: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 20;
/// 请求执行退出流程
const WM_REQUEST_QUIT: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 21;
/// 请求执行数据目录迁移（由 shared::request_migration 投递）
const WM_REQUEST_MIGRATION: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 22;
/// 请求确认退出（--prepare-update 同步发给宿主窗口，LRESULT 返回 1 允许 / 0 拒绝）
const WM_REQUEST_PREPARE_UPDATE: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 23;
/// `--prepare-update` 等退出确认与等进程退出的总超时（毫秒）
const PREPARE_UPDATE_TIMEOUT_MS: u64 = 30_000;
/// 热键 ID：快速记录
const HOTKEY_OPEN_NOTEPAD: i32 = 1;
/// 热键 ID：显隐切换
const HOTKEY_TOGGLE_VISIBILITY: i32 = 2;
/// 托盘图标 ID
const TRAY_ICON_ID: u32 = 1;
/// 嵌入 exe 的图标资源 ID，必须与 build.rs 的 APP_ICON_ID 保持一致
const APP_ICON_ID: u16 = 1;
/// 单实例转发数据标识
const COPYDATA_MAGIC: usize = 0x464E_4F54;

// 托盘菜单命令
const CMD_SHOW_MAIN: usize = 1;
const CMD_QUICK_NOTE: usize = 2;
const CMD_TOGGLE_CLOSE_TO_TRAY: usize = 3;
const CMD_TOGGLE_AUTOSTART: usize = 4;
const CMD_QUIT: usize = 5;
const CMD_TOGGLE_FILE_ASSOC: usize = 6;
/// 托盘子菜单“便签与快捷键”的命令编号（直接由宿主自绘 Win32 子菜单完成，不再打开单独窗口）
const CMD_SET_AUTOSAVE_SURFACE: usize = 200;
const CMD_SET_TILE_CTRL_CLOSE: usize = 201;
const CMD_SET_TILE_DBLCLICK: usize = 202;
const CMD_SET_TILE_SAVE_PIN: usize = 203;
const CMD_SET_TILE_MARKDOWN: usize = 204;
/// 磁贴颜色：跟随主题 + 预设色（基址 + 序号）
const CMD_TILE_COLOR_SYSTEM: usize = 299;
const CMD_TILE_COLOR_BASE: usize = 300;
/// 显隐快捷键：预设项（基址 + 序号），清空项单独编号
const CMD_TOGGLE_SHORTCUT_BASE: usize = 400;
const CMD_CLEAR_TOGGLE_SHORTCUT: usize = 499;
/// 托盘语言子菜单：简体中文 / 繁體中文（香港） / English（基址 + 序号，与 LANGS 顺序一致）
const CMD_LANG_BASE: usize = 500;
const LANGS: [Lang; 3] = [Lang::ZhCn, Lang::ZhHk, Lang::EnUs];
/// 磁贴颜色预设（名称, 色值）
const TILE_COLOR_PRESETS: [(&str, &str); 5] = [
    ("米白", "#f6f3ec"),
    ("暖黄", "#fdf6e3"),
    ("浅绿", "#e6efe8"),
    ("淡蓝", "#e6eef7"),
    ("樱粉", "#f7e9ec"),
];
/// 显隐快捷键预设（名称, 配置字符串）
const TOGGLE_SHORTCUT_PRESETS: [(&str, &str); 4] = [
    ("Ctrl+Alt+H", "Ctrl+Alt+H"),
    ("Ctrl+Shift+H", "Ctrl+Shift+H"),
    ("Ctrl+Alt+Space", "Ctrl+Alt+Space"),
    ("Ctrl+Shift+Space", "Ctrl+Shift+Space"),
];

/// 快捷键描述
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ShortcutSpec {
    modifiers: u32,
    vk: u32,
}

/// 宿主全局状态（均在 UI 线程读写）。
/// 窗口句柄以 isize 保存，使静态 Mutex 满足 Send 约束；使用时再还原为 HWND。
struct HostState {
    hwnd: isize,
    taskbar_created_msg: u32,
    tray_added: bool,
    open_notepad: Option<ShortcutSpec>,
    toggle_visibility: Option<ShortcutSpec>,
    hidden_windows: Vec<isize>,
    single_instance_handle: isize,
}

static HOST: Mutex<HostState> = Mutex::new(HostState {
    hwnd: 0,
    taskbar_created_msg: 0,
    tray_added: false,
    open_notepad: None,
    toggle_visibility: None,
    hidden_windows: Vec::new(),
    single_instance_handle: 0,
});

/// 进程实例隔离标识：仅当显式设置了非空的 FLORAL_NOTEPAPER_CONFIG_DIR 时启用，
/// 取配置目录路径的稳定哈希；默认用户为 None，名称与标题保持原样。
fn instance_tag() -> Option<String> {
    let value = std::env::var("FLORAL_NOTEPAPER_CONFIG_DIR").ok()?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    // FNV-1a 64 位哈希：与进程、平台无关，仅用于区分不同配置目录的实例
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in trimmed.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    Some(format!("{hash:016x}"))
}

/// 单实例互斥体名称：默认用户沿用原名，隔离验收时追加配置目录标识
fn instance_mutex_name() -> String {
    match instance_tag() {
        Some(tag) => format!("{INSTANCE_MUTEX}.{tag}"),
        None => INSTANCE_MUTEX.to_string(),
    }
}

/// 宿主隐藏窗口标题：默认用户为「花笺宿主」，隔离验收时追加配置目录标识，
/// 使第二实例与 --prepare-update 能定向找到同一配置目录的宿主窗口
fn host_window_title() -> String {
    match instance_tag() {
        Some(tag) => format!("{HOST_TITLE} [{tag}]"),
        None => HOST_TITLE.to_string(),
    }
}



/// 把 Rust 字符串转为以 0 结尾的 UTF-16
fn to_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 从 UTF-16 缓冲中读取到第一个 0 为止的字符串
fn from_wide(buf: &[u16]) -> String {
    let len = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// 取宿主窗口句柄（尚未创建时为空指针）
fn host_hwnd() -> HWND {
    HOST.lock()
        .map(|s| s.hwnd as HWND)
        .unwrap_or(std::ptr::null_mut())
}

/// 解析快捷键字符串（如 "Ctrl+Space"、"Ctrl+Alt+N"），要求至少一个修饰键。
fn parse_shortcut(value: &str) -> Option<ShortcutSpec> {
    let parts: Vec<&str> = value
        .split('+')
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() < 2 {
        return None;
    }
    let (mods, key_part) = parts.split_at(parts.len() - 1);
    let mut modifiers = MOD_NOREPEAT;
    let mut has_modifier = false;
    for m in mods {
        match m.to_ascii_lowercase().as_str() {
            "ctrl" | "control" | "cmdorctrl" | "commandorcontrol" => {
                modifiers |= MOD_CONTROL;
                has_modifier = true;
            }
            "alt" | "option" => {
                modifiers |= MOD_ALT;
                has_modifier = true;
            }
            "shift" => {
                modifiers |= MOD_SHIFT;
                has_modifier = true;
            }
            "meta" | "cmd" | "command" | "super" | "win" => {
                modifiers |= MOD_WIN;
                has_modifier = true;
            }
            _ => return None,
        }
    }
    if !has_modifier {
        return None;
    }
    let vk = parse_virtual_key(key_part[0])?;
    Some(ShortcutSpec { modifiers, vk })
}

/// 把单个按键名映射为 Win32 虚拟键码
fn parse_virtual_key(key: &str) -> Option<u32> {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() == 1 {
        let c = chars[0];
        if c.is_ascii_alphabetic() {
            return Some(c.to_ascii_uppercase() as u32);
        }
        if c.is_ascii_digit() {
            return Some(c as u32);
        }
        return match c {
            ';' | ':' => Some(0xBA),
            '=' | '+' => Some(0xBB),
            ',' | '<' => Some(0xBC),
            '-' | '_' => Some(0xBD),
            '.' | '>' => Some(0xBE),
            '/' | '?' => Some(0xBF),
            '`' | '~' => Some(0xC0),
            '[' | '{' => Some(0xDB),
            '\\' | '|' => Some(0xDC),
            ']' | '}' => Some(0xDD),
            '\'' | '"' => Some(0xDE),
            _ => None,
        };
    }
    let lower = key.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix('f') {
        if let Ok(n) = rest.parse::<u32>() {
            if (1..=12).contains(&n) {
                return Some(0x6F + n);
            }
        }
        return None;
    }
    Some(match lower.as_str() {
        "space" => 0x20,
        "tab" => 0x09,
        "enter" | "return" => 0x0D,
        "backspace" => 0x08,
        "delete" | "del" => 0x2E,
        "insert" | "ins" => 0x2D,
        "escape" | "esc" => 0x1B,
        "arrowup" | "up" => 0x26,
        "arrowdown" | "down" => 0x28,
        "arrowleft" | "left" => 0x25,
        "arrowright" | "right" => 0x27,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "pgup" => 0x21,
        "pagedown" | "pgdn" => 0x22,
        _ => return None,
    })
}

/// 解析配置中的可选快捷键：空串表示不注册；非法值返回中文错误。
fn parse_optional(field: &str, value: &str) -> Result<Option<ShortcutSpec>, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    match parse_shortcut(trimmed) {
        Some(spec) => Ok(Some(spec)),
        None => Err(format!("{field}快捷键“{value}”不受支持")),
    }
}

/// 应用配置到运行时：校验并重新注册全局热键。由 shared::save_config 在写盘前调用。
pub fn apply_config(cfg: &AppConfig) -> Result<(), String> {
    let open_spec = parse_optional("快速记录", &cfg.global_shortcut)?;
    let toggle_spec = parse_optional("显隐切换", &cfg.toggle_visibility_shortcut)?;
    if let (Some(a), Some(b)) = (open_spec, toggle_spec) {
        if a == b {
            return Err("显隐快捷键不能与快速记录快捷键相同".into());
        }
    }
    let hwnd = host_hwnd();
    if hwnd.is_null() {
        // 宿主窗口尚未建立（如测试环境）：仅做语法校验，启动时再统一注册
        return Ok(());
    }
    register_bindings(hwnd, open_spec, toggle_spec)
}

/// 检查某个快捷键当前是否可用（供设置界面调用）。不改变已注册的全局热键。
pub fn check_shortcut(value: &str) -> Result<(), String> {
    let spec = parse_optional("", value)?.ok_or_else(|| "快捷键不能为空".to_string())?;
    let hwnd = host_hwnd();
    if hwnd.is_null() {
        return Ok(());
    }
    // 与当前已注册项相同视为可用，不重复占坑
    if let Ok(state) = HOST.lock() {
        if state.open_notepad == Some(spec) || state.toggle_visibility == Some(spec) {
            return Ok(());
        }
    }
    unsafe {
        if RegisterHotKey(hwnd, 0, spec.modifiers, spec.vk) == 0 {
            return Err(format!("快捷键 {value} 已被系统或其他应用占用"));
        }
        UnregisterHotKey(hwnd, 0);
    }
    Ok(())
}

/// 重新注册热键：先注销旧的，再注册新的；任一失败时恢复旧绑定并返回错误。
fn register_bindings(
    hwnd: HWND,
    open_spec: Option<ShortcutSpec>,
    toggle_spec: Option<ShortcutSpec>,
) -> Result<(), String> {
    let mut state = HOST.lock().map_err(|_| "宿主状态不可用".to_string())?;
    let old_open = state.open_notepad;
    let old_toggle = state.toggle_visibility;
    if old_open == open_spec && old_toggle == toggle_spec {
        return Ok(());
    }
    unsafe {
        if old_open.is_some() {
            UnregisterHotKey(hwnd, HOTKEY_OPEN_NOTEPAD);
        }
        if old_toggle.is_some() {
            UnregisterHotKey(hwnd, HOTKEY_TOGGLE_VISIBILITY);
        }
    }
    let mut registered_open = false;
    if let Some(spec) = open_spec {
        let ok = unsafe { RegisterHotKey(hwnd, HOTKEY_OPEN_NOTEPAD, spec.modifiers, spec.vk) } != 0;
        if !ok {
            restore_bindings(hwnd, old_open, old_toggle);
            state.open_notepad = old_open;
            state.toggle_visibility = old_toggle;
            return Err("快速记录快捷键注册失败，可能已被系统或其他应用占用".into());
        }
        registered_open = true;
    }
    if let Some(spec) = toggle_spec {
        let ok =
            unsafe { RegisterHotKey(hwnd, HOTKEY_TOGGLE_VISIBILITY, spec.modifiers, spec.vk) } != 0;
        if !ok {
            unsafe {
                if registered_open {
                    UnregisterHotKey(hwnd, HOTKEY_OPEN_NOTEPAD);
                }
            }
            restore_bindings(hwnd, old_open, old_toggle);
            state.open_notepad = old_open;
            state.toggle_visibility = old_toggle;
            return Err("显隐快捷键注册失败，可能已被系统或其他应用占用".into());
        }
    }
    state.open_notepad = open_spec;
    state.toggle_visibility = toggle_spec;
    Ok(())
}

/// 尽力恢复旧的热键绑定
fn restore_bindings(hwnd: HWND, open_spec: Option<ShortcutSpec>, toggle_spec: Option<ShortcutSpec>) {
    unsafe {
        if let Some(spec) = open_spec {
            RegisterHotKey(hwnd, HOTKEY_OPEN_NOTEPAD, spec.modifiers, spec.vk);
        }
        if let Some(spec) = toggle_spec {
            RegisterHotKey(hwnd, HOTKEY_TOGGLE_VISIBILITY, spec.modifiers, spec.vk);
        }
    }
}

/// 单实例互斥：若已有实例则转发参数并返回 true（调用方应退出进程）。
///
/// 时序要点：第一实例在 main 开头就抢先创建互斥体，但宿主窗口要到之后才建立。
/// 第二实例发现互斥体已存在时，先查找宿主窗口；窗口还没出现才短轮询等待，
/// 就绪后立即发送 WM_COPYDATA，避免请求早到丢失；等待有上限，绝不无限阻塞。
/// 互斥体名称在显式设置 FLORAL_NOTEPAPER_CONFIG_DIR 时带配置目录标识，实现隔离验收。
pub fn acquire_single_instance(args: &[String]) -> bool {
    let name = to_wide(&instance_mutex_name());
    let handle: HANDLE = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if !already_exists {
        // 第一实例：持有互斥体句柄直到进程退出（不主动释放）
        if let Ok(mut state) = HOST.lock() {
            state.single_instance_handle = handle as isize;
        }
        return false;
    }
    if !handle.is_null() {
        unsafe {
            CloseHandle(handle);
        }
    }
    forward_to_existing_instance(args);
    true
}

/// 提取命令行中的 Markdown/文本文件参数，并解析为绝对路径。
/// 相对路径按第二实例自身的当前工作目录（cwd）展开，避免与第一实例工作目录不同导致定位错误。
pub fn extract_file_arg(args: &[String]) -> Option<PathBuf> {
    args.iter()
        .find(|arg| {
            let lower = arg.to_lowercase();
            lower.ends_with(".md") || lower.ends_with(".markdown") || lower.ends_with(".txt")
        })
        .map(|arg| absolutize(PathBuf::from(arg)))
}

/// 把路径转换为绝对路径：相对路径基于当前工作目录展开，规范化失败时退回拼接
fn absolutize(path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        return path;
    }
    let base = std::env::current_dir().unwrap_or_default();
    let joined = base.join(&path);
    std::fs::canonicalize(&joined).unwrap_or(joined)
}

/// 查找当前配置目录对应实例的宿主隐藏窗口（类名与标题精确匹配）
fn find_host_window() -> HWND {
    let class_name = to_wide(HOST_CLASS);
    let title = to_wide(&host_window_title());
    unsafe { FindWindowW(class_name.as_ptr(), title.as_ptr()) }
}

/// 取得已就绪的宿主窗口：已存在则立即返回；未就绪才短轮询，最多 READY_TIMEOUT_MS；
/// 超时返回空指针。不再依赖一次性信号量，后续每次启动都能立刻找到宿主。
fn wait_for_host_ready() -> HWND {
    let existing = find_host_window();
    if !existing.is_null() {
        return existing;
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(READY_TIMEOUT_MS);
    while std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(HOST_POLL_INTERVAL_MS));
        let hwnd = find_host_window();
        if !hwnd.is_null() {
            return hwnd;
        }
    }
    std::ptr::null_mut()
}

/// 把新实例的文件参数转发给已运行的宿主窗口，并唤起主窗；发送带超时，不无限阻塞
fn forward_to_existing_instance(args: &[String]) {
    let hwnd = wait_for_host_ready();
    if hwnd.is_null() {
        notify_error(locale::tr(
            "已有花笺实例正在运行，但尚未响应。请稍后重试。",
        ));
        return;
    }
    let payload = extract_file_arg(args)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut wide = to_wide(&payload);
    if wide.is_empty() {
        wide.push(0);
    }
    let cds = COPYDATASTRUCT {
        dwData: COPYDATA_MAGIC,
        cbData: (wide.len() * 2) as u32,
        lpData: wide.as_mut_ptr() as *mut std::ffi::c_void,
    };
    unsafe {
        // 带超时发送：即使第一实例窗口过程卡住，也不会无期限阻塞
        let mut result = 0usize;
        SendMessageTimeoutW(
            hwnd,
            WM_COPYDATA,
            0,
            &cds as *const COPYDATASTRUCT as isize,
            SMTO_ABORTIFHUNG,
            READY_TIMEOUT_MS as u32,
            &mut result,
        );
    }
}

/// 启动宿主：创建隐藏宿主窗口、托盘图标与热键，并按参数打开主窗。
/// 宿主窗口创建失败时返回中文错误，由入口提示并退出，不进入空的空转消息循环。
pub fn init(startup_file: Option<PathBuf>, silent: bool) -> Result<(), String> {
    let hwnd = create_host_window();
    if hwnd.is_null() {
        return Err("创建宿主窗口失败，程序无法继续运行。".into());
    }
    let taskbar_msg = unsafe { RegisterWindowMessageW(to_wide("TaskbarCreated").as_ptr()) };
    if let Ok(mut state) = HOST.lock() {
        state.hwnd = hwnd as isize;
        state.taskbar_created_msg = taskbar_msg;
    }
    add_tray_icon(hwnd);
    let cfg = shared::config();
    if let Err(err) = apply_config(&cfg) {
        eprintln!("[floral-native] {err}");
    }
    if let Some(path) = startup_file {
        // 外部文件冷启动：由 library::open 负责显示主窗并打开该文件，只打开一次
        let main = crate::library::open(None, Some(path));
        if main.is_null() {
            eprintln!("[floral-native] 主窗口创建失败");
        }
    } else if !silent {
        show_main_window();
    }
    Ok(())
}

/// 创建宿主隐藏窗口并注册窗口类
fn create_host_window() -> HWND {
    let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
    let class_name = to_wide(HOST_CLASS);
    let window_name = to_wide(&host_window_title());
    // 宿主类使用嵌入的原版应用图标（大图标 / 小图标各取系统对应尺寸）；
    // 资源未嵌入或加载失败时 load_app_icon 会自动退回系统默认图标
    let hicon = load_app_icon(unsafe { GetSystemMetrics(SM_CXICON) }, unsafe {
        GetSystemMetrics(SM_CYICON)
    });
    let hicon_sm = load_app_icon(unsafe { GetSystemMetrics(SM_CXSMICON) }, unsafe {
        GetSystemMetrics(SM_CYSMICON)
    });
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfnWndProc: Some(host_wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: hicon,
        hCursor: std::ptr::null_mut(),
        hbrBackground: std::ptr::null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: class_name.as_ptr(),
        hIconSm: hicon_sm,
    };
    unsafe {
        RegisterClassExW(&wc);
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            window_name.as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        )
    }
}

/// 宿主窗口过程：处理托盘回调、热键、单实例转发与退出请求
unsafe extern "system" fn host_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let taskbar_msg = HOST.lock().map(|s| s.taskbar_created_msg).unwrap_or(0);
    if taskbar_msg != 0 && msg == taskbar_msg {
        // 资源管理器重启后重新添加托盘图标
        if let Ok(mut state) = HOST.lock() {
            state.tray_added = false;
        }
        add_tray_icon(hwnd);
        return 0;
    }
    match msg {
        m if m == WM_TRAY_CALLBACK => {
            let event = (lparam as u32) & 0xFFFF;
            if event == WM_LBUTTONUP {
                show_main_window();
            } else if event == WM_RBUTTONUP || event == 0x007B {
                // 0x007B = WM_CONTEXTMENU（键盘菜单键）
                show_tray_menu(hwnd);
            }
            0
        }
        WM_HOTKEY => {
            match wparam as i32 {
                HOTKEY_OPEN_NOTEPAD => quick_note(),
                HOTKEY_TOGGLE_VISIBILITY => toggle_visibility(),
                _ => {}
            }
            0
        }
        WM_COPYDATA => {
            // 严格校验转发结构：指针非空、标识匹配、长度为偶数且在合理上限内
            if lparam == 0 {
                return 0;
            }
            let cds = &*(lparam as *const COPYDATASTRUCT);
            let valid = cds.dwData == COPYDATA_MAGIC
                && !cds.lpData.is_null()
                && cds.cbData >= 2
                && cds.cbData <= COPYDATA_MAX_BYTES
                && cds.cbData % 2 == 0;
            if !valid {
                return 0;
            }
            let count = (cds.cbData as usize) / 2;
            let slice = std::slice::from_raw_parts(cds.lpData as *const u16, count);
            let payload = from_wide(slice);
            if payload.is_empty() {
                show_main_window();
            } else {
                // 文件请求只调用一次 library::open(None, Some(path))：
                // 主窗单例内部会创建/唤起并显示窗口，避免先 show_main_window 再 open 造成重复切换
                let main = crate::library::open(None, Some(PathBuf::from(payload)));
                if main.is_null() {
                    eprintln!("[floral-native] 主窗口创建失败");
                }
            }
            1
        }
        m if m == WM_REQUEST_QUIT => {
            run_quit_flow();
            0
        }
        m if m == WM_REQUEST_MIGRATION => {
            run_migration_request();
            0
        }
        m if m == WM_REQUEST_PREPARE_UPDATE => {
            // 复用完整退出流程（逐窗保存确认）：允许则销毁窗口并投递 WM_QUIT 返回 1；
            // 任一窗口否决则中止并返回 0，窗口保持原样
            if run_quit_flow() { 1 } else { 0 }
        }
        WM_DESTROY => {
            remove_tray_icon(hwnd);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 运行消息循环，直到收到退出消息（WM_QUIT 时 GetMessageW 返回 0）
pub fn run_message_loop() {
    let mut msg = MSG::default();
    loop {
        let ret = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if ret <= 0 {
            break;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// 唤起或创建主窗
pub fn show_main_window() {
    let hwnd = crate::library::open(None, None);
    if !hwnd.is_null() {
        unsafe {
            ShowWindow(hwnd, 9); // SW_RESTORE
            SetForegroundWindow(hwnd);
        }
    }
}

/// 打开一张新的快记
fn quick_note() {
    let hwnd = crate::pad::open(None, false);
    if hwnd.is_null() {
        eprintln!("[floral-native] 快记窗口创建失败");
    }
}

/// 显隐切换：若当前有可见窗口则隐藏并记住；否则恢复此前隐藏的窗口
fn toggle_visibility() {
    let visible: Vec<isize> = shared::registered_windows()
        .into_iter()
        .filter(|w| unsafe { IsWindow(*w) != 0 && IsWindowVisible(*w) != 0 })
        .map(|w| w as isize)
        .collect();
    if !visible.is_empty() {
        for raw in &visible {
            unsafe {
                ShowWindow(*raw as HWND, 0); // SW_HIDE
            }
        }
        if let Ok(mut state) = HOST.lock() {
            state.hidden_windows = visible;
        }
        return;
    }
    let to_restore: Vec<isize> = HOST
        .lock()
        .map(|mut s| s.hidden_windows.drain(..).collect())
        .unwrap_or_default();
    let mut last: HWND = std::ptr::null_mut();
    for raw in to_restore {
        let hwnd = raw as HWND;
        if unsafe { IsWindow(hwnd) } != 0 {
            unsafe {
                ShowWindow(hwnd, 9); // SW_RESTORE
            }
            last = hwnd;
        }
    }
    if last.is_null() {
        show_main_window();
    } else {
        unsafe {
            SetForegroundWindow(last);
        }
    }
}

/// 由主窗或托盘请求退出：投递到宿主窗口，在 UI 线程执行完整退出流程
pub fn request_quit() {
    let hwnd = host_hwnd();
    if hwnd.is_null() {
        return;
    }
    unsafe {
        PostMessageW(hwnd, WM_REQUEST_QUIT, 0, 0);
    }
}

/// 由 shared::request_migration 调用：把迁移请求投递给宿主窗口在 UI 主线程处理
pub(crate) fn post_migration_request() -> Result<(), String> {
    let hwnd = host_hwnd();
    if hwnd.is_null() {
        return Err("宿主窗口尚未就绪，暂时无法迁移数据目录".into());
    }
    unsafe {
        PostMessageW(hwnd, WM_REQUEST_MIGRATION, 0, 0);
    }
    Ok(())
}

/// 宿主在 UI 主线程统一处理数据目录迁移请求：
/// 校验目标 → 弹窗确认 → 询问全部窗口 → 销毁窗口 → 迁移并切换配置 → 成功退出 / 失败恢复主窗。
///
/// 关键约束：
/// - 环境变量固定数据目录时拒绝迁移；目标是当前目录或非空目录时拒绝。
/// - 迁移前先销毁所有已注册窗口，确保迁移完成后不存在任何能回写旧配置的窗口。
/// - 迁移成功后不再调用 shared::save_config 或重新打开任何窗口，提示用户重开并退出。
/// - 迁移失败时原数据路径保持有效，重新打开主窗继续使用旧库。
fn run_migration_request() {
    let Some(target) = shared::take_pending_migration() else {
        return;
    };
    // 1. 环境变量固定数据目录时禁止迁移（配置目录固定无妨，数据目录不能动）
    if let Ok(value) = std::env::var("FLORAL_NOTEPAPER_DATA_DIR") {
        if !value.trim().is_empty() {
            notify_info(
                locale::tr("当前通过环境变量 FLORAL_NOTEPAPER_DATA_DIR 固定了数据目录，不支持迁移。"),
                MB_ICONWARNING,
            );
            return;
        }
    }
    let current = shared::store().data_dir().to_path_buf();
    // 规范化后比较是否同一目录
    let same = |a: &std::path::Path, b: &std::path::Path| -> bool {
        match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
            (Ok(x), Ok(y)) => x == y,
            _ => a == b,
        }
    };
    if same(&current, &target) {
        notify_info(locale::tr("所选目录就是当前数据目录，无需迁移。"), MB_ICONWARNING);
        return;
    }
    // 2. 拒绝非空目标：必须不存在，或存在但为空目录
    if target.exists() {
        if !target.is_dir() {
            notify_info(locale::tr("所选目标不是文件夹，请选择其它位置。"), MB_ICONWARNING);
            return;
        }
        let is_empty = std::fs::read_dir(&target)
            .map(|mut it| it.next().is_none())
            .unwrap_or(false);
        if !is_empty {
            notify_info(locale::tr("目标目录非空，为避免覆盖已有文件，请选择一个空目录或新目录。"), MB_ICONWARNING);
            return;
        }
    }
    // 3. 弹窗确认
    let message = locale::tr(
        "确定把花笺数据目录迁移到：\n{}\n\n当前目录：\n{}\n\n迁移会先复制数据再切换配置，期间所有窗口将被关闭。",
    )
    .replacen("{}", &target.display().to_string(), 1)
    .replacen("{}", &current.display().to_string(), 1);
    if !confirm_yes_no(&message, MB_ICONQUESTION) {
        return;
    }
    // 4. 询问全部窗口是否允许退出；任一拒绝则取消迁移
    let windows = shared::registered_windows();
    for hwnd in &windows {
        if unsafe { IsWindow(*hwnd) } != 0
            && unsafe { SendMessageW(*hwnd, shared::WM_QUERY_EXIT, 0, 0) } == 0
        {
            notify_info(locale::tr("有窗口存在未保存的内容或正在处理，迁移已取消。"), MB_ICONWARNING);
            return;
        }
    }
    // 5. 要求全部窗口销毁（销毁过程只写旧目录，迁移尚未开始）
    for hwnd in &windows {
        if unsafe { IsWindow(*hwnd) } != 0 {
            unsafe {
                SendMessageW(*hwnd, shared::WM_FORCE_DESTROY, 0, 0);
            }
        }
    }
    // 6. 最后才迁移并切换配置。此处之后不得再写旧配置
    let store = shared::store();
    match store.migrate_data_to(&target) {
        Ok(_new_store) => {
            // 成功：不更新内存配置、不重新打开窗口，直接提示并退出，避免旧配置回写
            notify_info(
                locale::tr("数据迁移完成。\n\n请重新打开花笺，程序将使用新的数据目录。"),
                MB_ICONINFORMATION,
            );
            let host = host_hwnd();
            if !host.is_null() {
                unsafe {
                    DestroyWindow(host);
                }
            }
            unsafe {
                PostQuitMessage(0);
            }
        }
        Err(err) => {
            // 失败：原目录与配置保持不变，恢复主窗
            notify_info(
                &locale::tr("数据迁移失败：{}\n\n原数据目录仍然有效，已恢复主窗口。").replacen("{}", &err.message, 1),
                MB_ICONWARNING,
            );
            let main = crate::library::open(None, None);
            if !main.is_null() {
                unsafe {
                    ShowWindow(main, 9); // SW_RESTORE
                    SetForegroundWindow(main);
                }
            }
        }
    }
}

pub(crate) fn finish_import(message: &str) {
    unsafe {
        for hwnd in shared::registered_windows() {
            if IsWindow(hwnd) != 0 {
                SendMessageW(hwnd, shared::WM_FORCE_DESTROY, 1, 0);
            }
        }
        DestroyWindow(host_hwnd());
        notify_info(message, MB_ICONINFORMATION);
        PostQuitMessage(0);
    }
}

/// 显示信息提示框（仅 OK 按钮）
fn notify_info(message: &str, icon: u32) {
    let caption = to_wide(locale::tr("花笺"));
    let text = to_wide(message);
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            MB_OK | icon,
        );
    }
}

/// 显示带“是/否”的确认框，只有点击“是”才返回 true
fn confirm_yes_no(message: &str, icon: u32) -> bool {
    let caption = to_wide(locale::tr("花笺"));
    let text = to_wide(message);
    let answer = unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            MB_YESNO | icon,
        )
    };
    answer == IDYES
}

/// 命令行模式 `--prepare-update`：请求同一配置目录下已运行的实例退出。
/// 通过 SendMessageTimeoutW 同步发送 WM_REQUEST_PREPARE_UPDATE，宿主复用 run_quit_flow
/// 做全窗口保存确认，并以 LRESULT 返回 1（允许）/ 0（拒绝）；允许后再等待该宿主进程退出。
/// 返回退出码：0 = 无实例（不启动 GUI）或实例已确认退出并结束；2 = 等待确认或等待进程退出超时；
/// 3 = 实例拒绝退出（窗口有未保存内容或用户取消）；1 = 其他错误。
/// 只发送退出意图，不下载、不运行任何安装程序。
pub fn run_prepare_update_cli(args: &[String]) -> Option<i32> {
    if !args.iter().skip(1).any(|arg| arg == "--prepare-update") {
        return None;
    }
    let timeout_ms = std::env::var("FLORAL_NOTEPAPER_PREPARE_UPDATE_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(PREPARE_UPDATE_TIMEOUT_MS);
    let hwnd = find_host_window();
    if hwnd.is_null() {
        // 没有正在运行的实例：直接返回 0，不启动 GUI
        return Some(0);
    }
    // 发送前取出宿主进程 PID，确认允许后据此等待进程真正退出
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
    }
    // 只等待标准超时（不因目标线程忙就立即返回），让模态保存确认有足够时间完成
    let mut reply: usize = 0;
    let ok = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_REQUEST_PREPARE_UPDATE,
            0,
            0,
            0,
            timeout_ms.min(u32::MAX as u64) as u32,
            &mut reply,
        )
    };
    if ok == 0 {
        // 目标进程已退出也算成功（无实例可退）；否则视为超时
        if find_host_window().is_null() {
            return Some(0);
        }
        return Some(2);
    }
    if reply == 0 {
        return Some(3);
    }
    // 宿主已允许退出并投递了 WM_QUIT：等待其进程结束
    if pid == 0 || pid == std::process::id() {
        return Some(0);
    }
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if process.is_null() {
        // 进程可能已经退出
        return Some(0);
    }
    let wait = unsafe { WaitForSingleObject(process, timeout_ms.min(u32::MAX as u64) as u32) };
    unsafe {
        CloseHandle(process);
    }
    match wait {
        WAIT_OBJECT_0 => Some(0),
        _ => Some(2),
    }
}

/// 退出流程：逐个窗口同步询问是否允许退出，任一拒绝则中止并返回 false；
/// 全部通过后要求销毁全部窗口、销毁宿主并退出消息循环，返回 true。
unsafe fn run_quit_flow() -> bool {
    // 任何调用方（托盘退出、--prepare-update）都逐窗同步询问，任一否决即中止
    let windows = shared::registered_windows();
    for hwnd in &windows {
        if IsWindow(*hwnd) != 0 && SendMessageW(*hwnd, shared::WM_QUERY_EXIT, 0, 0) == 0 {
            return false;
        }
    }
    for hwnd in &windows {
        if IsWindow(*hwnd) != 0 {
            SendMessageW(*hwnd, shared::WM_FORCE_DESTROY, 0, 0);
        }
    }
    let host = host_hwnd();
    if !host.is_null() {
        DestroyWindow(host);
    }
    PostQuitMessage(0);
    true
}

/// 显示托盘右键菜单并处理选择结果
fn show_tray_menu(hwnd: HWND) {
    let cfg = shared::config();
    let menu = unsafe { CreatePopupMenu() };
    if menu.is_null() {
        return;
    }
    let close_checked = if cfg.close_to_tray { MF_CHECKED } else { 0 };
    let autostart_checked = if cfg.autostart { MF_CHECKED } else { 0 };
    unsafe {
        append_menu_item(menu, MF_STRING, CMD_SHOW_MAIN, locale::tr("打开主窗口"));
        append_menu_item(menu, MF_STRING, CMD_QUICK_NOTE, locale::tr("快速记录"));
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        append_menu_item(menu, MF_STRING | close_checked, CMD_TOGGLE_CLOSE_TO_TRAY, locale::tr("关闭到托盘"));
        append_menu_item(menu, MF_STRING | autostart_checked, CMD_TOGGLE_AUTOSTART, locale::tr("开机自启动"));
        let assoc_checked = if is_file_association_registered() { MF_CHECKED } else { 0 };
        append_menu_item(menu, MF_STRING | assoc_checked, CMD_TOGGLE_FILE_ASSOC, locale::tr("加入文件“打开方式”"));
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        // “便签与快捷键”子菜单：全部由宿主直接构建 Win32 弹出菜单
        let sub = build_settings_submenu(&cfg);
        if !sub.is_null() {
            let label = to_wide(locale::tr("便签与快捷键"));
            AppendMenuW(menu, MF_POPUP, sub as usize, label.as_ptr());
        }
        // 语言子菜单：读写 cfg.locale，选中后经 shared::save_config 保存并广播给所有窗口
        let lang_menu = build_language_submenu(&cfg);
        if !lang_menu.is_null() {
            let label = to_wide(locale::tr("语言"));
            AppendMenuW(menu, MF_POPUP, lang_menu as usize, label.as_ptr());
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        append_menu_item(menu, MF_STRING, CMD_QUIT, locale::tr("退出"));
        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            0,
            hwnd,
            std::ptr::null(),
        ) as usize;
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        match cmd {
            CMD_SHOW_MAIN => show_main_window(),
            CMD_QUICK_NOTE => quick_note(),
            CMD_TOGGLE_CLOSE_TO_TRAY => toggle_close_to_tray(),
            CMD_TOGGLE_AUTOSTART => toggle_autostart(),
            CMD_TOGGLE_FILE_ASSOC => toggle_file_association(),
            CMD_QUIT => {
                run_quit_flow();
            }
            c if (CMD_LANG_BASE..CMD_LANG_BASE + LANGS.len()).contains(&c) => {
                switch_language(LANGS[c - CMD_LANG_BASE]);
            }
            _ => handle_settings_command(cmd),
        }
    }
}

/// 构建“便签与快捷键”Win32 弹出子菜单：磁贴/小窗开关、磁贴颜色、显隐快捷键。
/// 返回的 HMENU 由父菜单接管并在 DestroyMenu(父) 时一并销毁。
fn build_settings_submenu(
    cfg: &AppConfig,
) -> windows_sys::Win32::UI::WindowsAndMessaging::HMENU {
    let check = |on: bool| -> u32 { MF_STRING | if on { MF_CHECKED } else { 0 } };
    unsafe {
        let sub = CreatePopupMenu();
        append_menu_item(sub, check(cfg.note_surface_auto_save), CMD_SET_AUTOSAVE_SURFACE, locale::tr("小窗笔记自动保存"));
        append_menu_item(sub, check(cfg.tile_ctrl_close), CMD_SET_TILE_CTRL_CLOSE, locale::tr("Ctrl+右键快速关闭磁贴"));
        append_menu_item(sub, check(cfg.tile_double_click_to_edit), CMD_SET_TILE_DBLCLICK, locale::tr("双击磁贴进入编辑"));
        append_menu_item(sub, check(cfg.tile_save_returns_to_pin), CMD_SET_TILE_SAVE_PIN, locale::tr("保存后回到磁贴"));
        append_menu_item(sub, check(cfg.tile_render_markdown), CMD_SET_TILE_MARKDOWN, locale::tr("磁贴渲染 Markdown"));
        AppendMenuW(sub, MF_SEPARATOR, 0, std::ptr::null());

        // 磁贴颜色子菜单
        let colors = CreatePopupMenu();
        let system_on = cfg.tile_color_mode != "custom";
        append_menu_item(colors, check(system_on), CMD_TILE_COLOR_SYSTEM, locale::tr("跟随主题"));
        AppendMenuW(colors, MF_SEPARATOR, 0, std::ptr::null());
        let current = cfg.tile_color.to_ascii_lowercase();
        for (i, (name, hex)) in TILE_COLOR_PRESETS.iter().enumerate() {
            let on = !system_on && current == hex.to_ascii_lowercase();
            append_menu_item(colors, check(on), CMD_TILE_COLOR_BASE + i, locale::tr(name));
        }
        let colors_label = to_wide(locale::tr("磁贴颜色"));
        AppendMenuW(sub, MF_POPUP, colors as usize, colors_label.as_ptr());

        // 显隐快捷键子菜单
        let toggles = CreatePopupMenu();
        let cur_shortcut = cfg.toggle_visibility_shortcut.clone();
        for (i, (name, value)) in TOGGLE_SHORTCUT_PRESETS.iter().enumerate() {
            let on = cur_shortcut.eq_ignore_ascii_case(value);
            append_menu_item(toggles, check(on), CMD_TOGGLE_SHORTCUT_BASE + i, name);
        }
        AppendMenuW(toggles, MF_SEPARATOR, 0, std::ptr::null());
        let clear_flag = MF_STRING | if cur_shortcut.is_empty() { MF_CHECKED } else { 0 };
        append_menu_item(toggles, clear_flag, CMD_CLEAR_TOGGLE_SHORTCUT, locale::tr("清空（不设置）"));
        let toggles_label = to_wide(locale::tr("显示/隐藏窗口快捷键"));
        AppendMenuW(sub, MF_POPUP, toggles as usize, toggles_label.as_ptr());
        sub
    }
}

/// 构建托盘“语言”子菜单：三项分别对应 zh-CN / zh-HK / en-US，当前 cfg.locale 项打勾。
/// 菜单项名称始终用各语言的自称，便于用户在任意语言下找到自己的语言。
fn build_language_submenu(cfg: &AppConfig) -> windows_sys::Win32::UI::WindowsAndMessaging::HMENU {
    unsafe {
        let lang_menu = CreatePopupMenu();
        if lang_menu.is_null() {
            return lang_menu;
        }
        let current = Lang::from_locale(&cfg.locale);
        for (i, lang) in LANGS.iter().enumerate() {
            let flags = MF_STRING | if *lang == current { MF_CHECKED } else { 0 };
            append_menu_item(lang_menu, flags, CMD_LANG_BASE + i, lang.native_name());
        }
        lang_menu
    }
}

/// 切换界面语言：写入 cfg.locale，保存配置并广播；成功后立即更新本线程语言标志并重绘托盘提示。
fn switch_language(lang: Lang) {
    let mut cfg = shared::config();
    cfg.locale = lang.code().to_string();
    if let Err(err) = shared::save_config(cfg) {
        notify_error(&err);
        return;
    }
    // save_config 已通知所有已注册窗口（WM_CONFIG_CHANGED），各窗口在消息处理里同步语言标志并重绘
    locale::set_language(lang);
    update_tray_tip();
}

/// 刷新托盘图标的提示文字，使语言切换后提示跟随当前语言
fn update_tray_tip() {
    let hwnd = host_hwnd();
    if hwnd.is_null() {
        return;
    }
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_ID;
    nid.uFlags = NIF_TIP;
    let tip = to_wide(locale::tr("花笺"));
    for (i, c) in tip.iter().take(127).enumerate() {
        nid.szTip[i] = *c;
    }
    unsafe {
        Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

/// 处理“便签与快捷键”子菜单返回的命令：修改配置后统一经 shared::save_config 保存并广播。
fn handle_settings_command(cmd: usize) {
    let mut cfg = shared::config();
    match cmd {
        CMD_SET_AUTOSAVE_SURFACE => cfg.note_surface_auto_save = !cfg.note_surface_auto_save,
        CMD_SET_TILE_CTRL_CLOSE => cfg.tile_ctrl_close = !cfg.tile_ctrl_close,
        CMD_SET_TILE_DBLCLICK => cfg.tile_double_click_to_edit = !cfg.tile_double_click_to_edit,
        CMD_SET_TILE_SAVE_PIN => cfg.tile_save_returns_to_pin = !cfg.tile_save_returns_to_pin,
        CMD_SET_TILE_MARKDOWN => cfg.tile_render_markdown = !cfg.tile_render_markdown,
        CMD_TILE_COLOR_SYSTEM => cfg.tile_color_mode = "system".into(),
        CMD_CLEAR_TOGGLE_SHORTCUT => cfg.toggle_visibility_shortcut.clear(),
        c if (CMD_TILE_COLOR_BASE..CMD_TILE_COLOR_BASE + TILE_COLOR_PRESETS.len()).contains(&c) => {
            let (_, hex) = TILE_COLOR_PRESETS[c - CMD_TILE_COLOR_BASE];
            cfg.tile_color_mode = "custom".into();
            cfg.tile_color = hex.to_string();
        }
        c if (CMD_TOGGLE_SHORTCUT_BASE..CMD_TOGGLE_SHORTCUT_BASE + TOGGLE_SHORTCUT_PRESETS.len()).contains(&c) => {
            let (_, value) = TOGGLE_SHORTCUT_PRESETS[c - CMD_TOGGLE_SHORTCUT_BASE];
            cfg.toggle_visibility_shortcut = value.to_string();
        }
        _ => return,
    }
    if let Err(err) = shared::save_config(cfg) {
        notify_error(&err);
    }
}

/// 向弹出菜单追加一项
unsafe fn append_menu_item(menu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU, flags: u32, id: usize, label: &str) {
    let wide = to_wide(label);
    AppendMenuW(menu, flags, id, wide.as_ptr());
}

/// 切换“关闭到托盘”配置
fn toggle_close_to_tray() {
    let mut cfg = shared::config();
    cfg.close_to_tray = !cfg.close_to_tray;
    if let Err(err) = shared::save_config(cfg) {
        notify_error(&err);
    }
}

/// 切换开机自启动：先写注册表，再保存配置
fn toggle_autostart() {
    let mut cfg = shared::config();
    let next = !cfg.autostart;
    if let Err(err) = apply_autostart(next) {
        notify_error(&err);
        return;
    }
    cfg.autostart = next;
    if let Err(err) = shared::save_config(cfg) {
        notify_error(&err);
    }
}

/// 托盘菜单切换“打开方式”注册：只有用户确认后才写注册表；已注册则确认后撤销
fn toggle_file_association() {
    if is_file_association_registered() {
        let caption = to_wide(locale::tr("花笺"));
        let text = to_wide(locale::tr("撤销当前用户的文件“打开方式”注册？\n\n只会移除花笺写入的“打开方式”项，不影响其它程序和默认设置。"));
        let answer = unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                caption.as_ptr(),
                MB_YESNO | MB_ICONQUESTION,
            )
        };
        if answer != IDYES {
            return;
        }
        if let Err(err) = unregister_file_association() {
            notify_error(&err);
        }
        return;
    }
    let caption = to_wide(locale::tr("花笺"));
    let text = to_wide(locale::tr("把“花笺”加入 .md / .markdown / .txt 的右键“打开方式”？\n\n这只写入当前用户自己的注册表项，不会修改默认打开程序。"));
    let answer = unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            MB_YESNO | MB_ICONQUESTION,
        )
    };
    if answer != IDYES {
        return;
    }
    if let Err(err) = register_file_association() {
        notify_error(&err);
    }
}

/// 自启动注册表路径与值名
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "FloralNative";

/// 写入或删除当前用户的开机自启动项（仅在用户明确切换时调用）
pub fn apply_autostart(enabled: bool) -> Result<(), String> {
    if enabled {
        let exe = std::env::current_exe().map_err(|e| format!("无法定位程序路径：{e}"))?;
        let command = format!("\"{}\" --silent", exe.display());
        let mut hkey: HKEY = std::ptr::null_mut();
        let key_wide = to_wide(RUN_KEY);
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                key_wide.as_ptr(),
                0,
                std::ptr::null(),
                0,
                KEY_SET_VALUE,
                std::ptr::null(),
                &mut hkey,
                std::ptr::null_mut(),
            )
        };
        if status != 0 {
            return Err(format!("无法打开开机自启动注册表项（错误码 {status}）"));
        }
        let value_wide = to_wide(RUN_VALUE);
        let cmd_wide = to_wide(&command);
        let bytes = (cmd_wide.len() * 2) as u32;
        let status = unsafe {
            RegSetValueExW(
                hkey,
                value_wide.as_ptr(),
                0,
                REG_SZ,
                cmd_wide.as_ptr() as *const u8,
                bytes,
            )
        };
        unsafe {
            RegCloseKey(hkey);
        }
        if status != 0 {
            return Err(format!("写入开机自启动失败（错误码 {status}）"));
        }
        Ok(())
    } else {
        let mut hkey: HKEY = std::ptr::null_mut();
        let key_wide = to_wide(RUN_KEY);
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                key_wide.as_ptr(),
                0,
                KEY_SET_VALUE,
                &mut hkey,
            )
        };
        if status != 0 {
            return Err(format!("无法打开开机自启动注册表项（错误码 {status}）"));
        }
        let value_wide = to_wide(RUN_VALUE);
        let status = unsafe { RegDeleteValueW(hkey, value_wide.as_ptr()) };
        unsafe {
            RegCloseKey(hkey);
        }
        // 2 = ERROR_FILE_NOT_FOUND：本来就没有自启动项，视为成功
        if status != 0 && status != 2 {
            return Err(format!("移除开机自启动失败（错误码 {status}）"));
        }
        Ok(())
    }
}

/// 查询当前用户是否启用了本程序的开机自启动（只读，不修改注册表）
pub fn autostart_registered() -> bool {
    let mut hkey: HKEY = std::ptr::null_mut();
    let key_wide = to_wide(RUN_KEY);
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            key_wide.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        )
    };
    if status != 0 {
        return false;
    }
    let value_wide = to_wide(RUN_VALUE);
    let mut kind = 0u32;
    let mut size = 0u32;
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            value_wide.as_ptr(),
            std::ptr::null(),
            &mut kind,
            std::ptr::null_mut(),
            &mut size,
        )
    };
    unsafe {
        RegCloseKey(hkey);
    }
    status == 0 && size > 0
}

/// 添加托盘图标
fn add_tray_icon(hwnd: HWND) {
    let already = HOST.lock().map(|s| s.tray_added).unwrap_or(false);
    if already {
        return;
    }
    // 托盘图标按系统小图标尺寸从嵌入资源加载，缺失时自动退回系统默认图标
    let icon_width = unsafe { GetSystemMetrics(SM_CXSMICON) };
    let icon_height = unsafe { GetSystemMetrics(SM_CYSMICON) };
    let icon = load_app_icon(icon_width, icon_height);
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_ID;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY_CALLBACK;
    nid.hIcon = icon;
    let tip = to_wide(locale::tr("花笺"));
    for (i, c) in tip.iter().take(127).enumerate() {
        nid.szTip[i] = *c;
    }
    let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) };
    if ok != 0 {
        if let Ok(mut state) = HOST.lock() {
            state.tray_added = true;
        }
    }
}

/// 移除托盘图标
fn remove_tray_icon(hwnd: HWND) {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_ID;
    unsafe {
        Shell_NotifyIconW(NIM_DELETE, &nid);
    }
    if let Ok(mut state) = HOST.lock() {
        state.tray_added = false;
    }
}

/// 加载嵌入 exe 的原版应用图标（资源 ID 必须与 build.rs 的 APP_ICON_ID 一致），
/// 由系统从多尺寸 ICO 中挑选最匹配 `width`×`height` 的图像。
/// 使用 LR_SHARED 让系统缓存并共享图标句柄：同一资源重复加载不会累积句柄，
/// 也不需要（且不能）由调用方 DestroyIcon，与退回的系统默认图标语义一致。
/// 资源未嵌入（无 Windows SDK 构建）或加载失败时退回系统默认应用图标，保持降级可用。
fn load_app_icon(width: i32, height: i32) -> HICON {
    let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
    // MAKEINTRESOURCEW(APP_ICON_ID)：整数资源 ID 转为指针（高位为 0 的伪指针）
    let resource_name = APP_ICON_ID as usize as *const u16;
    let loaded = unsafe {
        LoadImageW(
            hinstance,
            resource_name,
            IMAGE_ICON,
            width,
            height,
            LR_DEFAULTCOLOR | LR_SHARED,
        )
    };
    if !loaded.is_null() {
        return loaded as HICON;
    }
    unsafe { LoadIconW(std::ptr::null_mut(), IDI_APPLICATION) }
}

/// 以警告框显示宿主层的错误
fn notify_error(message: &str) {
    let caption = to_wide(locale::tr("花笺"));
    let text = to_wide(message);
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            MB_OK | MB_ICONWARNING,
        );
    }
}

// ==================== 可选文件关联（仅当前用户“打开方式”，绝不改默认程序） ====================
//
// 设计约束：
// 1. 只在显式用户操作（命令行参数或托盘菜单确认）时写入 HKCU，启动阶段绝不自动注册。
// 2. 只写本程序自己的注册表项（ProgId `FloralNative.MarkdownFile` 与
//    `HKCU\Software\FloralNative`），以及在 `.md/.markdown/.txt` 的
//    `OpenWithProgids` 下追加我们的值名；绝不写入扩展名默认值、绝不碰
//    `HKLM`、`HKCR` 或原版 `floral-notepaper` 的任何注册项。
// 3. 支持撤销：删除我们写入的全部值名与自建键，不删除系统或他人创建的外层键。
// 4. 不设置默认程序：Windows 10/11 不允许程序自行设置默认，由用户在“打开方式”中选择。

/// 文件关联使用的 ProgId（唯一标识本程序的 Markdown 文档类型）
const FILE_ASSOC_PROGID: &str = "FloralNative.MarkdownFile";
/// 本程序在 RegisteredApplications 下的值名
const FILE_ASSOC_APP_NAME: &str = "FloralNative";
/// 本程序自有能力键路径（位于 HKCU\Software 下，归本程序所有）
const FILE_ASSOC_CAPABILITIES_KEY: &str = r"Software\FloralNative\Capabilities";
/// 支持的扩展名列表
const FILE_ASSOC_EXTENSIONS: [&str; 3] = [".md", ".markdown", ".txt"];
/// 注册表访问权限：读、写、创建子键
const KEY_FILE_ASSOC: u32 = 0x0002 | 0x0004 | 0x0001; // KEY_SET_VALUE | KEY_CREATE_SUB_KEY | KEY_QUERY_VALUE

/// 在指定 HKCU 子键下创建或打开键（REG_OPTION_NON_VOLATILE）
fn reg_create_subkey(subkey: &str, access: u32) -> Result<HKEY, String> {
    let wide = to_wide(subkey);
    let mut hkey: HKEY = std::ptr::null_mut();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            wide.as_ptr(),
            0,
            std::ptr::null(),
            0,
            access,
            std::ptr::null(),
            &mut hkey,
            std::ptr::null_mut(),
        )
    };
    if status != 0 {
        return Err(format!("无法打开注册表项 HKCU\\{subkey}（错误码 {status}）"));
    }
    Ok(hkey)
}

/// 打开已存在的 HKCU 子键（不存在返回 None，不创建）
fn reg_open_subkey(subkey: &str, access: u32) -> Option<HKEY> {
    let wide = to_wide(subkey);
    let mut hkey: HKEY = std::ptr::null_mut();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            wide.as_ptr(),
            0,
            access,
            &mut hkey,
        )
    };
    if status != 0 {
        None
    } else {
        Some(hkey)
    }
}

/// 向已打开的键写入字符串值（REG_SZ，含结尾 0）
fn reg_write_sz(hkey: HKEY, name: &str, value: &str) -> Result<(), String> {
    let name_wide = to_wide(name);
    let value_wide = to_wide(value);
    let bytes = (value_wide.len() * 2) as u32;
    let status = unsafe {
        RegSetValueExW(
            hkey,
            name_wide.as_ptr(),
            0,
            REG_SZ,
            value_wide.as_ptr() as *const u8,
            bytes,
        )
    };
    if status != 0 {
        return Err(format!("写入注册表值 {name} 失败（错误码 {status}）"));
    }
    Ok(())
}

/// 向已打开的键写入空值（REG_NONE），用于 OpenWithProgids 的 ProgId 标记
fn reg_write_empty(hkey: HKEY, name: &str) -> Result<(), String> {
    let name_wide = to_wide(name);
    let status = unsafe { RegSetValueExW(hkey, name_wide.as_ptr(), 0, 0, std::ptr::null(), 0) };
    if status != 0 {
        return Err(format!("写入注册表值 {name} 失败（错误码 {status}）"));
    }
    Ok(())
}

/// 删除键下的某个值（值不存在视为成功）
fn reg_delete_named_value(hkey: HKEY, name: &str) {
    let name_wide = to_wide(name);
    unsafe {
        RegDeleteValueW(hkey, name_wide.as_ptr());
    }
}

/// 在 HKCU 下递归删除仅属于本程序的自建键；键不存在视为成功
fn reg_delete_own_key(subkey: &str) -> Result<(), String> {
    let wide = to_wide(subkey);
    let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide.as_ptr()) };
    // 2 = ERROR_FILE_NOT_FOUND：本就没有该键
    if status != 0 && status != 2 {
        return Err(format!("删除注册表项 HKCU\\{subkey} 失败（错误码 {status}）"));
    }
    Ok(())
}

/// 查询某个扩展名的 OpenWithProgids 下是否已注册本程序
fn is_ext_open_with_registered(hkey_name: &str) -> bool {
    let Some(key) = reg_open_subkey(hkey_name, 0x0001) else {
        return false; // KEY_QUERY_VALUE
    };
    let name_wide = to_wide(FILE_ASSOC_PROGID);
    let mut size: u32 = 0;
    let status = unsafe {
        RegQueryValueExW(
            key,
            name_wide.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        )
    };
    unsafe {
        RegCloseKey(key);
    }
    status == 0
}

/// 判断当前用户是否已注册“打开方式”（以 `.md` 的 OpenWithProgids 为准）
pub fn is_file_association_registered() -> bool {
    is_ext_open_with_registered(r"Software\Classes\.md\OpenWithProgids")
}

/// 注册当前用户的“打开方式”（显式用户操作才会调用）：
/// 写入 ProgId、命令行、图标、RegisteredApplications 能力项以及各扩展名的 OpenWithProgids。
/// 不修改任何扩展名的默认值，不改变现有默认程序。
pub fn register_file_association() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法定位程序路径：{e}"))?;
    let exe_path = exe.to_string_lossy().to_string();
    let open_command = format!("\"{}\" \"%1\"", exe_path);
    let icon = format!("\"{}\",0", exe_path);

    // 1. ProgId 主键：默认值为显示名称，附带 open 命令与图标
    let progid_key = format!(r"Software\Classes\{FILE_ASSOC_PROGID}");
    let root = reg_create_subkey(&progid_key, KEY_FILE_ASSOC)?;
    let result = (|| -> Result<(), String> {
        reg_write_sz(root, "", "花笺 Markdown 文档")?;
        let shell = reg_create_subkey(&format!(r"{progid_key}\shell\open\command"), KEY_FILE_ASSOC)?;
        let r = reg_write_sz(shell, "", &open_command);
        unsafe { RegCloseKey(shell) };
        r?;
        let dicon = reg_create_subkey(&format!(r"{progid_key}\DefaultIcon"), KEY_FILE_ASSOC)?;
        let r = reg_write_sz(dicon, "", &icon);
        unsafe { RegCloseKey(dicon) };
        r?;
        let types = reg_create_subkey(&format!(r"{progid_key}\SupportedTypes"), KEY_FILE_ASSOC)?;
        let mut r = Ok(());
        for ext in FILE_ASSOC_EXTENSIONS {
            if let Err(e) = reg_write_empty(types, ext) {
                r = Err(e);
                break;
            }
        }
        unsafe { RegCloseKey(types) };
        r
    })();
    unsafe { RegCloseKey(root) };
    result?;

    // 2. 每个扩展名的 OpenWithProgids：只追加我们的值名，不碰默认值
    for ext in FILE_ASSOC_EXTENSIONS {
        let path = format!(r"Software\Classes\{ext}\OpenWithProgids");
        let key = reg_create_subkey(&path, KEY_FILE_ASSOC)?;
        let r = reg_write_empty(key, FILE_ASSOC_PROGID);
        unsafe { RegCloseKey(key) };
        r?;
    }

    // 3. 能力项与 RegisteredApplications（仅本程序自有键）
    let caps = reg_create_subkey(FILE_ASSOC_CAPABILITIES_KEY, KEY_FILE_ASSOC)?;
    let result = (|| -> Result<(), String> {
        reg_write_sz(caps, "ApplicationName", "花笺")?;
        reg_write_sz(caps, "ApplicationDescription", "花笺 Markdown 笔记")?;
        let fa = reg_create_subkey(
            &format!(r"{FILE_ASSOC_CAPABILITIES_KEY}\FileAssociations"),
            KEY_FILE_ASSOC,
        )?;
        let mut r = Ok(());
        for ext in FILE_ASSOC_EXTENSIONS {
            if let Err(e) = reg_write_sz(fa, ext, FILE_ASSOC_PROGID) {
                r = Err(e);
                break;
            }
        }
        unsafe { RegCloseKey(fa) };
        r
    })();
    unsafe { RegCloseKey(caps) };
    result?;

    let reg_apps = reg_create_subkey(r"Software\RegisteredApplications", KEY_FILE_ASSOC)?;
    let r = reg_write_sz(
        reg_apps,
        FILE_ASSOC_APP_NAME,
        FILE_ASSOC_CAPABILITIES_KEY,
    );
    unsafe { RegCloseKey(reg_apps) };
    r
}

/// 撤销当前用户的“打开方式”注册：仅删除本程序写入的值名与自建键，不影响其它程序或默认设置。
pub fn unregister_file_association() -> Result<(), String> {
    // 1. 移除各扩展名 OpenWithProgids 下我们的值名（外层键不动）
    for ext in FILE_ASSOC_EXTENSIONS {
        let path = format!(r"Software\Classes\{ext}\OpenWithProgids");
        if let Some(key) = reg_open_subkey(&path, 0x0002) {
            reg_delete_named_value(key, FILE_ASSOC_PROGID);
            unsafe { RegCloseKey(key) };
        }
    }
    // 2. 删除自建 ProgId 键
    reg_delete_own_key(&format!(r"Software\Classes\{FILE_ASSOC_PROGID}"))?;
    // 3. 删除 RegisteredApplications 中的本程序值
    if let Some(key) = reg_open_subkey(r"Software\RegisteredApplications", 0x0002) {
        reg_delete_named_value(key, FILE_ASSOC_APP_NAME);
        unsafe { RegCloseKey(key) };
    }
    // 4. 删除本程序自有的能力键
    reg_delete_own_key(r"Software\FloralNative")?;
    Ok(())
}

/// 命令行模式：处理文件关联的显式注册/撤销/查询，返回退出码；不匹配则返回 None 继续正常启动。
/// 用法：
/// - `--register-file-assoc`：注册当前用户“打开方式”（不改变默认程序）
/// - `--unregister-file-assoc`：撤销注册
/// - `--file-assoc-status`：仅查询当前状态
pub fn run_file_assoc_cli(args: &[String]) -> Option<i32> {
    let mode = args.iter().skip(1).find_map(|arg| match arg.as_str() {
        "--register-file-assoc" => Some("register"),
        "--unregister-file-assoc" => Some("unregister"),
        "--file-assoc-status" => Some("status"),
        _ => None,
    })?;
    let (caption, text, code) = match mode {
        "register" => match register_file_association() {
            Ok(()) => (
                locale::tr("花笺"),
                locale::tr("已为当前用户注册“打开方式”：在 .md / .markdown / .txt 文件的右键“打开方式”中选择“花笺 Markdown 文档”即可。\n\n不会修改任何文件的默认打开程序。").to_string(),
                0,
            ),
            Err(e) => (locale::tr("花笺 · 注册失败"), e, 1),
        },
        "unregister" => match unregister_file_association() {
            Ok(()) => (
                locale::tr("花笺"),
                locale::tr("已撤销当前用户的“打开方式”注册，其它程序与默认设置未受影响。").to_string(),
                0,
            ),
            Err(e) => (locale::tr("花笺 · 撤销失败"), e, 1),
        },
        _ => {
            let state = if is_file_association_registered() {
                locale::tr("已注册当前用户的“打开方式”。")
            } else {
                locale::tr("尚未注册“打开方式”。")
            };
            (locale::tr("花笺"), state.to_string(), 0)
        }
    };
    let caption_wide = to_wide(caption);
    let text_wide = to_wide(&text);
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text_wide.as_ptr(),
            caption_wide.as_ptr(),
            MB_OK | MB_ICONINFORMATION,
        );
    }
    Some(code)
}
