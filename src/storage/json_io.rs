//! JSON 原子写入工具。
//!
//! 出自原版 `src-tauri/src/json_io.rs`，仅把 `AppError` 的模块路径改为存储模块。
//! 写流程：同目录临时文件 → 序列化 → `sync_all` 落盘 → 重命名覆盖目标 → 同步父目录。
//! 这样任何时刻磁盘上的目标文件要么是旧的完整内容，要么是新的完整内容。

use super::notes::AppError;
use serde::Serialize;
use std::{
    fs,
    fs::OpenOptions,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
};

/// 把一个可序列化的值以格式化 JSON + 尾换行原子写入 `path`。
pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), AppError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let temp_path = temporary_json_path(path);
    // 写入过程放到独立作用域：先关闭临时文件句柄，再执行 rename，
    // 避免 Windows 上因句柄未释放导致重命名失败。
    //
    // 性能注意：`serde_json::to_writer_pretty` 直接写 `File` 会产生大量 1 字节 write 系统调用
    // （5 MB 索引约 3 秒）；套一层 64 KiB 的 BufWriter 后同样的
    // 格式化 JSON 只需约 17 ms（k10） / 6 ms（k1），输出字节完全一致。
    let write_result = (|| -> Result<(), AppError> {
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&temp_path)?;
        let mut buffered = BufWriter::with_capacity(64 * 1024, file);
        serde_json::to_writer_pretty(&mut buffered, value)?;
        buffered.write_all(b"\n")?;
        // 先 flush 缓冲，再取回 File 做 sync_all，保证落盘顺序正确
        buffered.flush()?;
        let temp_file = buffered
            .into_inner()
            .map_err(|error| AppError::from(error.into_error()))?;
        temp_file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        // 序列化/写入失败会残留半截临时文件；清理掉，避免污染数据目录或下次误读
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    if let Err(error) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(error.into());
    }
    sync_parent_dir(path)?;
    Ok(())
}

/// 临时文件路径：与目标同目录（保证同卷原子重命名），文件名加 `.tmp` 后缀。
fn temporary_json_path(path: &Path) -> PathBuf {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("state.json");
    path.with_file_name(format!("{file_name}.tmp"))
}

/// 非 Windows：同步父目录元数据，确保 rename 本身也持久化。
#[cfg(not(target_os = "windows"))]
fn sync_parent_dir(path: &Path) -> Result<(), AppError> {
    if let Some(parent) = path.parent() {
        fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

/// Windows 不支持对目录句柄做 `sync_all`，rename 已保证原子替换，直接返回成功。
#[cfg(target_os = "windows")]
fn sync_parent_dir(_path: &Path) -> Result<(), AppError> {
    Ok(())
}
