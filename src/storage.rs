//! 存储模块入口。
//!
//! 迁入原版 `src-tauri/src/services/notes.rs` 的 `NoteStore` 与 `src-tauri/src/json_io.rs`，
//! 移出 `tauri::Error` 转换，保持原字段、文件名生成、分类路径、图片引用、导入导出、
//! 索引重建与错误码不变；并按并行实施约定修正隔离、丢失数据、路径与兼容问题。
//!
//! 公开导出：
//! - `NoteStore`、`AppConfig`、`Note`、`NoteMetadata`、`SaveNoteRequest`、`AppError`
//! - `default_store()`：按原版路径解析顺序定位配置/数据目录（默认改为独立 `floral-native`）
//! - `save_checked()`：带冲突检测的保存（新建 / 更新）
//!
//! 本模块全部为同步纯函数式 API，不接触窗口消息，由 UI 线程直接调用。

mod json_io;
mod notes;
#[cfg(test)]
mod tests;

#[allow(unused_imports)]
pub use notes::{AppConfig, AppError, FontFamilies, Note, NoteMetadata, NoteStore, SaveNoteRequest};
// 供 crate 内其他模块（如 library）复用原子正文写入，不对外公开
pub(crate) use notes::write_text_atomic;

/// 按原版路径解析顺序创建默认存储：
/// 1. 配置目录：`FLORAL_NOTEPAPER_CONFIG_DIR` → `%APPDATA%\floral-native` → 当前目录 `floral-native`；
/// 2. 数据目录：`FLORAL_NOTEPAPER_DATA_DIR` → 显式配置目录中 `config.json` 的 `dataDir`/旧 `notesDir`
///    → `%USERPROFILE%\Documents\floral-native` → 当前目录 `floral-native-data`。
///
/// 与旧版的差异：不再自动扫描旧版个人文库 `花笺`，配置损坏时返回 `configCorrupt`
/// 且保留原文件不动。
pub fn default_store() -> Result<NoteStore, AppError> {
    notes::default_store()
}

/// 带冲突检查的保存入口（`base = None` 新建，`base = Some` 更新）。
///
/// 更新时以磁盘当前状态为准做乐观并发控制：
/// 1. 笔记已被删除 → 返回 `noteNotFound`，不重建文件；
/// 2. 磁盘标题与 `base.title` 不同 → 拒绝写入，返回 `saveConflict`（`conflict = title`），
///    磁盘上的最新标题保持不变；
/// 3. 磁盘正文与 `base.content` 不同 → 拒绝写入，返回 `saveConflict`（`conflict = content`），
///    `details.category` 给出磁盘最新分类；
/// 4. 正文与标题一致、仅分类不同（例如在快记编辑期间主窗把笔记移到了别的分类）→
///    以磁盘上的最新分类为准，除非调用方显式请求了不同于 `base.category` 的新分类。
///
/// 所有写入最终走 `NoteStore` 的原子写入路径，因此不会出现半截文件。
pub fn save_checked(
    store: &NoteStore,
    base: Option<&Note>,
    request: SaveNoteRequest,
) -> Result<Note, AppError> {
    let Some(base) = base else {
        // 新建：没有可对照的旧版本，直接走原版创建流程
        return store.create_note(request);
    };

    // 读取磁盘最新状态：笔记被外部删除时 read_note 返回 noteNotFound
    let disk = store.read_note(&base.id)?;

    // 标题冲突：先于正文判断，避免用户在看不清标题的情况下覆盖
    if disk.title != base.title {
        return Err(AppError::new(
            "saveConflict",
            format!(
                "笔记标题已被其他窗口修改为「{}」，已保留最新内容",
                disk.title
            ),
        )
        .with_detail("conflict", "title")
        .with_detail("noteId", &base.id)
        .with_detail("baseTitle", &base.title)
        .with_detail("diskTitle", &disk.title));
    }

    // 正文冲突：磁盘正文与草稿所依据的快照不一致，拒绝覆盖
    if disk.content != base.content {
        return Err(AppError::new(
            "saveConflict",
            "笔记正文已被其他窗口修改，已保留最新内容，请先手动合并",
        )
        .with_detail("conflict", "content")
        .with_detail("noteId", &base.id)
        .with_detail("category", &disk.category));
    }

    // 正文一致：分类以磁盘最新为准（主窗移动分类后快记仍持有旧分类快照）。
    // 只有调用方明确要求了“不同于 base 的新分类”时才采用请求值。
    let mut final_request = request;
    if final_request.category == base.category {
        final_request.category = disk.category.clone();
    }

    // 复用原版更新流程：标题变化、重命名文件、更新索引、回收旧路径
    store.update_note(&base.id, final_request)
}

/// 判断一个文本内容是否与快照不同，供 UI 侧快速判断“是否有未保存修改”时复用。
/// （纯工具函数，不读写磁盘。）
pub fn has_unsaved_changes(base: &Note, current_title: &str, current_content: &str) -> bool {
    base.content != current_content || base.title != current_title
}
