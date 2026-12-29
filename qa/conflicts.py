# -*- coding: utf-8 -*-
"""
花笺验收 · 外部文件打开与冲突 / 草稿保留（conflicts）
=====================================================

用途（只新增本脚本，不改产品代码）：
  1. 冷启动带外部文件 A：核对主窗 ID_BODY=102 正文确实是 A；
  2. 同一隔离环境启动第二实例传入外部文件 B：核对单实例转发后主窗正文变为 B，且第二实例自行退出；
  3. 自动保存开启：定向 WM_CHAR 修改 B 后立即由脚本从程序外写入不同内容，再定向 WM_CLOSE；
     断言外部更新完整保留、主窗未被销毁且草稿仍在编辑框中；
  4. 关闭自动保存：定向 WM_CHAR 输入后等待 1.5 秒不写盘；定向 WM_CLOSE 关到托盘，
     再向宿主投递托盘左键回调重开主窗，断言草稿仍在、磁盘原文未被改写；
     原 12 项检查保持完整后再做第二轮外部写入 OTHER2（D2 反例）。
  5. D1：关闭自动保存，库内两篇与外部两份分别来回切换、点当前项、手动保存、托盘重开，
     草稿均可恢复且磁盘不变；
  6. D3：自动保存开启，外部删除不重建、原路径重建 RESTORED 后草稿不被改掉且磁盘不被覆盖；
  7. D4 正常对照：无本地编辑时外部写 UPDATED 自动重载，追加 end 后正常保存；
  8. D5：自动保存关闭，第二实例重复打开同一路径始终拿到最新草稿，切换失败留在原文档。

预检与隔离说明：
  - 仅要求可执行文件存在，不按进程名、同路径实例或默认宿主窗口阻断（src/host.rs 148-180 行：
    显式 FLORAL_NOTEPAPER_CONFIG_DIR 即有独立互斥体与独立宿主窗口标题）；
  - 每个场景新建唯一隔离目录并核对全部环境变量位于其下；启动后只按本次 proc.pid 枚举窗口，
    并核对宿主窗口标题带有隔离目录的 FNV-1a 哈希标签，报告记录宿主 PID/主窗 HWND/隔离目录；
  - 侧栏点击坐标按主窗 ID_BODY 子控件上缘自动区分两套实测布局（旧包正文上缘 226、列表起点
    218、外部行中心 96 DPI 下 y=247/305、保存键 (380,68)；新版正文上缘 200、列表起点 190、
    行中心 y=219/277、保存键 (470,64)），所有坐标按窗口 DPI 缩放。

安全边界：
  - 每次场景在 --out 下的独立临时目录生成隔离配置（复用 samples）与合成外部 md，不读写用户库；
  - 只向本次启动进程（PID 核对）的窗口定向 SendMessage / PostMessage；
  - 不调用 SendInput / keybd_event / SetCursorPos 等全局输入接口，不读写剪贴板与注册表；
  - 只结束本次启动并加入 Job Object 的进程树。

用法：
  python qa/conflicts.py --exe <exe绝对路径> --out <输出目录>

报告：<输出目录>/conflicts_report.json（退出码 0 通过，1 失败，3 预检跳过）。
依赖：仅标准库 + 同目录 qa_win.py / runner.py / samples.py / combo.py。
"""

from __future__ import annotations

import argparse
import ctypes
import ctypes.wintypes as wt
import hashlib
import json
import subprocess
import sys
import tempfile
import time
import traceback
from pathlib import Path

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import combo  # noqa: E402
import qa_win  # noqa: E402
import runner  # noqa: E402
import samples  # noqa: E402

# ---------------------------------------------------------------------------
# 常量（与 src/host.rs、src/library/model.rs 约定一致）
# ---------------------------------------------------------------------------

WM_CHAR = 0x0102
EM_SETSEL = 0x00B1
WM_LBUTTONDOWN = 0x0201
WM_LBUTTONUP = 0x0202
MK_LBUTTON = 0x0001
WM_TRAY_CALLBACK = 0x8000 + 20  # src/host.rs：WM_APP + 20
SMTO_BLOCK = 0x0001
SMTO_ABORTIFHUNG = 0x0002

# 合成外部文件内容（全部由本脚本生成）
CONTENT_A = "# 外部文件 A\n\n冷启动应显示本文。A-标记-A\n第二行。\n"
CONTENT_B = "# 外部文件 B\n\n单实例转发后应切换到本文。B-标记-B\n第二行。\n"
CONTENT_B_EXTERNAL = (
    "# 外部文件 B（外部程序更新）\n\n"
    "这是其他程序写入的最新完整内容。EXTERNAL-UPDATE-完整\n"
    "第二行也必须完整保留。\n"
)
# D2 第二步：首次外部冲突后再写一次不同内容（OTHER2）
CONTENT_B_EXTERNAL2 = (
    "# 外部文件 B（外部程序第二次更新）\n\n"
    "第二次外部写入。EXTERNAL-UPDATE-2-OTHER2\n"
    "第二行也必须完整保留。\n"
)
CONTENT_C = "# 外部文件 C\n\n关闭自动保存测试。C-标记-C\n第二行。\n"

DRAFT_MARKER_CONFLICT = "草稿甲"
DRAFT_MARKER_UNSAVED = "未保存草稿乙"

# 本轮新增 D1/D3/D4/D5 使用的简短合成正文与输入标记（全部由本脚本生成，ASCII 便于精确比对）
CONTENT_SW_A = "A0"
CONTENT_SW_B = "B0"
CONTENT_RECREATE_RESTORED = "RESTORED"
CONTENT_RELOAD_UPDATED = "UPDATED"

# ---------------------------------------------------------------------------
# Win32 定向消息（仅本文件新增的少量声明，窗口枚举等复用 combo / qa_win）
# ---------------------------------------------------------------------------

_u32 = ctypes.WinDLL("user32", use_last_error=True)
_u32.SendMessageTimeoutW.argtypes = [
    wt.HWND,
    wt.UINT,
    ctypes.c_size_t,
    ctypes.c_ssize_t,
    wt.UINT,
    wt.UINT,
    ctypes.POINTER(ctypes.c_size_t),
]
_u32.SendMessageTimeoutW.restype = ctypes.c_ssize_t
_u32.PostMessageW.argtypes = [wt.HWND, wt.UINT, ctypes.c_size_t, ctypes.c_ssize_t]
_u32.PostMessageW.restype = wt.BOOL
_u32.GetDlgItem.argtypes = [wt.HWND, ctypes.c_int]
_u32.GetDlgItem.restype = wt.HWND
_u32.IsWindow.argtypes = [wt.HWND]
_u32.IsWindow.restype = wt.BOOL
_u32.IsWindowVisible.argtypes = [wt.HWND]
_u32.IsWindowVisible.restype = wt.BOOL
_u32.GetWindowRect.argtypes = [wt.HWND, ctypes.POINTER(wt.RECT)]
_u32.GetWindowRect.restype = wt.BOOL
_u32.ClientToScreen.argtypes = [wt.HWND, ctypes.POINTER(wt.POINT)]
_u32.ClientToScreen.restype = wt.BOOL
if hasattr(_u32, "GetDpiForWindow"):
    _u32.GetDpiForWindow.argtypes = [wt.HWND]
    _u32.GetDpiForWindow.restype = wt.UINT


def send_message(hwnd: int, pid: int, msg: int, wparam: int = 0, lparam: int = 0,
                 timeout_ms: int = 5000) -> int:
    """向本进程窗口同步定向发送消息；PID 不匹配立即拒绝，超时视为失败。"""
    if combo.pid_of(hwnd) != pid:
        raise RuntimeError(f"拒绝向非本次进程的窗口发送消息: hwnd={hwnd:#x}")
    result = ctypes.c_size_t(0)
    ok = _u32.SendMessageTimeoutW(
        hwnd, msg, wparam, lparam, SMTO_ABORTIFHUNG | SMTO_BLOCK, timeout_ms, ctypes.byref(result)
    )
    if not ok:
        raise RuntimeError(f"SendMessageTimeoutW 失败: msg={msg:#x} hwnd={hwnd:#x}")
    return int(result.value)


def post_message(hwnd: int, pid: int, msg: int, wparam: int = 0, lparam: int = 0) -> None:
    """向本进程窗口异步定向投递消息（PID 不匹配立即拒绝）。"""
    if combo.pid_of(hwnd) != pid:
        raise RuntimeError(f"拒绝向非本次进程的窗口投递消息: hwnd={hwnd:#x}")
    if not _u32.PostMessageW(hwnd, msg, wparam, lparam):
        raise RuntimeError(f"PostMessageW 失败: msg={msg:#x} hwnd={hwnd:#x}")


def get_text(hwnd: int, pid: int) -> str:
    """用 WM_GETTEXT 读取控件文本，并把换行归一化为 \\n。"""
    length = send_message(hwnd, pid, combo.WM_GETTEXTLENGTH, 0, 0)
    buf = ctypes.create_unicode_buffer(max(length + 1, 2))
    send_message(hwnd, pid, combo.WM_GETTEXT, len(buf), ctypes.addressof(buf))
    return combo.normalize_newlines(buf.value)


def move_caret_to_end(hwnd: int, pid: int) -> None:
    """把编辑控件光标移到末尾（定向 EM_SETSEL），使 WM_CHAR 输入追加在正文之后。"""
    send_message(hwnd, pid, EM_SETSEL, 0x7FFFFFFF, 0x7FFFFFFF)


def type_text(hwnd: int, pid: int, text: str) -> int:
    """逐 UTF-16 码元定向发送 WM_CHAR 模拟输入，返回发送的码元数。"""
    sent = 0
    for ch in text:
        code = ord(ch)
        if code > 0xFFFF:  # 非 BMP 字符拆成代理项对
            code -= 0x10000
            units = [0xD800 + (code >> 10), 0xDC00 + (code & 0x3FF)]
        else:
            units = [code]
        for unit in units:
            send_message(hwnd, pid, WM_CHAR, unit, 1)
            sent += 1
    return sent


# ---------------------------------------------------------------------------
# 隔离环境与工具
# ---------------------------------------------------------------------------


def normalize(text: str) -> str:
    return combo.normalize_newlines(text)


def sha256_of(path: Path) -> str:
    digest = hashlib.sha256()
    with Path(path).open("rb") as fh:
        for chunk in iter(lambda: fh.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def prepare_isolated(
    root: Path, *, external_auto_save: bool, note_auto_save: bool | None = None
) -> tuple[dict, Path]:
    """在 root 下生成隔离配置与空库，返回 (环境变量, 外部文件目录)。

    ``note_auto_save`` 缺省与 ``external_auto_save`` 相同，便于 D1 同时关闭库内与外部文件的自动保存。
    """
    config_dir = root / "config"
    data_dir = root / "data"
    webview_dir = root / "webview2"
    (data_dir / "notes").mkdir(parents=True, exist_ok=True)
    (data_dir / "metadata.json").write_text('{"notes": []}', encoding="utf-8")
    # 复用 samples 预写 config.json 与 updates/settings.json；热键留空避免占用全局热键
    cfg = samples.make_isolated_config(
        config_dir, data_dir, close_to_tray=True, hotkey="", toggle_hotkey=""
    )
    cfg["externalFileAutoSave"] = external_auto_save
    cfg["noteAutoSave"] = external_auto_save if note_auto_save is None else note_auto_save
    (config_dir / "config.json").write_text(
        json.dumps(cfg, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    env_vars = samples.isolated_env_vars(config_dir, data_dir, webview_dir)
    problems = samples.verify_isolation(env_vars, root)
    if problems:
        raise RuntimeError("隔离自检失败: " + "; ".join(problems))
    return env_vars, root / "external"


# ---------------------------------------------------------------------------
# 合成库笔记（D1/D5 库内笔记切换使用）
# ---------------------------------------------------------------------------


def _write_isolated_note(data_dir: Path, note_id: str, title: str, content: str, updated_at: str) -> dict:
    """向隔离库写入一篇合成笔记（notes/<id>_<标题>.md + metadata.json 条目）。"""
    file_name = f"{note_id}_{title}.md"
    path = data_dir / "notes" / file_name
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8", newline="\n")
    word_count = sum(1 for ch in content if not ch.isspace())
    preview = " ".join(content.split())[:80]
    return {
        "id": note_id,
        "title": title,
        "fileName": file_name,
        "category": "",
        "createdAt": updated_at,
        "updatedAt": updated_at,
        "wordCount": word_count,
        "preview": preview,
        "path": str(path),
    }


def write_library_pair(data_dir: Path) -> tuple[dict, dict]:
    """写出两篇未分类笔记 A/B（不同 id 与标题，正文 A0/B0），返回元数据字典（含 path）。"""
    note_a = _write_isolated_note(
        data_dir, "11111111-1111-4111-8111-111111111111", "TitleA", CONTENT_SW_A, "2026-12-28T10:00:00Z"
    )
    note_b = _write_isolated_note(
        data_dir, "22222222-2222-4222-8222-222222222222", "TitleB", CONTENT_SW_B, "2026-12-27T10:00:00Z"
    )
    notes = []
    for entry in (note_a, note_b):
        notes.append({k: v for k, v in entry.items() if k != "path"})
    (data_dir / "metadata.json").write_text(
        json.dumps({"notes": notes}, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    return note_a, note_b


def write_external(path: Path, content: str) -> Path:
    """写出合成外部 Markdown（UTF-8、LF 换行）。"""
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8", newline="\n")
    return path


def stop_process(job: qa_win.JobObject, proc: subprocess.Popen) -> None:
    """只结束本次启动并加入 Job 的进程树，随后释放 Job 句柄。"""
    try:
        runner.kill_job(job, proc)
    finally:
        job.close()


def now_iso() -> str:
    return time.strftime("%Y-%m-%dT%H:%M:%S")


# ---------------------------------------------------------------------------
# 验收主体
# ---------------------------------------------------------------------------


class ConflictRunner:
    def __init__(self, exe: Path, out_dir: Path):
        self.exe = exe.resolve()
        self.out_dir = out_dir.resolve()
        self.checks: dict[str, bool] = {}
        self.errors: list[str] = []
        self.scenarios: dict[str, dict] = {}
        self.precheck_info: dict = {}
        self.isolation_tag_expected: str = ""

    # -- 记录与预检 --------------------------------------------------------

    def record(self, name: str, ok: bool, detail: str = "") -> None:
        self.checks[name] = bool(ok)
        print(f"[conflicts] {'PASS' if ok else 'FAIL'} {name}" + (f"：{detail}" if detail and not ok else ""), flush=True)
        if not ok:
            self.errors.append(f"{name}: {detail}" if detail else name)

    def precheck(self) -> list[str]:
        """只读预检：仅要求可执行文件存在，绝不按进程名或默认宿主窗口阻断。

        隔离依据（src/host.rs 148-180 行）：
          - 显式设置 FLORAL_NOTEPAPER_CONFIG_DIR 时，单实例互斥体名与宿主窗口标题都会追加
            该配置目录的 FNV-1a 哈希，每个场景新建的唯一隔离配置目录对应独立互斥体与独立
            宿主窗口，与用户默认实例（无隔离标识的「花笺宿主」）互不冲突；
          - 是否连到本次实例不靠预检猜测：wait_windows 只按本次 proc.pid 枚举宿主窗口
            （类名 FloralNativeHost）与主窗，核对宿主窗口标题包含隔离目录哈希，再把宿主
            PID、主窗 HWND 与隔离目录写入报告。
        """
        problems: list[str] = []
        if not self.exe.exists():
            problems.append(f"可执行文件不存在: {self.exe}")
        self.precheck_info = {"exe": str(self.exe)}
        return problems

    @staticmethod
    def isolation_tag(config_dir_text: str) -> str:
        """复刻 src/host.rs instance_tag：对传入子进程的配置目录字符串做 FNV-1a 64 位哈希。

        必须使用环境变量原样字符串（仅去首尾空白），不能先 resolve，否则大小写或路径规范化
        可能与 Rust 侧哈希的字节不一致。
        """
        raw = str(config_dir_text).strip().encode("utf-8")
        value = 0xCBF29CE484222325
        for byte in raw:
            value ^= byte
            value = (value * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
        return f"{value:016x}"

    def verify_isolation_env(self, env_vars: dict, root: Path) -> None:
        """启动前核对环境变量确实指向本次唯一隔离目录（配置/数据/WebView2 均在 root 内）。"""
        problems = samples.verify_isolation(env_vars, root)
        if problems:
            raise RuntimeError("隔离环境核对失败: " + "; ".join(problems))
        raw_config_dir = env_vars["FLORAL_NOTEPAPER_CONFIG_DIR"]
        self.isolation_tag_expected = self.isolation_tag(raw_config_dir)

    # -- 窗口与文本辅助 ----------------------------------------------------

    def wait_windows(self, pid: int) -> tuple[int, int]:
        """等待本次 PID 自己的宿主隐藏窗口与可见主窗出现，返回 (host, main)。

        只按本次启动的 proc.pid 枚举窗口，并核对宿主窗口标题带有本次隔离目录的哈希标签，
        确认连接的是本次隔离实例而不是用户默认实例或其他并行实例。
        """
        host, _ = combo.wait_until(lambda: (combo.enum_top_windows(pid, combo.HOST_CLASS) or [0])[0], 20.0)
        if not host:
            raise RuntimeError("宿主窗口未出现（启动失败或单实例被占用）")
        expected_tag = getattr(self, "isolation_tag_expected", "")
        actual_title = combo.title_of(int(host))
        if expected_tag and expected_tag not in actual_title:
            raise RuntimeError(
                f"宿主窗口标题未包含隔离标签 {expected_tag}: {actual_title!r}（可能连接到了其他实例）"
            )
        main, _ = combo.wait_until(
            lambda: (combo.enum_top_windows(pid, combo.MAIN_CLASS, visible_only=True) or [0])[0], 20.0
        )
        if not main:
            raise RuntimeError("主窗未出现")
        return int(host), int(main)

    def body_of(self, main: int, pid: int) -> int:
        """取主窗 ID_BODY=102 子控件，并核对其属于本次进程。"""
        body = int(_u32.GetDlgItem(main, combo.ID_BODY) or 0)
        if not body:
            raise RuntimeError("主窗缺少 ID_BODY=102 子控件")
        if combo.pid_of(body) != pid:
            raise RuntimeError("ID_BODY 不属于本次进程，拒绝操作")
        return body

    def wait_body_equals(self, main: int, pid: int, expected: str, timeout: float = 8.0):
        """轮询 ID_BODY 文本直到等于 expected，返回 (是否相等, 最后读到的文本, 耗时)。"""
        body = self.body_of(main, pid)
        last = [None]

        def check():
            try:
                last[0] = get_text(body, pid)
            except Exception:
                return False
            return last[0] == expected

        ok, elapsed = combo.wait_until(check, timeout)
        return bool(ok), last[0], elapsed

    def new_workspace(self, name: str) -> Path:
        self.out_dir.mkdir(parents=True, exist_ok=True)
        return Path(tempfile.mkdtemp(prefix=f"floral-conflicts-{name}-", dir=str(self.out_dir))).resolve()

    # -- 隔离环境准备与核对 ------------------------------------------------

    def prepare_scoped(self, root: Path, **kwargs) -> tuple[dict, Path]:
        """生成隔离环境并核对环境变量都位于 root 下，同时记录本次隔离目录哈希标签。"""
        env_vars, ext_dir = prepare_isolated(root, **kwargs)
        self.verify_isolation_env(env_vars, root)
        return env_vars, ext_dir

    # -- 定向点击与磁盘读取辅助（新增场景使用） ------------------------------

    def dpi_scale(self, hwnd: int) -> tuple[int, float]:
        """读取窗口 DPI 并返回 (dpi, dpi/96.0)；读取失败回退 96 DPI。"""
        dpi = 96
        try:
            func = getattr(_u32, "GetDpiForWindow", None)
            if func is not None:
                value = int(func(hwnd))
                if value > 0:
                    dpi = value
        except Exception:
            dpi = 96
        return dpi, dpi / 96.0

    @staticmethod
    def _px(value: float, scale: float) -> int:
        """模拟 Rust f64::round 的四舍五入像素换算（逻辑像素 × DPI 缩放）。"""
        return int(value * scale + 0.5)

    # 两套实测布局（96 DPI 逻辑像素），以主窗正文子控件 ID_BODY 的上缘区分：
    #   0.1.0 旧包：正文上缘 226，侧栏列表起点 y=218，保存按钮 (380, 68)；
    #   候选新版：正文上缘 200，侧栏列表起点 y=190，保存按钮 (470, 64)。
    # 外部文件行高均为 58，库内笔记行高 106。
    LAYOUT_PROFILES = {
        "0.1.0": {"body_top": 226, "list_top": 218, "external_h": 58, "note_h": 106, "save": (380, 68)},
        "candidate": {"body_top": 200, "list_top": 190, "external_h": 58, "note_h": 106, "save": (470, 64)},
    }

    def layout_profile(self, main: int, pid: int) -> dict:
        """读取 ID_BODY 上缘（相对主窗客户区）并与两套实测布局比对，返回命中的布局字典。

        主窗客户区上缘按 ClientToScreen 换算，所有坐标按窗口 DPI 缩放后比较。
        """
        dpi, scale = self.dpi_scale(main)
        body = self.body_of(main, pid)
        rc = wt.RECT()
        if not _u32.GetWindowRect(body, ctypes.byref(rc)):
            raise RuntimeError("GetWindowRect(ID_BODY) 失败")
        origin = wt.POINT(0, 0)
        if not _u32.ClientToScreen(main, ctypes.byref(origin)):
            raise RuntimeError("ClientToScreen(主窗) 失败")
        body_top_px = int(rc.top) - int(origin.y)
        best_name = None
        best_diff = None
        for name, prof in self.LAYOUT_PROFILES.items():
            expected = self._px(float(prof["body_top"]), scale)
            diff = abs(body_top_px - expected)
            if best_diff is None or diff < best_diff:
                best_name, best_diff = name, diff
        prof = dict(self.LAYOUT_PROFILES[best_name or "0.1.0"])
        prof.update({
            "name": best_name,
            "dpi": dpi,
            "scale": scale,
            "body_top_px": body_top_px,
            "body_top_diff_px": best_diff,
            "client_origin": (int(origin.x), int(origin.y)),
        })
        return prof

    def list_row_point(self, main: int, pid: int, row_index: int, kind: str) -> tuple[int, int, int]:
        """按实测布局计算侧栏第 row_index 行中心（物理像素，按 DPI 缩放）。

        kind="external"：外部文件行，高 58 逻辑像素。
          - 旧包 list_top=218：96 DPI 下首行中心 y=247，第二行 y=305（y232/y290 均在行内）；
          - 新版 list_top=190：96 DPI 下首行中心 y=219，第二行 y=277。
        kind="note"：库内笔记行，高 106 逻辑像素。
        返回 (x, y, dpi)。
        """
        prof = self.layout_profile(main, pid)
        scale = prof["scale"]
        px = lambda v: self._px(float(v), scale)  # noqa: E731
        sidebar_w = px(276.0)
        list_top = px(prof["list_top"])
        row_h = px(prof["external_h"] if kind == "external" else prof["note_h"])
        y = list_top + row_index * row_h + row_h // 2
        x = sidebar_w // 2
        return x, y, int(prof["dpi"])

    def click_row(self, main: int, pid: int, row_index: int, kind: str) -> tuple[int, int, int]:
        """向主窗定向发送左键按下/抬起，点击侧栏第 row_index 行（外部行或笔记行）。"""
        x, y, dpi = self.list_row_point(main, pid, row_index, kind)
        lp = ((y & 0xFFFF) << 16) | (x & 0xFFFF)
        send_message(main, pid, WM_LBUTTONDOWN, MK_LBUTTON, lp)
        send_message(main, pid, WM_LBUTTONUP, 0, lp)
        return x, y, dpi

    def click_toolbar_save(self, main: int, pid: int) -> tuple[int, int]:
        """定向点击主窗工具栏「保存」按钮（按实测布局的保存键中心，含 DPI 缩放）。"""
        prof = self.layout_profile(main, pid)
        scale = prof["scale"]
        sx, sy = prof["save"]
        x = self._px(float(sx), scale)
        y = self._px(float(sy), scale)
        lp = ((y & 0xFFFF) << 16) | (x & 0xFFFF)
        send_message(main, pid, WM_LBUTTONDOWN, MK_LBUTTON, lp)
        send_message(main, pid, WM_LBUTTONUP, 0, lp)
        return x, y

    def body_now(self, main: int, pid: int) -> str | None:
        """读取当前主窗正文；主窗不存在或读取失败返回 None。"""
        if not _u32.IsWindow(main):
            return None
        try:
            return get_text(self.body_of(main, pid), pid)
        except Exception:
            return None

    @staticmethod
    def disk_now(path: Path) -> str | None:
        """读取合成文件磁盘内容；不存在返回 None。"""
        try:
            return path.read_text(encoding="utf-8")
        except OSError:
            return None

    def wait_disk_equals(self, path: Path, expected: str, timeout: float) -> tuple[bool, str | None]:
        """轮询等待磁盘文件内容等于 expected，返回 (是否相等, 最后一次读到的内容)。"""
        last: list[str | None] = [None]

        def check():
            last[0] = self.disk_now(path)
            return last[0] == expected

        ok, _ = combo.wait_until(check, timeout)
        return bool(ok), last[0]

    def launch_second(self, job: qa_win.JobObject, env_vars: dict, root: Path,
                      path: Path) -> tuple[bool, int | None, int]:
        """启动第二实例传入外部路径，等待其转发后自行退出；返回 (是否退出, 退出码, PID)。"""
        second = runner.launch(self.exe, [str(path)], runner.build_env(env_vars), cwd=root, job=job)
        exited = False
        try:
            second.wait(timeout=8.0)
            exited = True
        except subprocess.TimeoutExpired:
            second.kill()  # 只结束本次启动的第二进程
        return exited, second.poll(), second.pid

    def act(self, log: list, label: str, main: int, pid: int, files: list[Path]) -> str | None:
        """记录一步动作当前状态：[动作, 正文, 各合成磁盘内容...]，供报告复算。"""
        body = self.body_now(main, pid)
        log.append([label, body] + [self.disk_now(p) for p in files])
        return body

    def reopen_via_tray(self, host: int, pid: int) -> int | None:
        """关闭到托盘后向宿主投递托盘左键回调，等待主窗重新可见，返回主窗 hwnd。"""
        post_message(host, pid, WM_TRAY_CALLBACK, 0, WM_LBUTTONUP)
        reopened, _ = combo.wait_until(
            lambda: (combo.enum_top_windows(pid, combo.MAIN_CLASS, visible_only=True) or [0])[0], 5.0
        )
        return int(reopened) if reopened else None

    # -- 场景一 / 二：冷开 A，单实例传入 B ---------------------------------

    def scenario_open_and_forward(self) -> None:
        root = self.new_workspace("open")
        env_vars, ext_dir = self.prepare_scoped(root, external_auto_save=True)
        file_a = write_external(ext_dir / "A.md", CONTENT_A)
        file_b = write_external(ext_dir / "B.md", CONTENT_B)
        job = qa_win.JobObject(kill_on_close=True)
        proc = runner.launch(self.exe, [str(file_a)], runner.build_env(env_vars), cwd=root, job=job)
        detail: dict = {"workspace": str(root), "pid": proc.pid, "file_a": str(file_a), "file_b": str(file_b)}
        self.scenarios["open_and_forward"] = detail
        try:
            host, main = self.wait_windows(proc.pid)
            body = self.body_of(main, proc.pid)
            detail.update(host_hwnd=host, main_hwnd=main, body_hwnd=body)

            ok_a, actual_a, elapsed_a = self.wait_body_equals(main, proc.pid, normalize(CONTENT_A))
            detail["cold_open_a"] = {"expected": CONTENT_A, "actual": actual_a, "elapsed_s": round(elapsed_a, 3)}
            self.record("cold_open_a_body_is_a", ok_a, f"冷启动 A 后 ID_BODY 实际为 {actual_a!r}")

            # 启动真实第二实例并传入 B：它应通过单实例转发后自行退出
            second = runner.launch(self.exe, [str(file_b)], runner.build_env(env_vars), cwd=root, job=job)
            exited = False
            try:
                second.wait(timeout=8.0)
                exited = True
            except subprocess.TimeoutExpired:
                second.kill()  # 只结束本次启动的第二进程
            detail["second_instance"] = {"pid": second.pid, "exited": exited, "exit_code": second.poll()}
            self.record("second_instance_exited", exited, "第二实例 8 秒内未自行退出")

            ok_b, actual_b, elapsed_b = self.wait_body_equals(main, proc.pid, normalize(CONTENT_B))
            detail["forward_b"] = {"expected": CONTENT_B, "actual": actual_b, "elapsed_s": round(elapsed_b, 3)}
            self.record("single_instance_b_body_is_b", ok_b, f"单实例传入 B 后 ID_BODY 实际为 {actual_b!r}")
        finally:
            stop_process(job, proc)

    # -- 场景三：自动保存开启时的外部冲突与草稿保留 ------------------------

    def scenario_autosave_conflict(self) -> None:
        root = self.new_workspace("conflict")
        env_vars, ext_dir = self.prepare_scoped(root, external_auto_save=True)
        file_b = write_external(ext_dir / "B.md", CONTENT_B)
        job = qa_win.JobObject(kill_on_close=True)
        proc = runner.launch(self.exe, [str(file_b)], runner.build_env(env_vars), cwd=root, job=job)
        detail: dict = {"workspace": str(root), "pid": proc.pid, "file_b": str(file_b)}
        self.scenarios["autosave_conflict"] = detail
        try:
            host, main = self.wait_windows(proc.pid)
            body = self.body_of(main, proc.pid)
            detail.update(host_hwnd=host, main_hwnd=main, body_hwnd=body)
            ok_open, opened, _ = self.wait_body_equals(main, proc.pid, normalize(CONTENT_B))
            if not ok_open:
                raise RuntimeError(f"打开 B 失败，ID_BODY={opened!r}")

            started = time.perf_counter()
            move_caret_to_end(body, proc.pid)
            type_text(body, proc.pid, DRAFT_MARKER_CONFLICT)
            # 立即由脚本从程序外写入不同内容（远早于 900ms 自动保存防抖）
            file_b.write_text(CONTENT_B_EXTERNAL, encoding="utf-8", newline="\n")
            delay_ms = round((time.perf_counter() - started) * 1000.0, 1)
            draft = get_text(body, proc.pid)
            detail["draft"] = draft
            detail["external_write_delay_ms"] = delay_ms
            self.record(
                "autosave_conflict_draft_typed",
                DRAFT_MARKER_CONFLICT in draft and draft != normalize(CONTENT_B),
                f"WM_CHAR 后 ID_BODY 未体现草稿: {draft!r}",
            )

            # 定向 WM_CLOSE（同步等待处理完成），再静置覆盖 1000ms 外部轮询
            send_message(main, proc.pid, combo.WM_CLOSE, 0, 0)
            time.sleep(1.2)
            disk_now = file_b.read_text(encoding="utf-8")
            main_alive = bool(_u32.IsWindow(main))
            body_now = get_text(body, proc.pid) if main_alive else None
            detail["after_close"] = {"disk": disk_now, "main_alive": main_alive, "body": body_now}
            self.record(
                "autosave_conflict_external_update_intact",
                disk_now == CONTENT_B_EXTERNAL,
                f"外部文件被改写或截断: {disk_now!r}",
            )
            self.record("autosave_conflict_main_window_kept", main_alive, "WM_CLOSE 后主窗被销毁")
            self.record("autosave_conflict_draft_kept", body_now == draft, f"主窗草稿未保留: {body_now!r}")

            # ---- D2 第二步：已有一次外部冲突后，再把磁盘改写为 OTHER2 ----
            # 若第一次冲突让轮询悄悄更新了快照，第二次外部写入会被当作“无本地改动”直接重载，
            # 把草稿静默覆盖成 OTHER2。等待 2 秒覆盖 1000ms 轮询与 900ms 自动保存防抖。
            file_b.write_text(CONTENT_B_EXTERNAL2, encoding="utf-8", newline="\n")
            time.sleep(2.0)
            disk_2 = file_b.read_text(encoding="utf-8")
            main_alive_2 = bool(_u32.IsWindow(main))
            body_2 = get_text(body, proc.pid) if main_alive_2 else None
            detail["after_second_external_write"] = {
                "disk": disk_2,
                "main_alive": main_alive_2,
                "body": body_2,
                "expected_body": draft,
            }
            # 草稿必须仍是 A0draft（或包含用户原文与输入），不能被外部 OTHER2 替换
            self.record(
                "autosave_conflict_second_write_draft_kept",
                body_2 == draft,
                f"第二次外部写入后草稿被改写: {body_2!r}",
            )
            # 磁盘由外部程序写入的 OTHER2 必须完整保留，不能被应用自动保存覆盖
            self.record(
                "autosave_conflict_second_write_disk_intact",
                disk_2 == CONTENT_B_EXTERNAL2,
                f"第二次外部写入后磁盘被覆盖: {disk_2!r}",
            )
        finally:
            stop_process(job, proc)

    # -- 场景四：关闭自动保存，关到托盘重开后草稿仍在 ----------------------

    def scenario_autosave_off_tray(self) -> None:
        root = self.new_workspace("tray")
        env_vars, ext_dir = self.prepare_scoped(root, external_auto_save=False)
        file_c = write_external(ext_dir / "C.md", CONTENT_C)
        job = qa_win.JobObject(kill_on_close=True)
        proc = runner.launch(self.exe, [str(file_c)], runner.build_env(env_vars), cwd=root, job=job)
        detail: dict = {"workspace": str(root), "pid": proc.pid, "file_c": str(file_c)}
        self.scenarios["autosave_off_tray"] = detail
        try:
            host, main = self.wait_windows(proc.pid)
            body = self.body_of(main, proc.pid)
            detail.update(host_hwnd=host, main_hwnd=main, body_hwnd=body)
            ok_open, opened, _ = self.wait_body_equals(main, proc.pid, normalize(CONTENT_C))
            if not ok_open:
                raise RuntimeError(f"打开 C 失败，ID_BODY={opened!r}")

            move_caret_to_end(body, proc.pid)
            type_text(body, proc.pid, DRAFT_MARKER_UNSAVED)
            draft = get_text(body, proc.pid)
            detail["draft"] = draft
            self.record(
                "autosave_off_draft_typed",
                DRAFT_MARKER_UNSAVED in draft and draft != normalize(CONTENT_C),
                f"WM_CHAR 后 ID_BODY 未体现草稿: {draft!r}",
            )

            # 等待 1.5 秒：覆盖 900ms 自动保存防抖与 1000ms 外部轮询，不应写盘
            time.sleep(1.5)
            disk_1_5 = file_c.read_text(encoding="utf-8")
            detail["disk_after_1_5s"] = disk_1_5
            self.record(
                "autosave_off_no_write_within_1_5s",
                disk_1_5 == CONTENT_C,
                f"1.5 秒内磁盘被写入: {disk_1_5!r}",
            )

            # 定向 WM_CLOSE：有未保存草稿且关闭到托盘，主窗应隐藏而非销毁
            send_message(main, proc.pid, combo.WM_CLOSE, 0, 0)
            time.sleep(0.3)
            hidden = not bool(_u32.IsWindowVisible(main))
            host_alive = bool(_u32.IsWindow(host))
            detail["close_to_tray"] = {"main_hidden": hidden, "host_alive": host_alive}
            self.record("close_to_tray_main_hidden", hidden and host_alive, "WM_CLOSE 后主窗未隐藏到托盘")

            # 向宿主投递托盘左键回调，重开主窗
            post_message(host, proc.pid, WM_TRAY_CALLBACK, 0, WM_LBUTTONUP)
            reopened, elapsed = combo.wait_until(
                lambda: (combo.enum_top_windows(proc.pid, combo.MAIN_CLASS, visible_only=True) or [0])[0], 5.0
            )
            if reopened:
                new_main = int(reopened)
                new_body = self.body_of(new_main, proc.pid)
                body_reopen = get_text(new_body, proc.pid)
                disk_after = file_c.read_text(encoding="utf-8")
                detail["tray_reopen"] = {
                    "main_hwnd": new_main,
                    "body": body_reopen,
                    "disk": disk_after,
                    "elapsed_s": round(elapsed, 3),
                }
                self.record("tray_reopen_draft_kept", body_reopen == draft, f"重开后草稿丢失: {body_reopen!r}")
                self.record(
                    "autosave_off_disk_still_original",
                    disk_after == CONTENT_C,
                    f"重开后磁盘被写入: {disk_after!r}",
                )
            else:
                detail["tray_reopen"] = {"main_hwnd": None, "elapsed_s": round(elapsed, 3)}
                self.record("tray_reopen_draft_kept", False, "托盘回调后 5 秒内主窗未重开")
                self.record(
                    "autosave_off_disk_still_original",
                    file_c.read_text(encoding="utf-8") == CONTENT_C,
                    f"重开后磁盘被写入: {file_c.read_text(encoding='utf-8')!r}",
                )
        finally:
            stop_process(job, proc)

    # -- D1：自动保存关闭时切换草稿（库内两篇 + 外部两份） -------------------

    @staticmethod
    def _note_order(data_dir: Path) -> list[str]:
        """按 metadata.json 的 updatedAt 降序返回笔记 ID 顺序（与主窗侧栏排序一致）。"""
        try:
            meta = json.loads((data_dir / "metadata.json").read_text(encoding="utf-8"))
        except (OSError, ValueError):
            return []
        notes = meta.get("notes", [])
        ordered = sorted(notes, key=lambda n: str(n.get("updatedAt", "")), reverse=True)
        return [str(n.get("id", "")) for n in ordered]

    def scenario_d1_note_switch(self) -> None:
        """D1 库内版：关闭自动保存，A0 追加 first → 切 B0 追加 second → 来回切换并点当前项。"""
        root = self.new_workspace("d1-notes")
        env_vars, _ext_dir = self.prepare_scoped(root, external_auto_save=False, note_auto_save=False)
        data_dir = root / "data"
        note_a, note_b = write_library_pair(data_dir)
        file_a, file_b = Path(note_a["path"]), Path(note_b["path"])
        job = qa_win.JobObject(kill_on_close=True)
        proc = runner.launch(self.exe, [], runner.build_env(env_vars), cwd=root, job=job)
        detail: dict = {
            "workspace": str(root), "pid": proc.pid, "auto": False, "kind": "note",
            "note_a_id": note_a["id"], "note_b_id": note_b["id"],
            "file_a": str(file_a), "file_b": str(file_b), "log": [], "clicks": [],
        }
        self.scenarios["d1_note_switch"] = detail
        log = detail["log"]
        files = [file_a, file_b]
        try:
            host, main = self.wait_windows(proc.pid)
            body = self.body_of(main, proc.pid)
            ok_open, actual, _ = self.wait_body_equals(main, proc.pid, CONTENT_SW_A)
            self.act(log, "open", main, proc.pid, files)
            self.record("d1_note_open_a", ok_open, f"默认打开正文不是 A0: {actual!r}")
            if not ok_open:
                raise RuntimeError(f"默认未打开 A 笔记，ID_BODY={actual!r}")

            move_caret_to_end(body, proc.pid)
            type_text(body, proc.pid, "first")
            self.act(log, "+first", main, proc.pid, files)

            def click_note(label: str, note_id: str, expected: str, check_name: str | None = None) -> bool:
                order = self._note_order(data_dir)
                idx = order.index(note_id) if note_id in order else 0
                x, y, dpi = self.click_row(main, proc.pid, idx, "note")
                ok, got, _ = self.wait_body_equals(main, proc.pid, expected, 2.0)
                detail["clicks"].append({"label": label, "row": idx, "x": x, "y": y, "dpi": dpi})
                self.act(log, label, main, proc.pid, files)
                if check_name:
                    self.record(check_name, ok, f"{label} 后正文应为 {expected!r}，实际 {got!r}")
                return ok

            click_note("rowB", note_b["id"], CONTENT_SW_B, "d1_note_switch_b")
            move_caret_to_end(body, proc.pid)
            type_text(body, proc.pid, "second")
            self.act(log, "+second", main, proc.pid, files)
            click_note("rowA", note_a["id"], CONTENT_SW_A + "first", "d1_note_a_draft_restored")
            click_note("rowB", note_b["id"], CONTENT_SW_B + "second", "d1_note_b_draft_restored")
            click_note("rowA", note_a["id"], CONTENT_SW_A + "first", "d1_note_a_draft_again")
            click_note("rowA_current", note_a["id"], CONTENT_SW_A + "first", "d1_note_click_current_keeps_draft")
            click_note("rowB", note_b["id"], CONTENT_SW_B + "second", "d1_note_b_after_current_click")

            disk_ok = self.disk_now(file_a) == CONTENT_SW_A and self.disk_now(file_b) == CONTENT_SW_B
            self.record(
                "d1_note_disk_untouched",
                disk_ok,
                f"切换后磁盘应为 A0/B0，实际 {self.disk_now(file_a)!r}/{self.disk_now(file_b)!r}",
            )

            # 关闭到托盘再重开：两篇草稿都应可找回
            send_message(main, proc.pid, combo.WM_CLOSE, 0, 0)
            time.sleep(0.3)
            hidden = not bool(_u32.IsWindowVisible(main))
            reopened_hwnd = self.reopen_via_tray(host, proc.pid) if hidden else None
            if reopened_hwnd:
                main = int(reopened_hwnd)
                body = self.body_of(main, proc.pid)
                ok_b, got_b, _ = self.wait_body_equals(main, proc.pid, CONTENT_SW_B + "second", 3.0)
                self.act(log, "tray_reopen", main, proc.pid, files)
                ok_a = False
                got_a = None
                if ok_b:
                    order = self._note_order(data_dir)
                    idx_a = order.index(note_a["id"]) if note_a["id"] in order else 0
                    self.click_row(main, proc.pid, idx_a, "note")
                    ok_a, got_a, _ = self.wait_body_equals(main, proc.pid, CONTENT_SW_A + "first", 2.0)
                    self.act(log, "listA", main, proc.pid, files)
                self.record(
                    "d1_note_tray_reopen_drafts_kept",
                    ok_b and ok_a,
                    f"重开后 B 草稿 {got_b!r}，A 草稿 {got_a!r}",
                )
            else:
                self.record("d1_note_tray_reopen_drafts_kept", False, "关闭到托盘后主窗未隐藏或未重开")

            # 手动保存当前（若仍在 A 则先切到 B）：只写 B，不改变 A 的草稿与磁盘
            order = self._note_order(data_dir)
            idx_b = order.index(note_b["id"]) if note_b["id"] in order else 0
            if self.body_now(main, proc.pid) != CONTENT_SW_B + "second":
                self.click_row(main, proc.pid, idx_b, "note")
                self.wait_body_equals(main, proc.pid, CONTENT_SW_B + "second", 2.0)
            self.click_toolbar_save(main, proc.pid)
            saved_ok, disk_b = self.wait_disk_equals(file_b, CONTENT_SW_B + "second", 3.0)
            self.act(log, "saveB", main, proc.pid, files)
            ok_a_seq = self.disk_now(file_a) == CONTENT_SW_A and self.body_now(main, proc.pid) == CONTENT_SW_B + "second"
            self.record(
                "d1_note_manual_save_only_target",
                saved_ok and ok_a_seq,
                f"手动保存 B 后磁盘 B={disk_b!r}，磁盘 A={self.disk_now(file_a)!r}",
            )
            order = self._note_order(data_dir)
            idx_a = order.index(note_a["id"]) if note_a["id"] in order else 0
            self.click_row(main, proc.pid, idx_a, "note")
            ok_a_after, got_a_after, _ = self.wait_body_equals(main, proc.pid, CONTENT_SW_A + "first", 2.0)
            self.act(log, "listA_after_save", main, proc.pid, files)
            self.record(
                "d1_note_manual_save_other_draft_intact",
                ok_a_after and self.disk_now(file_a) == CONTENT_SW_A,
                f"保存 B 后切回 A 正文 {got_a_after!r}，磁盘 A={self.disk_now(file_a)!r}",
            )
        finally:
            stop_process(job, proc)

    def scenario_d1_external_switch(self) -> None:
        """D1 外部版：关闭自动保存，两个外部文件来回切换、点当前项、手动保存、托盘重开。"""
        root = self.new_workspace("d1-ext")
        env_vars, ext_dir = self.prepare_scoped(root, external_auto_save=False)
        file_a = write_external(ext_dir / "A.md", CONTENT_SW_A)
        file_b = write_external(ext_dir / "B.md", CONTENT_SW_B)
        job = qa_win.JobObject(kill_on_close=True)
        proc = runner.launch(self.exe, [str(file_a)], runner.build_env(env_vars), cwd=root, job=job)
        detail: dict = {
            "workspace": str(root), "pid": proc.pid, "auto": False, "kind": "external",
            "file_a": str(file_a), "file_b": str(file_b), "log": [], "clicks": [],
        }
        self.scenarios["d1_external_switch"] = detail
        log = detail["log"]
        files = [file_a, file_b]
        try:
            host, main = self.wait_windows(proc.pid)
            body = self.body_of(main, proc.pid)
            ok_open, actual, _ = self.wait_body_equals(main, proc.pid, CONTENT_SW_A)
            self.act(log, "open", main, proc.pid, files)
            self.record("d1_external_open_a", ok_open, f"冷开 A 正文不是 A0: {actual!r}")
            if not ok_open:
                raise RuntimeError(f"冷开 A 失败，ID_BODY={actual!r}")

            move_caret_to_end(body, proc.pid)
            type_text(body, proc.pid, "first")
            self.act(log, "+first", main, proc.pid, files)

            # 用第二实例传入 B 把 B 加入外部文件列表并切到 B（列表行序：首行 A、第二行 B）
            exited_b2, code_b2, pid_b2 = self.launch_second(job, env_vars, root, file_b)
            detail["second_open_b"] = {"pid": pid_b2, "exited": exited_b2, "exit_code": code_b2}
            ok_switch_b, got_switch_b, _ = self.wait_body_equals(main, proc.pid, CONTENT_SW_B, 3.0)
            self.act(log, "second:B", main, proc.pid, files)
            self.record(
                "d1_external_second_open_b",
                exited_b2 and ok_switch_b,
                f"第二实例传入 B 后正文 {got_switch_b!r}，第二实例退出={exited_b2}",
            )
            # 外部行中心按实测布局与窗口 DPI 缩放计算：旧包 96 DPI 为 247/305，新版为 219/277
            prof = self.layout_profile(main, proc.pid)
            row0_y = self.list_row_point(main, proc.pid, 0, "external")[1]
            row1_y = self.list_row_point(main, proc.pid, 1, "external")[1]
            detail["layout"] = prof
            detail["row_points"] = {
                "profile": prof["name"], "dpi": prof["dpi"], "row0_y": row0_y, "row1_y": row1_y,
            }
            # 两次点击命中自检：先点第一行 A（应恢复草稿 A0first），再点第二行 B（应为已保存的 B0）
            def click_ext(label: str, row: int, expected: str, check_name: str | None = None) -> bool:
                x, y, dpi = self.click_row(main, proc.pid, row, "external")
                ok, got, _ = self.wait_body_equals(main, proc.pid, expected, 2.0)
                detail["clicks"].append({"label": label, "row": row, "x": x, "y": y, "dpi": dpi})
                self.act(log, label, main, proc.pid, files)
                if check_name:
                    self.record(check_name, ok, f"{label} 后正文应为 {expected!r}，实际 {got!r}")
                return ok

            hit_a = click_ext("rowA", 0, CONTENT_SW_A + "first")
            hit_b = click_ext("rowB", 1, CONTENT_SW_B)
            self.record(
                "d1_external_row_click_hits_both",
                hit_a and hit_b,
                f"布局={prof['name']} row0_y={row0_y} row1_y={row1_y}：点 A 命中={hit_a}，点 B 命中={hit_b}",
            )
            body = self.body_of(main, proc.pid)
            move_caret_to_end(body, proc.pid)
            type_text(body, proc.pid, "second")
            self.act(log, "+second", main, proc.pid, files)
            click_ext("rowA", 0, CONTENT_SW_A + "first", "d1_external_a_draft_restored")
            click_ext("rowB", 1, CONTENT_SW_B + "second", "d1_external_b_draft_restored")
            click_ext("rowA", 0, CONTENT_SW_A + "first", "d1_external_a_draft_again")
            click_ext("rowA_current", 0, CONTENT_SW_A + "first", "d1_external_click_current_keeps_draft")
            click_ext("rowB", 1, CONTENT_SW_B + "second", "d1_external_b_after_current_click")

            self.record(
                "d1_external_disk_untouched",
                self.disk_now(file_a) == CONTENT_SW_A and self.disk_now(file_b) == CONTENT_SW_B,
                f"切换后磁盘应为 A0/B0，实际 {self.disk_now(file_a)!r}/{self.disk_now(file_b)!r}",
            )

            # 关闭到托盘再重开：两份草稿都应可找回
            send_message(main, proc.pid, combo.WM_CLOSE, 0, 0)
            time.sleep(0.3)
            hidden = not bool(_u32.IsWindowVisible(main))
            reopened_hwnd = self.reopen_via_tray(host, proc.pid) if hidden else None
            if reopened_hwnd:
                main = int(reopened_hwnd)
                body = self.body_of(main, proc.pid)
                ok_b, got_b, _ = self.wait_body_equals(main, proc.pid, CONTENT_SW_B + "second", 3.0)
                self.act(log, "tray_reopen", main, proc.pid, files)
                self.click_row(main, proc.pid, 0, "external")
                ok_a, got_a, _ = self.wait_body_equals(main, proc.pid, CONTENT_SW_A + "first", 2.0)
                self.act(log, "listA", main, proc.pid, files)
                self.record(
                    "d1_external_tray_reopen_drafts_kept",
                    ok_b and ok_a,
                    f"重开后 B 草稿 {got_b!r}，A 草稿 {got_a!r}",
                )
            else:
                self.record("d1_external_tray_reopen_drafts_kept", False, "关闭到托盘后主窗未隐藏或未重开")

            # 手动保存 B：只写 B，A 磁盘与其未保存草稿都不受影响
            if self.body_now(main, proc.pid) != CONTENT_SW_B + "second":
                self.click_row(main, proc.pid, 1, "external")
                self.wait_body_equals(main, proc.pid, CONTENT_SW_B + "second", 2.0)
            self.click_toolbar_save(main, proc.pid)
            saved_ok, disk_b = self.wait_disk_equals(file_b, CONTENT_SW_B + "second", 3.0)
            self.act(log, "saveB", main, proc.pid, files)
            self.record(
                "d1_external_manual_save_only_target",
                saved_ok and self.disk_now(file_a) == CONTENT_SW_A,
                f"手动保存 B 后磁盘 B={disk_b!r}，磁盘 A={self.disk_now(file_a)!r}",
            )
            self.click_row(main, proc.pid, 0, "external")
            ok_a_after, got_a_after, _ = self.wait_body_equals(main, proc.pid, CONTENT_SW_A + "first", 2.0)
            self.act(log, "listA_after_save", main, proc.pid, files)
            self.record(
                "d1_external_manual_save_other_draft_intact",
                ok_a_after and self.disk_now(file_a) == CONTENT_SW_A,
                f"保存 B 后切回 A 正文 {got_a_after!r}，磁盘 A={self.disk_now(file_a)!r}",
            )
        finally:
            stop_process(job, proc)

    # -- D3：自动保存开启，外部删除 / 原路径重建 ---------------------------

    def scenario_d3_delete_recreate(self) -> None:
        """D3：删除后不擅自重建；原路径重建 RESTORED 后草稿不被改掉，双方内容都保留。"""
        root = self.new_workspace("d3-recreate")
        env_vars, ext_dir = self.prepare_scoped(root, external_auto_save=True)
        file_a = write_external(ext_dir / "A.md", CONTENT_SW_A)
        job = qa_win.JobObject(kill_on_close=True)
        proc = runner.launch(self.exe, [str(file_a)], runner.build_env(env_vars), cwd=root, job=job)
        detail: dict = {"workspace": str(root), "pid": proc.pid, "auto": True, "file_a": str(file_a), "log": []}
        self.scenarios["d3_delete_recreate"] = detail
        log = detail["log"]
        files = [file_a]
        try:
            host, main = self.wait_windows(proc.pid)
            body = self.body_of(main, proc.pid)
            ok_open, actual, _ = self.wait_body_equals(main, proc.pid, CONTENT_SW_A)
            if not ok_open:
                raise RuntimeError(f"打开 A 失败，ID_BODY={actual!r}")
            self.act(log, "open", main, proc.pid, files)

            move_caret_to_end(body, proc.pid)
            type_text(body, proc.pid, "draft")
            self.act(log, "+draft", main, proc.pid, files)

            # 外部删除，等待覆盖自动保存防抖(900ms)与轮询(1000ms)
            file_a.unlink()
            time.sleep(1.6)
            self.act(log, "del+1.6", main, proc.pid, files)
            self.record(
                "d3_deleted_not_recreated",
                not file_a.exists(),
                f"删除后文件被擅自重建: {self.disk_now(file_a)!r}",
            )
            body_del = self.body_now(main, proc.pid)
            self.record(
                "d3_deleted_draft_kept",
                body_del == CONTENT_SW_A + "draft",
                f"删除后草稿被改写: {body_del!r}",
            )

            # 文件不存在时手动保存：不得重建文件，草稿保留
            self.click_toolbar_save(main, proc.pid)
            time.sleep(1.2)
            self.act(log, "save_missing+1.2", main, proc.pid, files)
            self.record(
                "d3_manual_save_missing_no_recreate",
                not file_a.exists() and self.body_now(main, proc.pid) == CONTENT_SW_A + "draft",
                f"缺失时保存后 exists={file_a.exists()}，正文={self.body_now(main, proc.pid)!r}",
            )

            # 原路径重建，再等待超过一轮轮询与自动保存
            write_external(file_a, CONTENT_RECREATE_RESTORED)
            time.sleep(1.6)
            self.act(log, "=RESTORED+1.6", main, proc.pid, files)
            body_res = self.disk_now(file_a)
            body_now = self.body_now(main, proc.pid)
            self.record(
                "d3_restored_body_keeps_draft",
                body_now == CONTENT_SW_A + "draft",
                f"重建后草稿被外部内容替换: {body_now!r}",
            )
            self.record(
                "d3_restored_disk_intact",
                body_res == CONTENT_RECREATE_RESTORED,
                f"重建后磁盘被应用覆盖: {body_res!r}",
            )

            # 重建后手动保存：冲突拒绝覆盖，草稿和磁盘都保留
            self.click_toolbar_save(main, proc.pid)
            time.sleep(1.2)
            self.act(log, "save_conflict+1.2", main, proc.pid, files)
            self.record(
                "d3_manual_save_conflict_refuses",
                self.disk_now(file_a) == CONTENT_RECREATE_RESTORED
                and self.body_now(main, proc.pid) == CONTENT_SW_A + "draft",
                f"重建后手动保存覆盖了磁盘或丢了草稿: disk={self.disk_now(file_a)!r} body={self.body_now(main, proc.pid)!r}",
            )

            # 继续输入后静置：自动保存仍不得覆盖 RESTORED，草稿继续保留
            move_caret_to_end(body, proc.pid)
            type_text(body, proc.pid, "end")
            time.sleep(1.6)
            self.act(log, "+end+1.6", main, proc.pid, files)
            self.record(
                "d3_after_input_draft_kept",
                self.body_now(main, proc.pid) == CONTENT_SW_A + "draftend",
                f"继续输入后草稿异常: {self.body_now(main, proc.pid)!r}",
            )
            self.record(
                "d3_after_input_disk_intact",
                self.disk_now(file_a) == CONTENT_RECREATE_RESTORED,
                f"继续输入后磁盘被覆盖: {self.disk_now(file_a)!r}",
            )
        finally:
            stop_process(job, proc)

    # -- D4：正常对照，无本地编辑时外部更新自动重载并正常保存 ---------------

    def scenario_d4_normal_reload(self) -> None:
        """D4 正常对照：不改本地正文，外部写 UPDATED 后自动重载，再追加 end 正常保存。"""
        root = self.new_workspace("d4-reload")
        env_vars, ext_dir = self.prepare_scoped(root, external_auto_save=True)
        file_a = write_external(ext_dir / "A.md", CONTENT_SW_A)
        job = qa_win.JobObject(kill_on_close=True)
        proc = runner.launch(self.exe, [str(file_a)], runner.build_env(env_vars), cwd=root, job=job)
        detail: dict = {"workspace": str(root), "pid": proc.pid, "auto": True, "file_a": str(file_a), "log": []}
        self.scenarios["d4_normal_reload"] = detail
        log = detail["log"]
        files = [file_a]
        try:
            host, main = self.wait_windows(proc.pid)
            body = self.body_of(main, proc.pid)
            ok_open, actual, _ = self.wait_body_equals(main, proc.pid, CONTENT_SW_A)
            if not ok_open:
                raise RuntimeError(f"打开 A 失败，ID_BODY={actual!r}")
            self.act(log, "open", main, proc.pid, files)

            write_external(file_a, CONTENT_RELOAD_UPDATED)
            loaded, got, elapsed = self.wait_body_equals(main, proc.pid, CONTENT_RELOAD_UPDATED, 3.0)
            self.act(log, "=UPDATED", main, proc.pid, files)
            self.record(
                "d4_external_change_reloaded",
                loaded,
                f"外部写 UPDATED 后正文未自动重载: {got!r}（等待 {elapsed:.2f}s）",
            )

            move_caret_to_end(body, proc.pid)
            type_text(body, proc.pid, "end")
            saved, disk = self.wait_disk_equals(file_a, CONTENT_RELOAD_UPDATED + "end", 3.5)
            self.act(log, "+end", main, proc.pid, files)
            self.record(
                "d4_save_after_reload",
                saved and self.body_now(main, proc.pid) == CONTENT_RELOAD_UPDATED + "end",
                f"重载后追加 end 未正常保存: disk={disk!r} body={self.body_now(main, proc.pid)!r}",
            )
        finally:
            stop_process(job, proc)

    # -- D5：同一路径重复打开（第二实例重开 / A→B→A / 切换失败留在原文档） ----

    def scenario_d5_reopen_same_path(self) -> None:
        """D5：自动保存关闭，第二实例重复打开同一路径始终关联同一份最新草稿。"""
        root = self.new_workspace("d5-reopen")
        env_vars, ext_dir = self.prepare_scoped(root, external_auto_save=False)
        file_a = write_external(ext_dir / "A.md", CONTENT_SW_A)
        file_b = write_external(ext_dir / "B.md", CONTENT_SW_B)
        job = qa_win.JobObject(kill_on_close=True)
        proc = runner.launch(self.exe, [str(file_a)], runner.build_env(env_vars), cwd=root, job=job)
        detail: dict = {
            "workspace": str(root), "pid": proc.pid, "auto": False,
            "file_a": str(file_a), "file_b": str(file_b), "log": [],
        }
        self.scenarios["d5_reopen_same_path"] = detail
        log = detail["log"]
        files = [file_a, file_b]
        try:
            host, main = self.wait_windows(proc.pid)
            body = self.body_of(main, proc.pid)
            ok_open, actual, _ = self.wait_body_equals(main, proc.pid, CONTENT_SW_A)
            if not ok_open:
                raise RuntimeError(f"打开 A 失败，ID_BODY={actual!r}")
            self.act(log, "open", main, proc.pid, files)
            move_caret_to_end(body, proc.pid)
            type_text(body, proc.pid, "draft")
            self.act(log, "+draft", main, proc.pid, files)

            # 第二实例再次传入同一路径 A：不丢失最新草稿，无需先点侧栏找回
            exited, code, pid2 = self.launch_second(job, env_vars, root, file_a)
            detail["second_same_path"] = {"pid": pid2, "exited": exited, "exit_code": code}
            same_ok, got_same, _ = self.wait_body_equals(main, proc.pid, CONTENT_SW_A + "draft", 2.5)
            self.act(log, "second:A", main, proc.pid, files)
            self.record(
                "d5_same_path_reopen_keeps_draft",
                exited and same_ok and self.disk_now(file_a) == CONTENT_SW_A,
                f"第二实例重开 A 后正文 {got_same!r}（第二实例退出={exited}）",
            )

            # A→B→A：第二实例传 B 再传 A
            exited_b, code_b, pid_b = self.launch_second(job, env_vars, root, file_b)
            detail["second_b"] = {"pid": pid_b, "exited": exited_b, "exit_code": code_b}
            ok_b, got_b, _ = self.wait_body_equals(main, proc.pid, CONTENT_SW_B, 2.5)
            self.act(log, "second:B", main, proc.pid, files)
            exited_a, code_a, pid_a = self.launch_second(job, env_vars, root, file_a)
            detail["second_a_again"] = {"pid": pid_a, "exited": exited_a, "exit_code": code_a}
            ok_a, got_a, _ = self.wait_body_equals(main, proc.pid, CONTENT_SW_A + "draft", 2.5)
            self.act(log, "second:A_again", main, proc.pid, files)
            self.record(
                "d5_second_instance_a_b_a_restores_draft",
                exited_b and ok_b and exited_a and ok_a,
                f"第二实例 A→B→A 后正文 B={got_b!r}，A={got_a!r}",
            )

            # 继续输入 + 侧栏切换：同一路径始终对应最新草稿
            move_caret_to_end(body, proc.pid)
            type_text(body, proc.pid, "more")
            self.act(log, "+more", main, proc.pid, files)
            self.click_row(main, proc.pid, 1, "external")
            ok_row_b, got_row_b, _ = self.wait_body_equals(main, proc.pid, CONTENT_SW_B, 2.0)
            self.act(log, "listB", main, proc.pid, files)
            self.click_row(main, proc.pid, 0, "external")
            ok_row_a, got_row_a, _ = self.wait_body_equals(main, proc.pid, CONTENT_SW_A + "draftmore", 2.0)
            self.act(log, "listA", main, proc.pid, files)
            self.record(
                "d5_continue_typing_then_sidebar_switch",
                ok_row_b and ok_row_a
                and self.disk_now(file_a) == CONTENT_SW_A and self.disk_now(file_b) == CONTENT_SW_B,
                f"侧栏切换后 B={got_row_b!r}，A={got_row_a!r}，磁盘 A={self.disk_now(file_a)!r}",
            )
        finally:
            stop_process(job, proc)

        # D5 补充：切换失败时留在原文档（自动保存开启，外部冲突导致离开失败）
        root2 = self.new_workspace("d5-stay")
        env2, ext2 = self.prepare_scoped(root2, external_auto_save=True)
        file_c = write_external(ext2 / "C.md", CONTENT_SW_A)
        file_d = write_external(ext2 / "D.md", CONTENT_SW_B)
        job2 = qa_win.JobObject(kill_on_close=True)
        proc2 = runner.launch(self.exe, [str(file_c)], runner.build_env(env2), cwd=root2, job=job2)
        detail2: dict = {
            "workspace": str(root2), "pid": proc2.pid, "auto": True,
            "file_c": str(file_c), "file_d": str(file_d), "log": [],
        }
        self.scenarios["d5_switch_failure_stays"] = detail2
        log2 = detail2["log"]
        files2 = [file_c, file_d]
        try:
            _host2, main2 = self.wait_windows(proc2.pid)
            body2 = self.body_of(main2, proc2.pid)
            ok_c, got_c, _ = self.wait_body_equals(main2, proc2.pid, CONTENT_SW_A)
            if not ok_c:
                raise RuntimeError(f"打开 C 失败，ID_BODY={got_c!r}")
            self.act(log2, "open", main2, proc2.pid, files2)
            # 先经第二实例打开 D 加入列表，再点回 C，使列表有两行
            exit_d, _code_d, pid_d = self.launch_second(job2, env2, root2, file_d)
            detail2["second_d"] = {"pid": pid_d, "exited": exit_d}
            ok_d_open, got_d_open, _ = self.wait_body_equals(main2, proc2.pid, CONTENT_SW_B, 2.5)
            self.act(log2, "second:D", main2, proc2.pid, files2)
            self.click_row(main2, proc2.pid, 0, "external")
            ok_back_c, got_back_c, _ = self.wait_body_equals(main2, proc2.pid, CONTENT_SW_A, 2.0)
            self.act(log2, "listC", main2, proc2.pid, files2)
            if not ok_back_c:
                raise RuntimeError(f"点击侧栏回到 C 失败：D 打开={got_d_open!r}，C={got_back_c!r}")
            move_caret_to_end(body2, proc2.pid)
            type_text(body2, proc2.pid, "draft")
            # 外部立刻改写磁盘，使后续保存/离开必然冲突
            write_external(file_c, CONTENT_B_EXTERNAL2)
            self.act(log2, "+draft=OTHER", main2, proc2.pid, files2)
            time.sleep(1.3)
            self.act(log2, "1.3", main2, proc2.pid, files2)
            # 点击侧栏另一份外部文件 D（第二行）：冲突未解决时切换必须失败并留在 C
            self.click_row(main2, proc2.pid, 1, "external")
            stayed, got_stay, _ = self.wait_body_equals(main2, proc2.pid, CONTENT_SW_A + "draft", 1.5)
            self.act(log2, "listD", main2, proc2.pid, files2)
            self.record(
                "d5_switch_failure_stays_in_current",
                stayed and self.disk_now(file_c) == CONTENT_B_EXTERNAL2,
                f"冲突时切到 D 后正文 {got_stay!r}，磁盘 C={self.disk_now(file_c)!r}",
            )
        finally:
            stop_process(job2, proc2)

    # -- 总流程 ------------------------------------------------------------

    def run(self) -> dict:
        result: dict = {
            "script": "qa/conflicts.py",
            "exe": str(self.exe),
            "out_dir": str(self.out_dir),
            "started_at": now_iso(),
        }
        problems = self.precheck()
        if problems:
            result.update(
                {"skipped": True, "problems": problems, "checks": {}, "scenarios": {}, "errors": [], "passed": False}
            )
            return result
        result["exe_sha256"] = sha256_of(self.exe)
        self.out_dir.mkdir(parents=True, exist_ok=True)
        qa_win.enable_dpi_awareness()
        steps = (
            ("open_and_forward", self.scenario_open_and_forward),
            ("autosave_conflict", self.scenario_autosave_conflict),
            ("autosave_off_tray", self.scenario_autosave_off_tray),
            ("d1_note_switch", self.scenario_d1_note_switch),
            ("d1_external_switch", self.scenario_d1_external_switch),
            ("d3_delete_recreate", self.scenario_d3_delete_recreate),
            ("d4_normal_reload", self.scenario_d4_normal_reload),
            ("d5_reopen_same_path", self.scenario_d5_reopen_same_path),
        )
        for name, func in steps:
            try:
                func()
            except Exception as exc:  # 单个场景中断不影响其余场景执行
                self.errors.append(f"{name} 中断: {type(exc).__name__}: {exc}")
                self.scenarios.setdefault(name, {})["traceback"] = traceback.format_exc()
        result.update(
            {
                "finished_at": now_iso(),
                "checks": self.checks,
                "scenarios": self.scenarios,
                "errors": self.errors,
                "passed": bool(self.checks) and not self.errors and all(self.checks.values()),
                "precheck_info": self.precheck_info,
            }
        )
        return result


# ---------------------------------------------------------------------------
# 入口
# ---------------------------------------------------------------------------


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(
        description="花笺外部文件打开 / 单实例转发 / 冲突保护 / 草稿保留验收（仅定向消息，不触碰全局输入与用户库）"
    )
    parser.add_argument("--exe", required=True, help="花笺可执行文件绝对路径")
    parser.add_argument("--out", required=True, help="报告输出目录")
    args = parser.parse_args(argv)

    exe = Path(args.exe).expanduser().resolve()
    out_dir = Path(args.out).expanduser().resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    runner_obj = ConflictRunner(exe, out_dir)
    result = runner_obj.run()
    report_path = out_dir / "conflicts_report.json"
    report_path.write_text(json.dumps(result, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    if result.get("skipped"):
        print("[conflicts] 跳过：" + "；".join(result.get("problems", [])), file=sys.stderr)
        print(f"[conflicts] 报告：{report_path}", flush=True)
        return 3
    print(f"[conflicts] 报告：{report_path} 通过={result['passed']}", flush=True)
    for err in result.get("errors", []):
        print(f"[conflicts] 错误：{err}", file=sys.stderr)
    return 0 if result["passed"] else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
