"""界面契约配置：源码真实契约（contract.py）优先，默认值兜底。

原生程序的窗口标题、窗口类名、控件类名、自定义消息和按钮 ID 以源码为准。
本模块把源码扫描结果（UiContract）转换为驱动层使用的 UiProfile：
- 主窗/便签/磁贴识别优先按窗口类名（源码 *_CLASS 常量），其次按窗口标题；
- 自定义消息、热键 ID、托盘命令等全部来自源码常量；
- 源码中尚不存在的接口保持 None，对应场景按 blocked 处理，不伪造通过。
"""

from __future__ import annotations

from dataclasses import dataclass, field
from pathlib import Path
from typing import Dict, List, Optional, Sequence

from . import win32
from .contract import UiContract, scan_contract

# 仅当源码未提供消息常量时使用以下默认值
CONVENTION_MESSAGES = {
    "WM_CHANGED": 0x8000 + 10,
    "WM_CONFIG_CHANGED": 0x8000 + 11,
    "WM_QUERY_EXIT": 0x8000 + 12,
    "WM_FORCE_DESTROY": 0x8000 + 13,
    "WM_APP_PREVIEW_TASK": 0x8000 + 40,
    "WM_APP_PREVIEW_SCROLL": 0x8000 + 41,
}

# 原版本地化标题（参考 floral-notepaper/src-tauri/src/locales.rs）
DEFAULT_MAIN_TITLES = ("花笺", "Floral Notepaper", "花箋")
DEFAULT_PAD_TITLES = ("花笺便签", "Floral Notepaper Quick Note", "花箋便箋")
DEFAULT_TILE_TITLES = ("花笺磁贴", "Floral Notepaper Pin Mode", "花箋磁貼")
DEFAULT_EDIT_CLASSES = ("RichEdit20W", "RichEdit50W", "RICHEDIT50W", "Edit", "EDIT")


@dataclass
class UiProfile:
    """被测程序的界面契约（只读配置，不修改程序）。"""

    contract: UiContract = field(default_factory=UiContract)
    main_titles: List[str] = field(default_factory=lambda: list(DEFAULT_MAIN_TITLES))
    pad_titles: List[str] = field(default_factory=lambda: list(DEFAULT_PAD_TITLES))
    tile_titles: List[str] = field(default_factory=lambda: list(DEFAULT_TILE_TITLES))
    edit_classes: List[str] = field(default_factory=lambda: list(DEFAULT_EDIT_CLASSES))
    window_classes: List[str] = field(default_factory=list)
    custom_messages: Dict[str, int] = field(default_factory=lambda: dict(CONVENTION_MESSAGES))
    hotkey_ids: Dict[str, int] = field(default_factory=dict)
    button_ids: Dict[str, int] = field(default_factory=dict)
    cli_flags: List[str] = field(default_factory=list)

    @classmethod
    def from_source(cls, src_dir: Path) -> "UiProfile":
        """扫描 src 目录并构建契约；src 不存在时使用默认值。"""
        contract = scan_contract(src_dir)
        profile = cls(contract=contract)
        # 源码消息覆盖约定默认值
        for name, value in contract.messages.items():
            profile.custom_messages[name] = value
        # 源码热键 ID
        if contract.hotkey_open_notepad is not None:
            profile.hotkey_ids["HOTKEY_OPEN_NOTEPAD"] = contract.hotkey_open_notepad
        if contract.hotkey_toggle_visibility is not None:
            profile.hotkey_ids["HOTKEY_TOGGLE_VISIBILITY"] = contract.hotkey_toggle_visibility
        profile.button_ids = dict(contract.button_ids)
        profile.cli_flags = list(contract.cli_flags)
        # 源码编辑控件类名优先（如 RichEdit20W），否则保留默认集合
        if contract.edit_classes:
            profile.edit_classes = list(contract.edit_classes)
        # 源码窗口类名
        for class_name in (
            contract.host_class,
            contract.main_class,
            contract.pad_class,
            contract.tile_class,
            contract.preview_class,
        ):
            if class_name and class_name not in profile.window_classes:
                profile.window_classes.append(class_name)
        # 源码中出现的标题若包含 便签/磁贴 关键字，放入对应候选列表首位
        for title in contract.window_titles:
            if ("便签" in title or "便箋" in title or "Quick Note" in title) and title not in profile.pad_titles:
                profile.pad_titles.insert(0, title)
            elif ("磁贴" in title or "磁貼" in title or "Pin Mode" in title) and title not in profile.tile_titles:
                profile.tile_titles.insert(0, title)
        return profile

    # ------------------------------------------------------------------
    # 源码契约查询
    # ------------------------------------------------------------------

    @property
    def host_class(self) -> str:
        return self.contract.host_class

    @property
    def main_class(self) -> str:
        return self.contract.main_class

    @property
    def pad_class(self) -> str:
        return self.contract.pad_class

    @property
    def tile_class(self) -> str:
        return self.contract.tile_class

    @property
    def preview_class(self) -> str:
        return self.contract.preview_class

    @property
    def cli_silent(self) -> str:
        """静默启动参数（源码存在 --silent 时返回该字符串）。"""
        return "--silent" if "--silent" in self.contract.cli_flags else ""

    def describe(self) -> str:
        return self.contract.summary()

    def hints_dict(self) -> dict:
        return self.contract.to_dict()

    # ------------------------------------------------------------------
    # 窗口分类（只读）
    # ------------------------------------------------------------------

    def classify_window(self, record) -> str:
        """根据窗口类名与标题判断窗口角色：host / main / pad / tile / preview / unknown。"""
        class_name = (record.class_name or "").lower()
        title = (record.title or "").strip()
        if self.host_class and class_name == self.host_class.lower():
            return "host"
        if self.main_class and class_name == self.main_class.lower():
            return "main"
        if self.pad_class and class_name == self.pad_class.lower():
            # 便签与磁贴若共用窗口类名，再按标题区分
            if self.tile_class and class_name == self.tile_class.lower():
                return "tile"
            if any(title.startswith(t) for t in self.tile_titles):
                return "tile"
            return "pad"
        if self.tile_class and class_name == self.tile_class.lower():
            return "tile"
        if self.preview_class and class_name == self.preview_class.lower():
            return "preview"
        if any(title.startswith(t) for t in self.tile_titles):
            return "tile"
        if any(title.startswith(t) for t in self.pad_titles):
            return "pad"
        if any(title.startswith(t) for t in self.main_titles):
            return "main"
        return "unknown"

    def is_main(self, record) -> bool:
        return self.classify_window(record) == "main"

    def is_pad(self, record) -> bool:
        return self.classify_window(record) == "pad"

    def is_tile(self, record) -> bool:
        return self.classify_window(record) == "tile"

    def is_host(self, record) -> bool:
        return self.classify_window(record) == "host"

    # ------------------------------------------------------------------
    # 子控件查找（只读枚举）
    # ------------------------------------------------------------------

    def find_children(self, app, parent: int) -> List[dict]:
        """枚举父窗口全部子窗口的只读信息。"""
        children = []
        for hwnd in app.child_windows(parent):
            try:
                children.append(win32.get_window_info(hwnd))
            except Exception:
                continue
        return children

    def find_edit_controls(self, app, parent: int) -> List[int]:
        """查找父窗口下所有编辑类子控件（RichEdit / Edit）。"""
        wanted = {name.lower() for name in self.edit_classes}
        return [
            child["hwnd"]
            for child in self.find_children(app, parent)
            if child["class_name"].lower() in wanted
        ]

    def body_edit_by_source_id(self, app, parent: int) -> Optional[int]:
        """按源码中的正文编辑控件 ID（如 ID_BODY）查找子窗口；源码未给出时返回 None。"""
        for name in ("ID_BODY", "ID_EDITOR", "ID_CONTENT", "ID_PAD_BODY", "ID_PAD_EDITOR"):
            control_id = self.contract.constants.get(name)
            if control_id is not None:
                hwnd = self.find_child_by_id(app, parent, control_id)
                if hwnd:
                    return hwnd
        return None

    def find_button_by_text(self, app, parent: int, keywords: Sequence[str]) -> Optional[int]:
        """按子控件文本包含关键词查找控件 HWND。"""
        for child in self.find_children(app, parent):
            text = (child.get("title") or "").strip()
            if text and any(keyword in text for keyword in keywords):
                return child["hwnd"]
        return None

    def find_child_by_id(self, app, parent: int, control_id: int) -> Optional[int]:
        """按控件 ID 查找直接子窗口（GetDlgItem 的只读等价实现）。"""
        import ctypes

        user32 = win32.user32
        user32.GetDlgItem.argtypes = [win32.wt.HWND, ctypes.c_int]
        user32.GetDlgItem.restype = win32.wt.HWND
        hwnd = user32.GetDlgItem(parent, control_id)
        return int(hwnd) if hwnd else None

    # ------------------------------------------------------------------
    # 常量查询
    # ------------------------------------------------------------------

    def message(self, *names: str) -> Optional[int]:
        for name in names:
            if name in self.custom_messages:
                return self.custom_messages[name]
        return None

    def hotkey_id(self, *names: str) -> Optional[int]:
        for name in names:
            if name in self.hotkey_ids:
                return self.hotkey_ids[name]
        return None
