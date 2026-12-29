"""交互验收场景实现（新程序专用，黑盒、定向 Win32 消息）。

约定：
- 每个场景函数签名 `run(ctx: ScenarioContext) -> ScenarioResult`。
- 场景只操作 ScenarioContext 中自己启动的 FloralApp；所有消息经 PID 校验。
- 每个场景开始前重建隔离工作区并重新启动被测程序，结束后只结束本进程。
- 界面契约（窗口类名、消息号、热键 ID、CLI 参数）来自 contract.py 对 src 的
  实时扫描；源码里没有的接口，场景以 blocked 状态记录缺口，不伪造通过。

真实源码接口（截至当前 src）：
- 宿主隐藏窗口：类名 FloralNativeHost（host.rs），承载托盘、热键、单实例转发与退出；
- 快捷便签：向宿主窗口投递 WM_HOTKEY(wParam=HOTKEY_OPEN_NOTEPAD) 触发 host::quick_note；
- 唤起主窗：向宿主窗口投递托盘回调 WM_TRAY_CALLBACK(lParam=WM_LBUTTONUP)；
- 退出：向宿主窗口投递 WM_REQUEST_QUIT，触发逐窗 WM_QUERY_EXIT/WM_FORCE_DESTROY；
- 单实例转发：第二个进程带文件路径启动 → 宿主收到 WM_COPYDATA(magic=COPYDATA_MAGIC)；
- 静默启动：--silent；
- 配置/数据隔离：FLORAL_NOTEPAPER_CONFIG_DIR / FLORAL_NOTEPAPER_DATA_DIR。

场景清单（与任务要求对应）：
  main_write        主窗创建、中文多行正文写入、900ms 后磁盘核对
  pad_pin           快捷便签首次输入、自动保存与钉屏（tile）
  cross_window      跨窗修改同一条目（主窗/便签之间同步）
  reopen            关窗重开，已保存内容保留
  open_external     打开外部文件（冷启动参数与单实例转发两条路径）
  draft_conflict    丢失草稿与冲突检测（磁盘被外部改写后保存应拒写）
  cycle_100         100 次开关窗口（热键打开便签 + 定向关闭）
  resident_tiles    1/5/10/30 张可见磁贴常驻测量（时延、句柄、内存）
"""

from __future__ import annotations

import time
import uuid
from dataclasses import dataclass, field
from pathlib import Path
from typing import Callable, Dict, List, Optional, Tuple

from . import metrics, win32
from .driver import FloralApp, WindowNotFoundError, WindowRecord
from .profile import UiProfile
from .report import ScenarioResult
from .workspace import IsolatedWorkspace, SyntheticNote, make_note

# 复用 qa/combo.py 的自绘按钮几何与文本工具（只导入纯函数，不触发任何 GUI）
import sys as _sys
_QA_DIR = str(Path(__file__).resolve().parents[2] / "qa")
if _QA_DIR not in _sys.path:
    _sys.path.insert(0, _QA_DIR)
try:
    import combo as _combo  # type: ignore
except Exception:  # pragma: no cover - combo 缺失时场景以 blocked 记录
    _combo = None  # type: ignore

# 原版托盘回调与热键消息（WinUser.h）
WM_HOTKEY = 0x0312
WM_LBUTTONUP = 0x0202
WM_CLOSE = 0x0010
WM_COMMAND = 0x0111
BM_CLICK = 0x00F5


# ---------------------------------------------------------------------------
# 场景上下文
# ---------------------------------------------------------------------------

@dataclass
class ScenarioContext:
    exe_path: Path
    src_dir: Path
    profile: UiProfile
    keep_workspace: bool = False
    extra_args: List[str] = field(default_factory=list)
    launch_timeout_ms: int = 15000

    def new_workspace(self, *, config_overrides: Optional[dict] = None,
                      notes: Optional[List[SyntheticNote]] = None) -> IsolatedWorkspace:
        ws = IsolatedWorkspace()
        ws.initialize(config_overrides=config_overrides, notes=notes)
        return ws

    def launch(self, workspace: IsolatedWorkspace, *, extra_args: Optional[List[str]] = None) -> FloralApp:
        app = FloralApp(
            self.exe_path,
            workspace,
            extra_args=(extra_args if extra_args is not None else self.extra_args),
            launch_timeout_ms=self.launch_timeout_ms,
        )
        app.start()
        return app


# ---------------------------------------------------------------------------
# 公共辅助
# ---------------------------------------------------------------------------

def _now() -> float:
    return time.perf_counter()


def _elapsed_ms(started: float) -> float:
    return round((_now() - started) * 1000.0, 2)


def _find_host(app: FloralApp, profile: UiProfile, timeout_ms: int = 8000) -> Optional[WindowRecord]:
    """查找宿主隐藏窗口（按源码 HOST_CLASS，包含不可见窗口）。"""
    host_class = profile.host_class
    if not host_class:
        return None
    found: List[WindowRecord] = []

    def _check() -> bool:
        for record in app.windows():
            if record.class_name.lower() == host_class.lower():
                found[:] = [record]
                return True
        return False

    if win32.wait_until(_check, timeout_ms, app.window_poll_ms):
        return found[0]
    return None


def _hotkey(app: FloralApp, profile: UiProfile, which: str) -> Tuple[bool, Optional[int]]:
    """向宿主窗口定向投递 WM_HOTKEY（模拟全局热键触发，但不使用全局键盘钩子）。

    which: "open_notepad" 或 "toggle_visibility"。返回 (是否投递成功, 热键 ID)。
    """
    host = _find_host(app, profile)
    if host is None:
        return False, None
    hotkey_id = (
        profile.contract.hotkey_open_notepad
        if which == "open_notepad"
        else profile.contract.hotkey_toggle_visibility
    )
    if hotkey_id is None:
        return False, None
    ok = app.post(host.hwnd, WM_HOTKEY, hotkey_id, 0)
    return ok, hotkey_id


def _show_main_via_tray(app: FloralApp, profile: UiProfile) -> bool:
    """向宿主窗口定向投递托盘左键回调，触发 host::show_main_window。"""
    host = _find_host(app, profile)
    tray_msg = profile.contract.messages.get("WM_TRAY_CALLBACK")
    if host is None or tray_msg is None:
        return False
    return app.post(host.hwnd, tray_msg, 0, WM_LBUTTONUP)


def _request_quit(app: FloralApp, profile: UiProfile) -> bool:
    """向宿主窗口投递退出请求消息，触发完整退出流程（WM_QUERY_EXIT/WM_FORCE_DESTROY）。"""
    host = _find_host(app, profile)
    quit_msg = profile.contract.messages.get("WM_REQUEST_QUIT")
    if host is None or quit_msg is None:
        return False
    return app.post(host.hwnd, quit_msg, 0, 0)


def _forward_file_via_copydata(app: FloralApp, profile: UiProfile, path: str) -> Tuple[bool, int]:
    """模拟第二实例转发：向宿主窗口发送 WM_COPYDATA(magic=COPYDATA_MAGIC, UTF-16 路径)。"""
    host = _find_host(app, profile)
    magic = profile.contract.copydata_magic
    if host is None or magic is None:
        return False, 0
    return win32.send_copydata(host.hwnd, app.pid, magic, path)


def _launch_second_instance(ctx: ScenarioContext, ws: IsolatedWorkspace,
                            args: List[str]) -> FloralApp:
    """启动第二实例（同一隔离工作区），用于验证单实例转发后自动退出。"""
    second = FloralApp(ctx.exe_path, ws, extra_args=args, launch_timeout_ms=ctx.launch_timeout_ms)
    second.start()
    return second


def _find_editor(ctx: ScenarioContext, app: FloralApp, window: WindowRecord) -> Tuple[Optional[int], dict]:
    """查找窗口中的正文编辑控件（RichEdit/Edit），返回 (hwnd, 诊断信息)。

    查找顺序：
      1. 源码声明的正文控件 ID（如 library/model.rs 的 ID_BODY = 102）；
      2. 枚举子窗口，按契约中的编辑类名（RichEdit20W/Edit 等）筛选，取面积最大者。
    """
    children = ctx.profile.find_children(app, window.hwnd)
    wanted = {name.lower() for name in ctx.profile.edit_classes}
    edits = [c for c in children if c["class_name"].lower() in wanted]
    diag = {
        "window": window.to_dict(),
        "child_count": len(children),
        "child_classes": sorted({c["class_name"] for c in children}),
        "edit_count": len(edits),
    }
    by_id = ctx.profile.body_edit_by_source_id(app, window.hwnd)
    diag["source_id_editor"] = by_id
    if by_id is not None:
        return by_id, diag
    if edits:
        def _area(info: dict) -> int:
            rect = info.get("rect")
            if not rect:
                return 0
            return max(0, rect[2] - rect[0]) * max(0, rect[3] - rect[1])

        edits.sort(key=_area, reverse=True)
        return edits[0]["hwnd"], diag
    return None, diag


def _note_saved_with_content(ws: IsolatedWorkspace, expected_content: str,
                             timeout_ms: int = 0) -> Optional[dict]:
    """在隔离数据目录中查找正文等于 expected_content 的已保存笔记。"""
    def _match(meta: dict) -> bool:
        content = ws.read_note_content(meta.get("fileName", ""), meta.get("category", ""))
        return content == expected_content

    if timeout_ms <= 0:
        for note in ws.read_metadata().get("notes", []):
            if _match(note):
                return note
        return None
    return ws.wait_for_note_file(_match, timeout_ms)


def _summarize(values: List[float]) -> dict:
    """统计时延列表：次数、最小、最大、平均、P95。"""
    if not values:
        return {"count": 0}
    ordered = sorted(values)
    p95_index = min(len(ordered) - 1, int(round(0.95 * (len(ordered) - 1))))
    return {
        "count": len(values),
        "min_ms": round(ordered[0], 2),
        "max_ms": round(ordered[-1], 2),
        "avg_ms": round(sum(ordered) / len(ordered), 2),
        "p95_ms": round(ordered[p95_index], 2),
    }


def _snapshot_windows(app: FloralApp) -> List[dict]:
    return [w.to_dict() for w in app.windows()]


def _stop_app(app: Optional[FloralApp], result: ScenarioResult,
              profile: Optional[UiProfile] = None) -> None:
    """场景收尾：先尝试正常退出（定向消息），再只结束本次启动的 PID。"""
    if app is None:
        return
    try:
        if app.is_alive() and profile is not None:
            _request_quit(app, profile)
            win32.wait_until(lambda: not app.is_alive(), 2000)
    finally:
        result.evidence["cleanup"] = app.stop()


def _find_pad_window(ctx: ScenarioContext, app: FloralApp, timeout_ms: int = 6000,
                     exclude: Optional[List[int]] = None) -> Optional[WindowRecord]:
    """等待可见的便签或磁贴窗口出现（可排除已知窗口，如已钉住的磁贴）。"""
    excluded = set(exclude or [])

    def _match(w: WindowRecord) -> bool:
        if w.hwnd in excluded:
            return False
        return ctx.profile.is_pad(w) or ctx.profile.is_tile(w)

    try:
        return app.wait_for_window(_match, timeout_ms, description="便签/磁贴窗口")
    except WindowNotFoundError:
        return None


def _main_new_note_point(ctx: ScenarioContext, app: FloralApp, main: WindowRecord) -> Optional[Tuple[int, int]]:
    """按 src/library/layout.rs 计算侧栏「新建笔记」按钮中心的客户区坐标（已按 DPI 缩放）。

    布局：SIDEBAR_W=280，SIDEBAR_PAD=12，搜索框 SEARCH_Y=57、SEARCH_H=32，
    新建按钮在搜索框下方 6px，100% 缩放下中心为 (140, 111)。
    """
    rect = win32.get_client_rect(main.hwnd)
    if not rect:
        return None
    width = rect[2] - rect[0]
    dpi = win32.get_dpi_for_window(main.hwnd)
    scale = dpi / 96.0
    px = lambda v: int(round(v * scale))
    sidebar_w = px(280.0)
    if width < sidebar_w + px(100.0):
        return None
    top = px(89.0) + px(6.0)
    return sidebar_w // 2, top + px(32.0) // 2


def _is_tile_window(ctx: ScenarioContext, app: FloralApp, record: WindowRecord) -> bool:
    """判断快记窗口是否已切换为钉屏磁贴：置顶工具窗且标题/正文编辑子控件已隐藏。

    pad 与 tile 共用同一窗口类（FloralNativePad），profile 按标题前缀无法区分，
    因此按运行时可观测状态判定。
    """
    if not (ctx.profile.is_pad(record) or ctx.profile.is_tile(record)):
        return False
    if not (record.is_topmost and record.is_tool_window):
        return False
    body = ctx.profile.find_child_by_id(app, record.hwnd, ctx.profile.contract.constants.get("ID_BODY", 102))
    title = ctx.profile.find_child_by_id(app, record.hwnd, ctx.profile.contract.constants.get("ID_TITLE", 101))
    children = [c for c in (body, title) if c]
    if not children:
        return False
    return all(not app.window(c).visible for c in children)


def _find_tile_window(ctx: ScenarioContext, app: FloralApp, timeout_ms: int = 5000) -> Optional[WindowRecord]:
    """等待任一快记窗口进入磁贴状态。"""
    found: List[WindowRecord] = []

    def _check() -> bool:
        for w in app.visible_windows():
            if _is_tile_window(ctx, app, w):
                found[:] = [w]
                return True
        return False

    win32.wait_until(_check, timeout_ms, 50)
    return found[0] if found else None


def _is_pad_class_window(ctx: ScenarioContext, record: WindowRecord) -> bool:
    """是否为快记类窗口（pad 与 tile 共用类名 FloralNativePad）。"""
    return ctx.profile.is_pad(record) or ctx.profile.is_tile(record)


def _wait_pad_became_tile(ctx: ScenarioContext, app: FloralApp, hwnd: int,
                          timeout_ms: int = 4000) -> Optional[WindowRecord]:
    """等待指定快记窗口 hwnd 原地切换为磁贴状态，返回其 WindowRecord。"""
    found: List[WindowRecord] = []

    def _check() -> bool:
        try:
            rec = app.window(hwnd)
        except Exception:
            return False
        if rec.visible and _is_tile_window(ctx, app, rec):
            found[:] = [rec]
            return True
        return False

    win32.wait_until(_check, timeout_ms, 50)
    return found[0] if found else None


def _visible_tile_hwnds(ctx: ScenarioContext, app: FloralApp) -> List[int]:
    return [w.hwnd for w in app.visible_windows() if ctx.profile.is_tile(w)]


def _main_metrics(ctx: ScenarioContext, app: FloralApp, main: WindowRecord) -> Optional[dict]:
    """按 src/library/layout.rs 计算主窗关键几何（物理像素，已按 DPI 缩放）。

    钉屏位置锚定主区域左侧，设置抽屉开合不改变展开侧栏时的按钮位置。
    """
    rect = win32.get_client_rect(main.hwnd)
    if not rect:
        return None
    width, height = rect[2] - rect[0], rect[3] - rect[1]
    dpi = win32.get_dpi_for_window(main.hwnd)
    s = dpi / 96.0
    px = lambda v: int(round(v * s))
    sidebar_w = px(280.0)
    if width < sidebar_w + px(100.0):
        return None
    list_top = px(190.0)
    tcy = px(64.0)
    pin_cx = sidebar_w + px(80.0)
    new_top = px(89.0) + px(6.0)
    return {
        "width": width,
        "height": height,
        "scale": s,
        "sidebar_w": sidebar_w,
        "list_top": list_top,
        "row_h": px(106.0),
        "new_note": (sidebar_w // 2, new_top + px(32.0) // 2),
        "pin": (pin_cx, tcy),
        "row_point": lambda index: (sidebar_w // 2, list_top + index * px(106.0) + px(106.0) // 2),
    }


def _body_id(ctx: ScenarioContext) -> int:
    """源码约定的正文控件 ID（ID_BODY，默认 102）。"""
    return int(ctx.profile.contract.constants.get("ID_BODY", 102))


def _visible_body(ctx: ScenarioContext, app: FloralApp, window: WindowRecord) -> Optional[int]:
    """用 GetDlgItem 查找正文控件并核验其可见，返回 hwnd；不可见/不存在返回 None。"""
    body = ctx.profile.find_child_by_id(app, window.hwnd, _body_id(ctx))
    if not body:
        return None
    try:
        return body if app.window(body).visible else None
    except Exception:
        return None


def _wait_visible_body(ctx: ScenarioContext, app: FloralApp, window: WindowRecord,
                       timeout_ms: int = 4000) -> Optional[int]:
    """等待窗口正文控件通过 GetDlgItem 可见（快记编辑态 / 主窗编辑态）。"""
    found: List[int] = []

    def _check() -> bool:
        body = _visible_body(ctx, app, window)
        if body:
            found[:] = [body]
            return True
        return False

    win32.wait_until(_check, timeout_ms, 50)
    return found[0] if found else None


def _wait_body_text(app: FloralApp, body: int, expected: str, timeout_ms: int = 3000) -> Optional[str]:
    """等待正文控件回读（换行已归一化为 LF）等于 expected，返回最后一次回读值。"""
    last: List[Optional[str]] = [None]

    def _check() -> bool:
        last[0] = app.get_text(body)
        return last[0] == expected

    win32.wait_until(_check, timeout_ms, 50)
    return last[0]


def _caret_to_end(hwnd: int, pid: int) -> None:
    """定向 EM_SETSEL(-1,-1) 把光标移到正文末尾（RichEdit 装载后光标默认在开头）。"""
    win32.send_message(hwnd, pid, win32.EM_SETSEL, -1, -1)


def _show_main_and_select_note(ctx: ScenarioContext, app: FloralApp, timeout_ms: int = 6000) -> Optional[WindowRecord]:
    """通过托盘左键回调唤起主窗（已可见则跳过），等待主窗出现。"""
    if not any(ctx.profile.is_main(w) for w in app.visible_windows()):
        _show_main_via_tray(app, ctx.profile)
    try:
        return app.wait_for_window(ctx.profile.is_main, timeout_ms, description="主窗")
    except WindowNotFoundError:
        return None


def _main_select_first_note(ctx: ScenarioContext, app: FloralApp, main: WindowRecord) -> Optional[int]:
    """定向点击侧栏列表第一行（单笔记工作区即目标笔记），返回可见正文控件 hwnd。"""
    geo = _main_metrics(ctx, app, main)
    if geo is None:
        return None
    x, y = geo["row_point"](0)
    win32.send_mouse_click(main.hwnd, app.pid, x, y)
    return _wait_visible_body(ctx, app, main, 3000)


def _main_click_pin(ctx: ScenarioContext, app: FloralApp, main: WindowRecord) -> Tuple[bool, Optional[Tuple[int, int]]]:
    """定向点击主窗工具栏「钉为磁贴」按钮（自绘真实矩形），返回 (是否发送成功, 点击坐标)。"""
    geo = _main_metrics(ctx, app, main)
    if geo is None:
        return False, None
    x, y = geo["pin"]
    ok_down, ok_up = win32.send_mouse_click(main.hwnd, app.pid, x, y)
    return bool(ok_down and ok_up), (x, y)


def _pad_pin_point(ctx: ScenarioContext, app: FloralApp, pad: WindowRecord) -> Optional[Tuple[int, int]]:
    """按 qa/combo.py 的快记布局计算自绘图钉按钮中心（物理像素）。"""
    if _combo is None:
        return None
    rect = win32.get_client_rect(pad.hwnd)
    if not rect:
        return None
    dpi = win32.get_dpi_for_window(pad.hwnd)
    geo = _combo.pad_layout(rect[2] - rect[0], rect[3] - rect[1], int(dpi))
    return geo["pin"]


def _click_pad_pin(ctx: ScenarioContext, app: FloralApp, pad: WindowRecord) -> Tuple[bool, Optional[Tuple[int, int]]]:
    """定向点击快记自绘图钉按钮（真实矩形）。"""
    point = _pad_pin_point(ctx, app, pad)
    if point is None:
        return False, None
    ok_down, ok_up = win32.send_mouse_click(pad.hwnd, app.pid, point[0], point[1])
    return bool(ok_down and ok_up), point


def _double_click_tile_to_edit(ctx: ScenarioContext, app: FloralApp, tile: WindowRecord) -> Optional[int]:
    """在磁贴空白处定向双击进入编辑态，返回可见正文控件 hwnd。

    完整发送双击序列：WM_LBUTTONDOWN → WM_LBUTTONUP → WM_LBUTTONDBLCLK → WM_LBUTTONUP。
    只发 DBLCLK 会让磁贴停留在拖动意图状态（600ms 定时器），补发抬起消息以清理。
    """
    rect = win32.get_client_rect(tile.hwnd)
    if not rect:
        return None
    cx, cy = (rect[2] - rect[0]) // 2, (rect[3] - rect[1]) // 2
    lparam = ((cy & 0xFFFF) << 16) | (cx & 0xFFFF)
    pid = app.pid
    win32.send_message(tile.hwnd, pid, win32.WM_LBUTTONDOWN, 0x0001, lparam)
    win32.send_message(tile.hwnd, pid, win32.WM_LBUTTONUP, 0, lparam)
    win32.send_double_click(tile.hwnd, pid, cx, cy)
    win32.send_message(tile.hwnd, pid, win32.WM_LBUTTONUP, 0, lparam)
    return _wait_visible_body(ctx, app, tile, 3000)


def _wait_new_tile(ctx: ScenarioContext, app: FloralApp, known: List[int],
                   timeout_ms: int = 5000) -> Optional[WindowRecord]:
    """等待一个进入磁贴状态的新窗口出现（不在 known 中；含同窗切换为磁贴的情况）。"""
    known_set = set(known)
    found: List[WindowRecord] = []

    def _check() -> bool:
        for w in app.visible_windows():
            if w.hwnd not in known_set and _is_tile_window(ctx, app, w):
                found[:] = [w]
                return True
        return False

    win32.wait_until(_check, timeout_ms, 50)
    return found[0] if found else None


# ---------------------------------------------------------------------------
# 场景 1：主窗创建 + 中文多行正文写入 + 900ms 后磁盘核对
# ---------------------------------------------------------------------------

def scenario_main_write(ctx: ScenarioContext) -> ScenarioResult:
    result = ScenarioResult("main_write", "主窗创建与中文多行正文写入（900ms 后磁盘核对）")
    started = _now()
    ws = ctx.new_workspace()
    app: Optional[FloralApp] = None
    try:
        app = ctx.launch(ws)
        result.evidence["identity"] = app.identity()
        host = _find_host(app, ctx.profile)
        result.check("宿主隐藏窗口已创建", host is not None,
                     expected=ctx.profile.host_class or "FloralNativeHost",
                     actual=[w.to_dict() for w in app.windows()])
        result.evidence["host_window"] = host.to_dict() if host else None

        try:
            main = app.wait_for_window(ctx.profile.is_main, 8000, description="主窗")
        except WindowNotFoundError as exc:
            result.check("主窗已创建并可见", False, expected="主窗可见", actual=str(exc)[:300])
            result.evidence["windows_at_timeout"] = _snapshot_windows(app)
            return result

        result.step("发现主窗", hwnd=main.hwnd, title=main.title, class_name=main.class_name)
        result.check("主窗为顶层可见窗口", main.visible, expected=True, actual=main.visible)
        result.check("主窗属于被测 PID", main.pid == app.pid, expected=app.pid, actual=main.pid)
        result.check(
            "主窗具备最小尺寸",
            bool(main.rect and (main.rect[2] - main.rect[0]) >= 600 and (main.rect[3] - main.rect[1]) >= 400),
            expected=">=600x400", actual=main.rect,
        )

        # 空库启动后没有选中任何笔记：先定向点击侧栏「新建笔记」按钮创建空白笔记
        editor, diag = _find_editor(ctx, app, main)
        result.evidence["editor_search"] = diag
        if editor is None:
            result.evidence["interface_gap"] = (
                "主窗下未发现 RichEdit/Edit 子控件；若正文由自绘编辑区承载，"
                "需按 src/library.rs 的真实文本输入接口（如自定义消息）补充定向写入"
            )
            result.block("主窗未暴露可定向写入的编辑子控件")
            return result
        current_text = app.get_text(editor)
        new_point = _main_new_note_point(ctx, app, main)
        result.evidence["new_note_button"] = {"point": new_point, "text_before": current_text}
        if new_point is not None:
            ok_down, ok_up = win32.send_mouse_click(main.hwnd, app.pid, new_point[0], new_point[1])
            result.step("定向点击「新建笔记」", ok_down=ok_down, ok_up=ok_up, point=new_point)
            # 等待新笔记创建（正文为空，或编辑器句柄被重建）
            win32.wait_until(lambda: (app.get_text(editor) or "") == "", 2000, 50)
            editor, diag = _find_editor(ctx, app, main)
            result.evidence["editor_search_after_new"] = diag
            if editor is None:
                result.block("新建笔记后未找到正文编辑控件")
                return result

        text = f"第一行：中文正文验收 {uuid.uuid4().hex[:8]}\n第二行：mixed 中英文 123\n第三行：结束。"
        started_at = _now()
        # 用 WM_CHAR 逐码元定向输入（换行发 CR，非 BMP 发代理项），走真实 EN_CHANGE → 置脏 → 防抖保存
        expected_chars = sum(2 if ord(c) > 0xFFFF else 1 for c in text if c not in "\r\n") + text.count("\n") + text.count("\r")
        typed = app.type_text(editor, text)
        result.step("WM_CHAR 逐字输入中文多行正文", typed=typed, expected=expected_chars)
        result.check("编辑控件收到全部字符", typed == expected_chars, expected=expected_chars, actual=typed)
        readback = app.get_text(editor)
        result.check("编辑控件回读文本一致", readback == win32.normalize_newlines(text),
                     expected=win32.normalize_newlines(text), actual=readback)
        if typed != expected_chars:
            return result

        # 防抖：500ms 时磁盘尚不应出现该内容；之后轮询至 3 秒内必须落盘。
        # 同时轮询记录首次命中时刻，得到可核验的「写入→落盘」时延。
        time.sleep(0.5)
        normalized_text = win32.normalize_newlines(text)
        early = _note_saved_with_content(ws, normalized_text)
        result.evidence["early_disk_hit_at_500ms"] = early is not None
        saved = None
        deadline = _now() + 3.0
        while _now() < deadline:
            saved = _note_saved_with_content(ws, normalized_text)
            if saved is not None:
                break
            time.sleep(0.05)
        result.metrics["write_to_disk_ms"] = _elapsed_ms(started_at)
        result.check("约 900ms 后正文写入磁盘", saved is not None,
                     expected="metadata 中存在正文一致的笔记",
                     actual="found" if saved else "not found")
        if saved is not None:
            result.evidence["saved_note"] = {
                "id": saved.get("id"),
                "title": saved.get("title"),
                "fileName": saved.get("fileName"),
                "category": saved.get("category"),
                "updatedAt": saved.get("updatedAt"),
            }
            disk_content = ws.read_note_content(saved.get("fileName", ""), saved.get("category", ""))
            disk_normalized = win32.normalize_newlines(disk_content)
            result.check("磁盘正文逐字节一致", disk_normalized == normalized_text,
                         expected=normalized_text, actual=disk_normalized)
        return result
    finally:
        result.duration_ms = _elapsed_ms(started)
        _stop_app(app, result, ctx.profile)
        ws.cleanup()
        result.finish()


# ---------------------------------------------------------------------------
# 场景 2：快捷便签首次输入与钉屏
# ---------------------------------------------------------------------------

def scenario_pad_pin(ctx: ScenarioContext) -> ScenarioResult:
    result = ScenarioResult("pad_pin", "快捷便签首次输入、自动保存与钉屏")
    started = _now()
    # 多磁贴场景覆盖默认纯文本。这里专测深色 Markdown 以捕捉预览遮挡和输入被截走的问题。
    ws = ctx.new_workspace(config_overrides={"theme": "dark", "tileRenderMarkdown": True})
    app: Optional[FloralApp] = None
    try:
        # 静默启动：只留宿主与托盘，验证快捷便签不依赖主窗
        silent = ctx.profile.cli_silent
        app = ctx.launch(ws, extra_args=[silent] if silent else [])
        result.evidence["identity"] = app.identity()
        host = _find_host(app, ctx.profile)
        result.check("静默启动后宿主窗口存在", host is not None,
                     expected=ctx.profile.host_class or "FloralNativeHost", actual=bool(host))
        result.check("静默启动不显示主窗", not any(ctx.profile.is_main(w) for w in app.visible_windows()),
                     expected="无可见主窗", actual=_snapshot_windows(app))
        if host is None:
            return result

        t0 = _now()
        ok_hotkey, hotkey_id = _hotkey(app, ctx.profile, "open_notepad")
        result.step("向宿主投递 WM_HOTKEY 触发快捷便签", ok=ok_hotkey, hotkey_id=hotkey_id)
        if not ok_hotkey:
            result.evidence["interface_gap"] = "源码未提供 HOTKEY_OPEN_NOTEPAD 常量"
            result.block("缺少快捷便签热键 ID")
            return result

        pad = _find_pad_window(ctx, app)
        first_show_ms = _elapsed_ms(t0)
        result.metrics["hotkey_to_pad_visible_ms"] = first_show_ms
        if pad is None:
            result.check("热键后出现快捷便签窗口", False, expected="可见便签窗口", actual=_snapshot_windows(app))
            result.evidence["interface_gap"] = (
                "宿主收到 WM_HOTKEY 后应调用 pad::open(None,false)；当前 pad.rs 尚未创建窗口"
            )
            return result

        result.check("热键后出现快捷便签窗口", True, expected="可见便签窗口", actual=pad.to_dict())
        result.check("便签为置顶工具窗", pad.is_topmost and pad.is_tool_window,
                     expected="TOPMOST+TOOLWINDOW",
                     actual={"topmost": pad.is_topmost, "tool": pad.is_tool_window})

        editor, diag = _find_editor(ctx, app, pad)
        result.evidence["pad_editor_search"] = diag
        if editor is None:
            result.block("便签窗口未发现可定向写入的编辑子控件")
            return result

        text = f"- [ ] 快捷便签 {uuid.uuid4().hex[:8]}\n- [x] 第二行"
        started_at = _now()
        typed = app.type_text(editor, text)
        expected_chars = sum(2 if ord(c) > 0xFFFF else 1 for c in text if c not in "\r\n") + text.count("\n") + text.count("\r")
        result.check("便签编辑控件收到全部字符", typed == expected_chars, expected=expected_chars, actual=typed)
        readback = app.get_text(editor)
        normalized_text = win32.normalize_newlines(text)
        result.check("便签编辑控件回读一致", readback == normalized_text, expected=normalized_text, actual=readback)
        saved = _note_saved_with_content(ws, normalized_text, timeout_ms=3000)
        result.metrics["first_input_to_disk_ms"] = _elapsed_ms(started_at)
        result.check("便签自动保存到磁盘", saved is not None, expected="found",
                     actual="found" if saved else "not found")
        if saved:
            result.evidence["saved_note"] = {"id": saved.get("id"), "fileName": saved.get("fileName")}

        # 钉屏：快记按钮全部自绘，复用 qa/combo.py 的布局几何计算真实矩形并定向点击
        if _combo is None:
            result.block("qa/combo.py 不可用，无法计算自绘图钉按钮矩形")
            return result
        rect = win32.get_client_rect(pad.hwnd)
        if not rect:
            result.block("无法读取便签客户区尺寸")
            return result
        dpi = win32.get_dpi_for_window(pad.hwnd)
        geo = _combo.pad_layout(rect[2] - rect[0], rect[3] - rect[1], int(dpi))
        pin_x, pin_y = geo["pin"]
        result.evidence["pin_button_search"] = {"method": "combo.pad_layout", "point": [pin_x, pin_y], "dpi": int(dpi)}
        ok_down, ok_up = win32.send_mouse_click(pad.hwnd, app.pid, pin_x, pin_y)
        result.step("定向点击自绘图钉按钮（真实矩形）", ok_down=ok_down, ok_up=ok_up, point=[pin_x, pin_y])
        tile = _find_tile_window(ctx, app, 5000)
        if tile is None:
            result.check("钉屏后进入磁贴状态", False, expected="置顶工具窗且编辑子控件隐藏",
                         actual=[w.to_dict() for w in app.visible_windows()])
            return result
        result.check("钉屏后进入磁贴状态", True, expected="同窗切换为磁贴", actual=tile.to_dict())
        result.check("磁贴为置顶工具窗", tile.is_topmost and tile.is_tool_window,
                     expected="TOPMOST+TOOLWINDOW",
                     actual={"topmost": tile.is_topmost, "tool": tile.is_tool_window})
        result.check("磁贴与快记为同一窗口（同窗切换）", tile.hwnd == pad.hwnd,
                     expected=pad.hwnd, actual=tile.hwnd)
        visible = [hwnd for hwnd in win32.enum_child_windows(tile.hwnd) if win32.is_window_visible(hwnd)]
        result.check("磁贴正文不叠加编辑或预览子窗口", not visible, expected=[], actual=visible)

        # 仅向本进程创建的隔离应用发送客户区消息。移动后，按下点在客户区内的位置不变。
        before = win32.get_window_rect(tile.hwnd)
        if before:
            scale = win32.get_dpi_for_window(tile.hwnd) / 96
            x, y = round(82 * scale), round(49 * scale)
            dx, dy = round(24 * scale), round(16 * scale)
            start = (y << 16) | x
            end = ((y + dy) << 16) | (x + dx)
            win32.send_message(tile.hwnd, app.pid, win32.WM_LBUTTONDOWN, 1, start)
            try:
                win32.send_message(tile.hwnd, app.pid, win32.WM_MOUSEMOVE, 1, end)
            finally:
                win32.send_message(tile.hwnd, app.pid, win32.WM_LBUTTONUP, 0, start)
            after = win32.get_window_rect(tile.hwnd)
            target = tuple(v + delta for v, delta in zip(before, (dx, dy, dx, dy)))
            result.check("从正文拖动后磁贴整体平移", after == target, expected=target, actual=after)
            # RichEdit 的选区索引与 WM_GETTEXT 的 CRLF 长度不同，第二行最容易误改右括号。
            for y in (47, 74):
                win32.send_mouse_click(tile.hwnd, app.pid, round(24 * scale), round(y * scale))
            checked = text.replace("[ ] 快捷", "[x] 快捷").replace("[x] 第二", "[ ] 第二")
            actual = app.get_text(editor)
            result.check("跨行勾选只改动任务标记", actual == checked, expected=checked, actual=actual)
            persisted = _note_saved_with_content(ws, checked, timeout_ms=2000)
            result.check("两处任务标记准确落盘", persisted is not None, expected=checked,
                         actual=checked if persisted else "磁盘未匹配")
        else:
            result.check("读取磁贴位置", False, expected="有效的窗口矩形", actual=before)
        return result
    finally:
        result.duration_ms = _elapsed_ms(started)
        _stop_app(app, result, ctx.profile)
        ws.cleanup()
        result.finish()


# ---------------------------------------------------------------------------
# 场景 3：跨窗修改同一条目
# ---------------------------------------------------------------------------

def scenario_cross_window(ctx: ScenarioContext) -> ScenarioResult:
    """跨窗修改同一条目：冷开主窗默认第一篇 → 点主窗钉屏 → 同一 ID 磁贴 → 主窗改字保存 → 双击磁贴检查正文刷新。"""
    result = ScenarioResult("cross_window", "跨窗修改同一条目（主窗钉屏磁贴与主窗同步）")
    started = _now()
    note = make_note("跨窗同步样本", "初始正文：跨窗同步测试")
    # 双击磁贴进入编辑依赖该配置；仅在本次隔离工作区显式开启，不改 workspace 默认值
    ws = ctx.new_workspace(notes=[note], config_overrides={"tileDoubleClickToEdit": True})
    app: Optional[FloralApp] = None
    try:
        result.check("初始笔记已写入隔离数据目录",
                     ws.read_note_content(note.file_name) == note.content,
                     expected=note.content, actual=ws.read_note_content(note.file_name))
        # 冷启动（不带 --silent），主窗出现并默认打开第一篇笔记
        app = ctx.launch(ws)
        result.evidence["identity"] = app.identity()
        host = _find_host(app, ctx.profile)
        if host is None:
            result.check("宿主窗口存在", False, expected=ctx.profile.host_class, actual=_snapshot_windows(app))
            return result
        try:
            main = app.wait_for_window(ctx.profile.is_main, 6000, description="主窗")
        except WindowNotFoundError as exc:
            result.block(f"冷开主窗未出现：{str(exc)[:160]}")
            return result
        main_body = _wait_visible_body(ctx, app, main, 4000)
        if main_body is None:
            result.block("主窗未通过 GetDlgItem 暴露可见正文控件")
            return result
        result.check("冷开主窗默认打开第一篇笔记",
                     _wait_body_text(app, main_body, win32.normalize_newlines(note.content), 3000)
                     == win32.normalize_newlines(note.content),
                     expected=win32.normalize_newlines(note.content), actual=app.get_text(main_body))

        # 定向点击主窗工具栏自绘钉屏按钮（layout.btn_pin）
        geo = _main_metrics(ctx, app, main)
        result.evidence["main_layout"] = {"width": geo["width"], "height": geo["height"],
                                          "scale": geo["scale"], "pin": geo["pin"]} if geo else None
        known_pads = [w.hwnd for w in app.visible_windows() if ctx.profile.is_pad(w)]
        pin_ok, pin_point = _main_click_pin(ctx, app, main)
        result.check("主窗钉屏按钮定向点击已发送", pin_ok, expected="click", actual=pin_point)
        if not pin_ok:
            return result
        tile = _wait_new_tile(ctx, app, known_pads, timeout_ms=4000)
        if tile is None:
            result.check("主窗钉屏后弹出磁贴", False, expected="tile", actual=_snapshot_windows(app))
            return result
        result.evidence["tile_hwnd"] = tile.hwnd
        # 磁贴对应同一篇笔记：ID 与文件名不变
        notes = ws.read_metadata().get("notes", [])
        result.check("磁贴对应同一笔记 ID",
                     len(notes) == 1 and notes[0].get("id") == note.id,
                     expected=note.id, actual=[n.get("id") for n in notes])

        # 主窗改字：先选中全部再输入，等待自动保存完成
        updated_text = f"主窗修改：{note.content} + 追加 {uuid.uuid4().hex[:6]}"
        win32.send_message(main_body, app.pid, win32.EM_SETSEL, 0, -1)
        app.type_text(main_body, updated_text)
        saved = _note_saved_with_content(ws, updated_text, timeout_ms=4000)
        result.check("主窗修改同一条目写入磁盘", saved is not None, expected="found",
                     actual="found" if saved else "not found")
        if saved is None:
            return result
        result.check("保存后的笔记 ID 未变", saved.get("id") == note.id,
                     expected=note.id, actual=saved.get("id"))

        # 双击磁贴切回编辑，核验正文刷新为最新内容
        tile_body = _double_click_tile_to_edit(ctx, app, tile)
        if tile_body is None:
            result.check("双击磁贴切回编辑并显示正文", False, expected="visible body", actual="none")
            return result
        expected = win32.normalize_newlines(updated_text)
        actual = _wait_body_text(app, tile_body, expected, 3000)
        result.check("磁贴切回编辑后正文已刷新", actual == expected, expected=expected, actual=actual)
        return result
    finally:
        result.duration_ms = _elapsed_ms(started)
        _stop_app(app, result, ctx.profile)
        ws.cleanup()
        result.finish()


# ---------------------------------------------------------------------------
# 场景 4：关窗重开
# ---------------------------------------------------------------------------

def scenario_reopen(ctx: ScenarioContext) -> ScenarioResult:
    result = ScenarioResult("reopen", "关窗重开：已保存内容在重启后仍可核对")
    started = _now()
    ws = ctx.new_workspace()
    app: Optional[FloralApp] = None
    try:
        app = ctx.launch(ws, extra_args=[ctx.profile.cli_silent] if ctx.profile.cli_silent else [])
        result.evidence["identity"] = app.identity()
        if _find_host(app, ctx.profile) is None:
            result.check("宿主窗口存在", False, expected=ctx.profile.host_class, actual=_snapshot_windows(app))
            return result
        ok_hotkey, _ = _hotkey(app, ctx.profile, "open_notepad")
        pad = _find_pad_window(ctx, app) if ok_hotkey else None
        if pad is None:
            result.evidence["interface_gap"] = "快捷便签窗口不可用，无法验证关窗重开"
            result.block("快捷便签窗口未创建")
            return result
        editor, diag = _find_editor(ctx, app, pad)
        result.evidence["editor_search"] = diag
        if editor is None:
            result.block("便签窗口未暴露编辑子控件")
            return result

        text = f"关窗重开样本 {uuid.uuid4().hex[:8]}\n第二行"
        app.type_text(editor, text)
        saved = _note_saved_with_content(ws, text, timeout_ms=3000)
        result.check("关闭前内容已落盘", saved is not None, expected="found",
                     actual="found" if saved else "not found")
        if saved is None:
            return result

        # 定向关闭便签窗口并走完整退出流程
        app.close_window(pad.hwnd, timeout_ms=2000)
        win32.wait_until(lambda: not win32.is_window(pad.hwnd) or not win32.is_window_visible(pad.hwnd), 3000)
        _request_quit(app, ctx.profile)
        exited = win32.wait_until(lambda: not app.is_alive(), 4000)
        result.check("WM_CLOSE 后退出流程结束进程", exited, expected=True, actual=app.is_alive())
        if not exited:
            app.stop()
        result.evidence["first_run_cleanup"] = {"pid": app.pid, "exited": exited}

        # 重开同一隔离工作区，核对笔记仍在磁盘且内容一致
        app2 = ctx.launch(ws, extra_args=[ctx.profile.cli_silent] if ctx.profile.cli_silent else [])
        try:
            host2 = _find_host(app2, ctx.profile)
            result.check("重开后宿主窗口存在", host2 is not None, expected=True, actual=bool(host2))
            disk = ws.read_note_content(saved["fileName"], saved.get("category", ""))
            result.check("重开后仍能读取已保存笔记", disk == text, expected=text, actual=disk)
            result.evidence["reopen_identity"] = app2.identity()
            return result
        finally:
            _stop_app(app2, result, ctx.profile)
    finally:
        result.duration_ms = _elapsed_ms(started)
        _stop_app(app, result, ctx.profile)
        ws.cleanup()
        result.finish()


# ---------------------------------------------------------------------------
# 场景 5：打开外部文件
# ---------------------------------------------------------------------------

def scenario_open_external(ctx: ScenarioContext) -> ScenarioResult:
    """打开外部文件：冷启动参数与单实例转发两条路径，均用 GetDlgItem(ID_BODY) 可见正文核验文本。"""
    result = ScenarioResult("open_external", "打开外部文件（冷启动参数与单实例转发）")
    started = _now()
    ws = ctx.new_workspace()
    external_text = "# 外部文件\n\n这是隔离目录中的合成外部 Markdown。\n"
    external = ws.create_external_file("外部笔记_验收.md", external_text)
    app: Optional[FloralApp] = None
    try:
        # 路径 A：冷启动直接带文件路径，主窗应加载该外部文件
        app = ctx.launch(ws, extra_args=[str(external)])
        result.evidence["identity"] = app.identity()
        host = _find_host(app, ctx.profile)
        result.check("冷启动带文件路径后宿主窗口存在", host is not None,
                     expected=ctx.profile.host_class or "FloralNativeHost", actual=bool(host))
        try:
            main = app.wait_for_window(ctx.profile.is_main, 8000, description="外部文件启动后的主窗")
            result.check("冷启动外部文件后主窗可见", main.visible, expected=True, actual=main.visible)
            result.step("冷启动外部文件", path=str(external), hwnd=main.hwnd)
        except WindowNotFoundError as exc:
            result.check("冷启动外部文件后主窗可见", False, expected="主窗可见", actual=str(exc)[:300])
            result.evidence["windows_at_timeout"] = _snapshot_windows(app)
            return result
        body = _wait_visible_body(ctx, app, main, 4000)
        result.check("冷启动外部文件后 GetDlgItem(102) 正文可见", body is not None,
                     expected="visible body", actual=body)
        if body is not None:
            expected_first = win32.normalize_newlines(external_text)
            actual_first = _wait_body_text(app, body, expected_first, 3000)
            result.check("冷启动外部文件正文回读一致", actual_first == expected_first,
                         expected=expected_first, actual=actual_first)

        # 外部文件不应被程序改写（打开本身不写盘）
        result.check("外部文件内容未被改写",
                     external.read_text(encoding="utf-8") == external_text,
                     expected=external_text, actual=external.read_text(encoding="utf-8"))

        # 路径 B：第二实例带另一个文件路径启动 → 转发到已运行实例后退出
        second_text = "第二实例转发的纯文本。\n"
        second_path = ws.create_external_file("第二个外部文件.txt", second_text)
        second = _launch_second_instance(ctx, ws, [str(second_path)])
        result.evidence["second_instance_identity"] = second.identity()
        exited = win32.wait_until(lambda: not second.is_alive(), 5000)
        result.check("第二实例转发后自行退出", exited, expected=True, actual=second.is_alive())
        if not exited:
            second.stop()
        result.evidence["second_instance_cleanup"] = {"pid": second.pid, "exited": exited}

        # 转发后主窗应切换到第二个外部文件：用 GetDlgItem(102) 校验可见正文文本
        body = _wait_visible_body(ctx, app, main, 4000)
        result.check("转发后 GetDlgItem(102) 正文可见", body is not None,
                     expected="visible body", actual=body)
        if body is not None:
            expected_second = win32.normalize_newlines(second_text)
            actual_second = _wait_body_text(app, body, expected_second, 4000)
            result.check("转发后正文回读为第二个外部文件文本", actual_second == expected_second,
                         expected=expected_second, actual=actual_second)
        result.check("第二个外部文件未被改写",
                     second_path.read_text(encoding="utf-8") == second_text,
                     expected=second_text, actual=second_path.read_text(encoding="utf-8"))
        return result
    finally:
        result.duration_ms = _elapsed_ms(started)
        _stop_app(app, result, ctx.profile)
        ws.cleanup()
        result.finish()


# ---------------------------------------------------------------------------
# 场景 6：丢失草稿 / 冲突检测
# ---------------------------------------------------------------------------

def scenario_draft_conflict(ctx: ScenarioContext) -> ScenarioResult:
    """冲突检测：主窗输入草稿落盘 → 程序外改写磁盘 → 再用 WM_CHAR 编辑触发 EN_CHANGE → 自动保存应拒写并保留草稿。"""
    result = ScenarioResult("draft_conflict", "丢失草稿与冲突检测（磁盘被外部改写后保存应拒写）")
    started = _now()
    note = make_note("冲突样本", "原始正文 A")
    ws = ctx.new_workspace(notes=[note])
    app: Optional[FloralApp] = None
    try:
        # 冷启动主窗，默认打开唯一一篇笔记
        app = ctx.launch(ws)
        result.evidence["identity"] = app.identity()
        if _find_host(app, ctx.profile) is None:
            result.check("宿主窗口存在", False, expected=ctx.profile.host_class, actual=_snapshot_windows(app))
            return result
        try:
            main = app.wait_for_window(ctx.profile.is_main, 6000, description="主窗")
        except WindowNotFoundError as exc:
            result.block(f"冷开主窗未出现：{str(exc)[:160]}")
            return result
        body = _wait_visible_body(ctx, app, main, 4000)
        if body is None:
            result.block("主窗未通过 GetDlgItem 暴露可见正文控件")
            return result
        expected_initial = win32.normalize_newlines(note.content)
        result.check("主窗默认打开冲突样本笔记",
                     _wait_body_text(app, body, expected_initial, 3000) == expected_initial,
                     expected=expected_initial, actual=app.get_text(body))

        # 第一次：WM_CHAR 输入（追加到光标末尾）并等待自动保存落盘
        _caret_to_end(body, app.pid)
        first_typed = f"程序内草稿 {uuid.uuid4().hex[:8]}"
        app.type_text(body, first_typed)
        draft = note.content + first_typed
        saved = _note_saved_with_content(ws, draft, timeout_ms=4000)
        result.check("首次 WM_CHAR 草稿已落盘", saved is not None, expected="found",
                     actual="found" if saved else "not found")
        if saved is None:
            return result

        # 在程序外改写磁盘上的同一条目，模拟外部变更
        note_path = ws.assert_inside(ws.notes_dir / saved["fileName"])
        external_text = "外部修改正文 B"
        note_path.write_text(external_text, encoding="utf-8")
        result.step("在程序外改写磁盘笔记正文", path=str(note_path), new_content=external_text)

        # 第二次：确实用 WM_CHAR 继续编辑，触发 EN_CHANGE 与 900ms 自动保存
        _caret_to_end(body, app.pid)
        second_typed = f" + 追加 {uuid.uuid4().hex[:6]}"
        typed_units = app.type_text(body, second_typed)
        result.check("第二次编辑通过 WM_CHAR 发送", typed_units == len(second_typed),
                     expected=len(second_typed), actual=typed_units)
        expected_draft = draft + second_typed
        # 等待超过自动保存防抖时间，让保存流程实际执行（预期冲突失败）
        time.sleep(1.8)
        readback = app.get_text(body)
        disk_after = note_path.read_text(encoding="utf-8")
        result.check("冲突时未静默覆盖磁盘", disk_after == external_text,
                     expected=external_text, actual=disk_after)
        result.check("冲突后草稿完整保留在正文控件",
                     readback is not None and win32.normalize_newlines(readback) == expected_draft,
                     expected=expected_draft, actual=readback)
        # 提示 UI 无法通过定向消息核验：单独如实标注，不并入检查项
        result.evidence["notice_ui"] = {
            "verified": False,
            "reason": "冲突提示条/文案属于自绘或提示 UI，定向消息无法读取其显示内容，需人工目测确认",
        }
        return result
    finally:
        result.duration_ms = _elapsed_ms(started)
        _stop_app(app, result, ctx.profile)
        ws.cleanup()
        result.finish()


# ---------------------------------------------------------------------------
# 场景 7：100 次开关窗口
# ---------------------------------------------------------------------------

def scenario_cycle_100(ctx: ScenarioContext) -> ScenarioResult:
    result = ScenarioResult("cycle_100", "100 次开关窗口（句柄、窗口数、内存增长检查）")
    started = _now()
    ws = ctx.new_workspace()
    app: Optional[FloralApp] = None
    try:
        app = ctx.launch(ws, extra_args=[ctx.profile.cli_silent] if ctx.profile.cli_silent else [])
        result.evidence["identity"] = app.identity()
        host = _find_host(app, ctx.profile)
        if host is None:
            result.check("宿主窗口存在", False, expected=ctx.profile.host_class, actual=_snapshot_windows(app))
            return result
        hotkey_id = ctx.profile.contract.hotkey_open_notepad
        if hotkey_id is None:
            result.block("源码未提供 HOTKEY_OPEN_NOTEPAD 常量")
            return result

        baseline = metrics.collect_window_and_handle_stats(app)
        result.metrics["baseline"] = {
            "handle_count": baseline["handle_count"],
            "gdi_objects": baseline["gdi_objects"],
            "user_objects": baseline["user_objects"],
            "visible_window_count": baseline["visible_window_count"],
            "private_ws_mib": baseline["memory"].get("sum_private_ws_mib"),
            "working_set_mib": baseline["memory"].get("sum_working_set_mib"),
        }
        samples: List[dict] = []
        open_times: List[float] = []
        close_times: List[float] = []
        failures: List[int] = []
        for index in range(100):
            t0 = _now()
            app.post(host.hwnd, WM_HOTKEY, hotkey_id, 0)
            pad = _find_pad_window(ctx, app, timeout_ms=3000)
            if pad is None:
                failures.append(index)
                break
            open_times.append(_elapsed_ms(t0))
            t1 = _now()
            app.close_window(pad.hwnd, timeout_ms=2000)
            closed = win32.wait_until(
                lambda h=pad.hwnd: not win32.is_window(h) or not win32.is_window_visible(h), 2000
            )
            if not closed:
                failures.append(index)
                break
            close_times.append(_elapsed_ms(t1))
            if index in (0, 9, 24, 49, 74, 99):
                stats = metrics.collect_window_and_handle_stats(app)
                samples.append({
                    "iteration": index + 1,
                    "handle_count": stats["handle_count"],
                    "gdi_objects": stats["gdi_objects"],
                    "user_objects": stats["user_objects"],
                    "visible_window_count": stats["visible_window_count"],
                    "top_level_window_count": stats["window_count"],
                    "private_ws_mib": stats["memory"].get("sum_private_ws_mib"),
                    "working_set_mib": stats["memory"].get("sum_working_set_mib"),
                })
        result.metrics["open_ms"] = _summarize(open_times)
        result.metrics["close_ms"] = _summarize(close_times)
        result.metrics["samples"] = samples
        result.check("100 次开关均成功", not failures and len(open_times) == 100,
                     expected=100, actual={"completed": len(open_times), "first_failure": failures[:1]})
        if len(samples) >= 2:
            first, last = samples[0], samples[-1]
            handle_delta = (last["handle_count"] or 0) - (first["handle_count"] or 0)
            result.metrics["handle_delta_first_to_last"] = handle_delta
            result.check("句柄数未持续增长（末次较首次增量 <= 20）", handle_delta <= 20,
                         expected="<=20", actual=handle_delta)
        return result
    finally:
        result.duration_ms = _elapsed_ms(started)
        _stop_app(app, result, ctx.profile)
        ws.cleanup()
        result.finish()


# ---------------------------------------------------------------------------
# 场景 8：1/5/10/30 张可见磁贴常驻测量
# ---------------------------------------------------------------------------

def scenario_resident_tiles(ctx: ScenarioContext) -> ScenarioResult:
    result = ScenarioResult("resident_tiles", "1/5/10/30 张可见磁贴常驻测量（时延、句柄、内存）")
    started = _now()
    ws = ctx.new_workspace()
    app: Optional[FloralApp] = None
    try:
        app = ctx.launch(ws, extra_args=[ctx.profile.cli_silent] if ctx.profile.cli_silent else [])
        result.evidence["identity"] = app.identity()
        host = _find_host(app, ctx.profile)
        if host is None:
            result.check("宿主窗口存在", False, expected=ctx.profile.host_class, actual=_snapshot_windows(app))
            return result
        hotkey_id = ctx.profile.contract.hotkey_open_notepad
        if hotkey_id is None:
            result.block("源码未提供 HOTKEY_OPEN_NOTEPAD 常量")
            return result

        # 通过「热键开便签 → 输入 → 等待保存 → 点击钉屏」逐张生成磁贴
        stages: Dict[str, dict] = {}
        target_counts = (1, 5, 10, 30)
        next_target_index = 0
        open_ms: List[float] = []
        created = 0
        max_attempts = 30
        while next_target_index < len(target_counts) and created < max_attempts:
            count = target_counts[next_target_index]
            t0 = _now()
            # 参考 combo.py：打开前先取所有快记窗口句柄，之后只找新出现的那个，
            # 避免把第一张磁贴再次当成快记编辑窗。
            known_pads = [w.hwnd for w in app.visible_windows() if _is_pad_class_window(ctx, w)]
            app.post(host.hwnd, WM_HOTKEY, hotkey_id, 0)
            pad = _find_pad_window(ctx, app, timeout_ms=4000, exclude=known_pads)
            if pad is None:
                result.check(f"第 {created + 1} 张磁贴：便签窗口未出现", False,
                             expected="便签窗口", actual=_snapshot_windows(app))
                break
            editor, diag = _find_editor(ctx, app, pad)
            if editor is None:
                result.evidence["interface_gap"] = f"便签编辑控件缺失：{diag}"
                result.block("便签窗口未暴露编辑子控件，无法生成磁贴内容")
                return result
            content = f"磁贴样本 {created + 1}：{uuid.uuid4().hex[:8]}"
            app.type_text(editor, content)
            saved = _note_saved_with_content(ws, content, timeout_ms=3000)
            if saved is None:
                result.check(f"第 {created + 1} 张磁贴：内容未落盘", False, expected="found", actual="not found")
                break
            clicked, pin_point = _click_pad_pin(ctx, app, pad)
            if not clicked:
                result.evidence["pin_button_search"] = f"自绘图钉点击失败：{pin_point}"
                result.evidence["interface_gap"] = "未能在快记窗口定位自绘图钉按钮"
                result.block("未找到钉屏按钮的定向点击接口")
                return result
            # 钉屏是在快记原窗口上切换为磁贴：校验该窗口已进入磁贴状态
            tile = _wait_pad_became_tile(ctx, app, pad.hwnd, timeout_ms=4000)
            open_ms.append(_elapsed_ms(t0))
            created += 1
            while next_target_index < len(target_counts) and created >= target_counts[next_target_index]:
                count = target_counts[next_target_index]
                time.sleep(0.3)
                stats = metrics.collect_window_and_handle_stats(app)
                visible_tiles = [w for w in app.visible_windows() if _is_tile_window(ctx, app, w)]
                stages[str(count)] = {
                    "visible_tiles": len(visible_tiles),
                    "handle_count": stats["handle_count"],
                    "gdi_objects": stats["gdi_objects"],
                    "user_objects": stats["user_objects"],
                    "visible_window_count": stats["visible_window_count"],
                    "top_level_window_count": stats["window_count"],
                    "private_ws_mib": stats["memory"].get("sum_private_ws_mib"),
                    "private_commit_mib": stats["memory"].get("sum_private_commit_mib"),
                    "working_set_mib": stats["memory"].get("sum_working_set_mib"),
                    "tile_open_ms_avg": _summarize(open_ms).get("avg_ms"),
                }
                result.check(f"{count} 张可见磁贴", len(visible_tiles) == count,
                             expected=count, actual=len(visible_tiles))
                next_target_index += 1
        result.metrics["stages"] = stages
        result.metrics["tile_create_ms"] = _summarize(open_ms)
        return result
    finally:
        result.duration_ms = _elapsed_ms(started)
        _stop_app(app, result, ctx.profile)
        ws.cleanup()
        result.finish()


# ---------------------------------------------------------------------------
# 场景注册表
# ---------------------------------------------------------------------------

SCENARIOS: Dict[str, Tuple[str, Callable[[ScenarioContext], ScenarioResult]]] = {
    "main_write": ("主窗创建与中文多行正文写入（900ms 后磁盘核对）", scenario_main_write),
    "pad_pin": ("快捷便签首次输入、自动保存与钉屏", scenario_pad_pin),
    "cross_window": ("跨窗修改同一条目", scenario_cross_window),
    "reopen": ("关窗重开", scenario_reopen),
    "open_external": ("打开外部文件", scenario_open_external),
    "draft_conflict": ("丢失草稿与冲突检测", scenario_draft_conflict),
    "cycle_100": ("100 次开关窗口", scenario_cycle_100),
    "resident_tiles": ("1/5/10/30 张可见磁贴常驻测量", scenario_resident_tiles),
}


def list_scenarios() -> List[Tuple[str, str]]:
    return [(sid, desc) for sid, (desc, _fn) in SCENARIOS.items()]
