//! `save_checked` 回归测试。
//!
//! 每个用例都在系统临时目录下的独立子目录中真实读写文件，不读取任何真实用户库。
//! 覆盖：
//! 1. 同一笔记两个窗口：A 窗口先保存，B 窗口持有旧稿与旧快照再保存 → 正文冲突拒写；
//! 2. 标题冲突：磁盘标题已被修改 → 拒写并保留最新标题；
//! 3. 分类移动：主窗把笔记移到新分类后，快记用旧快照保存 → 保留磁盘最新分类；
//! 4. 磁盘已删除：保存返回 `noteNotFound`，不重建正文与索引。

use super::json_io::write_json_atomic;
use super::*;
use std::fs;
use std::path::PathBuf;

/// 创建隔离的临时测试存储（配置目录与数据目录都位于独立子目录，并预写默认配置）。
fn isolated_store(name: &str) -> NoteStore {
    let base = std::env::var_os("FLORAL_NOTEPAPER_TEST_TEMP_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("floral-native-storage-tests"))
        .join("save-checked");
    let root = base.join(name);
    // 每个用例独占自己的目录：先清掉上次残留（仅限本测试自己的命名空间）
    if root.exists() {
        fs::remove_dir_all(&root).expect("清理上次测试目录");
    }
    let config_dir = root.join("config");
    let data_dir = root.join("data");
    fs::create_dir_all(&config_dir).expect("创建配置目录");
    fs::create_dir_all(&data_dir).expect("创建数据目录");
    let store = NoteStore::new(config_dir, data_dir);
    // 预写隔离配置：dataDir 指向本用例数据目录，避免默认目录解析触碰到其他位置
    let config = store.load_config().expect("初始化默认配置");
    write_json_atomic(&store.config_path(), &config).expect("写入隔离配置");
    store
}

/// 新建一条笔记并返回创建结果（作为“打开编辑器时的快照”）。
fn create_sample(store: &NoteStore, title: &str, content: &str) -> Note {
    store
        .create_note(SaveNoteRequest {
            title: title.into(),
            content: content.into(),
            category: String::new(),
        })
        .expect("创建示例笔记")
}

#[test]
fn save_checked_rejects_stale_draft_when_other_window_saved_first() {
    let store = isolated_store("content-conflict");
    let base = create_sample(&store, "会议纪要", "第一版正文");

    // 窗口 A：基于同一快照修改正文并成功保存
    let saved_a = save_checked(
        &store,
        Some(&base),
        SaveNoteRequest {
            title: "会议纪要".into(),
            content: "A 窗口写入的新正文".into(),
            category: base.category.clone(),
        },
    )
    .expect("窗口 A 首次保存应成功");
    assert_eq!(saved_a.content, "A 窗口写入的新正文");

    // 窗口 B：仍持有旧快照 base 与自己的旧稿，后保存
    let error = save_checked(
        &store,
        Some(&base),
        SaveNoteRequest {
            title: "会议纪要".into(),
            content: "B 窗口基于旧稿的修改".into(),
            category: base.category.clone(),
        },
    )
    .expect_err("窗口 B 持有旧快照保存必须被拒绝");
    assert_eq!(error.code, "saveConflict");
    assert_eq!(
        error.details.get("conflict").map(String::as_str),
        Some("content")
    );
    assert_eq!(
        error.details.get("noteId").map(String::as_str),
        Some(base.id.as_str())
    );

    // 磁盘上仍是窗口 A 的最新内容，B 的旧稿没有覆盖它
    let disk = store.read_note(&base.id).expect("读取磁盘笔记");
    assert_eq!(disk.content, "A 窗口写入的新正文");
    // 索引里的摘要与字数同步为 A 的内容
    let listed = store.list_notes().expect("列出笔记");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].preview, "A 窗口写入的新正文");

    // 冲突被处理后：窗口 B 以磁盘最新内容为新快照重新保存，可以正常写入
    let retried = save_checked(
        &store,
        Some(&disk),
        SaveNoteRequest {
            title: disk.title.clone(),
            content: "合并后的最终正文".into(),
            category: disk.category.clone(),
        },
    )
    .expect("基于最新快照保存应成功");
    assert_eq!(retried.content, "合并后的最终正文");
    assert_eq!(
        store.read_note(&base.id).unwrap().content,
        "合并后的最终正文"
    );
}

#[test]
fn save_checked_rejects_title_conflict_and_keeps_latest_title() {
    let store = isolated_store("title-conflict");
    let base = create_sample(&store, "旧标题", "相同正文");

    // 另一个窗口先把标题改成新标题（正文不变）
    let renamed = save_checked(
        &store,
        Some(&base),
        SaveNoteRequest {
            title: "新标题".into(),
            content: "相同正文".into(),
            category: base.category.clone(),
        },
    )
    .expect("另一个窗口修改标题应成功");
    assert_eq!(renamed.title, "新标题");

    // 本窗口仍拿着旧标题快照保存（即使正文完全一致）→ 标题冲突拒写
    let error = save_checked(
        &store,
        Some(&base),
        SaveNoteRequest {
            title: "旧标题".into(),
            content: "相同正文".into(),
            category: base.category.clone(),
        },
    )
    .expect_err("标题冲突必须拒写");
    assert_eq!(error.code, "saveConflict");
    assert_eq!(
        error.details.get("conflict").map(String::as_str),
        Some("title")
    );
    assert_eq!(
        error.details.get("baseTitle").map(String::as_str),
        Some("旧标题")
    );
    assert_eq!(
        error.details.get("diskTitle").map(String::as_str),
        Some("新标题")
    );

    // 磁盘标题保持最新，未被旧快照覆盖
    let disk = store.read_note(&base.id).expect("读取磁盘笔记");
    assert_eq!(disk.title, "新标题");
    assert_eq!(disk.file_name, renamed.file_name);
    assert!(store
        .data_dir()
        .join("notes")
        .join(&renamed.file_name)
        .exists());

    // 另一窗口改写正文并移动到“科研”分类后，本窗口基于旧快照保存：
    // 正文冲突错误明细里带出磁盘最新分类“科研”
    let disk = store.read_note(&base.id).expect("读取磁盘笔记");
    let written = save_checked(
        &store,
        Some(&disk),
        SaveNoteRequest {
            title: "新标题".into(),
            content: "另一窗口改写的正文".into(),
            category: disk.category.clone(),
        },
    )
    .expect("改写正文");
    store
        .move_note_to_category(&base.id, "科研")
        .expect("移动分类");
    let conflict = save_checked(
        &store,
        Some(&disk),
        SaveNoteRequest {
            title: "新标题".into(),
            content: "基于旧正文的草稿".into(),
            category: disk.category.clone(),
        },
    )
    .expect_err("正文冲突");
    assert_eq!(conflict.code, "saveConflict");
    assert_eq!(
        conflict.details.get("conflict").map(String::as_str),
        Some("content")
    );
    assert_eq!(
        conflict.details.get("category").map(String::as_str),
        Some("科研")
    );
    // 磁盘仍是“另一窗口改写的正文”，草稿没有覆盖它
    assert_eq!(
        store.read_note(&written.id).unwrap().content,
        "另一窗口改写的正文"
    );
}

#[test]
fn save_checked_keeps_latest_category_after_note_moved_to_another_category() {
    let store = isolated_store("category-moved");
    let base = create_sample(&store, "待归类笔记", "初始正文");
    assert_eq!(base.category, "");

    // 模拟主窗把笔记从“未分类”移动到“工作”分类
    let moved = store
        .move_note_to_category(&base.id, "工作")
        .expect("移动笔记到工作分类");
    assert_eq!(moved.category, "工作");

    // 模拟快记窗口仍持有旧快照 base（category 为空），在快记里改正文后保存
    let saved = save_checked(
        &store,
        Some(&base),
        SaveNoteRequest {
            title: "待归类笔记".into(),
            content: "快记里补充的正文".into(),
            category: base.category.clone(), // 旧快照中的空分类
        },
    )
    .expect("正文一致时保存应成功");
    // 关键断言：保存后仍保留磁盘上的最新分类“工作”
    assert_eq!(saved.category, "工作");
    assert_eq!(saved.content, "快记里补充的正文");

    let disk = store.read_note(&base.id).expect("读取磁盘笔记");
    assert_eq!(disk.category, "工作");
    assert_eq!(disk.content, "快记里补充的正文");
    // 正文文件位于 notes/工作/ 下，未分类根目录没有残留副本
    assert!(store
        .data_dir()
        .join("notes")
        .join("工作")
        .join(&disk.file_name)
        .exists());
    assert!(!store
        .data_dir()
        .join("notes")
        .join(&disk.file_name)
        .exists());
    // 列表中的分类同步为“工作”
    let listed = store.list_notes().expect("列出笔记");
    assert_eq!(listed[0].category, "工作");

    // 调用方显式要求不同于 base 的分类时，仍按请求值保存（这里是用户主动改分类）
    let saved_elsewhere = save_checked(
        &store,
        Some(&disk),
        SaveNoteRequest {
            title: "待归类笔记".into(),
            content: "再改一次正文".into(),
            category: "学习".into(),
        },
    )
    .expect("显式修改分类应成功");
    assert_eq!(saved_elsewhere.category, "学习");
    assert!(store
        .data_dir()
        .join("notes")
        .join("学习")
        .join(&saved_elsewhere.file_name)
        .exists());
}

#[test]
fn save_checked_does_not_recreate_deleted_note() {
    let store = isolated_store("deleted-note");
    let base = create_sample(&store, "将被删除", "删除前正文");
    let note_path = store.data_dir().join("notes").join(&base.file_name);
    assert!(note_path.exists());

    // 另一窗口删除了这条笔记
    store.delete_note(&base.id).expect("删除笔记");
    assert!(store.list_notes().expect("列出笔记").is_empty());

    // 本窗口仍持有旧快照保存 → 返回 noteNotFound，不重建正文与索引
    let error = save_checked(
        &store,
        Some(&base),
        SaveNoteRequest {
            title: "将被删除".into(),
            content: "删除后旧窗口的草稿".into(),
            category: base.category.clone(),
        },
    )
    .expect_err("已删除笔记的旧快照保存必须失败");
    assert_eq!(error.code, "noteNotFound");
    assert_eq!(
        error.details.get("noteId").map(String::as_str),
        Some(base.id.as_str())
    );

    assert!(!note_path.exists(), "被删除笔记的正文不应被重建");
    assert!(store.list_notes().expect("再次列出笔记").is_empty());
    let metadata = fs::read_to_string(store.metadata_path()).expect("读取索引");
    assert!(
        !metadata.contains(&base.id),
        "索引中不应重新出现已删除的笔记 ID"
    );
    // 直接读取该 ID 仍是 noteNotFound
    assert_eq!(store.read_note(&base.id).unwrap_err().code, "noteNotFound");
}

#[test]
fn save_checked_none_base_creates_new_note() {
    let store = isolated_store("create-new");
    let created = save_checked(
        &store,
        None,
        SaveNoteRequest {
            title: "新建笔记".into(),
            content: "新建正文".into(),
            category: "工作".into(),
        },
    )
    .expect("base 为 None 时应新建笔记");
    assert_eq!(created.title, "新建笔记");
    assert_eq!(created.category, "工作");
    assert!(store
        .data_dir()
        .join("notes")
        .join("工作")
        .join(&created.file_name)
        .exists());
    let notes = store.list_notes().expect("列出笔记");
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].id, created.id);
}

// ---------------------------------------------------------------------------
// 缓存优化后的回归：外部变更识别、坏索引恢复、路径校验、删除/移动/重命名后列表一致
// ---------------------------------------------------------------------------

#[test]
fn detects_external_write_without_internal_save() {
    let store = isolated_store("external-change");
    let base = create_sample(&store, "外部修改", "窗口内版本");

    // 预热索引缓存
    assert_eq!(store.read_note(&base.id).unwrap().content, "窗口内版本");

    // 外部程序直接改写正文文件（不经过 NoteStore）
    let note_path = store.data_dir().join("notes").join(&base.file_name);
    fs::write(&note_path, "外部程序写入的新内容，长度不同").expect("外部改写正文");
    assert_eq!(
        store.read_note(&base.id).expect("读取外部修改").content,
        "外部程序写入的新内容，长度不同"
    );

    // 外部把索引中该笔记的标题也改掉（metadata.json 指纹变化 → 缓存失效重新读盘）
    let mut metadata: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(store.metadata_path()).unwrap()).unwrap();
    metadata["notes"][0]["title"] = serde_json::Value::String("外部改的标题".into());
    metadata["notes"][0]["preview"] = serde_json::Value::String("外部改的预览".into());
    fs::write(
        store.metadata_path(),
        serde_json::to_string_pretty(&metadata).unwrap(),
    )
    .expect("外部改写索引");
    let listed = store.list_notes().expect("外部改索引后列出");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].title, "外部改的标题");
    assert_eq!(listed[0].preview, "外部改的预览");

    // 外部把正文删掉 → list_notes 不再返回该条，read_note 报错
    fs::remove_file(&note_path).expect("外部删除正文");
    assert!(store.list_notes().expect("外部删正文后列出").is_empty());
    assert!(store.read_note(&base.id).is_err());
}

#[test]
fn recovers_from_corrupted_metadata_after_cache_is_warm() {
    let store = isolated_store("corrupt-after-warm");
    let first = create_sample(&store, "损坏恢复一", "正文一");
    let second = store
        .create_note(SaveNoteRequest {
            title: "损坏恢复二".into(),
            content: "# 标题\n正文二".into(),
            category: "工作".into(),
        })
        .expect("创建第二条");

    // 预热缓存
    assert_eq!(store.list_notes().expect("预热列出").len(), 2);

    // 外部把 metadata.json 写坏（长度与修改时间都变化）
    fs::write(store.metadata_path(), "{ broken json after cache warm").expect("写坏索引");
    let repaired = store.list_notes().expect("坏索引自动重建");
    let ids: Vec<_> = repaired.iter().map(|n| n.id.as_str()).collect();
    assert_eq!(repaired.len(), 2);
    assert!(ids.contains(&first.id.as_str()));
    assert!(ids.contains(&second.id.as_str()));
    // 分类从目录结构恢复
    let second_meta = repaired.iter().find(|n| n.id == second.id).unwrap();
    assert_eq!(second_meta.category, "工作");
    // 损坏原件被备份保留
    let has_backup = fs::read_dir(store.data_dir())
        .expect("读数据目录")
        .filter_map(|e| e.ok())
        .any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("metadata.corrupt-")
        });
    assert!(has_backup, "损坏索引应备份保留");

    // 恢复后再走正常读写仍然一致
    assert_eq!(store.read_note(&first.id).unwrap().content, "正文一");
    let third = store
        .create_note(SaveNoteRequest {
            title: "恢复后新增".into(),
            content: "正文三".into(),
            category: String::new(),
        })
        .expect("恢复后新增");
    assert_eq!(store.list_notes().expect("恢复后列出").len(), 3);
    assert_eq!(store.read_note(&third.id).unwrap().content, "正文三");
}

#[test]
fn list_notes_ignores_outside_symlink_category_and_tampered_index() {
    let store = isolated_store("symlink-and-tamper");
    let note = create_sample(&store, "正常笔记", "正常正文");
    // 预热缓存
    assert_eq!(store.list_notes().unwrap().len(), 1);

    // 在数据目录外创建一个“外部.md”，并尝试用目录联接/符号链接把 notes/越界分类 指过去
    let outside = store.data_dir().parent().unwrap().join("outside-dir");
    fs::create_dir_all(&outside).expect("创建外部目录");
    fs::write(outside.join("outside.md"), "目录外内容").expect("写外部文件");
    let link_path = store.data_dir().join("notes").join("越界分类");
    #[cfg(windows)]
    let linked = std::process::Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            link_path.to_str().unwrap(),
            outside.to_str().unwrap(),
        ])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    #[cfg(not(windows))]
    let linked = std::os::unix::fs::symlink(&outside, &link_path).is_ok();

    // 无论链接是否创建成功，篡改索引指向该外部文件都不得出现在列表里
    let mut metadata: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(store.metadata_path()).unwrap()).unwrap();
    let tampered = serde_json::json!({
        "id": "evil-id",
        "title": "越界条目",
        "fileName": "outside.md",
        "category": "越界分类",
        "createdAt": "2026-01-01T00:00:00Z",
        "updatedAt": "2026-01-01T00:00:00Z",
        "wordCount": 5,
        "preview": "目录外内容"
    });
    metadata["notes"].as_array_mut().unwrap().push(tampered);
    fs::write(
        store.metadata_path(),
        serde_json::to_string_pretty(&metadata).unwrap(),
    )
    .unwrap();

    let listed = store.list_notes().expect("列出");
    assert_eq!(listed.len(), 1, "越界条目应被过滤: linked={linked}");
    assert_eq!(listed[0].id, note.id);
    assert_eq!(store.read_note("evil-id").unwrap_err().code, "unsafePath");

    // 清理创建的联接，避免影响后续清理
    if linked {
        let _ = fs::remove_dir(&link_path);
    }
    let _ = fs::remove_dir_all(&outside);
}

#[test]
fn cache_stays_consistent_across_mutations() {
    let store = isolated_store("mutation-consistency");
    let a = create_sample(&store, "A", "甲");
    let b = store
        .create_note(SaveNoteRequest {
            title: "B".into(),
            content: "乙".into(),
            category: "工作".into(),
        })
        .expect("创建 B");
    store.create_category("学习").expect("创建学习分类");
    store.rename_category("工作", "项目").expect("重命名分类");
    assert_eq!(store.read_note(&b.id).unwrap().category, "项目");
    assert_eq!(store.list_notes().unwrap().len(), 2);

    store.move_note_to_category(&a.id, "学习").expect("移动 A");
    let listed = store.list_notes().unwrap();
    assert_eq!(
        listed.iter().find(|n| n.id == a.id).unwrap().category,
        "学习"
    );

    store.delete_category("项目").expect("删除分类 项目");
    assert_eq!(store.read_note(&b.id).unwrap().category, "");
    let listed = store.list_notes().unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed.iter().find(|n| n.id == b.id).unwrap().category, "");

    // 图片保存/清理在缓存温热的存储上仍正常
    let rel = store
        .save_image(&a.id, b"\x89PNG\r\n\x1a\nfake", "png")
        .expect("保存图片");
    assert!(store.data_dir().join(&rel).exists());
    let removed = store
        .clean_unused_images(&a.id, "正文不引用图片")
        .expect("清理未引用图片");
    assert_eq!(removed.len(), 1);

    store.delete_note(&b.id).expect("删除 B");
    assert_eq!(store.list_notes().unwrap().len(), 1);
    assert_eq!(store.read_note(&b.id).unwrap_err().code, "noteNotFound");
}

// ---------------------------------------------------------------------------
// 附件清理保护（D7）：已保存正文引用、其它笔记引用、路径变体、读取失败不清理、走回收站
// ---------------------------------------------------------------------------

/// 向指定笔记图片目录写入一张合成图片，返回相对路径（images/<note_id>/<file>）。
fn write_sample_image(store: &NoteStore, note_id: &str, file_name: &str) -> String {
    let dir = store.images_dir(note_id);
    fs::create_dir_all(&dir).expect("创建图片目录");
    fs::write(dir.join(file_name), b"\x89PNG\r\n\x1a\nfake").expect("写入合成图片");
    format!("images/{note_id}/{file_name}")
}

#[test]
fn clean_unused_images_keeps_images_referenced_by_saved_content() {
    let store = isolated_store("clean-keeps-saved");
    let note = create_sample(&store, "图文", "![](images/placeholder/a.png)");
    // 用真实 ID 重新保存一条引用图片的已保存正文
    let image_name = "pic.png";
    let relative = write_sample_image(&store, &note.id, image_name);
    store
        .update_note(
            &note.id,
            SaveNoteRequest {
                title: "图文".into(),
                content: format!("正文引用：![]({relative})"),
                category: String::new(),
            },
        )
        .expect("保存引用图片的正文");

    // 模拟“用户在编辑器里删掉了图片引用但未保存”：传入的当前文本不含引用
    let removed = store
        .clean_unused_images(&note.id, "正文已删掉图片那一行")
        .expect("清理不应报错");
    assert!(removed.is_empty(), "已保存正文引用的图片不得被清理：{removed:?}");
    assert!(store.data_dir().join(&relative).exists(), "已保存正文引用的图片必须仍在");
}

#[test]
fn clean_unused_images_protects_images_referenced_by_other_notes() {
    let store = isolated_store("clean-other-note");
    let owner = create_sample(&store, "发起清理的笔记", "没有图片引用");
    let other = create_sample(&store, "另一篇笔记", "占位");
    let relative = write_sample_image(&store, &owner.id, "shared.png");
    store
        .update_note(
            &other.id,
            SaveNoteRequest {
                title: "另一篇笔记".into(),
                content: format!("另一篇正文引用：![]({relative})"),
                category: String::new(),
            },
        )
        .expect("保存另一篇笔记引用");

    let removed = store
        .clean_unused_images(&owner.id, "")
        .expect("清理不应报错");
    assert!(removed.is_empty(), "其它笔记正文引用的图片不得被清理：{removed:?}");
    assert!(store.data_dir().join(&relative).exists(), "被其它笔记引用的图片必须仍在");
}

#[test]
fn clean_unused_images_recognizes_path_variants() {
    let store = isolated_store("clean-path-variants");
    let note = create_sample(&store, "路径变体", "占位");
    // 四种在预览解析中与 images/<id>/<file> 等价的写法
    let slash = format!("images/{}/a.png", note.id);
    let backslash = slash.replace('/', "\\");
    let upper = slash.to_uppercase();
    let dotted = format!("images//{}/./a.png", note.id);
    let encoded = format!("images/{}/b%20c.png", note.id);

    for name in ["a.png", "b c.png"] {
        write_sample_image(&store, &note.id, name);
    }
    write_sample_image(&store, &note.id, "unused.png");

    store
        .update_note(
            &note.id,
            SaveNoteRequest {
                title: "路径变体".into(),
                content: format!("反斜杠：![]({backslash})\n大写：![]({upper})\n带点段：![]({dotted})\n编码：![]({encoded})"),
                category: String::new(),
            },
        )
        .expect("保存路径变体引用");

    let removed = store
        .clean_unused_images(&note.id, "")
        .expect("清理不应报错");
    assert_eq!(removed, vec!["unused.png".to_string()], "只应清理真正未引用的图片");
    assert!(store.images_dir(&note.id).join("a.png").exists(), "路径变体引用的图片必须保留");
    assert!(store.images_dir(&note.id).join("b c.png").exists(), "编码引用路径的图片必须保留");
}

#[test]
fn clean_unused_images_aborts_without_deleting_when_saved_note_unreadable() {
    let store = isolated_store("clean-read-failure");
    let note = create_sample(&store, "待清理", "无引用");
    let other = create_sample(&store, "损坏笔记", "占位");
    let relative = write_sample_image(&store, &note.id, "keep.png");

    // 让另一篇笔记的正文无法按 UTF-8 读取：写入非法字节
    let other_path = store.data_dir().join("notes").join(&other.file_name);
    fs::write(&other_path, [0xFF, 0xFE, 0xFD]).expect("写入无法解码的正文");

    let result = store.clean_unused_images(&note.id, "");
    assert!(result.is_err(), "任一已保存正文读取失败时必须中止清理");
    let error = result.unwrap_err();
    assert_eq!(error.code, "imageCleanupAborted");
    assert_eq!(
        error.details.get("noteId").map(String::as_str),
        Some(other.id.as_str())
    );
    assert!(store.data_dir().join(&relative).exists(), "读取失败时不得删除任何图片");
}

#[test]
fn clean_unused_images_recycles_unused_images_and_removes_empty_dir() {
    let store = isolated_store("clean-recycle");
    let note = create_sample(&store, "干净回收", "无引用");
    let relative = write_sample_image(&store, &note.id, "orphan.png");

    let removed = store
        .clean_unused_images(&note.id, "")
        .expect("清理未引用图片应成功");
    assert_eq!(removed, vec!["orphan.png".to_string()]);
    assert!(!store.data_dir().join(&relative).exists(), "未引用图片应从图片目录移走");
    assert!(!store.images_dir(&note.id).exists(), "图片目录为空时应被移除");
}

// ---------------------------------------------------------------------------
// 改名 / 移动分类 / 删除分类的索引写入失败回滚（D7）
// ---------------------------------------------------------------------------

/// 人为制造 metadata.json 写入失败：在同目录放一个同名临时目录，使临时文件无法创建。
fn block_metadata_write(store: &NoteStore) -> PathBuf {
    let blocker = store.data_dir().join("metadata.json.tmp");
    fs::create_dir_all(&blocker).expect("创建临时目录阻断索引写入");
    blocker
}

#[test]
fn rename_category_rolls_back_when_metadata_write_fails() {
    let store = isolated_store("rename-category-rollback");
    let note = store
        .create_note(SaveNoteRequest {
            title: "分类内笔记".into(),
            content: "正文".into(),
            category: "工作".into(),
        })
        .expect("创建分类内笔记");
    assert_eq!(store.read_note(&note.id).unwrap().category, "工作");

    let blocker = block_metadata_write(&store);
    let error = store
        .rename_category("工作", "项目")
        .expect_err("索引写入失败时应报错");
    assert!(matches!(error.code.as_str(), "io" | "json"), "unexpected code: {}", error.code);
    assert_eq!(
        error.details.get("recoveredPath").map(String::as_str),
        Some(store.data_dir().join("notes").join("工作").display().to_string().as_str()),
        "成功回滚后应附带恢复后的目录位置"
    );

    // 目录名已回滚，索引与磁盘仍然一致
    let notes_dir = store.data_dir().join("notes");
    assert!(notes_dir.join("工作").is_dir(), "分类目录应回滚为原名称");
    assert!(!notes_dir.join("项目").exists(), "新名称目录不应残留");
    assert_eq!(store.read_note(&note.id).unwrap().category, "工作");

    fs::remove_dir_all(&blocker).expect("移除阻断目录");
    store.rename_category("工作", "项目").expect("恢复后重命名应成功");
    assert_eq!(store.read_note(&note.id).unwrap().category, "项目");
}

#[test]
fn move_note_to_category_rolls_back_when_metadata_write_fails() {
    let store = isolated_store("move-note-rollback");
    let note = store
        .create_note(SaveNoteRequest {
            title: "移动目标".into(),
            content: "正文".into(),
            category: "工作".into(),
        })
        .expect("创建源分类笔记");
    let blocker = block_metadata_write(&store);

    let error = store
        .move_note_to_category(&note.id, "学习")
        .expect_err("索引写入失败时应报错");
    assert!(matches!(error.code.as_str(), "io" | "json"), "unexpected code: {}", error.code);
    assert_eq!(error.details.get("noteId").map(String::as_str), Some(note.id.as_str()));
    assert!(
        error.details.contains_key("recoveredPath"),
        "正文成功移回原分类后应给出 recoveredPath：{:?}",
        error.details
    );

    // 正文文件回到原分类目录，未分类目录不残留
    let notes_dir = store.data_dir().join("notes");
    assert!(notes_dir.join("工作").join(&note.file_name).exists(), "正文应移回原分类");
    assert!(!notes_dir.join("学习").join(&note.file_name).exists(), "新分类不应残留正文");
    assert_eq!(store.read_note(&note.id).unwrap().category, "工作");

    fs::remove_dir_all(&blocker).expect("移除阻断目录");
    store
        .move_note_to_category(&note.id, "学习")
        .expect("恢复后移动应成功");
    assert_eq!(store.read_note(&note.id).unwrap().category, "学习");
}

#[test]
fn delete_category_rolls_back_when_metadata_write_fails() {
    let store = isolated_store("delete-category-rollback");
    let note = store
        .create_note(SaveNoteRequest {
            title: "待删除分类内笔记".into(),
            content: "正文".into(),
            category: "工作".into(),
        })
        .expect("创建分类内笔记");
    let write_target = write_sample_image(&store, &note.id, "in-note.png");
    let blocker = block_metadata_write(&store);

    let error = store
        .delete_category("工作")
        .expect_err("索引写入失败时应报错");
    assert!(matches!(error.code.as_str(), "io" | "json"), "unexpected code: {}", error.code);
    assert!(
        !error.details.contains_key("rollbackError"),
        "回滚成功时不应把未回收文件写进 rollbackError：{:?}",
        error.details
    );

    // 笔记回到分类目录，索引仍指向原位置
    let notes_dir = store.data_dir().join("notes");
    assert!(notes_dir.join("工作").join(&note.file_name).exists(), "笔记应移回分类目录");
    assert!(!notes_dir.join(&note.file_name).exists(), "未分类根目录不应残留笔记");
    assert!(store.read_note(&note.id).is_ok(), "索引未改，笔记应仍可读");
    assert_eq!(store.read_note(&note.id).unwrap().category, "工作");
    assert!(store.data_dir().join(&write_target).exists(), "附件不受影响");

    fs::remove_dir_all(&blocker).expect("移除阻断目录");
    store.delete_category("工作").expect("恢复后删除分类应成功");
    assert!(!notes_dir.join("工作").exists(), "分类目录应被移入回收站");
    assert_eq!(store.read_note(&note.id).unwrap().category, "");
}

#[test]
fn delete_category_refuses_to_overwrite_existing_uncategorized_file() {
    let store = isolated_store("delete-category-conflict");
    let note = store
        .create_note(SaveNoteRequest {
            title: "同名冲突".into(),
            content: "分类内版本".into(),
            category: "工作".into(),
        })
        .expect("创建分类内笔记");
    // 在未分类根目录预先放一个同名文件，模拟历史遗留/外部写入
    let root_path = store.data_dir().join("notes").join(&note.file_name);
    fs::write(&root_path, "未分类旧版本").expect("写入未分类同名文件");

    let error = store
        .delete_category("工作")
        .expect_err("目标已存在时必须拒绝覆盖");
    assert_eq!(error.code, "categoryConflict");
    assert_eq!(fs::read_to_string(&root_path).unwrap(), "未分类旧版本", "原有未分类文件不得被覆盖");
    assert!(
        store.data_dir().join("notes").join("工作").join(&note.file_name).exists(),
        "分类内笔记应留在原位"
    );
    assert_eq!(store.read_note(&note.id).unwrap().content, "分类内版本");
}

#[test]
fn rebuild_metadata_keeps_single_entry_per_id_after_failed_rename_save() {
    let store = isolated_store("rebuild-dedupe-id");
    let note = create_sample(&store, "旧标题", "旧正文");

    // 标题改名保存时人为让索引写入失败：新文件名正文已落盘，旧文件仍在
    let blocker = block_metadata_write(&store);
    let error = store
        .update_note(
            &note.id,
            SaveNoteRequest {
                title: "新标题".into(),
                content: "新正文".into(),
                category: String::new(),
            },
        )
        .expect_err("索引写入失败应返回错误");
    assert!(error.details.contains_key("recoveryPath"), "应给出可恢复的新正文路径");
    let notes_dir = store.data_dir().join("notes");
    let md_files: Vec<String> = fs::read_dir(&notes_dir)
        .expect("读取 notes 目录")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|name| name.ends_with(".md"))
        .collect();
    assert_eq!(md_files.len(), 2, "失败后磁盘上同时存在新旧两个正文文件：{md_files:?}");

    // 移除阻断目录后把索引写坏并重建：同一 id 只能出现一条元数据
    fs::remove_dir_all(&blocker).expect("移除阻断目录");
    fs::write(store.metadata_path(), "{ broken").expect("写坏索引");
    let listed = store.list_notes().expect("重建索引");
    assert_eq!(listed.iter().filter(|n| n.id == note.id).count(), 1, "同一 id 不应重复：{listed:?}");
}

#[test]
fn data_transfer_roundtrip_preserves_library_and_local_preferences() {
    let source = isolated_store("transfer-source");
    source.create_category("空分类").unwrap();
    let note = source
        .create_note(SaveNoteRequest {
            title: "光影".into(),
            content: "沿着河岸散步".into(),
            category: "摄影".into(),
        })
        .unwrap();
    let image = source.save_image(&note.id, b"image-data", "png").unwrap();
    let mut config = source.load_config().unwrap();
    config.theme = "dark".into();
    config.global_shortcut = "Ctrl+Alt+Q".into();
    let wallpaper = source.config_dir().join("背景.png");
    fs::write(&wallpaper, b"wallpaper").unwrap();
    config.background_image_path = wallpaper.to_string_lossy().into_owned();
    source.save_config(config).unwrap();
    let path = source.config_dir().join("备份.zip");
    assert_eq!(source.export_data(&path).unwrap(), 1);
    let target = isolated_store("transfer-destination");
    let prior = create_sample(&target, "本机", "保留我");
    let local = target.load_config().unwrap();
    let backup = target.prepare_import(&path).unwrap().restore(&target).unwrap();
    assert_eq!(target.read_note(&note.id).unwrap(), note);
    assert!(target.list_categories().unwrap().contains(&"空分类".to_string()));
    assert_eq!(fs::read(target.data_dir().join(image)).unwrap(), b"image-data");
    let restored = target.load_config().unwrap();
    assert_eq!(restored.theme, "dark");
    assert_eq!(restored.data_dir, local.data_dir);
    assert_eq!(restored.global_shortcut, local.global_shortcut);
    assert_eq!(fs::read(restored.background_image_path).unwrap(), b"wallpaper");
    target.prepare_import(&backup).unwrap().restore(&target).unwrap();
    assert_eq!(target.list_notes().unwrap().len(), 1);
    assert_eq!(target.read_note(&prior.id).unwrap(), prior);
}

#[test]
fn data_transfer_rejects_unsafe_paths_and_missing_notes() {
    use std::io::Write;
    let store = isolated_store("transfer-bad");
    let prior = create_sample(&store, "原文", "不应被覆盖");
    let path = store.config_dir().join("invalid.zip");
    for name in [
        "notes/../../escaped.md",
        "notes/..\\escaped.md",
        "notes/NUL.md",
        "notes/a:b.md",
        "notes/",
    ] {
        let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
        let opts =
            zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for (item, bytes) in [
            ("metadata.json", fs::read(store.metadata_path()).unwrap()),
            ("config.json", fs::read(store.config_path()).unwrap()),
            (
                "floral.json",
                br#"{"format":"floral-native/1","notes":1,"entries":4}"#.to_vec(),
            ),
        ] {
            zip.start_file(item, opts).unwrap();
            zip.write_all(&bytes).unwrap();
        }
        zip.start_file(name, opts).unwrap();
        zip.finish().unwrap();
        assert!(store.prepare_import(&path).is_err());
        assert!(!store.data_dir().join("escaped.md").exists());
        assert_eq!(store.read_note(&prior.id).unwrap(), prior);
    }
}

#[test]
fn data_transfer_rolls_back_if_folder_is_locked() {
    use std::os::windows::fs::OpenOptionsExt;
    let source = isolated_store("transfer-lock-source");
    create_sample(&source, "新笔记", "新内容");
    let archive = source.config_dir().join("export.zip");
    source.export_data(&archive).unwrap();
    let target = isolated_store("transfer-lock-target");
    let prior = create_sample(&target, "旧笔记", "旧内容");
    let pending = target.prepare_import(&archive).unwrap();
    let _lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .custom_flags(0x02000000)
        .open(target.data_dir().join("notes"))
        .unwrap();
    assert!(pending.restore(&target).is_err());
    assert_eq!(target.read_note(&prior.id).unwrap(), prior);
}
