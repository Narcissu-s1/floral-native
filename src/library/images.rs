//! 主窗正文的图片粘贴与拖入：剪贴板 CF_HDROP / CF_DIB 以及 WM_DROPFILES 拖入的图片文件。
//!
//! 设计要点：
//! - 仅当剪贴板/拖放内容确实包含图片时才接管，普通文本粘贴仍交给 RichEdit 默认处理；
//! - 库内笔记走 `NoteStore::save_image`（每次生成随机 UUID 文件名，不会覆盖旧图）；
//! - 外部 Markdown 文件在其所在目录的 `images/` 下写入唯一新附件（`create_new`，绝不覆盖）；
//! - 图片上限 20 MiB；保存成功后用 `richedit::replace_sel` 插入 Markdown 引用，可撤销；
//! - 不改变自动保存开关：插入文本后由主窗原有 EN_CHANGE → 900ms 自动保存流程处理。
//!
//! 所有 Win32 调用都在状态借用之外执行，避免窗口过程同步重入导致状态冲突。

use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::Shell::{DragFinish, DragQueryFileW, HDROP};

use super::input::with_state;
use super::model::Selection;
use super::ops;
use super::richedit;

/// 支持的图片扩展名（与存储模块 `save_image` 的白名单一致）。
const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp", "svg"];
/// 图片大小上限：20 MiB。
const MAX_IMAGE_SIZE: usize = 20 * 1024 * 1024;
/// 外部文件附件的子目录名（相对外部 Markdown 所在目录）。
const EXTERNAL_IMAGE_DIR: &str = "images";

/// 剪贴板/拖放内容解析结果：是否应拦截默认粘贴，以及要处理的图片路径。
enum ClipboardOutcome {
    /// 不含图片：交回默认处理（普通文本粘贴照常工作）。
    NotImage,
    /// 含图片，但读取或格式不受支持：已拦截默认粘贴并提示。
    HandledFailed,
    /// 含图片文件路径：需要保存并插入。
    Files(Vec<PathBuf>),
    /// 剪贴板只有位图（CF_DIB）：需要封装为 BMP 后保存。
    Dib(Vec<u8>),
}

/// 判断路径是否为支持的图片扩展名，返回小写扩展名。
fn image_extension(path: &Path) -> Option<String> {
    let ext = path.extension().and_then(|e| e.to_str())?.to_ascii_lowercase();
    IMAGE_EXTENSIONS.contains(&ext.as_str()).then_some(ext)
}

/// 正文子控件收到 Ctrl+V / WM_PASTE 时的图片粘贴入口。
/// 返回 true 表示已拦截（剪贴板含图片，无论成功失败）；false 表示交回 RichEdit 默认粘贴。
pub fn on_body_paste(body: HWND, owner: HWND) -> bool {
    if body.is_null() {
        return false;
    }
    match read_clipboard_images() {
        ClipboardOutcome::NotImage => false,
        ClipboardOutcome::HandledFailed => true,
        ClipboardOutcome::Files(paths) => {
            insert_image_files(owner, body, &paths);
            true
        }
        ClipboardOutcome::Dib(bytes) => {
            if bytes.is_empty() {
                warn(owner, "剪贴板中的图片无法读取");
            } else if bytes.len() > MAX_IMAGE_SIZE {
                warn(owner, "图片文件过大（上限 20 MB）");
            } else if let Some(rel) = save_image(owner, &bytes, "bmp") {
                insert_reference(owner, body, &rel);
            }
            true
        }
    }
}

/// 主窗或正文子控件收到 WM_DROPFILES 时的拖入入口。
/// 仅当拖入的文件全部为图片时接管（与原版一致）；否则忽略，不影响其它拖放行为。
pub fn on_drop_files(owner: HWND, hdrop: HDROP) {
    let mut paths = Vec::new();
    unsafe {
        let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, std::ptr::null_mut(), 0);
        for i in 0..count {
            let len = DragQueryFileW(hdrop, i, std::ptr::null_mut(), 0);
            if len == 0 {
                continue;
            }
            let mut buf: Vec<u16> = vec![0; len as usize + 1];
            DragQueryFileW(hdrop, i, buf.as_mut_ptr(), buf.len() as u32);
            paths.push(PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])));
        }
        DragFinish(hdrop);
    }
    if paths.is_empty() || !paths.iter().all(|p| image_extension(p).is_some()) {
        return;
    }
    let body = with_state(owner, |st| st.body_hwnd).unwrap_or(std::ptr::null_mut());
    if body.is_null() {
        return;
    }
    insert_image_files(owner, body, &paths);
}

/// 读取剪贴板中的图片：优先 CF_HDROP 图片文件，其次 CF_DIB 位图。
/// 打开剪贴板失败时按“不含图片”处理，避免错误吞掉文本粘贴。
fn read_clipboard_images() -> ClipboardOutcome {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable,
    };
    use windows_sys::Win32::System::Ole::{CF_DIB, CF_HDROP};

    unsafe {
        // 先做格式探测，避免纯文本剪贴板也去占用剪贴板
        let has_files = IsClipboardFormatAvailable(CF_HDROP as u32) != 0;
        let has_dib = IsClipboardFormatAvailable(CF_DIB as u32) != 0;
        if !has_files && !has_dib {
            return ClipboardOutcome::NotImage;
        }
        if !super::richedit::open_clipboard(std::ptr::null_mut()) {
            // 剪贴板被其他程序短暂占用：含图片时拦截并提示，避免把位图当文本粘贴
            return if has_dib { ClipboardOutcome::HandledFailed } else { ClipboardOutcome::NotImage };
        }
        let mut outcome = ClipboardOutcome::NotImage;
        if has_files {
            let hdrop = GetClipboardData(CF_HDROP as u32);
            if !hdrop.is_null() {
                let paths = read_hdrop_paths(hdrop as HDROP);
                let has_any = !paths.is_empty();
                let images: Vec<PathBuf> = paths.into_iter().filter(|p| image_extension(p).is_some()).collect();
                if !images.is_empty() {
                    outcome = ClipboardOutcome::Files(images);
                } else if has_any {
                    // 复制的是非图片文件：不接管，交回默认处理
                    outcome = ClipboardOutcome::NotImage;
                }
            }
        }
        // 文件列表里没有图片时再看位图（例如截图工具复制的截图）
        if matches!(outcome, ClipboardOutcome::NotImage) && has_dib {
            let handle = GetClipboardData(CF_DIB as u32);
            if !handle.is_null() {
                if let Some(bytes) = read_hglobal_bytes(handle) {
                    outcome = ClipboardOutcome::Dib(dib_to_bmp(&bytes));
                } else {
                    outcome = ClipboardOutcome::HandledFailed;
                }
            }
        }
        CloseClipboard();
        outcome
    }
}

/// 从 HDROP 句柄枚举全部文件路径（调用方负责句柄生命周期）。
fn read_hdrop_paths(hdrop: HDROP) -> Vec<PathBuf> {
    let mut out = Vec::new();
    unsafe {
        let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, std::ptr::null_mut(), 0);
        for i in 0..count {
            let len = DragQueryFileW(hdrop, i, std::ptr::null_mut(), 0);
            if len == 0 {
                continue;
            }
            let mut buf: Vec<u16> = vec![0; len as usize + 1];
            DragQueryFileW(hdrop, i, buf.as_mut_ptr(), buf.len() as u32);
            out.push(PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])));
        }
    }
    out
}

/// 复制全局内存句柄（HGLOBAL）中的字节内容。
fn read_hglobal_bytes(handle: windows_sys::Win32::Foundation::HANDLE) -> Option<Vec<u8>> {
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    unsafe {
        let size = GlobalSize(handle);
        if size == 0 {
            return None;
        }
        let ptr = GlobalLock(handle) as *const u8;
        if ptr.is_null() {
            return None;
        }
        let slice = std::slice::from_raw_parts(ptr, size);
        let bytes = slice.to_vec();
        GlobalUnlock(handle);
        Some(bytes)
    }
}

/// 把 CF_DIB 内存块封装成完整 BMP 文件（补 14 字节 BITMAPFILEHEADER）。
fn dib_to_bmp(dib: &[u8]) -> Vec<u8> {
    if dib.len() < 40 {
        return Vec::new();
    }
    // BITMAPINFOHEADER 第 1 个 DWORD 是头大小
    let header_size = u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]) as usize;
    // 偏移 14 为 biBitCount，偏移 32 为 biClrUsed（仅 BITMAPINFOHEADER 及以上有效）
    let (bpp, clr_used) = if header_size >= 40 && dib.len() >= 36 {
        let bpp = u16::from_le_bytes([dib[14], dib[15]]);
        let clr = u32::from_le_bytes([dib[32], dib[33], dib[34], dib[35]]);
        (bpp, clr)
    } else {
        (24u16, 0u32)
    };
    let palette_bytes = if header_size >= 40 {
        if clr_used == 0 && bpp <= 8 {
            (1usize << bpp) * 4
        } else {
            clr_used as usize * 4
        }
    } else {
        0
    };
    let pixel_offset = 14 + header_size + palette_bytes;
    let file_size = 14 + dib.len();
    let mut out = Vec::with_capacity(file_size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(pixel_offset as u32).to_le_bytes());
    out.extend_from_slice(dib);
    out
}

/// 依次保存并插入拖入/粘贴的图片文件路径。
fn insert_image_files(owner: HWND, body: HWND, paths: &[PathBuf]) {
    for path in paths {
        let Some(ext) = image_extension(path) else {
            continue;
        };
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) => {
                warn(owner, &format!("读取图片失败：{err}"));
                continue;
            }
        };
        if bytes.is_empty() {
            warn(owner, "图片文件为空或无法读取");
            continue;
        }
        if bytes.len() > MAX_IMAGE_SIZE {
            warn(owner, "图片文件过大（上限 20 MB）");
            continue;
        }
        if let Some(rel) = save_image(owner, &bytes, &ext) {
            insert_reference(owner, body, &rel);
        }
    }
}

/// 按当前编辑对象保存图片，返回可写入 Markdown 的相对路径。
/// - 库内笔记：调用 `store.save_image`，返回 `images/{note_id}/{uuid}.{ext}`；
/// - 外部文件：写入外部文件同目录的 `images/` 下，返回 `images/{uuid}.{ext}`；
/// - 未选中任何笔记/外部文件：提示并放弃。
fn save_image(owner: HWND, bytes: &[u8], ext: &str) -> Option<String> {
    let selection = with_state(owner, |st| st.selection.clone()).unwrap_or(Selection::None);
    match selection {
        Selection::Note(note_id) => match crate::shared::store().save_image(&note_id, bytes, ext) {
            Ok(rel) => Some(rel),
            Err(err) => {
                warn(owner, &format!("保存图片失败：{}", err.message));
                None
            }
        },
        Selection::External(_) => {
            let base_dir = with_state(owner, |st| ops::base_dir_of(st)).unwrap_or_default();
            match save_external_image(&base_dir, bytes, ext) {
                Ok(rel) => Some(rel),
                Err(msg) => {
                    warn(owner, &msg);
                    None
                }
            }
        }
        Selection::None => {
            warn(owner, "请先选择或新建一篇笔记，再插入图片");
            None
        }
    }
}

/// 外部 Markdown 文件的图片附件：写入 `{base_dir}/images/{uuid}.{ext}`。
/// 使用 `create_new(true)` 独占创建，即使出现同名也绝不覆盖已有文件。
fn save_external_image(base_dir: &Path, bytes: &[u8], ext: &str) -> Result<String, String> {
    use std::io::Write;
    let ext = ext.to_ascii_lowercase();
    if !IMAGE_EXTENSIONS.contains(&ext.as_str()) {
        return Err(format!("不支持的图片格式：{ext}"));
    }
    let dir = base_dir.join(EXTERNAL_IMAGE_DIR);
    std::fs::create_dir_all(&dir).map_err(|err| format!("创建图片目录失败：{err}"))?;
    let file_name = format!("{}.{}", uuid::Uuid::new_v4(), ext);
    let path = dir.join(&file_name);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|err| format!("写入图片失败：{err}"))?;
    file.write_all(bytes).map_err(|err| format!("写入图片失败：{err}"))?;
    // 外部文件预览的 base_dir 就是外部文件所在目录，images/... 可直接相对解析
    Ok(format!("{EXTERNAL_IMAGE_DIR}/{file_name}"))
}

/// 在正文光标/选区处插入图片 Markdown 引用：独占一行、前后补换行、可撤销。
/// 使用 `richedit::replace_sel`（EM_REPLACESEL）进入 RichEdit 撤销栈；
/// 文本变化由 RichEdit 的 EN_CHANGE 通知驱动原有自动保存，不额外触发保存。
fn insert_reference(owner: HWND, body: HWND, rel_path: &str) {
    // 光标不在行首时先换行，让图片独占一行；引用后补换行方便继续输入
    let (sel_start, _) = richedit::get_sel(body);
    // RichEdit 选区偏移是 UTF-16 码元：取起点前一个码元判断是否为换行（\n 或 \r）
    let needs_leading = if sel_start == 0 {
        false
    } else {
        let text = richedit::get_text(body);
        match text.encode_utf16().nth(sel_start - 1) {
            Some(c) => c != 0x0A && c != 0x0D,
            None => false,
        }
    };
    // RichEdit 的 EM_REPLACESEL 以 \r\n 作为段落分隔
    let mut insertion = String::new();
    if needs_leading {
        insertion.push_str("\r\n");
    }
    insertion.push_str("![](");
    insertion.push_str(rel_path);
    insertion.push_str(")\r\n");
    richedit::replace_sel(body, &insertion);
    // 让正文获得焦点并滚动到插入位置；EN_CHANGE 会按原有防抖自动保存
    richedit::focus(body);
    richedit::refresh(body);
    let _ = owner;
}

/// 错误提示：通过主窗提示条（ops::push_toast）向用户显示具体原因，
/// 并启动提示条自动消失计时器；不改变自动保存开关与编辑内容。
fn warn(owner: HWND, message: &str) {
    let shown = with_state(owner, |st| {
        ops::push_toast(st, format!("插入图片失败：{message}"), true);
    })
    .is_some();
    if shown {
        // 状态借用外：标记计时器已启动、启动 3.2 秒自动消失并请求重绘提示条
        with_state(owner, |st| st.toast_timer_armed = true);
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::SetTimer(
                owner,
                super::model::TIMER_TOAST,
                3200,
                None,
            );
        }
        super::ui::invalidate(owner);
    }
}
