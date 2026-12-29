//! 快记 / 钉屏的业务逻辑：装载笔记、保存（含冲突处理）、自动保存、复制、打开面板数据。
//!
//! 这里的函数只处理纯数据与存储调用；需要读写 Win32 控件文本的步骤由调用方在
//! 借用状态之前/之后完成，避免 `RefCell` 重入。

use crate::pad::state::{get_state, with_state, PadState, Status, Surface};
use crate::storage::{save_checked, SaveNoteRequest};

/// 读取界面文本并保存当前快记。返回是否保存成功。
///
/// 流程：
/// 1. 在借用状态之前先读出标题与正文控件里的最新文本；
/// 2. 在状态借用内调用 `save_checked`（新建走 `create_note`，已有笔记按快照做冲突检测）；
/// 3. 借用结束后更新共享层、通知其他窗口并刷新状态栏。
///
/// `is_auto` 为 true 表示由 900ms 防抖定时器触发；自动保存失败时不弹窗，仅在状态栏提示。
pub fn save_current(hwnd: windows_sys::Win32::Foundation::HWND, is_auto: bool) -> bool {
    // 1. 先取文本（GetWindowText 可能在内部派发消息，必须在借用状态之前完成）
    let (title, content) = crate::pad::window::read_editor_texts(hwnd);

    // 2. 取出保存所需的快照字段（短借用，结束即释放）
    let Some(snapshot) = get_state(hwnd, |st| {
        (
            st.loading,
            st.note.clone(),
            st.save_returns_pin,
            st.surface,
        )
    }) else {
        return false;
    };
    let (loading, base_note, save_returns_pin, surface) = snapshot;
    if loading {
        return true;
    }
    let category = base_note
        .as_ref()
        .map(|n| n.category.clone())
        .unwrap_or_default();
    let request = SaveNoteRequest {
        title: title.clone(),
        content: content.clone(),
        category,
    };

    // 3. 不持有任何状态借用地执行存储写入（save_checked 只做文件 IO）
    let result = save_checked(crate::shared::store(), base_note.as_ref(), request);

    match result {
        Ok(saved) => {
            let id = saved.id.clone();
            // 4. 写入成功后短借用更新状态；不在此借用内调用任何 Win32 接口
            with_state(hwnd, |st| {
                st.note = Some(saved);
                st.dirty = false;
                st.status = Status::Saved;
            });
            // 写库成功后通知其他窗口刷新
            crate::shared::changed(hwnd, &id);
            // 若保存期间用户又输入了新字符，重新读一次文本并恢复「未保存」标记
            let (latest_title, latest_content) = crate::pad::window::read_editor_texts(hwnd);
            let changed_again = latest_title != title || latest_content != content;
            if changed_again {
                with_state(hwnd, |st| {
                    st.title_cache = latest_title;
                    st.content_cache = latest_content;
                    st.dirty = true;
                    st.status = Status::Dirty;
                });
            }
            // 手动保存且开启「保存后回到钉屏」时切回磁贴
            if save_returns_pin && !is_auto && surface == Surface::Pad && !changed_again {
                crate::pad::window::switch_surface(hwnd, Surface::Tile);
            }
            // 根据最新状态决定是否继续排程自动保存
            crate::pad::window::sync_autosave_timer(hwnd);
            crate::pad::window::refresh_ui(hwnd);
            true
        }
        Err(err) => {
            // 失败时保留草稿与磁盘快照，绝不丢内容
            with_state(hwnd, |st| {
                st.status = Status::SaveFailed;
                st.dirty = true;
            });
            if is_auto {
                crate::pad::window::show_notice(hwnd, &format!("自动保存失败：{}", err.message));
            } else {
                crate::pad::window::show_notice(hwnd, &err.message);
            }
            crate::pad::window::refresh_ui(hwnd);
            false
        }
    }
}

/// 把一篇已读取的笔记装载进窗口（标题、正文、快照、状态）。
/// 调用前调用方应先置 `loading = true`，装载完成后由 `finish_loading` 复位。
pub fn apply_note_to_state(st: &mut PadState, note: crate::storage::Note) {
    st.note = Some(note);
    st.dirty = false;
    st.status = Status::Opened;
    st.mode = crate::pad::state::Mode::Edit;
}

/// 重置为空白新草稿。
pub fn reset_draft_state(st: &mut PadState) {
    st.note = None;
    st.dirty = false;
    st.status = Status::Empty;
    st.mode = crate::pad::state::Mode::Edit;
    st.list_scroll = 0;
    st.query.clear();
}

/// 判断当前草稿是否「有内容」（决定自动保存与关闭保护是否生效）。
/// 与原版 `hasDraftContent` 一致：已有笔记 ID，或标题/正文非空白。
pub fn has_draft_content(st: &PadState, title: &str, content: &str) -> bool {
    st.note.is_some() || !title.trim().is_empty() || !content.trim().is_empty()
}

/// 把全文复制到系统剪贴板（CF_UNICODETEXT）。
/// 复制不会清除「未保存」状态，避免打断磁贴勾选后的自动保存（与原版一致）。
pub fn copy_to_clipboard(hwnd: windows_sys::Win32::Foundation::HWND) -> bool {
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows_sys::Win32::System::Ole::CF_UNICODETEXT;

    let text = crate::pad::window::read_editor_texts(hwnd).1;
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    let bytes = wide.len() * std::mem::size_of::<u16>();
    unsafe {
        if OpenClipboard(hwnd) == 0 {
            return false;
        }
        EmptyClipboard();
        let handle = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if handle.is_null() {
            CloseClipboard();
            return false;
        }
        let ptr = GlobalLock(handle) as *mut u16;
        if ptr.is_null() {
            GlobalFree(handle);
            CloseClipboard();
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        GlobalUnlock(handle);
        if SetClipboardData(CF_UNICODETEXT as u32, handle).is_null() {
            GlobalFree(handle);
            CloseClipboard();
            return false;
        }
        CloseClipboard();
    }
    // 复制成功：仅当当前不是「未保存 / 保存失败」时显示「已复制」
    with_state(hwnd, |st| {
        if st.status != Status::Dirty && st.status != Status::SaveFailed {
            st.status = Status::Copied;
        }
    });
    true
}

/// 从存储重新拉取笔记索引（仅在打开面板时调用）。
pub fn refresh_notes(hwnd: windows_sys::Win32::Foundation::HWND) {
    let list = crate::shared::store().list_notes().unwrap_or_default();
    with_state(hwnd, |st| {
        st.notes = list;
    });
}

/// 按关键字过滤笔记索引（与原版 `filterNotes` 一致：标题、预览、文件名、显示标题，
/// 去首尾空白并忽略大小写）。
pub fn filter_notes<'a>(
    notes: &'a [crate::storage::NoteMetadata],
    query: &str,
) -> Vec<&'a crate::storage::NoteMetadata> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return notes.iter().collect();
    }
    notes
        .iter()
        .filter(|note| {
            let haystack = format!(
                "{} {} {} {}",
                note.title,
                note.preview,
                note.file_name,
                display_title(note)
            )
            .to_lowercase();
            haystack.contains(&needle)
        })
        .collect()
}

/// 笔记列表的显示标题：标题优先，其次预览前 20 字，最后「无标题笔记」。
pub fn display_title(note: &crate::storage::NoteMetadata) -> String {
    let title = note.title.trim();
    if !title.is_empty() {
        return title.to_string();
    }
    let preview = note.preview.trim();
    if !preview.is_empty() {
        return preview.chars().take(20).collect();
    }
    "无标题笔记".to_string()
}

/// 非空白字符计数（与原版 `countNoteChars` 一致）。
pub fn count_chars(content: &str) -> usize {
    content.chars().filter(|c| !c.is_whitespace()).count()
}

/// 格式化为「MM-DD」短日期（与原版 `formatShortDate` 一致，按本地时区）。
pub fn format_short_date(value: &chrono::DateTime<chrono::Utc>) -> String {
    use chrono::Datelike;
    let local = value.with_timezone(&chrono::Local);
    format!("{:02}-{:02}", local.month(), local.day())
}

/// 窗口标题文字（任务栏 / Alt+Tab 显示）。
pub fn window_title(st: &PadState) -> String {
    let name = st
        .note
        .as_ref()
        .map(|n| n.title.trim().to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "快记".to_string());
    if st.surface == Surface::Tile {
        format!("{name} · 花笺")
    } else {
        format!("{name} · 花笺快记")
    }
}

/// 把编辑框里的 CRLF 统一成 LF，保证与预览排版使用的 UTF-8 字节偏移一致。
pub fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// 把规范化文本（`\n` 换行）中的字节偏移换算为原始控件文本中的 UTF-16 码元偏移。
/// 与 `normalize_newlines` 的规则一致：`\r\n` 合并为一个 `\n`，孤立 `\r` 归一为 `\n`。
/// 偏移不在规范化字符边界时返回 None。
fn utf16_index_of_normalized_offset(raw: &str, norm_offset: usize) -> Option<usize> {
    let mut chars = raw.chars().peekable();
    let mut norm_len = 0usize;
    let mut utf16_pos = 0usize;
    while norm_len < norm_offset {
        let ch = chars.next()?;
        if ch == '\r' {
            let paired_lf = chars.peek() == Some(&'\n');
            if paired_lf {
                chars.next();
            }
            norm_len += 1;
            utf16_pos += if paired_lf { 2 } else { 1 };
        } else {
            norm_len += ch.len_utf8();
            utf16_pos += ch.len_utf16();
        }
    }
    if norm_len == norm_offset {
        Some(utf16_pos)
    } else {
        None
    }
}

/// 处理磁贴任务复选框点击，源文偏移由当前排版提供。
///
/// 约定：`wparam` 为源文中 `[` 的 UTF-8 字节位置，`lparam` 为期望选中状态（1/0）。
/// 回写前必须校验：偏移在合法字符边界、当前位置确实是任务标记 `[ ]`/`[x]`，
/// 校验失败直接忽略（防止预览排版过期时写坏正文）。
/// 回写只替换标记中间的 1 个字符（EM_REPLACESEL，保留撤销栈），不再整篇重设文本。
pub fn on_task_checkbox(hwnd: windows_sys::Win32::Foundation::HWND, wparam: usize, lparam: isize) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetDlgItem, SendMessageW};

    let Some((surface, markdown)) = get_state(hwnd, |st| (st.surface, st.markdown)) else {
        return;
    };
    if surface != Surface::Tile || !markdown {
        return;
    }
    // 读取当前正文并统一换行
    let raw = crate::pad::window::get_control_text(hwnd, crate::pad::window::ID_BODY);
    let normalized = normalize_newlines(&raw);
    let offset = wparam;
    let desired_checked = lparam != 0;
    // 1. 偏移必须是字符边界；用 get 安全切片，越界不 panic
    if offset >= normalized.len() || !normalized.is_char_boundary(offset) {
        return;
    }
    let marker = match normalized.get(offset..offset + 3) {
        Some(m) => m,
        None => return,
    };
    // 2. 校验当前标记内容，兼容大小写 X；只替换中间的 1 个字符
    let replacement: &str = match (marker, desired_checked) {
        ("[ ]", true) => "x",
        ("[x]", false) | ("[X]", false) => " ",
        // 状态已一致或不是任务标记：忽略
        _ => return,
    };
    let body = unsafe { GetDlgItem(hwnd, crate::pad::window::ID_BODY) };
    if body.is_null() {
        return;
    }
    // RichEdit 的 WM_GETTEXT 返回 CRLF，但 EM_SETSEL 把一对 CRLF 算作一个段落标记。
    // 普通 EDIT 回退控件则按原始文本计数。两者都按 UTF-16 码元处理非 BMP 字符。
    const EM_GETTEXTMODE: u32 = 0x045a;
    let marker_start = if unsafe { SendMessageW(body, EM_GETTEXTMODE, 0, 0) } != 0 {
        normalized[..offset].encode_utf16().count()
    } else if let Some(pos) = utf16_index_of_normalized_offset(&raw, offset) {
        pos
    } else {
        return;
    };
    // 3. 记录原选区，选中标记中间的 1 个字符，用可撤销的 EM_REPLACESEL 替换，再恢复选区
    let mut sel: [u32; 2] = [0, 0];
    unsafe {
        SendMessageW(
            body,
            0x00B0, // EM_GETSEL
            &mut sel[0] as *mut u32 as usize,
            &mut sel[1] as *mut u32 as isize,
        );
    }
    let target_start = marker_start + 1;
    let wide_replacement: Vec<u16> = replacement.encode_utf16().chain(std::iter::once(0)).collect();
    // 加载保护：替换期间置 loading，避免 EN_CHANGE 误处理；结束后由下方显式同步缓存与状态
    with_state(hwnd, |st| st.loading = true);
    unsafe {
        SendMessageW(body, 0x00B1, target_start, target_start as isize + 1); // EM_SETSEL
        SendMessageW(body, 0x00C2, 1, wide_replacement.as_ptr() as isize); // EM_REPLACESEL（可撤销）
        SendMessageW(body, 0x00B1, sel[0] as usize, sel[1] as isize); // EM_SETSEL 恢复原选区
    }
    // 4. 同步缓存、置脏；自动保存开启时立即保存，关闭时保留脏稿等待明确保存
    // 缓存保持与控件完全相同的换行格式，否则从磁贴切回小窗时会误报未保存。
    let updated = crate::pad::window::get_control_text(hwnd, crate::pad::window::ID_BODY);
    let auto_save = get_state(hwnd, |st| st.auto_save).unwrap_or(false);
    with_state(hwnd, |st| {
        st.loading = false;
        st.content_cache = updated;
        st.dirty = true;
        st.status = Status::Dirty;
    });
    crate::pad::window::update_preview(hwnd);
    crate::pad::window::refresh_ui(hwnd);
    if auto_save {
        // 勾选后立即保存，保证复制 / 重开仍保留勾选结果
        save_current(hwnd, false);
    }
}
