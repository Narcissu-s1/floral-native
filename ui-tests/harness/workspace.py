"""合成隔离工作区：每次运行为被测程序准备独立的配置目录与数据目录。

隔离策略（参考全原生重写计划第 2 节数据兼容要求）：
- 使用系统临时目录下新建的唯一目录，绝不读写用户的真实配置或个人笔记库。
- 预置 config.json 与 metadata.json，并显式写入 dataDir，避免程序尝试旧目录迁移。
- 通过环境变量 FLORAL_NOTEPAPER_CONFIG_DIR / FLORAL_NOTEPAPER_DATA_DIR 绑定。
- 记录并校验生成路径均位于本次运行的工作根目录内，防止误触外部文件。
"""

from __future__ import annotations

import json
import os
import shutil
import tempfile
import uuid
from dataclasses import dataclass, field
from datetime import datetime, timezone
from pathlib import Path
from typing import Dict, List, Optional


def _utc_now() -> str:
    """返回与原版 serde chrono 序列化兼容的 UTC 时间字符串。"""
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%fZ")


def default_config(data_dir: Path, *, close_to_tray: bool = True,
                   note_surface_auto_save: bool = True,
                   note_auto_save: bool = True,
                   external_file_auto_save: bool = True,
                   tile_double_click_to_edit: bool = False,
                   tile_save_returns_to_pin: bool = False) -> dict:
    """生成与花笺 AppConfig 字段一致的合成配置。

    字段名与 camelCase 序列化规则对齐原版 services/notes.rs 中的 AppConfig，
    并显式指向本次运行的数据目录。
    """
    return {
        "locale": "zh-CN",
        "dataDir": str(data_dir),
        "globalShortcut": "",
        "closeToTray": close_to_tray,
        "autostart": False,
        "defaultViewMode": "split",
        "noteAutoSave": note_auto_save,
        "noteSurfaceAutoSave": note_surface_auto_save,
        "tileColor": "#f6f3ec",
        "tileColorMode": "system",
        "theme": "light",
        "fontSize": 14,
        "surfaceFontSize": 14,
        "tabIndentSize": 2,
        "externalFileAutoSave": external_file_auto_save,
        "backgroundImagePath": "",
        "backgroundFit": "cover",
        "backgroundDim": 0.25,
        "backgroundBlur": 0.0,
        "backgroundScale": 1.0,
        "backgroundPositionX": 50.0,
        "backgroundPositionY": 50.0,
        "rememberSurfaceSize": True,
        "tileCtrlClose": True,
        "tileDoubleClickToEdit": tile_double_click_to_edit,
        "tileSaveReturnsToPin": tile_save_returns_to_pin,
        "tileRenderMarkdown": False,
        "renderHtmlMarkdown": False,
        "splitScrollSync": True,
        "toggleVisibilityShortcut": "",
        "openAtCursor": False,
    }


@dataclass
class SyntheticNote:
    """合成笔记（写入隔离数据目录的 metadata.json 与 Markdown 正文）。"""

    id: str
    title: str
    content: str
    category: str = ""
    file_name: str = ""
    created_at: str = field(default_factory=_utc_now)
    updated_at: str = field(default_factory=_utc_now)

    def __post_init__(self) -> None:
        if not self.file_name:
            self.file_name = f"{self.id}_{self.title}.md" if self.title else f"{self.id}.md"


class IsolatedWorkspace:
    """一次验收运行使用的合成工作区。"""

    def __init__(self, root: Optional[Path] = None) -> None:
        self._owns_root = root is None
        if root is None:
            self.root = Path(tempfile.mkdtemp(prefix="floral-ui-tests-"))
        else:
            self.root = Path(root)
            self.root.mkdir(parents=True, exist_ok=True)
        self.root = self.root.resolve()
        self.config_dir = self.root / "config"
        self.data_dir = self.root / "data"
        self.notes_dir = self.data_dir / "notes"
        self.images_dir = self.data_dir / "images"
        self.external_dir = self.root / "external"
        self.artifacts_dir = self.root / "artifacts"
        for directory in (
            self.config_dir,
            self.data_dir,
            self.notes_dir,
            self.images_dir,
            self.external_dir,
            self.artifacts_dir,
        ):
            directory.mkdir(parents=True, exist_ok=True)
        self._initialized = False

    # ------------------------------------------------------------------
    # 路径校验
    # ------------------------------------------------------------------

    def assert_inside(self, path: Path) -> Path:
        """确保路径位于本次运行的工作根目录内，拒绝触碰外部路径。"""
        resolved = Path(path).resolve()
        try:
            resolved.relative_to(self.root)
        except ValueError as exc:
            raise ValueError(
                f"拒绝访问工作区之外的路径: {resolved}（工作区 {self.root}）"
            ) from exc
        return resolved

    @property
    def config_path(self) -> Path:
        return self.config_dir / "config.json"

    @property
    def metadata_path(self) -> Path:
        return self.data_dir / "metadata.json"

    # ------------------------------------------------------------------
    # 初始化与读写
    # ------------------------------------------------------------------

    def initialize(self, *, config_overrides: Optional[dict] = None,
                   notes: Optional[List[SyntheticNote]] = None) -> None:
        """写入初始配置与空/指定元数据。"""
        config = default_config(self.data_dir)
        if config_overrides:
            config.update(config_overrides)
        config["dataDir"] = str(self.data_dir)
        self._write_json(self.config_path, config)
        self.write_notes(notes or [])
        self._initialized = True

    def _write_json(self, path: Path, payload: dict) -> None:
        self.assert_inside(path)
        path.parent.mkdir(parents=True, exist_ok=True)
        temp = path.with_suffix(path.suffix + ".tmp")
        temp.write_text(
            json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
        )
        os.replace(temp, path)

    def write_notes(self, notes: List[SyntheticNote]) -> None:
        """把合成笔记正文写入隔离数据目录，并生成 metadata.json。"""
        metadata_notes = []
        for note in notes:
            content_path = self._note_path(note)
            content_path.parent.mkdir(parents=True, exist_ok=True)
            content_path.write_text(note.content, encoding="utf-8")
            metadata_notes.append(
                {
                    "id": note.id,
                    "title": note.title,
                    "fileName": note.file_name,
                    "category": note.category,
                    "createdAt": note.created_at,
                    "updatedAt": note.updated_at,
                    "wordCount": sum(1 for ch in note.content if not ch.isspace()),
                    "preview": " ".join(note.content.split())[:80],
                }
            )
        self._write_json(self.metadata_path, {"notes": metadata_notes})

    def _note_path(self, note: SyntheticNote) -> Path:
        base = self.notes_dir / note.category if note.category else self.notes_dir
        return self.assert_inside(base / note.file_name)

    def read_config(self) -> dict:
        return json.loads(self.config_path.read_text(encoding="utf-8"))

    def read_metadata(self) -> dict:
        if not self.metadata_path.exists():
            return {"notes": []}
        return json.loads(self.metadata_path.read_text(encoding="utf-8"))

    def read_note_content(self, file_name: str, category: str = "") -> Optional[str]:
        base = self.notes_dir / category if category else self.notes_dir
        path = self.assert_inside(base / file_name)
        if not path.exists():
            return None
        return path.read_text(encoding="utf-8")

    def wait_for_note_file(self, predicate, timeout_ms: int = 3000) -> Optional[dict]:
        """轮询 metadata.json，直到出现满足条件的笔记元数据。

        返回匹配到的元数据字典；超时返回 None。仅读取隔离目录内的文件。
        """
        import time

        deadline = time.perf_counter() + timeout_ms / 1000.0
        while time.perf_counter() < deadline:
            try:
                metadata = self.read_metadata()
                for note in metadata.get("notes", []):
                    if predicate(note):
                        return note
            except Exception:
                pass
            time.sleep(0.05)
        try:
            metadata = self.read_metadata()
            for note in metadata.get("notes", []):
                if predicate(note):
                    return note
        except Exception:
            pass
        return None

    def snapshot_tree(self) -> Dict[str, str]:
        """返回隔离数据目录内所有文本文件的内容快照（用于前后对比）。"""
        snapshot: Dict[str, str] = {}
        for path in sorted(self.data_dir.rglob("*")):
            if path.is_file():
                try:
                    snapshot[str(path.relative_to(self.data_dir))] = path.read_text(
                        encoding="utf-8"
                    )
                except UnicodeDecodeError:
                    snapshot[str(path.relative_to(self.data_dir))] = "<binary>"
        return snapshot

    def create_external_file(self, name: str, content: str) -> Path:
        """在隔离 external 目录中创建外部文件，返回其绝对路径。"""
        path = self.assert_inside(self.external_dir / name)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
        return path

    # ------------------------------------------------------------------
    # 环境变量与清理
    # ------------------------------------------------------------------

    def environment(self, base: Optional[dict] = None) -> Dict[str, str]:
        """生成启动被测程序使用的隔离环境变量（在基础环境上覆盖）。"""
        env = dict(os.environ if base is None else base)
        env["FLORAL_NOTEPAPER_CONFIG_DIR"] = str(self.config_dir)
        env["FLORAL_NOTEPAPER_DATA_DIR"] = str(self.data_dir)
        return env

    def cleanup(self) -> None:
        """清理本次创建的临时工作区（仅删除本工具创建的临时目录）。"""
        if self._owns_root and self.root.exists():
            shutil.rmtree(self.root, ignore_errors=True)

    def __enter__(self) -> "IsolatedWorkspace":
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        self.cleanup()


def make_note(title: str, content: str, category: str = "",
              note_id: Optional[str] = None) -> SyntheticNote:
    """构造一条合成笔记；ID 使用合法 UUID，标题和正文为调用方给定的合成文本。"""
    return SyntheticNote(
        id=note_id or str(uuid.uuid4()),
        title=title,
        content=content,
        category=category,
    )
