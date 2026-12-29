"""从 floral-native/src 的真实 Rust 源码中自动提取交互验收契约。

本模块只做只读文本解析，不执行、不修改任何源码。它把源码里「真实存在」的
窗口类名、窗口标题、自定义消息、热键 ID、托盘命令、命令行参数、单实例转发
协议和按钮/控件 ID 提取为 UiContract，供驱动层和场景层使用。

关键原则：
- 提取结果以源码为准；源码里没有的接口不会凭空编造（对应场景返回 blocked）。
- 源码随并行开发持续变化，每次运行 CLI 都重新扫描，不缓存旧结果。
- 源码缺失或格式变化时返回空集合，不抛异常。
"""

from __future__ import annotations

import re
from dataclasses import dataclass, field
from pathlib import Path
from typing import Dict, List, Optional


@dataclass
class UiContract:
    """从源码提取的界面与消息契约。"""

    src_dir: str = ""
    files_scanned: List[str] = field(default_factory=list)

    # 窗口类名
    host_class: str = ""
    main_class: str = ""
    pad_class: str = ""
    tile_class: str = ""
    preview_class: str = ""
    edit_classes: List[str] = field(default_factory=list)

    # 窗口标题字面量
    window_titles: List[str] = field(default_factory=list)

    # 自定义消息：名称 -> 消息号
    messages: Dict[str, int] = field(default_factory=dict)

    # 全部整型常量
    constants: Dict[str, int] = field(default_factory=dict)

    # 字符串常量（如类名、互斥体名）
    string_constants: Dict[str, str] = field(default_factory=dict)

    # 热键 ID 与托盘命令
    hotkey_open_notepad: Optional[int] = None
    hotkey_toggle_visibility: Optional[int] = None
    tray_show_main_cmd: Optional[int] = None
    tray_quick_note_cmd: Optional[int] = None

    # 单实例与转发
    instance_mutex: str = ""
    copydata_magic: Optional[int] = None

    # 命令行参数与启动文件扩展名
    cli_flags: List[str] = field(default_factory=list)
    startup_file_extensions: List[str] = field(default_factory=list)

    # 环境变量
    env_vars: List[str] = field(default_factory=list)

    # 按钮/控件 ID
    button_ids: Dict[str, int] = field(default_factory=dict)

    # 源码函数名
    functions: List[str] = field(default_factory=list)

    # 自绘按钮命中区域（自动发现）
    button_hitboxes: List[dict] = field(default_factory=list)

    # 磁贴/钉屏相关自定义消息（自动发现）
    tile_messages: Dict[str, int] = field(default_factory=dict)

    # 打开指定笔记相关自定义消息（自动发现）
    note_open_messages: Dict[str, int] = field(default_factory=dict)

    # 源码注释中的实现线索（仅提示，不参与断言）
    comment_hints: Dict[str, bool] = field(default_factory=dict)

    def to_dict(self) -> dict:
        return {
            "src_dir": self.src_dir,
            "files_scanned": self.files_scanned,
            "host_class": self.host_class,
            "main_class": self.main_class,
            "pad_class": self.pad_class,
            "tile_class": self.tile_class,
            "preview_class": self.preview_class,
            "edit_classes": self.edit_classes,
            "window_titles": self.window_titles,
            "messages": self.messages,
            "hotkey_open_notepad": self.hotkey_open_notepad,
            "hotkey_toggle_visibility": self.hotkey_toggle_visibility,
            "tray_show_main_cmd": self.tray_show_main_cmd,
            "tray_quick_note_cmd": self.tray_quick_note_cmd,
            "instance_mutex": self.instance_mutex,
            "copydata_magic": self.copydata_magic,
            "cli_flags": self.cli_flags,
            "startup_file_extensions": self.startup_file_extensions,
            "env_vars": self.env_vars,
            "button_ids": self.button_ids,
            "button_hitboxes": self.button_hitboxes,
            "tile_messages": self.tile_messages,
            "note_open_messages": self.note_open_messages,
            "comment_hints": self.comment_hints,
            "constants_count": len(self.constants),
        }

    def summary(self) -> str:
        if not self.files_scanned:
            return "未发现 src 源码（使用默认值）"
        return (
            f"扫描 {len(self.files_scanned)} 个 Rust 文件；"
            f"宿主类={self.host_class or '-'}；主窗类={self.main_class or '-'}；"
            f"便签类={self.pad_class or '-'}；磁贴类={self.tile_class or '-'}；"
            f"消息数={len(self.messages)}；CLI={self.cli_flags}"
        )

    def message(self, *names: str) -> Optional[int]:
        for name in names:
            if name in self.messages:
                return self.messages[name]
        return None


# ---------------------------------------------------------------------------
# 文本清理与解析辅助
# ---------------------------------------------------------------------------

def _strip_comments(text: str) -> str:
    """去除 Rust 行注释与块注释（尽量保留字符串字面量内容）。"""
    text = re.sub(r"/\*.*?\*/", "", text, flags=re.S)
    lines = []
    for line in text.splitlines():
        in_string = False
        escaped = False
        cut = len(line)
        index = 0
        while index < len(line) - 1:
            ch = line[index]
            if in_string:
                if escaped:
                    escaped = False
                elif ch == "\\":
                    escaped = True
                elif ch == '"':
                    in_string = False
            else:
                if ch == '"':
                    in_string = True
                elif ch == "/" and line[index + 1] == "/":
                    cut = index
                    break
            index += 1
        lines.append(line[:cut])
    return "\n".join(lines)


def _parse_int(raw: str) -> Optional[int]:
    cleaned = raw.replace("_", "").strip()
    try:
        return int(cleaned, 0)
    except ValueError:
        return None


def _collect_constants(text: str) -> Dict[str, int]:
    """收集 `const NAME: 类型 = 值;`（字面量、WM_APP+N、WM_USER+N）。"""
    constants: Dict[str, int] = {}
    for match in re.finditer(
        r"const\s+([A-Z][A-Z0-9_]*)\s*:\s*[A-Za-z0-9_:]+\s*=\s*(0x[0-9A-Fa-f_]+|\d[\d_]*)\s*;",
        text,
    ):
        value = _parse_int(match.group(2))
        if value is not None:
            constants[match.group(1)] = value
    for match in re.finditer(
        r"const\s+([A-Z][A-Z0-9_]*)\s*:\s*[A-Za-z0-9_:]+\s*=\s*(?:[A-Za-z0-9_:]*::)?(WM_APP|WM_USER)\s*\+\s*(\d+)\s*;",
        text,
    ):
        base = 0x8000 if match.group(2) == "WM_APP" else 0x0400
        constants[match.group(1)] = base + int(match.group(3))
    return constants


def _collect_string_constants(text: str) -> Dict[str, str]:
    """收集 `const NAME: &str = "值";` 形式的字符串常量。"""
    result: Dict[str, str] = {}
    for match in re.finditer(r'const\s+([A-Z][A-Z0-9_]*)\s*:\s*&str\s*=\s*"([^"]*)"\s*;', text):
        result[match.group(1)] = match.group(2)
    return result


def _collect_functions(text: str) -> List[str]:
    return sorted(set(re.findall(r"fn\s+([a-z_][a-z0-9_]*)\s*\(", text)))


def _collect_comment_keywords(raw_text: str) -> dict:
    """从注释中收集类名/按钮/消息关键词，用于报告「源码计划中的接口」。

    例如注释里写了「正文使用系统 RichEdit」或「钉屏（磁贴）」，即使实现尚未落地，
    也能在契约摘要中提示验收工具预期会出现的窗口类与控件。仅作线索展示，不参与断言。
    """
    lowered = raw_text.lower()
    keywords = {
        "mentions_richedit": "richedit" in lowered or "msftedit" in lowered,
        "mentions_tile": "磁贴" in raw_text or "tile" in lowered,
        "mentions_pin": "钉屏" in raw_text or "pin" in lowered,
        "mentions_900ms": "900" in raw_text,
        "mentions_custom_draw": "自绘" in raw_text,
    }
    return keywords


def _window_titles(text: str) -> List[str]:
    """提取窗口标题相关的字符串字面量（含中文或 Floral 的短标题）。"""
    titles: List[str] = []
    for candidate in re.findall(r'"([\u4e00-\u9fffA-Za-z][\u4e00-\u9fffA-Za-z0-9 ·\-]{1,24})"', text):
        if any(key in candidate for key in ("花笺", "花箋", "Floral")):
            if candidate not in titles:
                titles.append(candidate)
    return titles


def _first_present(constants: Dict[str, int], names: List[str]) -> Optional[int]:
    for name in names:
        if name in constants:
            return constants[name]
    return None


def scan_contract(src_dir: Path) -> UiContract:
    """扫描 src 目录并返回契约；目录不存在时返回空契约。"""
    contract = UiContract(src_dir=str(src_dir))
    if not src_dir.is_dir():
        return contract
    files = sorted(p for p in src_dir.rglob("*.rs") if p.is_file())
    contract.files_scanned = [str(p) for p in files]
    if not files:
        return contract

    all_text = ""
    raw_all = ""
    strings: Dict[str, str] = {}
    for path in files:
        try:
            raw = path.read_text(encoding="utf-8", errors="replace")
        except OSError:
            continue
        raw_all += "\n" + raw
        clean = _strip_comments(raw)
        all_text += "\n" + clean
        strings.update(_collect_string_constants(clean))

    contract.comment_hints = _collect_comment_keywords(raw_all)
    contract.string_constants = strings
    contract.constants = _collect_constants(all_text)
    contract.functions = _collect_functions(all_text)

    # 1. 窗口类名：优先从 *_CLASS 字符串常量取，其次从 FloralNative 类名字面量推断
    def _class_by(names: List[str]) -> str:
        for name in names:
            if name in strings:
                return strings[name]
        return ""

    contract.host_class = _class_by(["HOST_CLASS"])
    contract.main_class = _class_by(["MAIN_CLASS"])
    contract.pad_class = _class_by(["PAD_CLASS", "NOTEPAD_CLASS", "QUICK_NOTE_CLASS"])
    contract.tile_class = _class_by(["TILE_CLASS", "PIN_CLASS"])
    contract.preview_class = _class_by(["PREVIEW_CLASS"])
    for literal in re.findall(r'"([A-Za-z_][A-Za-z0-9_]*)"', all_text):
        lower = literal.lower()
        if "floralnative" not in lower and "floral_native" not in lower:
            continue
        if "host" in lower and not contract.host_class:
            contract.host_class = literal
        elif ("main" in lower or "library" in lower) and not contract.main_class:
            contract.main_class = literal
        elif "tile" in lower and not contract.tile_class:
            contract.tile_class = literal
        elif ("pad" in lower or "notepad" in lower or "quick" in lower) and not contract.pad_class:
            contract.pad_class = literal
        elif "preview" in lower and not contract.preview_class:
            contract.preview_class = literal

    # 2. 编辑控件类名（RichEdit 系列）
    edit_classes: List[str] = []
    for literal in re.findall(r'"([A-Za-z0-9_]+)"', all_text):
        lower = literal.lower()
        if ("richedit" in lower or lower in ("edit", "msctls_edit")) and literal not in edit_classes:
            edit_classes.append(literal)
    contract.edit_classes = edit_classes

    # 3. 标题
    contract.window_titles = _window_titles(all_text)

    # 4. 自定义消息：名称以 WM_ 开头且值落在 WM_USER..0xFFFF
    for name, value in contract.constants.items():
        if name.startswith("WM_") and 0x0400 <= value <= 0xFFFF:
            contract.messages[name] = value

    # 5. 热键 ID 与托盘命令
    contract.hotkey_open_notepad = _first_present(
        contract.constants, ["HOTKEY_OPEN_NOTEPAD", "HOTKEY_QUICK_NOTE", "HOTKEY_OPEN_PAD"]
    )
    contract.hotkey_toggle_visibility = _first_present(
        contract.constants, ["HOTKEY_TOGGLE_VISIBILITY", "HOTKEY_TOGGLE_VISIBLE"]
    )
    contract.tray_show_main_cmd = _first_present(contract.constants, ["CMD_SHOW_MAIN"])
    contract.tray_quick_note_cmd = _first_present(contract.constants, ["CMD_QUICK_NOTE"])

    # 6. 单实例
    contract.instance_mutex = strings.get("INSTANCE_MUTEX", "")
    contract.copydata_magic = _first_present(contract.constants, ["COPYDATA_MAGIC"])

    # 7. 命令行参数与启动文件扩展名
    contract.cli_flags = sorted(set(re.findall(r'"(--[a-z][a-z0-9-]*)"', all_text)))
    extensions: List[str] = []
    for literal in re.findall(r'"(\.[a-z0-9]+)"', all_text):
        if literal not in extensions:
            extensions.append(literal)
    contract.startup_file_extensions = extensions

    # 8. 环境变量
    contract.env_vars = sorted(set(re.findall(r'"(FLORAL_[A-Z0-9_]+)"', all_text)))

    # 9. 按钮/控件 ID
    contract.button_ids = {
        name: value
        for name, value in contract.constants.items()
        if (("BTN" in name) or ("BUTTON" in name) or name.startswith("ID_"))
        and 0 < value < 0x8000
    }

    # 10. 自动发现：源码中的自绘按钮/命中区域与自定义消息用法
    contract.button_hitboxes = _collect_button_hitboxes(all_text)
    contract.tile_messages = _collect_tile_messages(all_text, contract.messages)
    contract.note_open_messages = _collect_note_open_messages(all_text, contract.messages)
    return contract


# 自绘按钮常见命名（命中矩形常量 + 按钮动作名）
_BUTTON_ACTION_WORDS = (
    "PIN", "TILE", "CLOSE", "SAVE", "COPY", "CLEAR", "OPEN", "NEW", "EDIT",
    "SETTINGS", "MENU", "SEARCH", "EXPORT", "IMPORT",
)


def _collect_button_hitboxes(text: str) -> List[dict]:
    """发现自绘按钮的命中区域：源码中成对出现的 `*_BTN_*_RECT` / `*_BUTTON_*` 常量。

    返回 [{"name": "PIN_BTN_RECT", "action": "PIN", "rect_constant": "..."}]，
    找不到时返回空列表。
    """
    names = set(re.findall(r"const\s+([A-Z][A-Z0-9_]*(?:BTN|BUTTON)[A-Z0-9_]*)\s*:", text))
    found: List[dict] = []
    for name in sorted(names):
        upper = name.upper()
        action = next((word for word in _BUTTON_ACTION_WORDS if word in upper), "")
        if not action:
            continue
        found.append({"name": name, "action": action})
    return found


def _collect_tile_messages(text: str, messages: Dict[str, int]) -> Dict[str, int]:
    """查找与磁贴/钉屏相关的自定义消息常量（名称含 TILE 或 PIN）。"""
    result: Dict[str, int] = {}
    for name, value in messages.items():
        upper = name.upper()
        if "TILE" in upper or "PIN" in upper:
            result[name] = value
    return result


def _collect_note_open_messages(text: str, messages: Dict[str, int]) -> Dict[str, int]:
    """查找与“打开指定笔记”相关的自定义消息常量（名称含 OPEN_NOTE / OPEN_PAD / EDIT_NOTE）。"""
    result: Dict[str, int] = {}
    for name, value in messages.items():
        upper = name.upper()
        if "OPEN_NOTE" in upper or "OPEN_PAD" in upper or "EDIT_NOTE" in upper or "SHOW_NOTE" in upper:
            result[name] = value
    return result
