# -*- coding: utf-8 -*-
"""
花笺验收工具 · 隔离环境与合成样本生成
======================================

职责：
  1. 在指定的运行根目录下生成完全隔离的配置目录、数据目录、WebView2 用户目录：
       <root>/config/config.json        预写，禁用更新、固定主题、避开日常热键
       <root>/config/updates/settings.json  预写 autoCheck=false
       <root>/data/{notes,images,backgrounds,metadata.json}  合成笔记库
       <root>/webview2/                 WEBVIEW2_USER_DATA_FOLDER
       <root>/external/                 外部 Markdown/TXT 样本（用于文件唤起）
  2. 生成与原版存储格式完全一致的合成笔记库（不读取任何真实用户数据）：
       empty  空库（0 条）
       k1     1,000 条，含一篇 20 KiB 复杂 Markdown（表格/任务/代码/公式/HTML/4K 图）
       k10    10,000 条，含分布均匀的轻量 Markdown
       stress 千条库 + 1 MiB 长文 + 多张 4K 图片 + 超大表格/超长代码块
  3. 写出 samples_manifest.json，记录关键样本的笔记 ID、文件路径、图片路径等，
     供后续场景与报告引用。

所有内容均为本脚本合成，不触碰原版程序、用户真实笔记或系统设置。
"""

from __future__ import annotations

import datetime as _dt
import json
import math
import random
import shutil
import struct
import sys
import time
import uuid
import zlib
from pathlib import Path

# ---------------------------------------------------------------------------
# 常量与工具
# ---------------------------------------------------------------------------

# 固定时间基准，保证每次生成的元数据排序稳定（updatedAt 越新越靠前）
_BASE_TIME = _dt.datetime(2026, 1, 1, 12, 0, 0, tzinfo=_dt.timezone.utc)

# 分类目录（中文路径，覆盖原版分类存储规则）
_CATEGORIES = ["", "工作", "学习", "科研", "生活", "项目"]

# 合成笔记 ID 的固定种子前缀
_SEED = "floral-native-qa-v1"

# 样本库定义：名称 -> 生成函数描述
LIBRARY_SPECS = {
    "empty": {"count": 0, "desc": "空库（0 条笔记）"},
    "k1": {"count": 1000, "desc": "1,000 条笔记，含 20 KiB 复杂 Markdown 与 4K 图片"},
    "k10": {"count": 10000, "desc": "10,000 条笔记，轻量 Markdown"},
    "stress": {"count": 1000, "desc": "压力组：千条库 + 1 MiB 长文 + 多张 4K 图 + 超大表格/代码块"},
}

# 预置隔离配置使用的测试热键（避开 Ctrl+Space 等日常组合）
DEFAULT_HOTKEY = "Ctrl+Alt+Shift+F9"
DEFAULT_TOGGLE_HOTKEY = "Ctrl+Alt+Shift+F10"


def _iso(ts: _dt.datetime) -> str:
    """chrono DateTime<Utc> 的序列化格式（RFC3339，带 Z）。"""
    return ts.strftime("%Y-%m-%dT%H:%M:%SZ")


def _note_id(index: int, library: str) -> str:
    """确定性 UUIDv5，便于复现与报告引用。"""
    return str(uuid.uuid5(uuid.NAMESPACE_URL, f"{_SEED}/{library}/{index}"))


def _safe_file_stem(title: str) -> str:
    """复刻原版 safe_file_stem：空白与非法字符转为下划线，最长 48 字符。"""
    stem: list[str] = []
    last_sep = False
    for ch in title.strip():
        if ch.isspace() or ch in '<>:"/\\|?*' or ord(ch) < 32 or 0x7F <= ord(ch) <= 0x9F:
            if stem and not last_sep:
                stem.append("_")
                last_sep = True
            continue
        stem.append(ch)
        last_sep = False
        if len(stem) >= 48:
            break
    return "".join(stem).strip("_")


def _count_words(content: str) -> int:
    """原版 count_words：非空白字符数。"""
    return sum(1 for ch in content if not ch.isspace())


def _preview(content: str) -> str:
    """原版 preview：空白折叠后取前 80 个字符。"""
    return " ".join(content.split())[:80]


def _file_name_for(note_id: str, title: str) -> str:
    """原版 file_name_for：<id>_<安全标题>.md，标题为空时仅 <id>.md。"""
    safe = _safe_file_stem(title)
    return f"{note_id}_{safe}.md" if safe else f"{note_id}.md"


# ---------------------------------------------------------------------------
# 合成图片（纯标准库 PNG 编码，不依赖 PIL / numpy）
# ---------------------------------------------------------------------------


def _png_chunk(tag: bytes, data: bytes) -> bytes:
    return (
        struct.pack(">I", len(data))
        + tag
        + data
        + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
    )


def _write_png(path: Path, width: int, height: int, rows: list[bytes]) -> None:
    """rows 为每行 RGB 字节（长度 width*3）。使用逐行过滤 0 写出 PNG。"""
    raw = bytearray()
    for row in rows:
        raw.append(0)
        raw.extend(row)
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    png = (
        b"\x89PNG\r\n\x1a\n"
        + _png_chunk(b"IHDR", ihdr)
        + _png_chunk(b"IDAT", zlib.compress(bytes(raw), 6))
        + _png_chunk(b"IEND", b"")
    )
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(png)


def make_4k_image(path: Path, width: int = 3840, height: int = 2160, variant: int = 0) -> dict:
    """
    生成一张 4K（3840x2160）RGB 渐变+色块+网格线 PNG，模拟真实大图解码成本。
    使用逐行缓存复用，纯 Python 生成约 1~3 秒。返回文件信息。
    """
    if path.exists() and path.stat().st_size > 0:
        return {"path": str(path), "width": width, "height": height, "bytes": path.stat().st_size}
    # 预生成颜色查找表，加速逐像素计算
    base_r = [int(127 + 127 * math.sin(i * 0.012 + variant)) for i in range(width)]
    base_g = [int(127 + 127 * math.sin(i * 0.007 + 1.3 + variant)) for i in range(width)]
    base_b = [int(127 + 127 * math.cos(i * 0.004 + 2.1 + variant)) for i in range(width)]
    rows: list[bytes] = []
    # 几条水平色带，避免整图过度可压缩
    for y in range(height):
        row = bytearray(width * 3)
        gy = int(127 + 127 * math.sin(y * 0.006 + variant * 0.7))
        by = int(127 + 127 * math.cos(y * 0.009 + 0.5))
        offset = 0
        for x in range(width):
            r = (base_r[x] + gy) >> 1
            g = (base_g[x] + gy) >> 1
            b = (base_b[x] + by) >> 1
            # 细网格线，每 64 像素一条暗线
            if (x & 63) == 0 or (y & 63) == 0:
                r >>= 1
                g >>= 1
                b >>= 1
            row[offset] = r
            row[offset + 1] = g
            row[offset + 2] = b
            offset += 3
        # 中央白色方框，模拟图形内容
        if height // 3 < y < 2 * height // 3:
            start = (width // 3) * 3
            end = (2 * width // 3) * 3
            row[start:end] = b"\xfa\xf6\xec" * (width // 3)
        rows.append(bytes(row))
    _write_png(path, width, height, rows)
    return {"path": str(path), "width": width, "height": height, "bytes": path.stat().st_size}


def make_small_image(path: Path, width: int = 128, height: int = 128, variant: int = 0) -> dict:
    """生成小尺寸棋盘格 PNG（用于对照小图加载）。"""
    if path.exists() and path.stat().st_size > 0:
        return {"path": str(path), "width": width, "height": height, "bytes": path.stat().st_size}
    rows: list[bytes] = []
    for y in range(height):
        row = bytearray()
        for x in range(width):
            checker = ((x // 16) + (y // 16)) % 2 == 0
            if checker:
                row.extend((230, 120 + variant * 20, 90))
            else:
                row.extend((246, 243, 236))
        rows.append(bytes(row))
    _write_png(path, width, height, rows)
    return {"path": str(path), "width": width, "height": height, "bytes": path.stat().st_size}


# ---------------------------------------------------------------------------
# 合成 Markdown 内容
# ---------------------------------------------------------------------------


def build_complex_markdown(note_id: str, target_bytes: int = 20 * 1024, image_name: str = "", small_name: str = "") -> str:
    """
    构造一篇约 20 KiB 的复杂 Markdown，覆盖：
    中文/英文/emoji、嵌套列表、重复任务、宽表、代码块、行内/块级公式、提醒块、
    安全 HTML、链接、图片引用、脚注、删除线、分隔线。
    任务列表故意包含重复同名任务，供磁贴勾选与主窗同步测试。
    """
    parts: list[str] = []
    parts.append("# 花笺原生分屏 · 复杂 Markdown 综合样本\n")
    parts.append(
        "这是一篇用于验收的中英文混排文档（QA 合成样本，不含任何真实笔记）。"
        "It mixes Chinese, English, numbers 1234567890, and emoji 🚀📌✅🧪.\n"
    )

    parts.append("\n## 1. 文本与行内样式\n")
    parts.append(
        "普通段落，含**加粗**、*斜体*、***粗斜体***、~~删除线~~、`行内代码`、"
        "[示例链接](https://example.com/floral) 与自动链接 <https://example.com>。\n"
    )
    parts.append(
        "行内公式示例：质能方程 $E = mc^2$，欧拉恒等式 $e^{i\\pi} + 1 = 0$，"
        "以及分式 $\\frac{\\partial u}{\\partial t} = \\alpha \\nabla^2 u$。\n"
    )
    parts.append("引用文本：\n> 纸上得来终觉浅，绝知此事要躬行。\n")

    parts.append("\n### 提醒块（GitHub Alerts）\n")
    parts.append("> [!NOTE]\n> 这是一条 NOTE 提醒，用于检查左侧色条与图标。\n\n")
    parts.append("> [!TIP]\n> 这是一条 TIP 提醒，原生预览应保持与正文一致的字体层级。\n\n")
    parts.append("> [!WARNING]\n> 这是一条 WARNING 提醒，包含**加粗**与 `代码`。\n\n")

    parts.append("\n## 2. 嵌套列表与任务\n")
    parts.append("- 一级条目 A\n  - 二级条目 A.1\n    - 三级条目 A.1.1\n      - 四级条目 A.1.1.1\n  - 二级条目 A.2\n- 一级条目 B\n  1. 有序子项一\n  2. 有序子项二\n     - 混合嵌套项\n")
    parts.append("\n任务列表（含重复同名任务，用于勾选同步测试）：\n")
    parts.append("- [ ] 复核实验数据\n- [ ] 复核实验数据\n- [x] 复核实验数据\n- [ ] 整理本周阅读笔记 📚\n- [x] 提交周报\n- [ ] 复核实验数据\n")
    parts.append("  - [ ] 子任务：核对误差棒\n  - [x] 子任务：导出矢量图\n")

    parts.append("\n## 3. 宽表格\n")
    parts.append("| 编号 | 方法 | 数据集 | 准确率 | 召回率 | F1 | 延迟 (ms) | 内存 (MiB) | 备注 |\n")
    parts.append("|---:|---|---|---:|---:|---:|---:|---:|---|\n")
    for row in range(1, 9):
        parts.append(
            f"| {row} | 原生排版 v{row} | 中文混排集-{row} | {80 + row * 1.5:.2f}% | {75 + row:.1f}% | "
            f"{0.80 + row * 0.01:.3f} | {12 + row * 3} | {20 + row * 2} | 第 {row} 组对照实验 |\n"
        )

    parts.append("\n## 4. 代码块\n")
    parts.append("```rust\nfn main() {\n    let items = vec![1, 2, 3, 4];\n    let sum: i32 = items.iter().sum();\n    println!(\"sum = {sum}\");\n}\n```\n")
    parts.append("\n```python\nimport math\n\ndef softmax(xs):\n    m = max(xs)\n    exps = [math.exp(x - m) for x in xs]\n    total = sum(exps)\n    return [e / total for e in exps]\n```\n")
    parts.append("\n```json\n{\"name\": \"花笺\", \"native\": true, \"processes\": 1, \"webview\": 0}\n```\n")

    parts.append("\n## 5. 块级公式\n")
    parts.append("$$\n\\int_{0}^{1} x^{2} \\, dx = \\frac{1}{3}\n$$\n\n")
    parts.append("$$\n\\begin{aligned}\n\\nabla \\cdot \\mathbf{E} &= \\frac{\\rho}{\\varepsilon_0} \\\\\n\\nabla \\times \\mathbf{B} &= \\mu_0 \\mathbf{J} + \\mu_0 \\varepsilon_0 \\frac{\\partial \\mathbf{E}}{\\partial t}\n\\end{aligned}\n$$\n\n")
    parts.append("$$\n\\mathbf{A} = \\begin{pmatrix} a_{11} & a_{12} \\\\ a_{21} & a_{22} \\end{pmatrix}, \\quad \\det(\\mathbf{A}) = a_{11}a_{22} - a_{12}a_{21}\n$$\n")

    parts.append("\n## 6. 安全 HTML 子集\n")
    parts.append(
        "<details open>\n<summary>折叠面板（details/summary）</summary>\n\n"
        "面板内的正文，含 <strong>粗体</strong>、<em>斜体</em>、<sub>下标</sub>、<sup>上标</sup>、"
        "<kbd>Ctrl</kbd>+<kbd>Space</kbd> 与 <span style=\"color:#b45309\">着色文本</span>。<br>\n"
        "第二行文本。\n\n</details>\n"
    )
    parts.append("\n<script>window.__qa_should_not_run = true;</script>\n")
    parts.append("\n<iframe src=\"https://example.com/embed\"></iframe>\n")

    parts.append("\n## 7. 图片\n")
    if image_name:
        parts.append(f"![4K 合成图（3840x2160）](images/{note_id}/{image_name})\n\n")
    if small_name:
        parts.append(f"![小尺寸棋盘图](images/{note_id}/{small_name})\n\n")
    parts.append("<img src=\"images/placeholder.png\" alt=\"不应加载的占位图\" width=\"32\">\n")

    parts.append("\n## 8. 脚注与分隔线\n")
    parts.append("这里引用一个脚注[^1]，以及另一个脚注[^note]。\n\n[^1]: 脚注一：合成样本说明。\n[^note]: 脚注二：用于检查脚注渲染。\n")
    parts.append("\n---\n")

    # 用重复但不完全相同的段落补足到目标字节数（按 UTF-8 字节计）
    parts.append("\n## 9. 补充段落（填充至约 20 KiB）\n")
    filler_index = 0
    current = "".join(parts).encode("utf-8")
    while len(current) < target_bytes:
        filler_index += 1
        para = (
            f"第 {filler_index} 段补充文本：在长文档中来回滚动时，可见块与邻近块应优先布局，"
            f"滚动条与源码行号保持同步。Paragraph {filler_index} keeps the document mixed "
            f"with Chinese and English so that shaping and line breaking are exercised. "
            f"随机数值 {random.Random(filler_index).randint(1000, 9999)}。\n\n"
        )
        parts.append(para)
        current = "".join(parts).encode("utf-8")
    return "".join(parts)


def build_long_markdown(target_bytes: int = 1024 * 1024) -> str:
    """构造约 1 MiB 的超长 Markdown（用于滚动、布局与内存压力测试）。"""
    parts: list[str] = ["# 超长文档 · 1 MiB 压力样本\n\n"]
    parts.append("本文档由 QA 脚本合成，用于测试超长文档的解析、布局缓存与滚动性能。\n\n")
    index = 0
    total = len("".join(parts).encode("utf-8"))
    while total < target_bytes:
        index += 1
        block = (
            f"## 第 {index} 节 · Section {index}\n\n"
            f"这是第 {index} 节的正文段落。长文档滚动时，只应精确布局可见块和邻近块；"
            f"公式 $a_{{{index}}} = \\sqrt{{x^2 + y^2}}$ 与代码 `let v{index} = {index};` 混排。\n\n"
            f"- 列表项 {index}.1\n- 列表项 {index}.2\n- 列表项 {index}.3\n\n"
            f"> 引用块 {index}：保持锚点在图片加载完成后不漂移。\n\n"
            f"```text\nline {index}: the quick brown fox jumps over the lazy dog\n```\n\n"
            f"| 列 A | 列 B | 列 C |\n|---|---|---|\n| {index} | {index * 2} | {index * 3} |\n\n"
        )
        parts.append(block)
        total += len(block.encode("utf-8"))
    return "".join(parts)


def build_wide_table(rows: int = 400, cols: int = 12) -> str:
    """构造一张超大宽表（压力样本）。"""
    header = "| " + " | ".join(f"指标列 {c}" for c in range(1, cols + 1)) + " |"
    align = "|" + "|".join("---:" for _ in range(cols)) + "|"
    lines = [header, align]
    for r in range(1, rows + 1):
        cells = [f"行{r}列{c}值{(r * c) % 997}" for c in range(1, cols + 1)]
        lines.append("| " + " | ".join(cells) + " |")
    return "\n".join(lines) + "\n"


def build_long_code(lines: int = 2000) -> str:
    """构造一个超长代码块（压力样本）。"""
    body = [f"    let value_{i}: usize = {i} * {i % 17};" for i in range(lines)]
    return "```rust\n" + "\n".join(body) + "\n```\n"


# ---------------------------------------------------------------------------
# 笔记库生成
# ---------------------------------------------------------------------------


def _medium_markdown(index: int) -> str:
    """千条/万条库中普通笔记的中等长度 Markdown（约 1~2 KiB）。"""
    return (
        f"# 合成笔记 {index:05d}\n\n"
        f"这是第 {index} 条合成笔记，用于列表搜索、排序与内存基线。"
        f"关键词：笔记{index % 97}、分类{index % 7}、批次{index % 13}。\n\n"
        f"## 小节\n\n"
        f"- 要点一：列表搜索按标题、预览、文件名匹配。\n"
        f"- 要点二：第 {index} 条的摘要包含数字 {index * 37 % 100000}。\n"
        f"- [ ] 待办：复核第 {index} 条记录\n\n"
        f"| 字段 | 值 |\n|---|---|\n| 序号 | {index} |\n| 批次 | {index % 13} |\n\n"
        f"```text\nsample line {index}\n```\n\n"
        f"行内公式 $x_{{{index}}} = {index}$，结束。\n"
    )


def _light_markdown(index: int) -> str:
    """万条库中的轻量笔记（约 300~500 字节），保证生成速度与磁盘占用可控。"""
    return (
        f"# 笔记 {index:05d}\n\n"
        f"第 {index} 条轻量合成笔记，用于万条库的元数据加载与搜索压力测试。"
        f"标签 tag{index % 53}，序号 {index}。\n\n"
        f"- [ ] 待办 {index % 10}\n- 要点：轻量内容 {index * 7 % 1000}\n"
    )


def _write_note(data_dir: Path, note_id: str, title: str, category: str, content: str,
                created: _dt.datetime, updated: _dt.datetime) -> dict:
    """写出一条笔记的正文文件，并返回其元数据条目（与原版 NoteMetadata 字段一致）。"""
    file_name = _file_name_for(note_id, title)
    notes_dir = data_dir / "notes"
    path = (notes_dir / category / file_name) if category else (notes_dir / file_name)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8", newline="\n")
    return {
        "id": note_id,
        "title": title,
        "fileName": file_name,
        "category": category,
        "createdAt": _iso(created),
        "updatedAt": _iso(updated),
        "wordCount": _count_words(content),
        "preview": _preview(content),
        "_path": str(path),
    }


def build_library(data_dir: Path, library: str, force: bool = False, verbose: bool = True) -> dict:
    """
    在 data_dir 下生成指定合成笔记库。
    若已有同库清单且未指定 force，则直接复用（节省重复生成 1 万文件的时间）。
    返回清单 dict（含 notes 总数、关键样本信息）。
    """
    data_dir = Path(data_dir)
    manifest_path = data_dir / "qa_samples_manifest.json"
    if manifest_path.exists() and not force:
        try:
            existing = json.loads(manifest_path.read_text(encoding="utf-8"))
            if existing.get("library") == library:
                if verbose:
                    print(f"[samples] 复用已有样本库: {library} ({existing.get('note_count')} 条)", flush=True)
                return existing
        except Exception:
            pass

    started = time.time()
    if data_dir.exists():
        # 只清理本脚本生成的合成库目录（data_dir 由调用方保证位于隔离运行根内）
        shutil.rmtree(data_dir)
    data_dir.mkdir(parents=True, exist_ok=True)
    (data_dir / "notes").mkdir(exist_ok=True)
    (data_dir / "images").mkdir(exist_ok=True)
    (data_dir / "backgrounds").mkdir(exist_ok=True)

    spec = LIBRARY_SPECS.get(library)
    if spec is None:
        raise ValueError(f"未知样本库: {library}，可选: {', '.join(LIBRARY_SPECS)}")

    count = spec["count"]
    metadata: list[dict] = []
    key_notes: dict[str, dict] = {}
    images_info: list[dict] = []

    # 随机但可复现的内容变体选择
    rng = random.Random(20261229)

    # 复杂样本笔记固定为第 0 条（位于未分类根目录），方便直接定位
    complex_id = _note_id(0, library) if count > 0 else ""
    image_dir = data_dir / "images" / complex_id if complex_id else None

    if count > 0:
        # --- 第 0 条：复杂 Markdown（含 4K 图与小图）---
        big_image_name = "4k_gradient_3840x2160.png"
        small_image_name = "small_checker_128x128.png"
        if image_dir is not None:
            big = make_4k_image(image_dir / big_image_name, variant=0)
            small = make_small_image(image_dir / small_image_name, variant=0)
            images_info.extend([big, small])
        complex_content = build_complex_markdown(
            complex_id, target_bytes=20 * 1024,
            image_name=big_image_name, small_name=small_image_name,
        )
        updated0 = _BASE_TIME + _dt.timedelta(seconds=1)
        entry = _write_note(
            data_dir, complex_id, "花笺原生分屏 · 复杂 Markdown 综合样本", "",
            complex_content, updated0, updated0,
        )
        metadata.append(entry)
        key_notes["complex_md"] = {
            "id": complex_id,
            "path": entry["_path"],
            "bytes": len(complex_content.encode("utf-8")),
            "image_4k": str(image_dir / big_image_name) if image_dir else "",
            "image_small": str(image_dir / small_image_name) if image_dir else "",
        }

    # --- 其余笔记 ---
    for index in range(1, count):
        note_id = _note_id(index, library)
        category = _CATEGORIES[index % len(_CATEGORIES)]
        if library == "k10":
            title = f"合成笔记 {index:05d} · {category or '未分类'}"
            content = _light_markdown(index)
        else:
            if index % 3 == 0:
                title = f"实验记录 {index:05d} · {category or '未分类'}"
                content = _medium_markdown(index)
            else:
                title = f"合成笔记 {index:05d}"
                content = _light_markdown(index)
        # updatedAt 依次递减，使第 0 条（复杂样本）排在最前
        updated = _BASE_TIME - _dt.timedelta(seconds=index)
        created = updated - _dt.timedelta(days=rng.randint(0, 30))
        entry = _write_note(data_dir, note_id, title, category, content, created, updated)
        metadata.append(entry)

    # --- 压力组追加：1 MiB 长文、多张 4K 图、超大表格、超长代码 ---
    if library == "stress":
        stress_defs = [
            ("long_doc", "超长文档 · 1 MiB 压力样本", "", build_long_markdown()),
            ("wide_table", "超大宽表 · 400 行 12 列", "科研", "# 超大宽表压力样本\n\n" + build_wide_table()),
            ("long_code", "超长代码块 · 2000 行", "学习", "# 超长代码块压力样本\n\n" + build_long_code()),
        ]
        for offset, (key, title, category, content) in enumerate(stress_defs, start=1):
            note_id = _note_id(count - 1 + offset, library)
            updated = _BASE_TIME + _dt.timedelta(seconds=offset)
            entry = _write_note(data_dir, note_id, title, category, content, updated, updated)
            metadata.append(entry)
            key_notes[key] = {
                "id": note_id,
                "path": entry["_path"],
                "bytes": len(content.encode("utf-8")),
            }

        # 多张 4K 图：分散到 3 条笔记，各自 2 张（共 6 张 4K + 3 张小图）
        for img_note_index in range(1, 4):
            note_id = _note_id(img_note_index, library)
            category = _CATEGORIES[img_note_index % len(_CATEGORIES)]
            img_dir = data_dir / "images" / note_id
            img_names = []
            for variant in range(2):
                name = f"4k_stress_{img_note_index}_{variant}.png"
                info = make_4k_image(img_dir / name, variant=img_note_index * 2 + variant)
                info["note_id"] = note_id
                images_info.append(info)
                img_names.append(name)
            small_name = f"small_stress_{img_note_index}.png"
            info = make_small_image(img_dir / small_name, variant=img_note_index)
            info["note_id"] = note_id
            images_info.append(info)
            img_names.append(small_name)
            # 更新该笔记正文，加入图片引用
            refs = "\n\n".join(f"![压力图 {i + 1}](images/{note_id}/{n})" for i, n in enumerate(img_names))
            content = (
                f"# 多图笔记 {img_note_index:05d}\n\n"
                f"本条笔记引用 {len(img_names)} 张合成图片（含 4K 大图），用于测图片解码峰值与离屏释放。\n\n"
                + refs + "\n\n" + _light_markdown(img_note_index)
            )
            entry = _write_note(data_dir, note_id, f"多图笔记 {img_note_index:05d}", category,
                                content, _BASE_TIME - _dt.timedelta(seconds=img_note_index),
                                _BASE_TIME - _dt.timedelta(seconds=img_note_index))
            # 替换 metadata 中对应条目（按 id 查找）
            for i, item in enumerate(metadata):
                if item["id"] == note_id:
                    metadata[i] = entry
                    break
            key_notes[f"multi_image_{img_note_index}"] = {
                "id": note_id,
                "path": entry["_path"],
                "images": [str(img_dir / n) for n in img_names],
            }

    # 写出 metadata.json（保持数组顺序：最新更新在前）
    metadata.sort(key=lambda n: n["updatedAt"], reverse=True)
    public_metadata = [{k: v for k, v in item.items() if not k.startswith("_")} for item in metadata]
    (data_dir / "metadata.json").write_text(
        json.dumps({"notes": public_metadata}, ensure_ascii=False, indent=1),
        encoding="utf-8",
    )

    # --- 外部文件样本（用于“外部文件唤起”与外部变更检测）---
    # 外部 Markdown 的相对图片资源以其所在目录为基准，因此把 4K 图复制到
    # external/images/external/ 下，与笔记内引用 images/external/xxx.png 对应。
    external_dir = data_dir.parent / "external"
    external_dir.mkdir(parents=True, exist_ok=True)
    ext_image_dir = external_dir / "images" / "external"
    ext_image_dir.mkdir(parents=True, exist_ok=True)
    ext_big_name = "4k_gradient_3840x2160.png"
    ext_small_name = "small_checker_128x128.png"
    make_4k_image(ext_image_dir / ext_big_name, variant=0)
    make_small_image(ext_image_dir / ext_small_name, variant=0)
    external_md = external_dir / "外部笔记_复杂样本.md"
    external_md.write_text(
        build_complex_markdown("external", target_bytes=8 * 1024,
                               image_name=ext_big_name, small_name=ext_small_name),
        encoding="utf-8", newline="\n",
    )
    external_txt = external_dir / "外部纯文本.txt"
    external_txt.write_text("这是外部纯文本样本，用于验证 .txt 文件唤起。\n第二行。\n", encoding="utf-8", newline="\n")
    # 1 MiB 外部长文（压力组外部打开）
    external_long = external_dir / "外部超长文档_1MiB.md"
    if not external_long.exists() or external_long.stat().st_size < 1024 * 1024:
        external_long.write_text(build_long_markdown(1024 * 1024), encoding="utf-8", newline="\n")

    # 多图外部样本：引用 6 张 4K 图（压力组图片解码峰值）
    ext_multi_dir = external_dir / "images" / "external_multi"
    ext_multi_dir.mkdir(parents=True, exist_ok=True)
    multi_refs: list[str] = []
    for variant in range(6):
        img_name = f"4k_external_multi_{variant}.png"
        make_4k_image(ext_multi_dir / img_name, variant=10 + variant)
        multi_refs.append(f"![外部 4K 图 {variant + 1}](images/external_multi/{img_name})")
    external_multi = external_dir / "外部多图样本_6x4K.md"
    external_multi.write_text(
        "# 外部多图样本 · 6 张 4K 图\n\n"
        "本外部文档引用 6 张 3840x2160 合成大图，用于测图片解码峰值与离屏释放。\n\n"
        + "\n\n".join(multi_refs)
        + "\n\n## 尾段\n\n用于滚动后触发全部图片进入视口。\n",
        encoding="utf-8", newline="\n",
    )

    manifest = {
        "library": library,
        "desc": spec["desc"],
        "note_count": len(metadata),
        "generated_at": _dt.datetime.now().astimezone().isoformat(timespec="seconds"),
        "generation_seconds": round(time.time() - started, 2),
        "categories": [c or "未分类" for c in _CATEGORIES],
        "key_notes": key_notes,
        "images": images_info,
        "external_files": {
            "md": str(external_md),
            "txt": str(external_txt),
            "long_md": str(external_long),
            "multi_image_md": str(external_multi),
            "image_4k": str(ext_image_dir / ext_big_name),
        },
        "data_dir": str(data_dir),
    }
    manifest_path.write_text(json.dumps(manifest, ensure_ascii=False, indent=2), encoding="utf-8")
    if verbose:
        print(
            f"[samples] 已生成样本库 {library}: {len(metadata)} 条笔记, "
            f"{len(images_info)} 张图片, 用时 {manifest['generation_seconds']} 秒",
            flush=True,
        )
    return manifest


# ---------------------------------------------------------------------------
# 隔离配置（config.json + updates/settings.json）
# ---------------------------------------------------------------------------


def make_isolated_config(config_dir: Path, data_dir: Path, *, theme: str = "light",
                         hotkey: str = DEFAULT_HOTKEY,
                         toggle_hotkey: str = DEFAULT_TOGGLE_HOTKEY,
                         close_to_tray: bool = True) -> dict:
    """
    写出与原版 AppConfig 字段完全对应的 config.json。
    关键点：
      - dataDir 显式指向隔离数据目录，避免原版解析到真实用户库
      - globalShortcut 使用非常见组合，避免抢占用户日常热键
      - autostart=false，启动时原版会 sync_autostart_to_config(false)（只读检查，不写入）
      - theme 固定，保证截图与内存对照公平
    """
    config_dir.mkdir(parents=True, exist_ok=True)
    data_dir.mkdir(parents=True, exist_ok=True)
    (data_dir / "notes").mkdir(exist_ok=True)
    # 显式要求不注册快速记录热键（hotkey 为空字符串）时，显隐热键也强制清空：
    # 隔离驻留（如 8 小时验收）绝不能占用用户的全局热键；默认参数保持原样。
    if hotkey == "":
        toggle_hotkey = ""
    config = {
        "locale": "zh-CN",
        "dataDir": str(data_dir),
        "globalShortcut": hotkey,
        "closeToTray": close_to_tray,
        "autostart": False,
        "defaultViewMode": "split",
        "noteAutoSave": True,
        "noteSurfaceAutoSave": True,
        "tileColor": "#f6f3ec",
        "tileColorMode": "system",
        "theme": theme,
        "fontSize": 14,
        "surfaceFontSize": 14,
        "tabIndentSize": 2,
        "externalFileAutoSave": True,
        "backgroundImagePath": "",
        "backgroundFit": "cover",
        "backgroundDim": 0.25,
        "backgroundBlur": 0.0,
        "backgroundScale": 1.0,
        "backgroundPositionX": 50.0,
        "backgroundPositionY": 50.0,
        "rememberSurfaceSize": True,
        "tileCtrlClose": True,
        "tileDoubleClickToEdit": False,
        "tileSaveReturnsToPin": False,
        "tileRenderMarkdown": False,
        "renderHtmlMarkdown": False,
        "splitScrollSync": True,
        "toggleVisibilityShortcut": toggle_hotkey,
        "openAtCursor": True,
    }
    (config_dir / "config.json").write_text(
        json.dumps(config, ensure_ascii=False, indent=2), encoding="utf-8"
    )
    # 更新器设置：位于 config_dir/updates/settings.json（原版 UpdatePaths::settings_path）
    write_update_settings(config_dir)
    return config


def write_update_settings(config_dir: Path) -> Path:
    """预写更新器设置：关闭自动检查与自动下载，并记录上次检查时间（双保险）。"""
    updates_dir = config_dir / "updates"
    updates_dir.mkdir(parents=True, exist_ok=True)
    settings = {
        "autoCheck": False,
        "autoDownload": False,
        "checkIntervalHours": 24,
        "checkSourcePreference": "mirrorChyanFirst",
        "downloadSourcePreference": "mirrorChyanFirst",
        "channel": "stable",
        "allowPrerelease": False,
        "lastAutoCheckAt": _iso(_dt.datetime.now(_dt.timezone.utc)),
    }
    path = updates_dir / "settings.json"
    path.write_text(json.dumps(settings, ensure_ascii=False, indent=2), encoding="utf-8")
    return path


def isolated_env_vars(config_dir: Path, data_dir: Path, webview_dir: Path) -> dict[str, str]:
    """
    返回需要注入子进程的环境变量（在调用方现有环境基础上覆盖）：
      FLORAL_NOTEPAPER_CONFIG_DIR   隔离配置目录（原版与新版均优先读取）
      FLORAL_NOTEPAPER_DATA_DIR     隔离数据目录
      WEBVIEW2_USER_DATA_FOLDER     WebView2 用户数据目录（仅原版使用，新版无 WebView2）
      FLORAL_NOTEPAPER_UPDATE_OFFLINE=1  原版更新检查强制离线，不访问网络
    """
    webview_dir.mkdir(parents=True, exist_ok=True)
    return {
        "FLORAL_NOTEPAPER_CONFIG_DIR": str(config_dir),
        "FLORAL_NOTEPAPER_DATA_DIR": str(data_dir),
        "WEBVIEW2_USER_DATA_FOLDER": str(webview_dir),
        "FLORAL_NOTEPAPER_UPDATE_OFFLINE": "1",
    }


def prepare_run_root(root: Path, library: str = "empty", *, force_samples: bool = False,
                     theme: str = "light", hotkey: str = DEFAULT_HOTKEY) -> dict:
    """
    在 root 下建立完整隔离环境（不启动任何进程）：
      config/  数据目录隔离 + 预写 config.json 与 updates/settings.json
      data/    合成笔记库
      webview2/
      external/
    返回包含各路径、环境变量与样本清单的字典。
    """
    root = Path(root).resolve()
    config_dir = root / "config"
    data_dir = root / "data"
    webview_dir = root / "webview2"
    root.mkdir(parents=True, exist_ok=True)
    manifest = build_library(data_dir, library, force=force_samples)
    config = make_isolated_config(config_dir, data_dir, theme=theme, hotkey=hotkey)
    env_vars = isolated_env_vars(config_dir, data_dir, webview_dir)
    # 外部文件位于 data 同级的 external/，与 build_library 保持一致
    return {
        "root": str(root),
        "config_dir": str(config_dir),
        "data_dir": str(data_dir),
        "webview2_dir": str(webview_dir),
        "config_path": str(config_dir / "config.json"),
        "updates_settings_path": str(config_dir / "updates" / "settings.json"),
        "env": env_vars,
        "config": config,
        "samples": manifest,
    }


def verify_isolation(env: dict, run_root: Path) -> list[str]:
    """
    启动前自检：确认配置/数据/WebView2 目录都位于隔离运行根内，且配置文件已预写。
    返回问题列表（空列表表示通过）。
    """
    problems: list[str] = []
    root = Path(run_root).resolve()
    for key in ("FLORAL_NOTEPAPER_CONFIG_DIR", "FLORAL_NOTEPAPER_DATA_DIR", "WEBVIEW2_USER_DATA_FOLDER"):
        value = env.get(key, "")
        if not value:
            problems.append(f"缺少环境变量 {key}")
            continue
        try:
            Path(value).resolve().relative_to(root)
        except ValueError:
            problems.append(f"{key}={value} 不在隔离根 {root} 内")
    if env.get("FLORAL_NOTEPAPER_UPDATE_OFFLINE") != "1":
        problems.append("未设置 FLORAL_NOTEPAPER_UPDATE_OFFLINE=1")
    config_path = Path(env.get("FLORAL_NOTEPAPER_CONFIG_DIR", "")) / "config.json"
    if not config_path.exists():
        problems.append(f"缺少预写配置文件 {config_path}")
    else:
        try:
            cfg = json.loads(config_path.read_text(encoding="utf-8"))
            if Path(cfg.get("dataDir", "")).resolve() != Path(env.get("FLORAL_NOTEPAPER_DATA_DIR", "")).resolve():
                problems.append("config.json 的 dataDir 与隔离数据目录不一致")
        except Exception as exc:
            problems.append(f"config.json 解析失败: {exc}")
    settings_path = Path(env.get("FLORAL_NOTEPAPER_CONFIG_DIR", "")) / "updates" / "settings.json"
    if not settings_path.exists():
        problems.append(f"缺少更新设置 {settings_path}")
    else:
        try:
            settings = json.loads(settings_path.read_text(encoding="utf-8"))
            if settings.get("autoCheck") is not False:
                problems.append("更新设置 autoCheck 未关闭")
        except Exception as exc:
            problems.append(f"updates/settings.json 解析失败: {exc}")
    return problems


# ---------------------------------------------------------------------------
# 命令行入口（也可由 qa_cli.py 调用）
# ---------------------------------------------------------------------------


def main(argv: list[str]) -> int:
    import argparse

    parser = argparse.ArgumentParser(description="花笺验收工具 · 隔离环境与合成样本生成")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_prep = sub.add_parser("prepare", help="生成隔离环境与样本库")
    p_prep.add_argument("--root", required=True, help="隔离运行根目录（例如 qa/runs/demo）")
    p_prep.add_argument("--library", default="empty", choices=list(LIBRARY_SPECS), help="样本库类型")
    p_prep.add_argument("--force", action="store_true", help="强制重新生成样本")
    p_prep.add_argument("--theme", default="light", help="固定主题 light/dark")
    p_prep.add_argument("--hotkey", default=DEFAULT_HOTKEY, help="测试用全局热键")

    p_lib = sub.add_parser("build-library", help="仅生成合成笔记库")
    p_lib.add_argument("--data-dir", required=True)
    p_lib.add_argument("--library", default="empty", choices=list(LIBRARY_SPECS))
    p_lib.add_argument("--force", action="store_true")

    args = parser.parse_args(argv)
    if args.cmd == "prepare":
        info = prepare_run_root(Path(args.root), args.library, force_samples=args.force,
                                theme=args.theme, hotkey=args.hotkey)
        print(json.dumps(info, ensure_ascii=False, indent=2))
        return 0
    if args.cmd == "build-library":
        manifest = build_library(Path(args.data_dir), args.library, force=args.force)
        print(json.dumps(manifest, ensure_ascii=False, indent=2))
        return 0
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
