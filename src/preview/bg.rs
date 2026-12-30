//! 预览的后台排版：单工作线程、按窗口合并更新、仅最新代次生效。
//!
//! 设计约束：
//! - 全进程只有一个工作线程，串行执行大文档/多图排版，避免并发抢占 UI 与内存；
//! - 每个预览窗口在待办队列中最多保留一个任务（新任务覆盖旧任务），结果也只保留最新一份；
//! - 工作线程不读写任何窗口状态，也不向预览窗口发送裸指针消息：完成后只向一个
//!   进程级常驻的消息窗口投递 `WM_APP + 52`（wParam 为窗口令牌），由 UI 线程自行取结果；
//! - 窗口销毁时注销令牌，之后工作线程产生的结果会直接在工作线程释放 GDI，不再投递。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, PostMessageW, RegisterClassExW, HWND_MESSAGE, WM_APP,
    WNDCLASSEXW,
};

use super::block;
use super::layout::{self, Doc, LayoutParams, Theme};

/// 通知 UI 线程“后台排版已完成”的内部消息（wParam 为窗口令牌，lParam 为 0）。
const WM_PREVIEW_LAYOUT_DONE: u32 = WM_APP + 52;

/// 通知窗口类名。
const NOTIFY_CLASS: &str = "FloralNativePreviewNotify";

/// 包装 `Doc` 以便跨线程移交。`Doc` 内的 GDI 句柄是进程级内核对象；
/// 工作线程构建完成后不再访问它，经互斥锁移交 UI 线程后由 UI 线程独占使用与释放。
struct SendDoc(Doc);
unsafe impl Send for SendDoc {}

/// 一次后台排版任务的完整输入（全部为拥有所有权的数据，不借用窗口状态）。
struct Job {
    tile: bool,
    token: usize,
    generation: u64,
    text: String,
    base_dir: PathBuf,
    font_size: u32,
    paragraph_gap: u32,
    dark: bool,
    allow_html: bool,
    scale: f32,
    width: i32,
}

/// 已完成、等待 UI 线程取走的结果。
struct ResultEntry {
    generation: u64,
    doc: SendDoc,
}

/// 完成排版后分派到相应视图。磁贴不使用预览子窗口的 GWLP_USERDATA。
#[derive(Clone, Copy)]
pub enum Owner {
    Preview(isize),
    Tile(isize),
}

/// 全局共享状态（由互斥锁保护，工作线程与 UI 线程只在此交换数据）。
struct Shared {
    /// 已注册的预览窗口：令牌 -> HWND 数值。
    owners: HashMap<usize, Owner>,
    /// 每个窗口待排版的最新任务（新任务覆盖旧任务）。
    pending: HashMap<usize, Job>,
    /// 每个窗口尚未被 UI 取走的最新结果。
    results: HashMap<usize, ResultEntry>,
}

/// 全局工作线程与共享状态。
struct Global {
    shared: Mutex<Shared>,
    cv: Condvar,
}

static GLOBAL: OnceLock<Global> = OnceLock::new();
/// 进程级通知窗口句柄（数值形式，0 表示尚未创建）。
static NOTIFY_HWND: AtomicIsize = AtomicIsize::new(0);
/// 下一个窗口令牌（只增不复用）。
static NEXT_TOKEN: AtomicUsize = AtomicUsize::new(1);
/// 工作线程是否已成功启动。
static WORKER_STARTED: AtomicBool = AtomicBool::new(false);

/// 取得全局状态。
fn global() -> &'static Global {
    GLOBAL.get_or_init(|| Global {
        shared: Mutex::new(Shared {
            owners: HashMap::new(),
            pending: HashMap::new(),
            results: HashMap::new(),
        }),
        cv: Condvar::new(),
    })
}

/// 启动单工作线程（只启动一次）；失败返回 false，调用方退回同步排版。
fn ensure_worker() -> bool {
    if WORKER_STARTED.load(Ordering::Acquire) {
        return true;
    }
    let g = global();
    let spawned = std::thread::Builder::new()
        .name("floral-preview-layout".to_string())
        .spawn(move || worker_loop(g))
        .is_ok();
    if spawned {
        WORKER_STARTED.store(true, Ordering::Release);
    }
    spawned
}

/// 工作线程主循环：取最新任务 -> 排版 -> 存结果 -> 投递整数通知。
fn worker_loop(g: &'static Global) {
    loop {
        // 等待并取走任一窗口的最新待办任务（每个窗口最多一个，旧任务已被覆盖）
        let job = {
            let mut s = g.shared.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                let token = s.pending.keys().next().copied();
                if let Some(token) = token {
                    if let Some(job) = s.pending.remove(&token) {
                        break job;
                    }
                }
                s = g.cv.wait(s).unwrap_or_else(|e| e.into_inner());
            }
        };
        // 排版期间不持有任何锁，UI 线程可继续提交更新任务
        let doc = run_job(&job);
        // 存结果：窗口已销毁则直接在工作线程释放；替换掉的旧结果也在此释放
        let (notify, stale_doc) = {
            let mut s = g.shared.lock().unwrap_or_else(|e| e.into_inner());
            if !s.owners.contains_key(&job.token) {
                (0isize, Some(SendDoc(doc)))
            } else {
                let old = s.results.insert(
                    job.token,
                    ResultEntry {
                        generation: job.generation,
                        doc: SendDoc(doc),
                    },
                );
                (NOTIFY_HWND.load(Ordering::Acquire), old.map(|e| e.doc))
            }
        };
        if let Some(mut old) = stale_doc {
            old.0.dispose();
        }
        // 只向进程级常驻通知窗口投递整数消息，不触碰任何窗口状态或裸指针
        if notify != 0 {
            unsafe {
                let _ = PostMessageW(notify as HWND, WM_PREVIEW_LAYOUT_DONE, job.token, 0);
            }
        }
    }
}

/// 在工作线程上执行一次完整排版（解析 + 布局，与 UI 线程同步路径完全一致）。
fn run_job(job: &Job) -> Doc {
    let blocks = block::parse_markdown(&job.text, job.allow_html);
    let theme = Theme::for_dark(job.dark);
    let params = LayoutParams {
        source: &job.text,
        blocks: &blocks,
        theme: &theme,
        font_size: job.font_size,
        paragraph_gap: job.paragraph_gap,
        scale: job.scale,
        width: job.width,
        base_dir: &job.base_dir,
        tile: job.tile,
    };
    layout::layout_document(&params)
}

// ---------------------------------------------------------------------------
// 通知窗口（UI 线程，进程生命周期常驻，不随预览窗口销毁，因此句柄不会失效或被复用）
// ---------------------------------------------------------------------------

/// 通知窗口过程：只处理后台排版完成消息。
unsafe extern "system" fn notify_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_PREVIEW_LAYOUT_DONE {
        super::window::on_layout_done(wparam);
        return 1;
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// 确保通知窗口已创建（必须在 UI 线程调用）；失败返回 false，调用方退回同步排版。
fn ensure_notify_window() -> bool {
    if NOTIFY_HWND.load(Ordering::Acquire) != 0 {
        return true;
    }
    unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let class_name = super::window::wide(NOTIFY_CLASS);
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(notify_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            std::ptr::null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return false;
        }
        NOTIFY_HWND.store(hwnd as isize, Ordering::Release);
    }
    true
}

// ---------------------------------------------------------------------------
// 供 doc.rs / window.rs 调用的接口（均在 UI 线程调用）
// ---------------------------------------------------------------------------

/// 为预览窗口注册后台排版令牌并启动工作线程；失败返回 0（表示只走同步排版）。
pub fn register(owner: Owner) -> usize {
    if !ensure_worker() {
        return 0;
    }
    let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
    let mut s = global().shared.lock().unwrap_or_else(|e| e.into_inner());
    s.owners.insert(token, owner);
    token
}

/// 注销窗口令牌：移除待办任务与尚未取走的结果，返回结果供 UI 线程释放 GDI。
///
/// 正在工作线程上执行的任务无法中断；它完成后会发现令牌已注销并在工作线程自行释放。
pub fn unregister(token: usize) -> Option<Doc> {
    if token == 0 {
        return None;
    }
    let mut s = global().shared.lock().unwrap_or_else(|e| e.into_inner());
    s.owners.remove(&token);
    s.pending.remove(&token);
    s.results.remove(&token).map(|e| e.doc.0)
}

/// 取消该窗口尚未执行的任务与尚未取走的结果（用于同步排版追上最新输入后清理旧任务）。
pub fn cancel(token: usize) -> Option<Doc> {
    if token == 0 {
        return None;
    }
    let mut s = global().shared.lock().unwrap_or_else(|e| e.into_inner());
    s.pending.remove(&token);
    s.results.remove(&token).map(|e| e.doc.0)
}

/// 提交一次后台排版任务；同一窗口已有待办任务时直接覆盖（只保留最新一代）。
/// 返回 false 表示未提交（调用方应退回同步排版）。
#[allow(clippy::too_many_arguments)]
pub fn submit(
    token: usize,
    generation: u64,
    text: &str,
    base_dir: &std::path::Path,
    font_size: u32,
    paragraph_gap: u32,
    dark: bool,
    allow_html: bool,
    scale: f32,
    width: i32,
) -> bool {
    if token == 0 || !ensure_worker() || !ensure_notify_window() {
        return false;
    }
    let Some(owner) = owner(token) else { return false; };
    let job = Job {
        tile: matches!(owner, Owner::Tile(_)),
        token,
        generation,
        text: text.to_string(),
        base_dir: base_dir.to_path_buf(),
        font_size,
        paragraph_gap,
        dark,
        allow_html,
        scale,
        width,
    };
    let g = global();
    let mut s = g.shared.lock().unwrap_or_else(|e| e.into_inner());
    if !s.owners.contains_key(&token) {
        return false;
    }
    s.pending.insert(token, job);
    drop(s);
    g.cv.notify_one();
    true
}

/// 取走该窗口已完成的结果（代次，文档）。
pub fn take_result(token: usize) -> Option<(u64, Doc)> {
    if token == 0 {
        return None;
    }
    let mut s = global().shared.lock().unwrap_or_else(|e| e.into_inner());
    s.results.remove(&token).map(|e| (e.generation, e.doc.0))
}

/// 按令牌查询仍在存活的预览窗口句柄数值。
pub fn owner(token: usize) -> Option<Owner> {
    let s = global().shared.lock().unwrap_or_else(|e| e.into_inner());
    s.owners.get(&token).copied()
}

/// 重新向通知窗口投递完成消息（UI 线程处理时若状态正被同步重入借用，稍后重试）。
pub fn repost(token: usize) {
    let notify = NOTIFY_HWND.load(Ordering::Acquire);
    if notify != 0 {
        unsafe {
            let _ = PostMessageW(notify as HWND, WM_PREVIEW_LAYOUT_DONE, token, 0);
        }
    }
}
