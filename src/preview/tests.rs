//! 预览模块单元测试：任务字节定位、本地切换、解析结构与公式渲染。
//!
//! 运行方式：`cargo test --offline preview::tests`（需要 Windows 与已加入 Cargo.toml 的依赖）。

use super::block::{self, BlockKind};
use super::doc::PreviewState;
use super::layout::{self, LayoutParams, Theme};
use std::path::Path;

/// 构造一个不依赖窗口的预览状态，按给定宽度排版。
fn make_state(text: &str, allow_html: bool, width: i32) -> PreviewState {
    let mut st = PreviewState::new();
    st.dpi = 96;
    st.viewport_w = width;
    st.viewport_h = 600;
    st.font_size = 14;
    st.text = text.to_string();
    st.allow_html = allow_html;
    st.reflow();
    st
}

/// 测试样本：包含 emoji、中文、重复同名任务、嵌套任务、有序任务。
const TASK_SAMPLE: &str = r#"# 标题 🚀 任务

普通段落：含 emoji 📌 和中文，随后是任务。

- [ ] 复核实验数据
- [ ] 复核实验数据
- [x] 复核实验数据
- [ ] 整理本周阅读笔记 📚
  - [ ] 子任务：核对误差棒
  - [x] 子任务：导出矢量图
- [ ] 复核实验数据

1. [ ] 有序任务一
2. [x] 有序任务二

> 引用内任务：
> - [ ] 引用任务
"#;

#[test]
fn tile_link_hit_survives_nested_style() {
    let mut st = make_state("[**查看摘录**](https://example.org/) 后文", false, 240);
    st.tile = true;
    st.reflow();
    let links = &st.doc.as_ref().unwrap().links;
    assert!(!links.is_empty());
    for link in links {
        assert!(matches!(st.hit_test(link.x, link.y),
            Some(super::doc::Hit::Link(url)) if url == "https://example.org/"));
    }
    assert!(st.hit_test(210, 10).is_none());
    st.dispose(std::ptr::null_mut());
}

#[test]
fn task_offsets_point_to_left_bracket_in_source() {
    let st = make_state(TASK_SAMPLE, false, 600);
    let doc = st.doc.as_ref().expect("应已排版");
    let source = TASK_SAMPLE.as_bytes();
    // 样本中共有 6 个一级无序任务 + 2 个嵌套子任务 + 2 个有序任务 + 1 个引用内任务 = 10 个
    assert_eq!(doc.tasks.len(), 10, "任务数量应为 10");
    // 每个命中区的 offset 必须正好指向源文中的 `[`
    for t in &doc.tasks {
        assert_eq!(source[t.offset], b'[', "offset {} 应指向 [", t.offset);
        let next = source[t.offset + 1];
        assert!(
            next == b' ' || next == b'x' || next == b'X',
            "offset {} 后一字节应为空格或 x，实际 {:?}",
            t.offset,
            next as char
        );
        assert_eq!(source[t.offset + 2], b']');
        // 勾选状态与源文一致
        assert_eq!(t.checked, next == b'x' || next == b'X');
    }
    // 重复同名任务必须各自定位到不同的 `[`，且按源码顺序递增
    let mut offsets: Vec<usize> = doc.tasks.iter().map(|t| t.offset).collect();
    let sorted = {
        let mut s = offsets.clone();
        s.sort_unstable();
        s
    };
    assert_eq!(offsets, sorted, "命中区应按源码顺序排列");
    offsets.dedup();
    assert_eq!(offsets.len(), 10, "每个任务应有唯一的字节位置");
    // 验证第一个任务位于“复核实验数据”这一行的 `[`（emoji 不影响字节偏移）
    let first = doc.tasks[0].offset;
    let line_start = TASK_SAMPLE.find("- [ ] 复核实验数据").unwrap();
    assert_eq!(first, line_start + 2);
    // 带 emoji 的任务：其前文已有多个 4 字节 emoji，字节偏移仍应精确
    let idx4 = TASK_SAMPLE.find("- [ ] 整理本周阅读笔记").unwrap() + 2;
    assert!(
        doc.tasks.iter().any(|t| t.offset == idx4),
        "带 emoji 的任务偏移应精确"
    );
    // 子任务（嵌套两格缩进）
    let sub = TASK_SAMPLE.find("  - [ ] 子任务：核对误差棒").unwrap() + 4;
    assert!(
        doc.tasks.iter().any(|t| t.offset == sub),
        "嵌套任务偏移应精确"
    );
    let sub_checked = TASK_SAMPLE.find("  - [x] 子任务：导出矢量图").unwrap() + 4;
    assert!(
        doc.tasks
            .iter()
            .any(|t| t.offset == sub_checked && t.checked),
        "嵌套已勾选任务应识别"
    );
    // 有序列表任务
    let ord = TASK_SAMPLE.find("1. [ ] 有序任务一").unwrap() + 3;
    assert!(
        doc.tasks.iter().any(|t| t.offset == ord),
        "有序任务偏移应精确"
    );
}

#[test]
fn task_hit_test_maps_click_to_task_offset() {
    let st = make_state(TASK_SAMPLE, false, 600);
    let doc = st.doc.as_ref().unwrap();
    // 取第三个任务（已勾选），点击其复选框中心
    let t = doc.tasks[2].clone();
    assert!(t.checked);
    let cx = t.x + t.w / 2;
    let cy = t.y + t.h / 2 - st.scroll_y;
    match st.hit_test(cx, cy) {
        Some(super::doc::Hit::Task { offset, checked }) => {
            assert_eq!(offset, t.offset);
            assert!(checked);
        }
        other => panic!("点击应命中任务复选框，实际 {other:?}"),
    }
    // 点击空白处不应命中
    assert!(
        st.hit_test(599, 590).is_none()
            || doc.tasks.iter().any(|t| {
                let cx = 599;
                let cy = 590 + st.scroll_y;
                cx >= t.x && cx < t.x + t.w && cy >= t.y && cy < t.y + t.h
            })
    );
}

#[test]
fn local_toggle_changes_only_marker_byte() {
    let mut st = make_state(TASK_SAMPLE, false, 600);
    let doc = st.doc.as_ref().unwrap();
    let target = doc.tasks[1].clone();
    assert!(!target.checked);
    let before = st.text.as_bytes().to_vec();
    assert!(st.toggle_task_local(target.offset, true));
    let after = st.text.as_bytes().to_vec();
    assert_eq!(before.len(), after.len(), "UTF-8 字节长度不变");
    let diff: Vec<usize> = before
        .iter()
        .zip(after.iter())
        .enumerate()
        .filter(|(_, (a, b))| a != b)
        .map(|(i, _)| i)
        .collect();
    // offset 是 `[` 的字节位置，被改动的标记字符位于 offset + 1
    assert_eq!(
        diff,
        vec![target.offset + 1],
        "只允许改动目标任务的标记字节"
    );
    assert_eq!(after[target.offset], b'[');
    assert_eq!(after[target.offset + 1], b'x');
    assert_eq!(after[target.offset + 2], b']');
    // 重新排版后该任务变为已勾选，其余字节与偏移保持不变
    let doc2 = st.doc.as_ref().unwrap();
    assert!(doc2.tasks[1].checked);
    assert_eq!(doc2.tasks[1].offset, target.offset);
    // 取消勾选
    assert!(st.toggle_task_local(target.offset, false));
    assert_eq!(st.text.as_bytes(), before.as_slice());
    // 非标记位置拒绝修改：标题首字节、标记字符本身、越界位置
    assert!(!st.toggle_task_local(0, true));
    assert!(!st.toggle_task_local(target.offset + 1, true));
    assert!(!st.toggle_task_local(st.text.len(), true));
    assert!(!st.toggle_task_local(usize::MAX, false));
    // 期望状态与当前相同：不做无意义修改
    let mut st_same = make_state("- [x] 已完成\n", false, 400);
    let off = st_same.doc.as_ref().unwrap().tasks[0].offset;
    assert!(!st_same.toggle_task_local(off, true));
}

#[test]
fn parse_alerts_tables_and_html_sanitizing() {
    let md =
        "> [!WARNING]\n> 警告内容 **加粗**\n\n| 左 | 中 | 右 |\n|:---|:---:|---:|\n| a | b | c |\n";
    let blocks = block::parse_markdown(md, false);
    match &blocks[0].kind {
        BlockKind::Quote {
            alert: Some(kind),
            blocks: inner,
        } => {
            assert_eq!(kind.name(), "warning");
            assert!(!inner.is_empty());
        }
        other => panic!("首块应为警告提醒，实际 {other:?}"),
    }
    match &blocks[1].kind {
        BlockKind::Table { aligns, head, rows } => {
            assert_eq!(aligns.len(), 3);
            assert_eq!(head.len(), 3);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].len(), 3);
        }
        other => panic!("第二块应为表格，实际 {other:?}"),
    }

    // HTML 子集：script/iframe 必须整体丢弃，details/summary 保留文字
    let html_md = "<details open>\n<summary>折叠面板</summary>\n\n正文 <strong>粗体</strong> 与 <span style=\"color:#b45309\">着色</span>。\n\n</details>\n\n<script>window.__bad = true;</script>\n\n<iframe src=\"https://example.com\"></iframe>\n";
    let blocks = block::parse_markdown(html_md, true);
    let mut all_text = String::new();
    fn collect(blocks: &[block::Block], out: &mut String) {
        for b in blocks {
            match &b.kind {
                BlockKind::Para(inl) | BlockKind::Heading { inlines: inl, .. } => {
                    for i in inl {
                        if let block::Inline::Text { text, .. } = i {
                            out.push_str(text);
                        }
                    }
                }
                BlockKind::Quote { blocks, .. } | BlockKind::Footnote { blocks, .. } => {
                    collect(blocks, out)
                }
                BlockKind::RawHtml(raw) => out.push_str(raw),
                _ => {}
            }
        }
    }
    collect(&blocks, &mut all_text);
    assert!(
        !all_text.contains("__bad"),
        "script 内容不得出现: {all_text}"
    );
    assert!(!all_text.contains("iframe"), "iframe 不得出现");
    assert!(all_text.contains("折叠面板"), "summary 文字应保留");
    assert!(all_text.contains("粗体"), "strong 内文字应保留");
    // 未开启 HTML 时原样作为文本显示
    let raw_blocks = block::parse_markdown("<script>x</script>", false);
    assert!(matches!(raw_blocks[0].kind, BlockKind::RawHtml(_)));
}

#[test]
fn display_and_inline_math_render_to_bitmaps() {
    // 块级公式：矩阵与定界符
    let md = "行内公式 $E = mc^2$ 结束。\n\n$$\n\\mathbf{A} = \\begin{pmatrix} a_{11} & a_{12} \\\\ a_{21} & a_{22} \\end{pmatrix}\n$$\n";
    let st = make_state(md, false, 600);
    let doc = st.doc.as_ref().unwrap();
    let bitmaps = doc.bitmaps.len();
    assert!(
        bitmaps >= 2,
        "行内与块级公式应各生成一张位图，实际 {bitmaps}"
    );
    for b in &doc.bitmaps {
        assert!(b.w > 8 && b.h > 8, "公式位图尺寸应合理: {}x{}", b.w, b.h);
    }
    // 非法公式不应 panic，而是回退为红色源码块
    let bad = "$$\n\\frac{1}{\n$$\n";
    let st_bad = make_state(bad, false, 600);
    let doc_bad = st_bad.doc.as_ref().unwrap();
    assert!(doc_bad.blocks[0].h > 0, "非法公式应产生可见的错误块");
    // 直接调用公式渲染：确认返回非空像素
    let r = super::math::render_math("a^2 + b^2 = c^2", false, 14.0, 1.0, 0x3d3d38)
        .expect("公式渲染应成功");
    assert!(r.width > 10 && r.height > 5);
    assert_eq!(r.rgba.len(), (r.width * r.height * 4) as usize);
    // 至少有非透明像素
    assert!(
        r.rgba.chunks_exact(4).any(|px| px[3] > 0),
        "公式应有可见像素"
    );
}

#[test]
fn layout_produces_text_ops_for_each_block() {
    let md = "# 标题\n\n段落 **粗体** 和 `代码`。\n\n- 列表\n- 第二项\n\n```rust\nfn main() {}\n```\n\n---\n";
    let st = make_state(md, false, 480);
    let doc = st.doc.as_ref().unwrap();
    assert!(doc.blocks.len() >= 5, "块数量不足: {}", doc.blocks.len());
    assert!(doc.blocks.iter().all(|b| b.h > 0), "每个块高度应为正");
    assert_eq!(doc.blocks[0].start, 0);
    let ops: usize = doc.blocks.iter().map(|b| b.ops.len()).sum();
    assert!(ops > 5, "应生成绘制指令");
    assert_eq!(doc.copies.len(), 1, "应有一个代码复制按钮");
    // scroll_to 的定位：标题块与代码块落在不同位置
    let blocks = block::parse_markdown(md, false);
    let _ = blocks;
    let heading_pos = doc.blocks[0].y;
    let code_offset = md.find("```rust").unwrap();
    let code_block = doc
        .blocks
        .iter()
        .find(|b| b.start == code_offset)
        .expect("应找到代码块");
    assert!(code_block.y > heading_pos);
    let p = LayoutParams {
        tile: false,
        source: md,
        blocks: &block::parse_markdown(md, false),
        theme: &Theme::light(),
        font_size: 14,
        scale: 1.0,
        width: 480,
        base_dir: Path::new("."),
    };
    let doc2 = layout::layout_document(&p);
    assert!(doc2.height > 0);
}

#[test]
fn adjacent_inline_styles_do_not_leak() {
    // 强调/加粗/删除线/链接各自闭合后，后文不得继承样式
    // （上标/下标来自内联 HTML 标签，见下方 allow_html 用例）
    let md = "**粗**正 *斜*正 ~~删~~正 [链](https://e.com)正 `码`正\n";
    let blocks = block::parse_markdown(md, false);
    let inlines = match &blocks[0].kind {
        BlockKind::Para(v) => v,
        other => panic!("应为段落，实际 {other:?}"),
    };
    let texts: Vec<(&str, &block::InlineStyle)> = inlines
        .iter()
        .filter_map(|i| match i {
            block::Inline::Text { text, style } => Some((text.as_str(), style)),
            _ => None,
        })
        .collect();
    // 每段含“正”的文本都必须是默认样式（相邻文本事件会被 pulldown 合并，不能按段数计数）
    let mut plain_hits = 0;
    for (t, s) in &texts {
        if t.contains('正') {
            plain_hits += 1;
            assert!(s.is_plain(), "样式泄漏到后文：{t:?} -> {s:?}");
        }
    }
    assert!(plain_hits >= 4, "应有多段无样式文本，实际 {texts:?}");
    let find = |t: &str| texts.iter().find(|(x, _)| x.contains(t)).map(|(_, s)| *s).unwrap();
    assert!(find("粗").bold && !find("粗").italic);
    assert!(find("斜").italic && !find("斜").bold);
    assert!(find("删").strike);
    assert!(find("链").link && !find("链").bold);

    // 上标/下标：经内联 HTML 标签开启，闭合后不泄漏
    let md_sup = "x<sup>2</sup>正<sub>1</sub>正\n";
    let blocks = block::parse_markdown(md_sup, true);
    let inlines = match &blocks[0].kind {
        BlockKind::Para(v) => v,
        other => panic!("应为段落，实际 {other:?}"),
    };
    let texts: Vec<(&str, &block::InlineStyle)> = inlines
        .iter()
        .filter_map(|i| match i {
            block::Inline::Text { text, style } => Some((text.as_str(), style)),
            _ => None,
        })
        .collect();
    assert!(
        texts.iter().any(|(t, s)| t.contains('2') && s.sup && !s.sub),
        "上标样式应生效：{texts:?}"
    );
    assert!(
        texts.iter().any(|(t, s)| t.contains('1') && s.sub && !s.sup),
        "下标样式应生效：{texts:?}"
    );
    for (t, s) in &texts {
        if t.contains('正') {
            assert!(s.is_plain(), "上下标样式泄漏到后文：{t:?} -> {s:?}");
        }
    }

    // 同一段落内嵌套强调闭合后，后续文本不得残留粗体/斜体
    let md2 = "**粗*斜***普通 ~~删~~ **粗2**\n";
    let blocks = block::parse_markdown(md2, false);
    let inlines = match &blocks[0].kind {
        BlockKind::Para(v) => v,
        other => panic!("应为段落，实际 {other:?}"),
    };
    let mut plain_found = false;
    let mut bold2_found = false;
    for i in inlines {
        if let block::Inline::Text { text, style } = i {
            if text.contains("普通") {
                plain_found = true;
                assert!(style.is_plain(), "嵌套样式闭合后泄漏：{style:?}");
            }
            if text.contains("粗2") {
                bold2_found = true;
                assert!(style.bold && !style.italic && !style.strike);
            }
        }
    }
    assert!(plain_found && bold2_found, "应找到普通文本与粗2");
}

#[test]
fn inline_code_gets_single_background_and_alerts_keep_fill() {
    // 行内代码逐字切分后应合并为一个底色块（不是每字一个框）
    let md = "前文 `inline_code` 后文。\n";
    let st = make_state(md, false, 600);
    let doc = st.doc.as_ref().unwrap();
    let code_bg = st.theme().code_bg;
    let rects: Vec<(i32, i32, i32, i32)> = doc.blocks[0]
        .ops
        .iter()
        .filter_map(|op| match op {
            layout::Op::RoundRect {
                x,
                y,
                w,
                h,
                color,
                stroke: 0,
                ..
            } if *color == code_bg => Some((*x, *y, *w, *h)),
            _ => None,
        })
        .collect();
    assert_eq!(rects.len(), 1, "行内代码应只有一个底色块，实际 {rects:?}");

    // 提醒块：背景圆角矩形仍是填充（stroke == 0），图标圆形为填充
    let alert_md = "> [!NOTE]\n> 提醒内容 `code`\n";
    let st = make_state(alert_md, false, 600);
    let doc = st.doc.as_ref().unwrap();
    let (_, bg) = st.theme().alert_colors(block::AlertKind::Note);
    let alert_bg = doc.blocks[0].ops.iter().find(|op| {
        matches!(
            op,
            layout::Op::RoundRect { color, stroke: 0, .. } if *color == bg
        )
    });
    assert!(alert_bg.is_some(), "提醒块背景应为填充型圆角矩形");
}

#[test]
fn scroll_target_and_visible_block_roundtrip() {
    // 构造 80 个段落的长文档
    let mut md = String::new();
    for i in 0..80 {
        md.push_str(&format!("段落 {i}：内容内容内容内容内容内容。\n\n"));
    }
    let mut st = make_state(&md, false, 400);
    st.viewport_h = 300;
    st.resize(std::ptr::null_mut(), 400, 300);
    let doc = st.doc.as_ref().unwrap();
    assert!(doc.height > 300, "文档应可滚动，高度 {}", doc.height);
    // 选中间某个段落的字节位置
    let target_off = doc.blocks[40].start;
    let y = st.target_scroll_for(target_off);
    assert!(y > 0, "中间块应滚动到正偏移");
    st.scroll_y = y as i32;
    let visible = st.visible_block_offset().unwrap();
    let idx = doc.visible_block_index(st.scroll_y).unwrap();
    assert_eq!(visible, doc.blocks[idx].start);
    // scroll_to 后再报告可见块应与目标块相近（块起点在视口顶部留白内）
    let vis_idx = doc.block_index_for_offset(visible).unwrap();
    assert!(
        vis_idx >= 38 && vis_idx <= 42,
        "可见块 {vis_idx} 应接近目标块 40"
    );
}
