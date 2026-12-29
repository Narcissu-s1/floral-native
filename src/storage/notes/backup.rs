use super::{validate_category_name, AppConfig, MetadataFile, NoteStore, DATA_DIR_ITEMS};
use std::{
    collections::HashSet,
    fs::{self, File},
    io,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
};
use uuid::Uuid;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const FORMAT: &str = "floral-native/1";

#[derive(serde::Serialize, serde::Deserialize)]
struct Manifest {
    format: String,
    notes: usize,
    entries: usize,
}

fn valid_name(name: &str, dir: bool) -> bool {
    let path = name.strip_suffix('/').unwrap_or(name);
    let parts: Vec<_> = path.split('/').collect();
    if parts
        .iter()
        .any(|s| validate_category_name(s).is_err() || s.contains('\0'))
    {
        return false;
    }
    if dir {
        return matches!(
            parts.as_slice(),
            ["notes" | "images" | "backgrounds"] | ["notes" | "images", _]
        );
    }
    let ext = Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match parts.as_slice() {
        ["config.json" | "metadata.json" | "floral.json"] => true,
        ["notes", _] | ["notes", _, _] => ext == "md",
        ["images", _, _] | ["images" | "backgrounds", _] => matches!(
            ext.as_str(),
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "ico" | "tif" | "tiff"
        ),
        _ => false,
    }
}

fn write_item(zip: &mut ZipWriter<io::BufWriter<File>>, path: &Path, name: &str) -> Result<usize> {
    let mut entries = 1;
    let meta = path.symlink_metadata()?;
    // 禁止通过目录联接或符号链接把笔记库以外的文件带入备份。
    if meta.file_attributes() & 0x400 != 0 || !valid_name(name, meta.is_dir()) {
        return Err(format!("不支持的备份条目：{name}").into());
    }
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    if meta.is_dir() {
        zip.add_directory(format!("{name}/"), options)?;
        for item in fs::read_dir(path)? {
            let item = item?;
            let file = item.file_name().into_string().map_err(|_| "无法读取文件名")?;
            entries += write_item(zip, &item.path(), &format!("{name}/{file}"))?;
        }
    } else {
        zip.start_file(name, options.large_file(meta.len() >= u32::MAX as u64))?;
        if io::copy(&mut File::open(path)?, zip)? != meta.len() {
            return Err(format!("文件在导出期间发生变化：{name}").into());
        }
    }
    Ok(entries)
}

fn validate_notes(root: &Path) -> Result<usize> {
    let metadata: MetadataFile =
        serde_json::from_reader(io::BufReader::new(File::open(root.join("metadata.json"))?))?;
    let store = NoteStore::new(root.to_owned(), root.to_owned());
    let mut ids = HashSet::new();
    let mut files = HashSet::new();
    for note in &metadata.notes {
        NoteStore::validate_note_id_path(&note.id)?;
        let path = store.checked_note_path(&note.file_name, &note.category)?;
        if !ids.insert(note.id.to_lowercase()) || !files.insert(path.to_string_lossy().to_lowercase()) {
            return Err("索引包含重复的笔记或文件".into());
        }
        if !path.is_file() || !super::is_markdown_path(&path) {
            return Err(format!("找不到笔记正文：{}", note.file_name).into());
        }
        fs::read_to_string(path)?;
    }
    Ok(metadata.notes.len())
}

impl NoteStore {
    pub fn export_data(&self, destination: &Path) -> Result<usize> {
        let dir = destination.parent().ok_or("请选择备份保存位置")?;
        let parent = dir.canonicalize()?;
        let inside_library = DATA_DIR_ITEMS.iter().any(|name| {
            self.data_dir
                .join(name)
                .canonicalize()
                .is_ok_and(|path| parent.starts_with(path))
        });
        if !destination
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
            || inside_library
        {
            return Err("请把 ZIP 保存到笔记、图片和背景文件夹以外的位置".into());
        }
        let temp = dir.join(format!(".floral-{}.tmp", Uuid::new_v4()));
        let file = File::create_new(&temp)?;
        let result = self.write_backup(file).and_then(|count| {
            fs::rename(&temp, destination)?;
            Ok(count)
        });
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }

    fn write_backup(&self, file: File) -> Result<usize> {
        let mut config = self.load_config()?;
        config.data_dir = None;
        let mut zip = ZipWriter::new(io::BufWriter::new(file));
        let mut entries = 0;
        for item in DATA_DIR_ITEMS {
            let path = self.data_dir.join(item);
            if path.try_exists()? {
                entries += write_item(&mut zip, &path, item)?;
            }
        }
        let count = validate_notes(&self.data_dir)?;
        let bg = Path::new(&config.background_image_path);
        let backgrounds = self.data_dir.join("backgrounds");
        config.background_image_path = if bg.is_file() {
            if bg.parent() == Some(backgrounds.as_path()) {
                format!("backgrounds/{}", bg.file_name().unwrap().to_string_lossy())
            } else {
                let ext = bg
                    .extension()
                    .and_then(|v| v.to_str())
                    .ok_or("背景图片格式无效")?;
                let name = format!("backgrounds/{}.{ext}", Uuid::new_v4());
                entries += write_item(&mut zip, bg, &name)?;
                name
            }
        } else {
            String::new()
        };
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        zip.start_file("config.json", options)?;
        serde_json::to_writer(&mut zip, &config)?;
        zip.start_file("floral.json", options)?;
        serde_json::to_writer(
            &mut zip,
            &Manifest {
                format: FORMAT.into(),
                notes: count,
                entries: entries + 2,
            },
        )?;
        zip.finish()?.into_inner()?.sync_all()?;
        Ok(count)
    }

    pub fn prepare_import(&self, source: &Path) -> Result<Import> {
        let mut zip = ZipArchive::new(File::open(source)?)?;
        let path = self.data_dir.join(format!(".import-{}", Uuid::new_v4()));
        let local = self.load_config()?;
        fs::create_dir(&path)?;
        let mut import = Import {
            path,
            count: 0,
            config: local,
            keep: false,
        };
        let mut seen = HashSet::new();
        for i in 0..zip.len() {
            let mut item = zip.by_index(i)?;
            let name = item.name().to_owned();
            // 本程序生成的 ZIP 使用 Store 模式，逐项校验路径、实际长度和 CRC。
            if item.compression() != CompressionMethod::Stored
                || item.compressed_size() != item.size()
                || item.is_symlink()
                || !valid_name(&name, item.is_dir())
                || !seen.insert(name.trim_end_matches('/').to_lowercase())
            {
                return Err(format!("无效的备份条目：{name}").into());
            }
            let dest = import.path.join(&name);
            if item.is_dir() {
                fs::create_dir_all(dest)?;
            } else {
                fs::create_dir_all(dest.parent().ok_or("备份路径无效")?)?;
                let mut output = File::create_new(dest)?;
                if io::copy(&mut item, &mut output)? != item.size() {
                    return Err("备份文件不完整".into());
                }
            }
        }
        let manifest: Manifest = serde_json::from_slice(&fs::read(import.path.join("floral.json"))?)?;
        import.count = validate_notes(&import.path)?;
        if manifest.format != FORMAT
            || manifest.notes != import.count
            || manifest.entries != zip.len()
            || !import.path.join("notes").is_dir()
        {
            return Err("备份格式或笔记数量不匹配".into());
        }
        let mut config: AppConfig = serde_json::from_slice(&fs::read(import.path.join("config.json"))?)?;
        if !(10..=32).contains(&config.font_size) || !(10..=32).contains(&config.surface_font_size) {
            return Err("备份中的字号超出允许范围".into());
        }
        let bg = &config.background_image_path;
        if !bg.is_empty() {
            if !bg.starts_with("backgrounds/") || !valid_name(bg, false) || !import.path.join(bg).is_file() {
                return Err("备份中的背景图片无效".into());
            }
            config.background_image_path = self.data_dir.join(bg).to_string_lossy().into_owned();
        }
        config.data_dir = import.config.data_dir.take();
        config.global_shortcut = import.config.global_shortcut.clone();
        config.toggle_visibility_shortcut = import.config.toggle_visibility_shortcut.clone();
        config.autostart = import.config.autostart;
        import.config = config;
        Ok(import)
    }
}

pub struct Import {
    path: PathBuf,
    pub count: usize,
    config: AppConfig,
    keep: bool,
}

impl Import {
    pub fn restore(mut self, store: &NoteStore) -> Result<PathBuf> {
        let root = store.data_dir();
        let backup = root.join(format!(
            "花笺-导入前-{}-{}.zip",
            chrono::Local::now().format("%Y%m%d-%H%M%S"),
            &Uuid::new_v4().to_string()[..8]
        ));
        store.export_data(&backup)?;
        let previous = self.path.join("previous");
        fs::create_dir(&previous)?;
        // 每一次重命名都登记逆操作，配置最后提交。忽略数据目录里的其他文件。
        let mut moves = Vec::new();
        let mut move_item = |from: PathBuf, to: PathBuf| -> io::Result<()> {
            if from.try_exists()? {
                fs::rename(&from, &to)?;
                moves.push((to, from));
            }
            Ok(())
        };
        let result = (|| -> Result<()> {
            for item in DATA_DIR_ITEMS {
                move_item(root.join(item), previous.join(item))?;
                move_item(self.path.join(item), root.join(item))?;
            }
            store.save_config(self.config.clone())?;
            Ok(())
        })();
        store.invalidate_index_cache();
        if let Err(error) = result {
            let mut failed = false;
            for (from, to) in moves.into_iter().rev() {
                if fs::rename(from, to).is_err() {
                    failed = true;
                }
            }
            if failed {
                let recovery = self.path.clone();
                self.keep = true;
                return Err(format!(
                    "恢复原目录失败，已保留 {} 和 {}",
                    recovery.display(),
                    backup.display()
                )
                .into());
            }
            return Err(error);
        }
        Ok(backup)
    }
}

impl Drop for Import {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}
