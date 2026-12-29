# -*- coding: utf-8 -*-
"""
花笺验收工具 · 快记 / 钉屏组合场景（combo）
=============================================

用途（只写本脚本，不改产品代码）：
  启动主窗（隔离 k1 千条库）→ 向本进程宿主窗口定向投递 WM_HOTKEY 依次打开 10 张快记 →
  逐张输入超长中文文字（> 200 字，覆盖 RichEdit 长度上限回归）→ 等待自动保存并核对磁盘 →
  点击自绘「钉屏」按钮 → 验证磁贴可见且置顶 → 在 1 / 5 / 10 张时记录进程私有工作集、
  私有提交与句柄数并截图 → 关闭主窗后测 10 磁贴 → 关闭全部磁贴后按 --settle 秒静置采样，
  取托盘宿主进程的私有工作集与句柄数。

安全边界（必须遵守）：
  - 只操作本次启动的根 PID 及其后代 PID 的窗口；只向这些窗口定向 PostMessage / SendMessage；
  - 不调用 SendInput / keybd_event / SetCursorPos 等全局输入接口；
  - 不读写系统剪贴板；不读写用户真实数据（使用 --root 指定的已准备隔离 k1 样本根）；
  - 不结束其他实例；结束进程只针对本次启动的根进程（Job Object + 根句柄）。

用法：
  python qa/combo.py --exe <exe绝对路径> --root <已准备的隔离k1样本根> --out <输出路径> [--settle 120] [--count 30]
  python qa/combo.py --selftest        # 离线自检（不启动任何 GUI）

  --out：若以 .json 结尾，则作为汇总 JSON 文件，截图与 CSV 写到同目录 <stem>_shots/；
         否则作为输出目录（写入 summary.json、samples.csv、shots/）。

依赖：仅标准库 + 同目录 qa_win.py / runner.py / samples.py。
"""

from __future__ import annotations

import argparse
import csv
import ctypes
import ctypes.wintypes as wt
import json
import os
import statistics
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import qa_win  # noqa: E402
import runner  # noqa: E402
import samples  # noqa: E402

# ---------------------------------------------------------------------------
# 常量（与 src/host.rs、src/pad/ 约定一致）
# ---------------------------------------------------------------------------

WM_SETTEXT = 0x000C
WM_GETTEXT = 0x000D
WM_GETTEXTLENGTH = 0x000E
WM_CLOSE = 0x0010
WM_COMMAND = 0x0111
WM_HOTKEY = 0x0312
WM_LBUTTONDOWN = 0x0201
WM_LBUTTONUP = 0x0202
EN_CHANGE = 0x0300
MK_LBUTTON = 0x0001

HOST_CLASS = "FloralNativeHost"
MAIN_CLASS = "FloralNativeMainWindow"
PAD_CLASS = "FloralNativePad"
ID_TITLE = 101
ID_BODY = 102
HOTKEY_OPEN_NOTEPAD = 1

WS_EX_TOPMOST = 0x00000008
WS_EX_TOOLWINDOW = 0x00000080
GWL_EXSTYLE = -20

DEFAULT_TILE_COUNT = 10
# 固定保留的采样点（1/5/10 张）；--count 大于 10 时追加 count 张采样点
BASE_SAMPLE_AT = (1, 5, 10)
DEFAULT_SETTLE = 120.0

_u32 = ctypes.WinDLL("user32", use_last_error=True)
_u32.SendMessageW.argtypes = [wt.HWND, wt.UINT, wt.WPARAM, wt.LPARAM]
_u32.SendMessageW.restype = ctypes.c_ssize_t
_u32.PostMessageW.argtypes = [wt.HWND, wt.UINT, wt.WPARAM, wt.LPARAM]
_u32.PostMessageW.restype = wt.BOOL
_u32.GetDlgItem.argtypes = [wt.HWND, ctypes.c_int]
_u32.GetDlgItem.restype = wt.HWND
_u32.GetClientRect.argtypes = [wt.HWND, ctypes.POINTER(qa_win.RECT)]
_u32.GetClientRect.restype = wt.BOOL
_u32.IsWindow.argtypes = [wt.HWND]
_u32.IsWindow.restype = wt.BOOL
_u32.IsWindowVisible.argtypes = [wt.HWND]
_u32.IsWindowVisible.restype = wt.BOOL
_u32.GetDpiForWindow.argtypes = [wt.HWND]
_u32.GetDpiForWindow.restype = wt.UINT
_u32.GetWindowLongW.argtypes = [wt.HWND, ctypes.c_int]
_u32.GetWindowLongW.restype = wt.LONG
_u32.GetWindowTextLengthW.argtypes = [wt.HWND]
_u32.GetWindowTextLengthW.restype = ctypes.c_int
_u32.GetWindowTextW.argtypes = [wt.HWND, wt.LPWSTR, ctypes.c_int]
_u32.GetWindowTextW.restype = ctypes.c_int
_u32.GetClassNameW.argtypes = [wt.HWND, wt.LPWSTR, ctypes.c_int]
_u32.GetClassNameW.restype = ctypes.c_int
_u32.GetWindowThreadProcessId.argtypes = [wt.HWND, ctypes.POINTER(wt.DWORD)]
_u32.GetWindowThreadProcessId.restype = wt.DWORD


def wide(text: str) -> ctypes.Array:
    """Python 字符串 → 以 0 结尾的 UTF-16 缓冲。"""
    return ctypes.create_unicode_buffer(text)


def class_of(hwnd: int) -> str:
    buf = ctypes.create_unicode_buffer(256)
    _u32.GetClassNameW(hwnd, buf, 256)
    return buf.value


def title_of(hwnd: int) -> str:
    n = max(_u32.GetWindowTextLengthW(hwnd), 0)
    buf = ctypes.create_unicode_buffer(n + 2)
    _u32.GetWindowTextW(hwnd, buf, n + 1)
    return buf.value


def pid_of(hwnd: int) -> int:
    pid = wt.DWORD(0)
    _u32.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
    return int(pid.value)


def enum_top_windows(pid: int, cls: str | None = None, visible_only: bool = False) -> list[int]:
    """枚举指定 PID 的顶层窗口（只返回属于该 PID 的句柄）。"""
    out: list[int] = []

    def cb(hwnd, _lp):
        h = int(hwnd)
        if pid_of(h) == pid:
            if cls is None or class_of(h) == cls:
                if not visible_only or _u32.IsWindowVisible(h):
                    out.append(h)
        return True

    proc = ctypes.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)(cb)
    _u32.EnumWindows(proc, 0)
    return out


def wait_until(predicate, timeout: float, step: float = 0.05):
    """轮询等待条件成立，返回 (是否成立, 实际耗时秒)。"""
    start = time.perf_counter()
    while True:
        value = predicate()
        if value:
            return value, time.perf_counter() - start
        if time.perf_counter() - start >= timeout:
            return value, time.perf_counter() - start
        time.sleep(step)


# ---------------------------------------------------------------------------
# 快记窗口几何（与 src/pad/state.rs 的 layout() 保持一致）
# ---------------------------------------------------------------------------


def round_half_up(v: float) -> int:
    """模拟 Rust f32::round（四舍五入，.5 远离零）。"""
    return int(v + 0.5) if v >= 0 else -int(-v + 0.5)


def pad_layout(w: int, h: int, dpi: int, font_size: int = 14) -> dict:
    """按当前客户区尺寸与 DPI 计算自绘按钮中心坐标（物理像素）。"""
    s = dpi / 96.0
    p = lambda v: round_half_up(v * s)
    compact = w < p(330.0)
    btn = p(24.0 if compact else 28.0)
    inset = p(8.0 if compact else 16.0)
    gap = p(2.0 if compact else 7.0)
    y = (p(15.0) + p(43.0)) // 2
    return {
        name: (w - inset - i * (btn + gap) - (btn + 1) // 2, y)
        for i, name in enumerate(("close", "pin", "topmost", "clear"))
    }


def click(hwnd: int, x: int, y: int) -> None:
    """向指定窗口定向发送一次左键按下 + 抬起（客户区坐标，不走全局输入）。"""
    lp = ((y & 0xFFFF) << 16) | (x & 0xFFFF)
    _u32.SendMessageW(hwnd, WM_LBUTTONDOWN, MK_LBUTTON, lp)
    _u32.SendMessageW(hwnd, WM_LBUTTONUP, 0, lp)


# ---------------------------------------------------------------------------
# 文本与磁盘核对
# ---------------------------------------------------------------------------


def make_texts(index: int, tag: str) -> tuple[str, str]:
    """生成第 index 张快记的标题与正文（正文 > 200 字，含中英文与两行）。"""
    title = f"验收快记{index:02d}-{tag}"
    line1 = f"第{index}张快记自动验收文本-{tag}-" + ("花笺纸色工具窗，输入保存钉屏。" * 14)
    line2 = f"line2-{index}-abcdefghijklmnopqrstuvwxyz-0123456789"
    return title, line1 + "\r\n" + line2


def normalize_newlines(text: str) -> str:
    return text.replace("\r\n", "\n").replace("\r", "\n")


def read_note_by_title(data_dir: Path, title: str) -> dict | None:
    """在隔离库 metadata.json 中按标题找到笔记并读取正文文件。"""
    meta_path = data_dir / "metadata.json"
    try:
        meta = json.loads(meta_path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    for item in meta.get("notes", []):
        if item.get("title") == title:
            notes_dir = data_dir / "notes"
            cat = item.get("category") or ""
            path = (notes_dir / cat / item["fileName"]) if cat else (notes_dir / item["fileName"])
            content = None
            try:
                content = path.read_text(encoding="utf-8")
            except OSError:
                pass
            return {"meta": item, "path": str(path), "content": content}
    return None


# ---------------------------------------------------------------------------
# 采样与截图
# ---------------------------------------------------------------------------


def mem_sample(pid: int, procs: dict) -> dict:
    """读取指定 PID 的内存 / 句柄（qa_win.query_process 封装）。"""
    threads = procs.get(pid, {}).get("threads")
    info = qa_win.query_process(pid, threads=threads)
    if not info:
        return {"pid": pid, "ok": False}
    return {
        "pid": pid,
        "ok": True,
        "private_ws_mib": round(info["private_ws_mib"], 3),
        "private_commit_mib": round(info["private_commit_mib"], 3),
        "working_set_mib": round(info["working_set_mib"], 3),
        "handles": info["handles"],
        "threads": threads,
        "cpu_seconds": round(info["cpu_seconds"], 3) if info["cpu_seconds"] is not None else None,
    }


def capture_visible(pid: int, shots_dir: Path, tag: str) -> list[dict]:
    """对本次进程的全部可见顶层窗口截图，返回清单。"""
    qa_win.enable_dpi_awareness()
    shots_dir.mkdir(parents=True, exist_ok=True)
    windows = qa_win.list_windows(pid, include_hidden=False)
    results: list[dict] = []
    for idx, info in enumerate(windows):
        if not info["visible"]:
            continue
        name = f"{tag}_{idx:02d}_{info['hwnd_hex']}_{info['class']}.png"
        res = qa_win.capture_window(info["hwnd"], shots_dir / name)
        results.append(
            {
                "ok": bool(res.get("ok")),
                "path": res.get("path"),
                "class": info["class"],
                "hwnd": info["hwnd_hex"],
                "title": info["title"],
                "rect": info["rect"],
                "topmost": info["topmost"],
                "toolwindow": info["toolwindow"],
                "error": res.get("error"),
            }
        )
    return results


# ---------------------------------------------------------------------------
# 主流程
# ---------------------------------------------------------------------------


class ComboRunner:
    def __init__(self, exe: Path, root: Path, out_dir: Path, settle: float, count: int = DEFAULT_TILE_COUNT):
        self.exe = exe.resolve()
        self.root = root.resolve()
        self.out_dir = out_dir.resolve()
        self.settle = float(settle)
        if count < 1:
            raise ValueError("--count 必须 >= 1")
        self.count = int(count)
        # 保留 1/5/10 采样点，并追加 count 采样点（去重、不超过 count）
        self.sample_at = tuple(sorted({i for i in (*BASE_SAMPLE_AT, self.count) if i <= self.count}))
        self.shots = self.out_dir / "shots"
        self.proc = None
        self.job = None
        self.pid = 0
        self.host = 0
        self.main = 0
        self.tiles: list[dict] = []  # 每张快记：hwnd、标题、正文、编号、各阶段结果
        self.samples_rows: list[dict] = []
        self.mem: dict[str, dict] = {}
        self.errors: list[str] = []
        self.checks: dict[str, bool] = {}
        self.tag = time.strftime("%H%M%S")

    # -- 环境与启动 --------------------------------------------------------

    def check_root(self) -> list[str]:
        """确认 --root 是已准备的隔离 k1 样本根（不自动重建，避免误删用户数据）。"""
        problems: list[str] = []
        if not self.exe.exists():
            problems.append(f"可执行文件不存在: {self.exe}")
        cfg = self.root / "config" / "config.json"
        meta = self.root / "data" / "metadata.json"
        if not cfg.exists():
            problems.append(f"缺少隔离配置: {cfg}（请先用 qa_cli.py prepare --library k1 准备 --root）")
        if not meta.exists():
            problems.append(f"缺少隔离库索引: {meta}")
        else:
            try:
                count = len(json.loads(meta.read_text(encoding="utf-8")).get("notes", []))
                if count < 900:
                    problems.append(f"隔离库笔记数 {count} 不足千条，不是 k1 样本根")
            except (OSError, ValueError) as exc:
                problems.append(f"读取 metadata.json 失败: {exc}")
        running = qa_win.find_processes(str(self.exe))
        if running:
            problems.append(f"已有同名实例在运行（PID {running}），单实例机制会干扰本次验收，已中止")
        return problems

    def env(self) -> dict:
        """构造隔离环境变量（不触碰真实配置与数据目录）。"""
        cfg_dir = self.root / "config"
        data_dir = self.root / "data"
        web_dir = self.root / "webview2"
        vars_ = samples.isolated_env_vars(cfg_dir, data_dir, web_dir)
        problems = samples.verify_isolation(vars_, self.root)
        if problems:
            raise RuntimeError("隔离自检失败: " + "; ".join(problems))
        return runner.build_env(vars_)

    def start(self) -> None:
        qa_win.enable_dpi_awareness()
        self.job = qa_win.JobObject(kill_on_close=True)
        # 不带 --silent：启动即创建主窗（千条库）
        self.proc = runner.launch(self.exe, [], self.env(), cwd=self.root, job=self.job)
        self.pid = self.proc.pid
        print(f"[combo] 已启动 pid={self.pid} exe={self.exe.name}", flush=True)

        # 等待宿主窗口与主窗出现
        host, _ = wait_until(
            lambda: (enum_top_windows(self.pid, HOST_CLASS) or [0])[0], 20.0
        )
        if not host:
            raise RuntimeError("宿主窗口未出现（启动失败或单实例被占用）")
        self.host = int(host)
        main, elapsed = wait_until(
            lambda: (enum_top_windows(self.pid, MAIN_CLASS, visible_only=True) or [0])[0], 30.0
        )
        if not main:
            raise RuntimeError("主窗未出现")
        self.main = int(main)
        print(f"[combo] 宿主={self.host:#x} 主窗={self.main:#x} 就绪耗时={elapsed:.2f}s", flush=True)
        # 给主窗一点时间完成首篇装载
        time.sleep(2.0)

    def stop(self) -> None:
        """结束本次启动的进程树（Job + 根句柄）。"""
        try:
            if self.proc is not None:
                runner.kill_job(self.job, self.proc)
        except Exception as exc:  # 清理失败只记录
            self.errors.append(f"清理进程失败: {exc}")

    # -- 单张快记 ----------------------------------------------------------

    def open_one_pad(self, index: int) -> dict:
        """定向 WM_HOTKEY 打开一张快记，输入文字、保存、钉屏，返回记录。"""
        before = set(enum_top_windows(self.pid, PAD_CLASS))
        ok = _u32.PostMessageW(self.host, WM_HOTKEY, HOTKEY_OPEN_NOTEPAD, 0)
        if not ok:
            raise RuntimeError("PostMessage WM_HOTKEY 失败")
        found, elapsed = wait_until(
            lambda: [h for h in enum_top_windows(self.pid, PAD_CLASS) if h not in before],
            8.0,
        )
        if not found:
            raise RuntimeError(f"第 {index} 张快记未出现（WM_HOTKEY 未创建窗口）")
        hwnd = int(found[0])
        rec = {
            "index": index,
            "hwnd": hwnd,
            "hwnd_hex": f"{hwnd:#x}",
            "open_latency_s": round(elapsed, 3),
        }
        title, content = make_texts(index, self.tag)
        rec["title"] = title

        # 1. 写入标题与正文（WM_SETTEXT 跨进程由系统封送；随后补发 EN_CHANGE 模拟输入通知）
        title_edit = _u32.GetDlgItem(hwnd, ID_TITLE)
        body_edit = _u32.GetDlgItem(hwnd, ID_BODY)
        rec["title_edit"] = int(title_edit or 0)
        rec["body_edit"] = int(body_edit or 0)
        if not title_edit or not body_edit:
            raise RuntimeError(f"第 {index} 张快记缺少子控件 title={title_edit} body={body_edit}")
        _u32.SendMessageW(title_edit, WM_SETTEXT, 0, ctypes.cast(wide(title), ctypes.c_void_p).value)
        _u32.SendMessageW(body_edit, WM_SETTEXT, 0, ctypes.cast(wide(content), ctypes.c_void_p).value)
        _u32.PostMessageW(hwnd, WM_COMMAND, (EN_CHANGE << 16) | ID_TITLE, title_edit)
        _u32.PostMessageW(hwnd, WM_COMMAND, (EN_CHANGE << 16) | ID_BODY, body_edit)

        # 2. 校验正文没有被 RichEdit 长度上限截断（读回控件文本）
        n = _u32.SendMessageW(body_edit, WM_GETTEXTLENGTH, 0, 0)
        rec["body_len_in_control"] = int(n)
        rec["body_len_expected"] = len(content)
        self.checks.setdefault("body_not_truncated", True)
        if int(n) < len(content):
            self.checks["body_not_truncated"] = False
            self.errors.append(
                f"第 {index} 张快记正文被截断：控件长度 {n} < 期望 {len(content)}"
            )

        # 3. 等待 900ms 自动保存写入磁盘
        data_dir = self.root / "data"
        deadline = time.perf_counter() + 3.0
        saved = None
        while time.perf_counter() < deadline:
            saved = read_note_by_title(data_dir, title)
            if saved and saved.get("content") is not None:
                break
            time.sleep(0.1)
        autosave_ok = bool(saved and saved.get("content") is not None)
        rec["autosave_ok"] = autosave_ok
        self.checks.setdefault("autosave_all", True)
        if not autosave_ok:
            self.checks["autosave_all"] = False
            self.errors.append(f"第 {index} 张快记自动保存未落盘")

        # 4. 核对磁盘正文与输入一致（换行归一化后比较）
        disk_content = saved.get("content") if saved else None
        content_ok = disk_content is not None and normalize_newlines(disk_content) == normalize_newlines(content)
        rec["content_matches"] = content_ok
        self.checks.setdefault("content_all", True)
        if not content_ok:
            self.checks["content_all"] = False
            self.errors.append(
                f"第 {index} 张快记磁盘正文与输入不一致：disk_len={len(disk_content or '')} exp_len={len(content)}"
            )

        # 5. 点击自绘「钉屏」按钮（图钉），同窗切换为磁贴
        rc = qa_win.RECT()
        _u32.GetClientRect(hwnd, ctypes.byref(rc))
        dpi = int(_u32.GetDpiForWindow(hwnd) or 96)
        geo = pad_layout(rc.right - rc.left, rc.bottom - rc.top, dpi)
        click(hwnd, *geo["pin"])
        time.sleep(0.4)

        # 6. 验证磁贴：窗口仍可见、置顶 + 工具窗、编辑子控件已隐藏、标题变为磁贴标题
        ex = _u32.GetWindowLongW(hwnd, GWL_EXSTYLE)
        visible = bool(_u32.IsWindowVisible(hwnd))
        topmost = bool(ex & WS_EX_TOPMOST)
        toolwindow = bool(ex & WS_EX_TOOLWINDOW)
        edits_hidden = not bool(_u32.IsWindowVisible(body_edit)) and not bool(_u32.IsWindowVisible(title_edit))
        rec.update(
            {
                "tile_visible": visible,
                "tile_topmost": topmost,
                "tile_toolwindow": toolwindow,
                "edits_hidden_in_tile": edits_hidden,
                "window_title": title_of(hwnd),
            }
        )
        self.checks.setdefault("tiles_visible", True)
        if not (visible and topmost and toolwindow and edits_hidden):
            self.checks["tiles_visible"] = False
            self.errors.append(
                f"第 {index} 张磁贴状态异常 visible={visible} topmost={topmost} tool={toolwindow} edits_hidden={edits_hidden}"
            )
        return rec

    # -- 各阶段采样 --------------------------------------------------------

    def sample_stage(self, name: str, tag: str) -> dict:
        procs = qa_win.list_processes()
        mem = mem_sample(self.pid, procs)
        pads = [t for t in self.tiles if _u32.IsWindow(t["hwnd"])]
        shots = capture_visible(self.pid, self.shots, tag)
        row = {
            "stage": name,
            "t": round(time.time(), 3),
            "pad_count": len(pads),
            "private_ws_mib": mem.get("private_ws_mib"),
            "private_commit_mib": mem.get("private_commit_mib"),
            "handles": mem.get("handles"),
            "threads": mem.get("threads"),
            "shot_count": sum(1 for s in shots if s["ok"]),
        }
        self.mem[name] = {"mem": mem, "shots": shots, "pads": [t["hwnd_hex"] for t in pads]}
        self.samples_rows.append(row)
        print(
            f"[combo] {name}: pads={len(pads)} 私有工作集={mem.get('private_ws_mib')} MiB "
            f"提交={mem.get('private_commit_mib')} MiB 句柄={mem.get('handles')} 截图={row['shot_count']}",
            flush=True,
        )
        return row

    def close_main(self) -> bool:
        """关闭主窗（WM_CLOSE），等待其销毁。"""
        if not _u32.IsWindow(self.main):
            return True
        _u32.PostMessageW(self.main, WM_CLOSE, 0, 0)
        gone, elapsed = wait_until(lambda: not _u32.IsWindow(self.main), 10.0)
        print(f"[combo] 主窗关闭 {'完成' if gone else '超时'} 耗时={elapsed:.2f}s", flush=True)
        if not gone:
            self.errors.append("主窗 WM_CLOSE 后未销毁")
        return bool(gone)

    def close_tiles(self) -> int:
        """关闭全部磁贴（WM_CLOSE），返回仍未销毁的数量。"""
        remaining = []
        for t in self.tiles:
            hwnd = t["hwnd"]
            if _u32.IsWindow(hwnd):
                _u32.PostMessageW(hwnd, WM_CLOSE, 0, 0)
        for t in self.tiles:
            hwnd = t["hwnd"]
            if _u32.IsWindow(hwnd):
                gone, _ = wait_until(lambda h=hwnd: not _u32.IsWindow(h), 4.0)
                if not gone:
                    remaining.append(hwnd)
        print(f"[combo] 磁贴关闭后残留 {len(remaining)} 个", flush=True)
        if remaining:
            self.errors.append(f"磁贴关闭后仍残留 {len(remaining)} 个窗口")
        return len(remaining)

    def settle_and_measure(self) -> dict:
        """静置 --settle 秒，每秒采样托盘宿主进程，返回汇总统计。"""
        rows: list[dict] = []
        start = time.perf_counter()
        while True:
            procs = qa_win.list_processes()
            mem = mem_sample(self.pid, procs)
            elapsed = time.perf_counter() - start
            rows.append(
                {
                    "elapsed_s": round(elapsed, 2),
                    "private_ws_mib": mem.get("private_ws_mib"),
                    "private_commit_mib": mem.get("private_commit_mib"),
                    "handles": mem.get("handles"),
                    "threads": mem.get("threads"),
                }
            )
            if elapsed >= self.settle:
                break
            time.sleep(1.0)

        ws = [r["private_ws_mib"] for r in rows if r["private_ws_mib"] is not None]
        hs = [r["handles"] for r in rows if r["handles"] is not None]
        last = rows[-1]
        summary = {
            "duration_s": round(time.perf_counter() - start, 2),
            "samples": len(rows),
            "final": last,
            "private_ws_mib": {
                "first": ws[0] if ws else None,
                "median": round(statistics.median(ws), 3) if ws else None,
                "min": min(ws) if ws else None,
                "max": max(ws) if ws else None,
                "last": ws[-1] if ws else None,
            },
            "handles": {
                "first": hs[0] if hs else None,
                "median": statistics.median(hs) if hs else None,
                "min": min(hs) if hs else None,
                "max": max(hs) if hs else None,
                "last": hs[-1] if hs else None,
            },
            "host_alive": bool(self.host and _u32.IsWindow(self.host)),
            "pads_alive": sum(1 for t in self.tiles if _u32.IsWindow(t["hwnd"])),
            "main_alive": bool(self.main and _u32.IsWindow(self.main)),
            "series": rows,
        }
        print(
            f"[combo] 静置 {summary['duration_s']}s：托盘私有工作集 中位={summary['private_ws_mib']['median']} MiB "
            f"末值={summary['private_ws_mib']['last']} MiB 句柄 中位={summary['handles']['median']} "
            f"末值={summary['handles']['last']} 宿主存活={summary['host_alive']}",
            flush=True,
        )
        return summary

    # -- 总流程 ------------------------------------------------------------

    def run(self) -> dict:
        result: dict = {
            "exe": str(self.exe),
            "root": str(self.root),
            "out_dir": str(self.out_dir),
            "settle_s": self.settle,
            "count": self.count,
            "started_at": time.strftime("%Y-%m-%dT%H:%M:%S"),
        }
        problems = self.check_root()
        if problems:
            result["skipped"] = True
            result["problems"] = problems
            return result

        self.out_dir.mkdir(parents=True, exist_ok=True)
        try:
            self.start()
            self.sample_stage("baseline_main", "00_baseline")
            for i in range(1, self.count + 1):
                rec = self.open_one_pad(i)
                self.tiles.append(rec)
                print(
                    f"[combo] 快记 {i}/{self.count} hwnd={rec['hwnd_hex']} 打开={rec['open_latency_s']}s "
                    f"自动保存={rec['autosave_ok']} 内容一致={rec['content_matches']} 磁贴可见={rec['tile_visible']}",
                    flush=True,
                )
                if i in self.sample_at:
                    self.sample_stage(f"pads_{i}", f"{i:02d}_pads")

            # 关闭主窗，只剩 count 张磁贴
            self.close_main()
            time.sleep(1.0)
            self.sample_stage(
                f"tiles_{self.count}_after_main_closed", f"{self.count + 1:02d}_tiles_after_main"
            )

            # 关闭全部磁贴，进入托盘静置
            self.close_tiles()
            time.sleep(1.0)
            self.sample_stage("tray_after_tiles_closed", f"{self.count + 2:02d}_tray")
            result["settle"] = self.settle_and_measure()
        except Exception as exc:  # 记录失败并继续写结果
            self.errors.append(f"运行中断: {type(exc).__name__}: {exc}")
            import traceback

            result["traceback"] = traceback.format_exc()
        finally:
            self.stop()

        result.update(
            {
                "pid": self.pid,
                "tag": self.tag,
                "tiles": self.tiles,
                "memory": self.mem,
                "stages": self.samples_rows,
                "checks": self.checks,
                "errors": self.errors,
                "passed": not self.errors,
                "finished_at": time.strftime("%Y-%m-%dT%H:%M:%S"),
            }
        )
        return result

    def write_outputs(self, result: dict) -> Path:
        self.out_dir.mkdir(parents=True, exist_ok=True)
        summary_path = self.out_dir / "summary.json"
        summary_path.write_text(json.dumps(result, ensure_ascii=False, indent=2), encoding="utf-8")
        if self.samples_rows:
            csv_path = self.out_dir / "samples.csv"
            fields = [
                "stage",
                "t",
                "pad_count",
                "private_ws_mib",
                "private_commit_mib",
                "handles",
                "threads",
                "shot_count",
            ]
            with csv_path.open("w", encoding="utf-8", newline="") as fp:
                writer = csv.DictWriter(fp, fieldnames=fields)
                writer.writeheader()
                for row in self.samples_rows:
                    writer.writerow({k: row.get(k) for k in fields})
        return summary_path


# ---------------------------------------------------------------------------
# 离线自检（不启动任何 GUI）
# ---------------------------------------------------------------------------


def selftest() -> int:
    """纯函数自检：布局几何、文本生成、换行归一化、参数解析。"""
    failures = 0

    def check(name: str, cond: bool, detail: str = "") -> None:
        nonlocal failures
        print(f"[selftest] {'PASS' if cond else 'FAIL'} {name} {detail}")
        if not cond:
            failures += 1

    # 1. 布局几何：96 DPI 260x260
    geo = pad_layout(260, 260, 96)
    check("layout_96_pin", geo["pin"] == (214, 29), f"pin={geo['pin']}")
    check("layout_96_topmost", geo["topmost"] == (188, 29), f"topmost={geo['topmost']}")
    check("layout_96_clear", geo["clear"] == (162, 29), f"clear={geo['clear']}")
    check("layout_96_close", geo["close"] == (240, 29), f"close={geo['close']}")
    # 144 DPI 下分别核对紧凑与常规顶栏。
    geo2 = pad_layout(390, 390, 144)
    check("layout_144_pin", geo2["pin"] == (321, 44), f"pin={geo2['pin']}")
    check("layout_144_topmost", geo2["topmost"] == (282, 44), f"topmost={geo2['topmost']}")
    check("layout_144_clear", geo2["clear"] == (243, 44), f"clear={geo2['clear']}")
    wide = pad_layout(540, 600, 144)
    check("layout_144_wide", wide["clear"] == (336, 44), f"clear={wide['clear']}")

    # 3. 文本生成：正文长度 > 200 且含换行
    title, content = make_texts(1, "000000")
    check("text_len_over_200", len(content) > 200, f"len={len(content)}")
    check("text_has_two_lines", "\r\n" in content)
    check("text_title_unique", title != make_texts(2, "000000")[0])

    # 4. 换行归一化
    check("normalize_crlf", normalize_newlines("a\r\nb\rc\n") == "a\nb\nc\n")

    # 5. 参数解析：--out 为 .json 时推导目录
    out_json = Path("C:/tmp/demo.json")
    out_dir = resolve_out_dir(out_json)
    check("out_json_to_dir", out_dir.name == "demo_shots", f"dir={out_dir}")
    out_plain = Path("C:/tmp/demo_out")
    check("out_dir_kept", resolve_out_dir(out_plain) == out_plain.resolve())

    # 6. 常量与产品约定一致
    check("consts", WM_HOTKEY == 0x0312 and EN_CHANGE == 0x0300 and HOTKEY_OPEN_NOTEPAD == 1)

    # 7. 写输出自检：临时目录写出 summary.json 与 samples.csv
    import tempfile

    with tempfile.TemporaryDirectory() as tmp:
        r = ComboRunner(Path(sys.executable), Path(tmp), Path(tmp) / "out", 0.0)
        r.samples_rows.append(
            {
                "stage": "s",
                "t": 1.0,
                "pad_count": 1,
                "private_ws_mib": 10.0,
                "private_commit_mib": 20.0,
                "handles": 100,
                "threads": 5,
                "shot_count": 1,
            }
        )
        path = r.write_outputs({"passed": True})
        check("write_summary", path.exists() and json.loads(path.read_text(encoding="utf-8"))["passed"] is True)
        check("write_csv", (Path(tmp) / "out" / "samples.csv").exists())

    print(f"[selftest] 完成，失败 {failures} 项")
    return 0 if failures == 0 else 1


# ---------------------------------------------------------------------------
# 入口
# ---------------------------------------------------------------------------


def resolve_out_dir(out: Path) -> Path:
    """--out 以 .json 结尾时视为汇总文件，返回 <stem>_shots 目录；否则原样作为目录。"""
    out = Path(out)
    if out.suffix.lower() == ".json":
        return out.resolve().parent / (out.stem + "_shots")
    return out.resolve()


def parse_args(argv: list[str]) -> argparse.Namespace:
    p = argparse.ArgumentParser(description="花笺快记 / 钉屏组合验收（只操作本进程窗口与定向消息）")
    p.add_argument("--exe", help="花笺可执行文件绝对路径")
    p.add_argument("--root", help="已准备的隔离 k1 样本根目录")
    p.add_argument("--out", help="输出路径（目录，或 .json 汇总文件）")
    p.add_argument("--settle", type=float, default=DEFAULT_SETTLE, help="关闭磁贴后静置秒数（默认 120）")
    p.add_argument("--count", type=int, default=DEFAULT_TILE_COUNT, help="快记/磁贴张数（默认 10，可传 30）")
    p.add_argument("--selftest", action="store_true", help="离线自检（不启动 GUI）")
    return p.parse_args(argv)


def main(argv: list[str]) -> int:
    args = parse_args(argv)
    if args.selftest:
        return selftest()
    if not args.exe or not args.root or not args.out:
        print("必须提供 --exe、--root、--out（或使用 --selftest）", file=sys.stderr)
        return 2
    exe = Path(args.exe).resolve()
    root = Path(args.root).resolve()
    out_dir = resolve_out_dir(Path(args.out))
    if args.count < 1:
        print("--count 必须 >= 1", file=sys.stderr)
        return 2
    runner_obj = ComboRunner(exe, root, out_dir, args.settle, args.count)
    result = runner_obj.run()
    summary_path = runner_obj.write_outputs(result)
    if result.get("skipped"):
        print("[combo] 跳过：" + "；".join(result.get("problems", [])), file=sys.stderr)
        return 3
    print(f"[combo] 结果写入 {summary_path} 通过={result.get('passed')}", flush=True)
    if result.get("errors"):
        for err in result["errors"]:
            print(f"[combo] 错误: {err}", file=sys.stderr)
    return 0 if result.get("passed") else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
