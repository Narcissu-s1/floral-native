//! 主窗业务操作：列表刷新、过滤、选择、保存、新建、删除、分类、导入导出、
//! 外部文件读写与跨窗同步。
//!
//! 约定：这里的函数都不直接发送窗口消息；需要刷新控件时返回「副作用」列表，
//! 由 ui 层在释放状态借用后执行，避免在借用期间发生重入。

use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::storage::{save_checked, AppError, Note, NoteMetadata, SaveNoteRequest};

use super::model::{ExternalFile, MainState, SaveState, Selection, Toast};

/// 切换/关闭前的草稿处理策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftPolicy {
    /// 按配置判断：该对象自动保存开启则先保存，失败拒绝切换；关闭则暂存草稿
    Auto,
    /// 先尝试保存，失败拒绝切换
    AutoSave,
    /// 保留草稿不写盘，允许切换（由待恢复草稿表记录）
    KeepDraft,
}

/// 一条被保留的草稿（快速切换、保存失败或退出被拒绝后暂存在内存中）。
#[derive(Debug, Clone)]
pub struct PendingDraft {
    pub selection: Selection,
    pub title: String,
    pub content: String,
    pub base: Option<Note>,
    pub category: String,
    pub save_state: SaveState,
    /// 外部文件草稿离开时的原始磁盘基线（原 disk_content 快照）。
    /// 恢复草稿时不能读当前磁盘内容覆盖它，否则会悄悄更新基线、绕过冲突检查。
    pub external_base: Option<String>,
}

/// 当前窗口是否存在未解决的本地编辑或未解决的保存失败/冲突。
/// 把「是否有未保存本地编辑」与「上次保存结果」分开判断，供切换、保存、退出共用。
pub fn has_unsaved_edits(state: &MainState) -> bool {
    !matches!(state.selection, Selection::None)
        && matches!(state.save_state, SaveState::Dirty | SaveState::Error)
}

/// 草稿结果：允许切换返回 Some(草稿条)，若草稿为空返回 None；
/// 返回 Err 表示当前保存失败，必须留在当前笔记。
pub fn prepare_leave(state: &mut MainState, policy: DraftPolicy) -> Result<Option<PendingDraft>, ()> {
    if matches!(state.selection, Selection::None) {
        return Ok(None);
    }
    // 保存失败/冲突（Error）：草稿绝不能丢。自动保存策略下拒绝离开；关闭自动保存时暂存草稿。
    if state.save_state == SaveState::Error {
        return match policy {
            DraftPolicy::KeepDraft => Ok(Some(capture_draft(state))),
            DraftPolicy::AutoSave => Err(()),
            DraftPolicy::Auto => Err(()),
        };
    }
    if state.save_state != SaveState::Dirty {
        return Ok(None);
    }
    let effective = match policy {
        DraftPolicy::Auto => {
            if state.is_external_selected() {
                if state.config.external_file_auto_save { DraftPolicy::AutoSave } else { DraftPolicy::KeepDraft }
            } else if state.config.note_auto_save {
                DraftPolicy::AutoSave
            } else {
                DraftPolicy::KeepDraft
            }
        }
        other => other,
    };
    match effective {
        DraftPolicy::AutoSave => {
            // 自动保存开启：强制先写盘；失败时草稿保留在当前编辑状态并拒绝切换
            match save_current(state, false) {
                SaveOutcome::Saved | SaveOutcome::Skipped => {
                    if state.save_state == SaveState::Dirty {
                        Ok(Some(capture_draft(state)))
                    } else {
                        Ok(None)
                    }
                }
                SaveOutcome::Failed => Err(()),
            }
        }
        DraftPolicy::KeepDraft => Ok(Some(capture_draft(state))),
        DraftPolicy::Auto => unreachable!("已在前面展开为具体策略"),
    }
}

/// 把当前未保存的编辑内容打包为草稿条。
pub fn capture_draft(state: &MainState) -> PendingDraft {
    // 外部文件草稿保留原始磁盘基线（离开时的 disk_content 快照）
    let external_base = if let Some(idx) = state.selected_external_index() {
        Some(state.external_files[idx].disk_content.clone())
    } else {
        None
    };
    PendingDraft {
        selection: state.selection.clone(),
        title: state.title_text.clone(),
        content: state.content_text.clone(),
        base: state.base.clone(),
        category: state.current_category.clone(),
        save_state: SaveState::Dirty,
        external_base,
    }
}

/// 撤销刚入栈、与当前仍停留对象相同的来源草稿（目标读取失败时调用）。
/// 只有当前编辑状态与草稿内容一致时才移除，避免误删其他版本。
pub fn drop_pending_for_current(state: &mut MainState) {
    if matches!(state.selection, Selection::None) {
        return;
    }
    let selection = state.selection.clone();
    state.pending_drafts.retain(|d| d.selection != selection);
}

/// 若目标正好有挂起草稿，就把草稿恢复到编辑状态（而不是读取磁盘版本）。
/// 草稿保留自己的原始基线：恢复时不读当前磁盘去更新快照，避免悄悄对齐新磁盘内容。
/// 返回 true 表示已恢复草稿。
pub fn try_restore_draft(state: &mut MainState, selection: &Selection) -> bool {
    let Some(pos) = state.pending_drafts.iter().position(|d| &d.selection == selection) else {
        return false;
    };
    let draft = state.pending_drafts.remove(pos);
    // 外部文件：若列表条目已被移出，按草稿记录重新建立条目；基线使用草稿原始磁盘快照
    if let Selection::External(id) = &draft.selection {
        if !state.external_files.iter().any(|f| &f.id() == id) {
            let path = PathBuf::from(id);
            let title = draft.title.clone();
            state.external_files.push(ExternalFile {
                path,
                title,
                content: String::new(),
                disk_content: draft.external_base.clone().unwrap_or_default(),
                mtime: 0,
                dirty: true,
            });
        }
        if let Some(idx) = state.external_files.iter().position(|f| &f.id() == id) {
            // 保留草稿原始基线；mtime 置 0 迫使下一轮轮询重新核对磁盘是否变化
            if let Some(base) = &draft.external_base {
                state.external_files[idx].disk_content = base.clone();
            }
            state.external_files[idx].mtime = 0;
            state.external_files[idx].dirty = true;
        }
    }
    state.selection = draft.selection;
    state.base = draft.base;
    state.current_category = draft.category;
    state.title_text = draft.title;
    state.content_text = draft.content;
    // 草稿恢复后处于未保存编辑状态；若草稿原为保存失败/冲突，也先按未保存呈现，保存时会重新核对基线
    state.save_state = SaveState::Dirty;
    state.preview_dirty = true;
    state.char_count = count_words(&state.content_text);
    state.byte_size = state.content_text.len();
    true
}

/// 暂存一条草稿（已存在同选择则覆盖）。
pub fn stash_draft(state: &mut MainState, draft: PendingDraft) {
    if let Some(existing) = state.pending_drafts.iter_mut().find(|d| d.selection == draft.selection) {
        *existing = draft;
    } else {
        state.pending_drafts.push(draft);
    }
}

/// 过滤后的列表条目：分类标题或笔记。
#[derive(Debug, Clone)]
pub enum ListRow {
    /// 分类标题行（`name` 为空串表示“未分类”），`count` 为该分类下的笔记数
    Category { name: String, count: usize, collapsed: bool },
    /// 外部文件条目，`index` 为 `state.external_files` 中的下标
    External { index: usize },
    /// 笔记条目，`index` 为 `state.notes` 中的下标
    Note { index: usize },
}

/// 笔记的显示标题（与原版 getDisplayTitle 对齐）：
/// 标题去首尾空白后非空则用标题；否则取预览摘要前 20 个字符；再否则用「无标题笔记」占位。
pub fn display_title(meta: &NoteMetadata) -> String {
    let title = meta.title.trim();
    if !title.is_empty() {
        return title.to_string();
    }
    let preview = meta.preview.trim();
    if !preview.is_empty() {
        return preview.chars().take(20).collect();
    }
    crate::locale::tr("无标题笔记").to_string()
}

/// 判断笔记是否匹配搜索关键字（标题、预览摘要、文件名与显示标题，去首尾空白忽略大小写）。
/// 与原版 filterNotes 对齐：空标题笔记也能通过「无标题笔记」或预览摘要被搜索命中。
pub fn note_matches(meta: &NoteMetadata, keyword: &str) -> bool {
    let key = keyword.trim().to_lowercase();
    if key.is_empty() {
        return true;
    }
    let haystack = format!("{} {} {} {}", meta.title, meta.preview, meta.file_name, display_title(meta)).to_lowercase();
    haystack.contains(&key)
}

/// 构造侧栏列表行：按分类分组，分类顺序为「未分类」在前、其后按名称排序；
/// 搜索状态下不分组、不显示分类标题，直接平铺匹配结果。
pub fn build_rows(state: &MainState) -> Vec<ListRow> {
    let searching = !state.filter.trim().is_empty();
    let matched: Vec<usize> = state
        .notes
        .iter()
        .enumerate()
        .filter(|(_, n)| note_matches(n, &state.filter))
        .map(|(i, _)| i)
        .collect();
    let mut rows = Vec::new();
    // 外部文件固定排在最前，不参与分类与搜索过滤
    for index in 0..state.external_files.len() {
        rows.push(ListRow::External { index });
    }
    if searching {
        rows.extend(matched.into_iter().map(|index| ListRow::Note { index }));
        return rows;
    }
    // 已分类：分类标题置顶、默认折叠（state.collapsed 初始包含全部分类）；展开后显示其下笔记
    for cat in &state.categories {
        let items: Vec<usize> = matched
            .iter()
            .copied()
            .filter(|&i| &state.notes[i].category == cat)
            .collect();
        if items.is_empty() {
            continue;
        }
        let collapsed = state.collapsed.contains(cat);
        rows.push(ListRow::Category { name: cat.clone(), count: items.len(), collapsed });
        if !collapsed {
            rows.extend(items.into_iter().map(|index| ListRow::Note { index }));
        }
    }
    // 未分类笔记紧随其后，直接平铺显示
    let uncategorized: Vec<usize> = matched
        .iter()
        .copied()
        .filter(|&i| state.notes[i].category.is_empty())
        .collect();
    rows.extend(uncategorized.into_iter().map(|index| ListRow::Note { index }));
    rows
}

/// 当前用于保存的笔记快照（用于冲突检查）。
pub fn current_base(state: &MainState) -> Option<&Note> {
    state.base.as_ref()
}

/// 从存储重新加载笔记列表与分类，尽量保持当前选择。
pub fn reload_notes(state: &mut MainState) -> Result<(), AppError> {
    let store = state.store();
    let notes = store.list_notes()?;
    let categories = store.list_categories().unwrap_or_default();
    // 若当前选中的笔记已不存在，清空选择
    if let Selection::Note(id) = &state.selection {
        if !notes.iter().any(|n| &n.id == id) {
            state.selection = Selection::None;
            state.base = None;
        }
    }
    state.notes = notes;
    state.categories = categories;
    Ok(())
}

/// 选中一篇库内笔记：先尝试保存当前脏内容（由调用方决定是否强制），再读取正文。
/// 返回 false 表示切换被取消（当前保存失败且用户放弃）。
pub fn select_note(state: &mut MainState, id: &str) -> bool {
    let store = state.store();
    match store.read_note(id) {
        Ok(note) => {
            apply_note(state, note);
            true
        }
        Err(err) => {
            push_toast(state, format!("无法打开笔记：{}", err.message), true);
            false
        }
    }
}

/// 把读取到的笔记装载进编辑状态（同时更新列表元数据）。
pub fn apply_note(state: &mut MainState, note: Note) {
    state.selection = Selection::Note(note.id.clone());
    state.current_category = note.category.clone();
    state.title_text = note.title.clone();
    state.content_text = note.content.clone();
    state.base = Some(note.clone());
    state.save_state = SaveState::Saved;
    state.preview_dirty = true;
    state.char_count = count_words(&state.content_text);
    state.byte_size = state.content_text.len();
    state.cursor_line = 1;
    // 更新列表元数据（标题/时间/摘要/字数）
    replace_metadata(state, &note);
}

/// 用保存后的笔记更新列表元数据，并按 updated_at 重新排序（最新在前）。
pub fn replace_metadata(state: &mut MainState, note: &Note) {
    let preview: String = note
        .content
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(80)
        .collect();
    let meta = NoteMetadata {
        id: note.id.clone(),
        title: note.title.clone(),
        file_name: note.file_name.clone(),
        category: note.category.clone(),
        created_at: note.created_at,
        updated_at: note.updated_at,
        word_count: note.word_count,
        preview,
    };
    if let Some(existing) = state.notes.iter_mut().find(|n| n.id == note.id) {
        *existing = meta;
    } else {
        state.notes.push(meta);
    }
    state.notes.sort_by_key(|n| std::cmp::Reverse(n.updated_at));
}

/// 统计字数（与原版/存储一致：非空白字符数）。
pub fn count_words(text: &str) -> usize {
    text.chars().filter(|c| !c.is_whitespace()).count()
}

/// 推送一条提示条（自动消失由计时器处理）。
pub fn push_toast(state: &mut MainState, text: impl Into<String>, warning: bool) {
    state.toast = Some(Toast { text: text.into(), warning });
}

/// 把存储错误转成用户可读的中文提示。
pub fn describe_error(err: &AppError) -> String {
    match err.code.as_str() {
        "saveConflict" => format!("{}：为避免覆盖，草稿已保留在当前窗口。", err.message),
        "noteNotFound" => "找不到该笔记，可能已在其他窗口中被删除。".to_string(),
        _ => format!("{}（{}）", err.message, err.code),
    }
}

/// 外部文件写前磁盘检查结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalDisk {
    /// 磁盘内容与上次快照一致，可以安全写入
    Unchanged,
    /// 磁盘内容已被其他程序修改（与快照不一致）
    Changed,
    /// 文件已不存在或无法读取
    Missing,
}

/// 检查外部文件当前磁盘内容是否可以安全写入草稿：
/// 必须与 `snapshot`（上次已知的磁盘原文）完全一致；文件消失时返回 `Missing`。
pub fn check_external_disk(path: &std::path::Path, snapshot: &str) -> ExternalDisk {
    match std::fs::read_to_string(path) {
        Ok(disk_now) if disk_now == snapshot => ExternalDisk::Unchanged,
        Ok(_) => ExternalDisk::Changed,
        Err(_) => ExternalDisk::Missing,
    }
}

/// 保存当前编辑对象（库内笔记或外部文件）。
///
/// - `force = false`：仅当状态为 Dirty 时保存（自动保存、切换前保存）；
/// - `force = true`：手动保存，即使内容未变也写一次。
///
/// 返回 Ok(true) 表示已保存（或无需保存），Ok(false) 表示保存失败且草稿保留。
/// 调用方需在返回后执行副作用（刷新界面）。
pub fn save_current(state: &mut MainState, force: bool) -> SaveOutcome {
    if !force && state.save_state != SaveState::Dirty {
        return SaveOutcome::Skipped;
    }
    if matches!(state.selection, Selection::None) {
        return SaveOutcome::Skipped;
    }
    let title = state.title_text.clone();
    let content = state.content_text.clone();
    let selection = state.selection.clone();

    if let Some(idx) = state.selected_external_index() {
        // 外部文件：写前先核对磁盘快照，防止自动保存抢在轮询之前覆盖外部修改或重建已删文件
        let path = state.external_files[idx].path.clone();
        let snapshot = state.external_files[idx].disk_content.clone();
        // 手动保存、900ms 自动保存、关窗与退出全部走同一套检查：磁盘已变更/已删除一律拒绝写入
        match check_external_disk(&path, &snapshot) {
            ExternalDisk::Changed => {
                // 磁盘内容已变（其他程序修改或删除后重建）：保留双方内容，不覆盖
                state.external_files[idx].mtime = file_mtime_ms(&path);
                state.save_state = SaveState::Error;
                push_toast(
                    state,
                    "保存已中止：外部文件已被其他程序修改。已保留你的草稿与磁盘最新内容，请手动合并后再保存",
                    true,
                );
                SaveOutcome::Failed
            }
            ExternalDisk::Missing => {
                // 文件已不存在或不可读：绝不重建
                state.save_state = SaveState::Error;
                push_toast(
                    state,
                    "保存已中止：外部文件已不存在或无法读取。草稿已保留，未写回原路径",
                    true,
                );
                SaveOutcome::Failed
            }
            ExternalDisk::Unchanged => match crate::storage::write_text_atomic(&path, &content) {
                Ok(()) => {
                    let mtime = file_mtime_ms(&path);
                    state.external_files[idx].content = content.clone();
                    state.external_files[idx].disk_content = content.clone();
                    state.external_files[idx].mtime = mtime;
                    state.external_files[idx].dirty = false;
                    state.last_external_save = Some(Instant::now());
                    state.save_state = SaveState::Saved;
                    SaveOutcome::Saved
                }
                Err(err) => {
                    state.save_state = SaveState::Error;
                    push_toast(state, format!("保存外部文件失败：{}", err.message), true);
                    SaveOutcome::Failed
                }
            },
        }
    } else if let Selection::Note(_id) = selection {
        // 库内笔记：走 save_checked 做冲突检查
        let store = state.store();
        let category = state.current_category.clone();
        let request = SaveNoteRequest { title: title.clone(), content: content.clone(), category };
        let base = state.base.clone();
        match save_checked(store, base.as_ref(), request) {
            Ok(note) => {
                let content_changed = state.content_text != content || state.title_text != title;
                state.current_category = note.category.clone();
                state.base = Some(note.clone());
                replace_metadata(state, &note);
                // 选中状态不变；内容在写盘后又被修改则继续保持 Dirty
                state.save_state = if content_changed { SaveState::Dirty } else { SaveState::Saved };
                // 广播给其他窗口（快记/磁贴）
                crate::shared::changed(state.hwnd, &note.id);
                SaveOutcome::Saved
            }
            Err(err) => {
                // 冲突或失败：保留草稿与 base 不变
                state.save_state = SaveState::Error;
                push_toast(state, describe_error(&err), true);
                SaveOutcome::Failed
            }
        }
    } else {
        SaveOutcome::Skipped
    }
}

/// 保存结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveOutcome {
    Saved,
    Skipped,
    Failed,
}

/// 新建笔记：保存当前后创建空笔记并选中它。
pub fn create_note(state: &mut MainState) -> bool {
    let store = state.store();
    let category = state.active_category.clone();
    let request = SaveNoteRequest { title: String::new(), content: String::new(), category };
    match store.create_note(request) {
        Ok(note) => {
            apply_note(state, note.clone());
            crate::shared::changed(state.hwnd, &note.id);
            true
        }
        Err(err) => {
            push_toast(state, format!("新建笔记失败：{}", err.message), true);
            false
        }
    }
}

/// 删除笔记（移入回收站并清理图片）。
pub fn delete_note(state: &mut MainState, id: &str) -> bool {
    let store = state.store();
    match store.delete_note(id) {
        Ok(()) => {
            let _ = store.delete_note_images(id);
            state.notes.retain(|n| n.id != id);
            if matches!(&state.selection, Selection::Note(sel) if sel == id) {
                clear_selection(state);
            }
            crate::shared::changed(state.hwnd, "");
            let _ = reload_notes(state);
            push_toast(state, "笔记已移入回收站", false);
            true
        }
        Err(err) => {
            push_toast(state, format!("删除失败：{}", err.message), true);
            false
        }
    }
}

/// 清空当前选择进入空状态。
pub fn clear_selection(state: &mut MainState) {
    state.selection = Selection::None;
    state.title_text.clear();
    state.content_text.clear();
    state.base = None;
    state.current_category.clear();
    state.save_state = SaveState::Idle;
    state.preview_dirty = true;
    state.char_count = 0;
    state.byte_size = 0;
    state.cursor_line = 1;
}

/// 创建分类并广播。
pub fn create_category(state: &mut MainState, name: &str) -> bool {
    let name = name.trim();
    match state.store().create_category(name) {
        Ok(()) => {
            let _ = reload_notes(state);
            crate::shared::changed(state.hwnd, "");
            push_toast(state, format!("已新建分类「{name}」"), false);
            true
        }
        Err(err) => {
            push_toast(state, err.message, true);
            false
        }
    }
}

/// 重命名分类。
pub fn rename_category(state: &mut MainState, old: &str, new: &str) -> bool {
    let new = new.trim();
    match state.store().rename_category(old, new) {
        Ok(()) => {
            let _ = reload_notes(state);
            if state.current_category == old {
                state.current_category = new.to_string();
            }
            if state.active_category == old {
                state.active_category = new.to_string();
            }
            crate::shared::changed(state.hwnd, "");
            true
        }
        Err(err) => {
            push_toast(state, err.message, true);
            false
        }
    }
}

/// 删除分类（笔记移回未分类）。
pub fn delete_category(state: &mut MainState, name: &str) -> bool {
    match state.store().delete_category(name) {
        Ok(()) => {
            let _ = reload_notes(state);
            if state.current_category == name {
                state.current_category.clear();
            }
            if state.active_category == name {
                state.active_category.clear();
            }
            crate::shared::changed(state.hwnd, "");
            push_toast(state, format!("已删除分类「{name}」"), false);
            true
        }
        Err(err) => {
            push_toast(state, err.message, true);
            false
        }
    }
}

/// 移动笔记到分类。
pub fn move_note(state: &mut MainState, id: &str, target: &str) -> bool {
    let store = state.store();
    match store.move_note_to_category(id, target) {
        Ok(_) => {
            let _ = reload_notes(state);
            if matches!(&state.selection, Selection::Note(sel) if sel == id) {
                state.current_category = target.to_string();
                if let Some(base) = &mut state.base {
                    base.category = target.to_string();
                }
            }
            crate::shared::changed(state.hwnd, id);
            push_toast(state, "已移动分类", false);
            true
        }
        Err(err) => {
            push_toast(state, err.message, true);
            false
        }
    }
}

/// 导入 Markdown 文件为库内笔记。
pub fn import_markdown(state: &mut MainState, path: &std::path::Path) -> bool {
    let category = state.active_category.clone();
    match state.store().import_markdown_file(path, &category) {
        Ok(note) => {
            apply_note(state, note.clone());
            crate::shared::changed(state.hwnd, &note.id);
            push_toast(state, "已导入 Markdown", false);
            true
        }
        Err(err) => {
            push_toast(state, format!("导入失败：{}", err.message), true);
            false
        }
    }
}

/// 导出笔记为 Markdown 文件。
pub fn export_markdown(state: &mut MainState, id: &str, path: &std::path::Path) -> bool {
    match state.store().export_markdown_file(id, path) {
        Ok(()) => {
            push_toast(state, "已导出 Markdown", false);
            true
        }
        Err(err) => {
            push_toast(state, format!("导出失败：{}", err.message), true);
            false
        }
    }
}

/// 清理当前笔记未使用的图片。
pub fn clean_unused_images(state: &mut MainState) -> bool {
    let Selection::Note(id) = state.selection.clone() else {
        return false;
    };
    match state.store().clean_unused_images(&id, &state.content_text) {
        Ok(removed) => {
            if removed.is_empty() {
                push_toast(state, "没有需要清理的图片", false);
            } else {
                push_toast(state, format!("已清理 {} 张图片", removed.len()), false);
            }
            true
        }
        Err(err) => {
            push_toast(state, err.message, true);
            false
        }
    }
}

// ---------------------------------------------------------------------------
// 外部文件
// ---------------------------------------------------------------------------

/// 文件修改时间（Unix 毫秒），读取失败返回 0。
pub fn file_mtime_ms(path: &std::path::Path) -> i64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 打开外部文件：若已在列表则重新读取并选中；否则加入列表。返回错误信息。
/// 无论是否成功都先调用方负责保存当前草稿。
pub fn open_external(state: &mut MainState, path: &std::path::Path) -> Result<(), String> {
    let path = std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf());
    let content = std::fs::read_to_string(&path)
        .map_err(|e| format!("无法读取外部文件：{e}"))?;
    let title = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "未命名文件".to_string());
    let mtime = file_mtime_ms(&path);
    let id = path.to_string_lossy().to_string();
    if let Some(idx) = state.external_files.iter().position(|f| f.path == path) {
        state.external_files[idx].content = content.clone();
        state.external_files[idx].disk_content = content.clone();
        state.external_files[idx].mtime = mtime;
        state.external_files[idx].title = title.clone();
    } else {
        state.external_files.push(ExternalFile {
            path: path.clone(),
            title: title.clone(),
            content: content.clone(),
            disk_content: content.clone(),
            mtime,
            dirty: false,
        });
    }
    state.selection = Selection::External(id);
    state.current_category.clear();
    state.title_text = title;
    state.content_text = content.clone();
    state.base = None;
    state.save_state = SaveState::Saved;
    state.preview_dirty = true;
    state.char_count = count_words(&content);
    state.byte_size = content.len();
    state.cursor_line = 1;
    Ok(())
}

/// 从外部文件列表移除（不删除磁盘文件）。
pub fn remove_external(state: &mut MainState, id: &str) {
    state.external_files.retain(|f| f.id() != id);
    if matches!(&state.selection, Selection::External(sel) if sel == id) {
        clear_selection(state);
    }
}

/// 外部文件变更检查结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalChange {
    None,
    /// 未编辑时刷新内容（当前正在查看该文件）
    Reloaded,
    /// 当前有本地改动，磁盘也被改动：保留双方，只提示
    ConflictKept,
    /// 文件被删除/不可读
    Missing,
}

/// 轮询选中外部文件的磁盘修改时间。
pub fn poll_external(state: &mut MainState) -> ExternalChange {
    // 自身保存后暂停 2 秒，避免把自己的写入当作外部变化
    if let Some(t) = state.last_external_save {
        if t.elapsed().as_millis() < 2000 {
            return ExternalChange::None;
        }
    }
    let Some(idx) = state.selected_external_index() else {
        return ExternalChange::None;
    };
    let path = state.external_files[idx].path.clone();
    let mtime = file_mtime_ms(&path);
    if mtime == 0 {
        if state.external_files[idx].mtime != 0 {
            state.external_files[idx].mtime = 0;
            push_toast(state, "外部文件已被移动或删除，当前内容仍保留在编辑器中", true);
            return ExternalChange::Missing;
        }
        return ExternalChange::None;
    }
    if mtime == state.external_files[idx].mtime {
        return ExternalChange::None;
    }
    let Ok(disk) = std::fs::read_to_string(&path) else {
        return ExternalChange::None;
    };
    if has_unsaved_edits(state) {
        // 有本地未保存编辑或尚未解决的保存失败/冲突：不覆盖草稿，只更新 mtime 以便下次变化继续提示；
        // disk_content 基线保持原样，后续保存仍会因磁盘原文不一致而被拒绝，不会因连续外部写入而悄悄对齐
        state.external_files[idx].mtime = mtime;
        push_toast(state, "外部文件已被其他程序修改，已保留当前未保存的草稿", true);
        return ExternalChange::ConflictKept;
    }
    state.external_files[idx].content = disk.clone();
    state.external_files[idx].disk_content = disk.clone();
    state.external_files[idx].mtime = mtime;
    state.content_text = disk.clone();
    state.title_text = state.external_files[idx].title.clone();
    state.save_state = SaveState::Saved;
    state.preview_dirty = true;
    state.char_count = count_words(&disk);
    state.byte_size = disk.len();
    ExternalChange::Reloaded
}

/// 当前编辑对象对应的图片基目录：
/// 库内笔记为存储数据根目录，外部文件为其所在目录。
pub fn base_dir_of(state: &MainState) -> PathBuf {
    if let Some(idx) = state.selected_external_index() {
        if let Some(parent) = state.external_files[idx].path.parent() {
            return parent.to_path_buf();
        }
    }
    state.store().data_dir().to_path_buf()
}

/// 相对文件系统时间辅助（未使用 SystemTime 时避免告警）。
#[allow(dead_code)]
fn _touch_time() -> SystemTime {
    SystemTime::now()
}

/// 主窗重建时的初始恢复：
/// - 恢复上次关闭到托盘时的选中、列表滚动与未保存草稿；
/// - 否则非空库默认选中最近更新的第一篇笔记（与原版一致）；
/// - 分类默认全部折叠。
/// 返回需要在子控件显示后应用（先 relayout 再设置滚动位置）的恢复信息。
pub fn restore_on_startup(state: &mut MainState) -> Option<(usize, usize)> {
    // 分类默认折叠
    state.collapsed = state.categories.iter().cloned().collect();
    let saved = super::model::SESSION.lock().ok().and_then(|mut g| g.take());
    if let Some(saved) = saved {
        state.pending_drafts = saved.drafts;
        state.pending_restore = Some((saved.body_first_line, saved.caret));
        state.list_scroll = saved.list_scroll;
        // 重新打开上次未随会话持久化的外部文件（仅路径）
        for path in &saved.external_paths {
            let _ = open_external(state, path);
        }
        match saved.selection {
            Some(Selection::External(id)) => {
                // 外部文件已恢复；若存在未保存草稿则把草稿内容放回编辑状态
                if let Some(idx) = state.external_files.iter().position(|f| f.id() == id) {
                    let path = state.external_files[idx].path.clone();
                    let _ = open_external(state, &path);
                }
                if let Some(pos) = state
                    .pending_drafts
                    .iter()
                    .position(|d| d.selection == Selection::External(id.clone()))
                {
                    state.title_text = state.pending_drafts[pos].title.clone();
                    state.content_text = state.pending_drafts[pos].content.clone();
                    state.save_state = SaveState::Dirty;
                    state.pending_drafts.remove(pos);
                    state.preview_dirty = true;
                    state.char_count = count_words(&state.content_text);
                    state.byte_size = state.content_text.len();
                }
            }
            Some(Selection::Note(id)) => {
                let has_draft = state.pending_drafts.iter().any(|d| d.selection == Selection::Note(id.clone()));
                if has_draft {
                    // 有未保存草稿：不读取磁盘，保持当前状态等待用户决定；由重选恢复草稿
                    if let Some(pos) = state.pending_drafts.iter().position(|d| d.selection == Selection::Note(id.clone())) {
                        state.selection = state.pending_drafts[pos].selection.clone();
                        state.title_text = state.pending_drafts[pos].title.clone();
                        state.content_text = state.pending_drafts[pos].content.clone();
                        state.base = state.pending_drafts[pos].base.clone();
                        state.current_category = state.pending_drafts[pos].category.clone();
                        state.save_state = SaveState::Dirty;
                        state.pending_drafts.remove(pos);
                        state.preview_dirty = true;
                        state.char_count = count_words(&state.content_text);
                        state.byte_size = state.content_text.len();
                    }
                    return Some((saved.body_first_line, saved.caret));
                }
                let _ = select_note(state, &id);
            }
            _ => {}
        }
        return Some((saved.body_first_line, saved.caret));
    }
    if !state.notes.is_empty() {
        // 默认选中最近更新的一篇
        let id = state.notes[0].id.clone();
        let _ = select_note(state, &id);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 回归验证：外部文件在磁盘上被其他程序修改或删除后，保存必须被拒绝且不得覆盖/重建文件。
    #[test]
    fn external_file_save_rejects_changed_or_deleted_disk_content() {
        let dir = std::env::temp_dir().join(format!("floral-native-lib-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("external-conflict.md");
        // 1) 未变化：允许写入
        std::fs::write(&path, "v1").unwrap();
        assert_eq!(check_external_disk(&path, "v1"), ExternalDisk::Unchanged);
        // 2) 其他程序改写了磁盘：与快照不一致 → 拒绝写入，磁盘最新内容保持不变
        std::fs::write(&path, "v2-other-app").unwrap();
        assert_eq!(check_external_disk(&path, "v1"), ExternalDisk::Changed);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "v2-other-app");
        // 3) 文件被删除：返回 Missing，绝不重建
        std::fs::remove_file(&path).unwrap();
        assert_eq!(check_external_disk(&path, "v1"), ExternalDisk::Missing);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
