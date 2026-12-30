//! 共享调度层：进程内存储单例、配置快照、窗口注册与跨窗变更消息。
//!
//! 约定：所有函数都在 UI 线程调用；任何锁都不会跨过 Win32 调用持有，
//! 以免窗口过程同步重入时发生死锁或 RefCell 重借冲突。
//!
//! 消息号：
//! - `WM_APP + 10`：笔记/列表变更，wParam 为本接收者独立 token，用 `take_change` 取出变更 ID
//! - `WM_APP + 11`：配置变更，无参数
//! - `WM_APP + 12`：宿主退出前询问，返回 1 允许、0 阻止
//! - `WM_APP + 13`：宿主要求窗口销毁

#![allow(dead_code)]

use crate::storage::{AppConfig, NoteStore};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

/// 笔记变更通知（wParam = 接收者独立 token）
pub const WM_CHANGED: u32 = WM_APP + 10;
/// 配置变更通知
pub const WM_CONFIG_CHANGED: u32 = WM_APP + 11;
/// 退出前询问（返回 1 允许，0 阻止）
pub const WM_QUERY_EXIT: u32 = WM_APP + 12;
/// 退出流程通过后要求销毁窗口
pub const WM_FORCE_DESTROY: u32 = WM_APP + 13;

/// 进程内唯一存储实例
static STORE: OnceLock<NoteStore> = OnceLock::new();
/// 内存配置快照（读写都持有短锁，不跨 Win32 调用）
static CONFIG: OnceLock<Mutex<AppConfig>> = OnceLock::new();
/// 已注册的顶级窗口（存 isize 以便跨线程共享）
static WINDOWS: Mutex<Vec<isize>> = Mutex::new(Vec::new());
/// 待取走的变更：token -> (目标窗口, 变更 ID)
static PENDING_CHANGES: Mutex<Option<HashMap<usize, (isize, String)>>> = Mutex::new(None);
/// 下一个 token
static NEXT_TOKEN: AtomicUsize = AtomicUsize::new(1);

/// 进程启动时显式初始化共享层：解析存储目录并加载配置。
///
/// 关键约束：存储或配置初始化失败时不回退到临时库、也不替换为默认配置，
/// 直接返回中文错误，由入口提示用户并退出，避免把空库误认成用户数据、
/// 或把损坏的 config.json 覆盖掉。
pub fn init() -> Result<(), String> {
    let store = crate::storage::default_store().map_err(|err| {
        format!(
            "无法打开笔记数据目录（{}）：{}\n为避免误写数据，程序将退出。",
            err.code, err.message
        )
    })?;
    let cfg = store.load_config().map_err(|err| {
        format!(
            "读取配置文件失败（{}）：{}\n原配置文件已保留，程序将退出，不会用默认配置覆盖。",
            err.code, err.message
        )
    })?;
    let _ = STORE.set(store);
    let _ = CONFIG.set(Mutex::new(cfg));
    Ok(())
}

/// 取得进程内唯一存储。必须在 `init()` 成功之后调用。
pub fn store() -> &'static NoteStore {
    STORE
        .get()
        .expect("共享存储尚未初始化：入口必须先调用 shared::init()")
}

/// 返回内存中的配置快照副本。必须在 `init()` 成功之后调用。
pub fn config() -> AppConfig {
    CONFIG
        .get()
        .expect("共享配置尚未初始化：入口必须先调用 shared::init()")
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
}

/// 排版线程和窗口共享同一份字体配置。只复制引用，调用 GDI 前已释放配置锁。
pub fn fonts() -> std::sync::Arc<crate::storage::FontFamilies> {
    let Some(config) = CONFIG.get() else {
        // 无窗口排版测试不初始化存储。
        return Default::default();
    };
    config.lock().unwrap_or_else(|err| err.into_inner()).fonts.clone()
}

pub fn paragraph_gap() -> u32 {
    CONFIG.get().map_or(10, |config| {
        config.lock().unwrap_or_else(|err| err.into_inner()).paragraph_gap.min(32)
    })
}

/// 注册一个顶级窗口。重复注册会被忽略。
pub fn register(hwnd: HWND) {
    let raw = hwnd as isize;
    if let Ok(mut windows) = WINDOWS.lock() {
        if !windows.contains(&raw) {
            windows.push(raw);
        }
    }
}

/// 注销窗口并清理它的待处理 token。
pub fn unregister(hwnd: HWND) {
    let raw = hwnd as isize;
    if let Ok(mut windows) = WINDOWS.lock() {
        windows.retain(|w| *w != raw);
    }
    if let Ok(mut guard) = PENDING_CHANGES.lock() {
        if let Some(map) = guard.as_mut() {
            map.retain(|_, (target, _)| *target != raw);
        }
    }
}

/// 笔记成功写库后调用。`id` 为空串表示列表整体变化。
pub fn changed(source: HWND, id: &str) {
    let targets: Vec<HWND> = match WINDOWS.lock() {
        Ok(windows) => windows
            .iter()
            .map(|raw| *raw as HWND)
            .filter(|hwnd| *hwnd != source)
            .collect(),
        Err(_) => return,
    };
    for target in targets {
        let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut guard) = PENDING_CHANGES.lock() {
            guard
                .get_or_insert_with(HashMap::new)
                .insert(token, (target as isize, id.to_string()));
        }
        // 只登记与目标匹配的 token，接收方保证自己只取自己的 wParam
        unsafe {
            PostMessageW(target, WM_CHANGED, token, 0);
        }
    }
}

/// 接收方处理 `WM_CHANGED` 时用 wParam 取出变更 ID。
pub fn take_change(token: usize) -> Option<String> {
    let mut guard = PENDING_CHANGES.lock().ok()?;
    let map = guard.as_mut()?;
    map.remove(&token).map(|(_, id)| id)
}

/// 向所有已注册窗口广播配置变更通知。
pub fn notify_config_changed() {
    let targets: Vec<HWND> = match WINDOWS.lock() {
        Ok(windows) => windows.iter().map(|raw| *raw as HWND).collect(),
        Err(_) => return,
    };
    for target in targets {
        unsafe {
            PostMessageW(target, WM_CONFIG_CHANGED, 0, 0);
        }
    }
}

/// 保存配置并应用到运行时（热键重新注册等）。冲突或失败时返回中文错误，内存快照保持不变。
pub fn save_config(cfg: AppConfig) -> Result<(), String> {
    // 记录旧配置：写盘失败时据此把热键恢复原状
    let previous = config();
    // 先校验并应用热键（含格式、重复与占用检查），失败不改任何状态
    crate::host::apply_config(&cfg)?;
    let saved = match store().save_config(cfg) {
        Ok(saved) => saved,
        Err(err) => {
            // 磁盘写入失败：回滚运行时热键绑定到旧配置
            let _ = crate::host::apply_config(&previous);
            return Err(format!("保存配置失败：{}", err.message));
        }
    };
    if let Some(cell) = CONFIG.get() {
        match cell.lock() {
            Ok(mut guard) => *guard = saved,
            Err(poisoned) => *poisoned.into_inner() = saved,
        }
    }
    notify_config_changed();
    Ok(())
}

/// 查询当前已注册窗口快照（供宿主退出流程使用）。
pub fn registered_windows() -> Vec<HWND> {
    match WINDOWS.lock() {
        Ok(windows) => windows.iter().map(|raw| *raw as HWND).collect(),
        Err(_) => Vec::new(),
    }
}

/// 由主窗在关闭且不留托盘时请求退出：把退出流程投递给宿主窗口在 UI 线程执行。
pub fn quit() {
    crate::host::request_quit();
}

/// 待处理的数据目录迁移请求（目标路径）。仅由宿主在 UI 线程取走处理。
static PENDING_MIGRATION: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);

/// 请求把当前数据目录迁移到 `path`。本函数只做投递，不直接触碰文件或注册表；
/// 真正的确认、关闭窗口、迁移与切换全部由宿主在 UI 主线程统一执行。
pub fn request_migration(path: std::path::PathBuf) -> Result<(), String> {
    if let Ok(mut guard) = PENDING_MIGRATION.lock() {
        *guard = Some(path);
    }
    crate::host::post_migration_request()
}

/// 宿主处理迁移请求时取走待迁移的目标路径。
pub(crate) fn take_pending_migration() -> Option<std::path::PathBuf> {
    PENDING_MIGRATION.lock().ok().and_then(|mut guard| guard.take())
}
