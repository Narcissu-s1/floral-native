# -*- coding: utf-8 -*-
"""
花笺验收工具 · 快记冷/热打开延迟（latency）
============================================

复用 qa/combo.py 的窗口枚举、等待与隔离启动逻辑，只向本次启动进程的宿主窗口定向投递
WM_HOTKEY，向快记窗口定向发送 WM_CHAR / WM_GETTEXT，不触碰全局键鼠、剪贴板或其他实例。

测量两类延迟（各 --count 次，默认 30）：
  - 冷：每次独立启动 `--silent` 进程，宿主窗口就绪后首次 WM_HOTKEY 打开快记；
  - 热：同一托盘进程内重复「打开快记 → 定向输入首字 → 关闭快记」。
每次记录：
  - open_ms：投递 WM_HOTKEY 起，到快记窗口出现且正文 RichEdit（RICHEDIT50W）可见、
    可响应 WM_NULL 为止；
  - char_ms：向正文定向 WM_CHAR 投递首字（「花」）起，到 WM_GETTEXT 回读包含该字且
    InvalidateRect + UpdateWindow 同步重绘后 GetUpdateRect 为空（重绘完成）为止；
  - 首窗内存：首次打开快记后根进程的私有工作集 / 私有提交 / 句柄数。

用法：
  python qa/latency.py --exe <exe绝对路径> --out <结果.json> [--count 30]
  python qa/latency.py --selftest

隔离：在 --out 同目录建立 `latency_iso_root`（qa/samples.prepare_run_root 合成空库），
所有进程注入隔离环境变量；结束只针对本次启动的根进程 / Job 对象。
"""

from __future__ import annotations

import argparse
import ctypes
import ctypes.wintypes as wt
import json
import math
import statistics
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import combo  # noqa: E402
import qa_win  # noqa: E402
import runner  # noqa: E402
import samples  # noqa: E402

WM_NULL = 0x0000
WM_CHAR = 0x0102
WM_GETTEXT = 0x000D
WM_GETTEXTLENGTH = 0x000E
WM_CLOSE = 0x0010
WM_HOTKEY = 0x0312
SMTO_ABORTIFHUNG = 0x0002
FIRST_CHAR = 0x82B1  # 「花」

_u32 = ctypes.WinDLL("user32", use_last_error=True)
_u32.SendMessageTimeoutW.argtypes = [
    wt.HWND, wt.UINT, wt.WPARAM, wt.LPARAM, wt.UINT, wt.UINT, ctypes.POINTER(ctypes.c_size_t),
]
_u32.SendMessageTimeoutW.restype = ctypes.c_ssize_t
_u32.UpdateWindow.argtypes = [wt.HWND]
_u32.UpdateWindow.restype = wt.BOOL
_u32.InvalidateRect.argtypes = [wt.HWND, ctypes.c_void_p, wt.BOOL]
_u32.InvalidateRect.restype = wt.BOOL
_u32.GetUpdateRect.argtypes = [wt.HWND, ctypes.POINTER(qa_win.RECT), wt.BOOL]
_u32.GetUpdateRect.restype = wt.BOOL


def send_timeout(hwnd: int, msg: int, wp: int = 0, lp: int = 0, timeout_ms: int = 500) -> tuple[bool, int]:
    """带超时的 SendMessage，返回 (是否成功, 返回值)。"""
    result = ctypes.c_size_t(0)
    ok = _u32.SendMessageTimeoutW(hwnd, msg, wp, lp, SMTO_ABORTIFHUNG, timeout_ms, ctypes.byref(result))
    return bool(ok), int(result.value)


def read_control_text(control: int) -> str:
    """WM_GETTEXT 读取子控件文本。"""
    n = send_timeout(control, WM_GETTEXTLENGTH)[1]
    if n <= 0:
        return ""
    buf = ctypes.create_unicode_buffer(n + 2)
    ok, _ = send_timeout(control, WM_GETTEXT, n + 1, ctypes.cast(buf, ctypes.c_void_p).value)
    return buf.value if ok else ""


def percentile(values: list[float], p: float) -> float | None:
    """最近秩法百分位（P95 = ceil(0.95*n)-1 位）。"""
    if not values:
        return None
    ordered = sorted(values)
    idx = max(0, min(len(ordered) - 1, math.ceil(p * len(ordered)) - 1))
    return ordered[idx]


def stats(values: list[float]) -> dict:
    if not values:
        return {"n": 0}
    return {
        "n": len(values),
        "min": round(min(values), 2),
        "p50": round(percentile(values, 0.50), 2),
        "p95": round(percentile(values, 0.95), 2),
        "max": round(max(values), 2),
        "mean": round(statistics.fmean(values), 2),
    }


def find_new_pad(before: set[int], pid: int, timeout: float) -> int:
    """等待本次 PID 出现新的快记窗口。"""
    found, _ = combo.wait_until(
        lambda: [h for h in combo.enum_top_windows(pid, combo.PAD_CLASS) if h not in before],
        timeout,
        step=0.005,
    )
    return int(found[0]) if found else 0


def wait_pad_ready(hwnd: int, timeout: float = 5.0) -> tuple[bool, int]:
    """等待快记正文 RichEdit 可用：窗口可见、子控件存在且可见、类名 RICHEDIT50W、响应 WM_NULL。"""
    deadline = time.perf_counter() + timeout
    body = 0
    while time.perf_counter() < deadline:
        if hwnd and _u32.IsWindow(hwnd) and _u32.IsWindowVisible(hwnd):
            if not body:
                body = int(_u32.GetDlgItem(hwnd, combo.ID_BODY) or 0)
            if body and _u32.IsWindowVisible(body) and combo.class_of(body) == "RICHEDIT50W":
                ok, _ = send_timeout(body, WM_NULL, timeout_ms=200)
                if ok:
                    return True, body
        time.sleep(0.002)
    return False, body


def type_first_char(hwnd: int, body: int, timeout: float = 2.0) -> float | None:
    """定向 WM_CHAR 首字并等待回读 + 重绘完成，返回耗时（毫秒）。"""
    t0 = time.perf_counter()
    ok, _ = send_timeout(body, WM_CHAR, FIRST_CHAR, 0, timeout_ms=500)
    if not ok:
        return None
    expected = chr(FIRST_CHAR)
    deadline = t0 + timeout
    while time.perf_counter() < deadline:
        text = read_control_text(body)
        if expected in text:
            # 强制一次同步重绘，并确认更新区域已清空
            _u32.InvalidateRect(hwnd, None, False)
            _u32.UpdateWindow(hwnd)
            rc = qa_win.RECT()
            if not _u32.GetUpdateRect(hwnd, ctypes.byref(rc), False):
                return (time.perf_counter() - t0) * 1000.0
        time.sleep(0.001)
    return None


class LatencyRunner:
    def __init__(self, exe: Path, out: Path, count: int):
        self.exe = exe.resolve()
        self.out = out.resolve()
        self.count = count
        self.iso_root = self.out.parent / "latency_iso_root"
        self.env_vars: dict[str, str] = {}
        self.env: dict[str, str] = {}
        self.errors: list[str] = []

    def prepare(self) -> None:
        if not self.exe.exists():
            raise RuntimeError(f"可执行文件不存在: {self.exe}")
        running = qa_win.find_processes(str(self.exe))
        if running:
            raise RuntimeError(f"已有同名实例在运行（PID {running}），单实例机制会干扰测量，已中止")
        samples.prepare_run_root(self.iso_root, "empty", force_samples=False)
        self.env_vars = samples.isolated_env_vars(
            self.iso_root / "config", self.iso_root / "data", self.iso_root / "webview2"
        )
        problems = samples.verify_isolation(self.env_vars, self.iso_root)
        if problems:
            raise RuntimeError("隔离自检失败: " + "; ".join(problems))
        self.env = runner.build_env(self.env_vars)

    def launch_silent(self) -> tuple:
        job = qa_win.JobObject(kill_on_close=True)
        proc = runner.launch(self.exe, ["--silent"], self.env, cwd=self.iso_root, job=job)
        return proc, job

    def wait_host(self, pid: int, timeout: float = 20.0) -> int:
        host, _ = combo.wait_until(
            lambda: (combo.enum_top_windows(pid, combo.HOST_CLASS) or [0])[0], timeout, step=0.005
        )
        if not host:
            return 0
        send_timeout(int(host), WM_NULL, timeout_ms=500)
        return int(host)

    def memory_of(self, pid: int) -> dict:
        procs = qa_win.list_processes()
        return combo.mem_sample(pid, procs)

    # -- 冷：每次独立 --silent 进程 -----------------------------------------

    def measure_cold(self) -> dict:
        open_ms: list[float] = []
        char_ms: list[float] = []
        open_to_char_ms: list[float] = []
        ready_s: list[float] = []
        memory_first: list[dict] = []
        failures = 0
        for i in range(self.count):
            proc, job = self.launch_silent()
            try:
                t_launch = time.perf_counter()
                host = self.wait_host(proc.pid)
                if not host:
                    failures += 1
                    self.errors.append(f"冷 {i + 1}: 宿主窗口未出现")
                    continue
                ready = time.perf_counter() - t_launch
                ready_s.append(ready)

                before = set(combo.enum_top_windows(proc.pid, combo.PAD_CLASS))
                t0 = time.perf_counter()
                _u32.PostMessageW(host, WM_HOTKEY, combo.HOTKEY_OPEN_NOTEPAD, 0)
                hwnd = find_new_pad(before, proc.pid, 8.0)
                ok, body = wait_pad_ready(hwnd)
                t_open = (time.perf_counter() - t0) * 1000.0
                if not ok:
                    failures += 1
                    self.errors.append(f"冷 {i + 1}: 快记或 RichEdit 未就绪")
                    continue
                open_ms.append(t_open)
                t_char = type_first_char(hwnd, body)
                if t_char is None:
                    failures += 1
                    self.errors.append(f"冷 {i + 1}: 首字未回读或未完成重绘")
                else:
                    char_ms.append(t_char)
                    open_to_char_ms.append((time.perf_counter() - t0) * 1000.0)
                # 首窗内存放在首字重绘完成之后采样，避免把输入与重绘成本算进打开延迟
                mem = self.memory_of(proc.pid)
                if i == 0:
                    memory_first.append({"run": 1, "after_first_char": mem})
                print(f"[latency] 冷 {i + 1}/{self.count} 就绪={ready:.2f}s 打开={t_open:.1f}ms 首字={t_char}ms 私有工作集={mem.get('private_ws_mib')}MiB", flush=True)
            finally:
                runner.kill_job(job, proc)
                # 等待进程彻底退出，释放单实例互斥体
                combo.wait_until(lambda: not qa_win.find_processes(str(self.exe)), 5.0)
        return {
            "ready_s": stats(ready_s),
            "open_ms": stats(open_ms),
            "char_ms": stats(char_ms),
            "open_to_char_ms": stats(open_to_char_ms),
            "first_window_memory": memory_first,
            "failures": failures,
            "series": {"open_ms": open_ms, "char_ms": char_ms, "open_to_char_ms": open_to_char_ms, "ready_s": ready_s},
        }

    # -- 热：同一托盘进程重复开关 -------------------------------------------

    def measure_hot(self) -> dict:
        """同一托盘进程内：第 1 次开启作为预热不计入统计，随后测 count 个真实重复开关。"""
        open_ms: list[float] = []
        char_ms: list[float] = []
        open_to_char_ms: list[float] = []
        memory_first: list[dict] = []
        failures = 0
        proc, job = self.launch_silent()
        try:
            host = self.wait_host(proc.pid)
            if not host:
                self.errors.append("热: 宿主窗口未出现")
                return {"open_ms": stats([]), "char_ms": stats([]), "failures": self.count}
            # 预热 1 次（首次开启）不计入 30 个样本
            warmup = self._hot_cycle(host, proc.pid, None)
            if warmup is None:
                failures += 1
                self.errors.append("热: 预热开启失败")
            else:
                print(f"[latency] 热 预热 打开={warmup['open_ms']:.1f}ms 首字={warmup['char_ms']}ms（不计入统计）", flush=True)
            for i in range(self.count):
                sample = self._hot_cycle(host, proc.pid, i)
                if sample is None:
                    failures += 1
                    self.errors.append(f"热 {i + 1}: 快记未就绪或首字未回读")
                    break
                open_ms.append(sample["open_ms"])
                if sample["char_ms"] is not None:
                    char_ms.append(sample["char_ms"])
                    open_to_char_ms.append(sample["open_to_char_ms"])
                if i == 0:
                    memory_first.append({"run": 1, "after_first_char": self.memory_of(proc.pid)})
                print(f"[latency] 热 {i + 1}/{self.count} 打开={sample['open_ms']:.1f}ms 首字={sample['char_ms']}ms", flush=True)
        finally:
            runner.kill_job(job, proc)
            combo.wait_until(lambda: not qa_win.find_processes(str(self.exe)), 5.0)
        return {
            "open_ms": stats(open_ms),
            "char_ms": stats(char_ms),
            "open_to_char_ms": stats(open_to_char_ms),
            "first_window_memory": memory_first,
            "failures": failures,
            "warmup": {"open_ms": warmup["open_ms"] if warmup else None, "char_ms": warmup["char_ms"] if warmup else None},
            "series": {"open_ms": open_ms, "char_ms": char_ms, "open_to_char_ms": open_to_char_ms},
        }

    def _hot_cycle(self, host: int, pid: int, index: int | None) -> dict | None:
        """一次热开关：打开快记 → 定向首字并回读重绘 → 采样内存 → 关闭并等待销毁。"""
        before = set(combo.enum_top_windows(pid, combo.PAD_CLASS))
        t0 = time.perf_counter()
        _u32.PostMessageW(host, WM_HOTKEY, combo.HOTKEY_OPEN_NOTEPAD, 0)
        hwnd = find_new_pad(before, pid, 8.0)
        ok, body = wait_pad_ready(hwnd)
        t_open = (time.perf_counter() - t0) * 1000.0
        if not ok:
            return None
        t_char = type_first_char(hwnd, body)
        open_to_char = (time.perf_counter() - t0) * 1000.0
        # 关闭快记（会触发自动保存到隔离空库），等待销毁后再开下一张
        _u32.PostMessageW(hwnd, WM_CLOSE, 0, 0)
        gone, _ = combo.wait_until(lambda h=hwnd: not _u32.IsWindow(h), 5.0, step=0.005)
        if not gone:
            return None
        time.sleep(0.05)
        return {"open_ms": t_open, "char_ms": t_char, "open_to_char_ms": open_to_char if t_char is not None else None}

    def run(self) -> dict:
        result = {"exe": str(self.exe), "count": self.count, "started_at": time.strftime("%Y-%m-%dT%H:%M:%S")}
        try:
            self.prepare()
            result["cold"] = self.measure_cold()
            result["hot"] = self.measure_hot()
        except Exception as exc:
            self.errors.append(f"运行中断: {type(exc).__name__}: {exc}")
        result["errors"] = self.errors
        result["passed"] = not self.errors
        result["finished_at"] = time.strftime("%Y-%m-%dT%H:%M:%S")
        return result


def selftest() -> int:
    failures = 0

    def check(name: str, cond: bool, detail: str = "") -> None:
        nonlocal failures
        print(f"[selftest] {'PASS' if cond else 'FAIL'} {name} {detail}")
        if not cond:
            failures += 1

    check("percentile_30_p95", percentile(list(range(1, 31)), 0.95) == 29)
    check("percentile_empty", percentile([], 0.95) is None)
    check("percentile_single", percentile([7.0], 0.95) == 7.0)
    st = stats([1.0, 2.0, 3.0, 4.0, 5.0])
    check("stats_fields", st["n"] == 5 and st["min"] == 1.0 and st["max"] == 5.0 and st["p50"] == 3.0)
    check("consts", WM_CHAR == 0x0102 and FIRST_CHAR == 0x82B1 and chr(FIRST_CHAR) == "花")
    print(f"[selftest] 完成，失败 {failures} 项")
    return 0 if failures == 0 else 1


def main(argv: list[str]) -> int:
    p = argparse.ArgumentParser(description="花笺快记冷/热打开延迟测量（只操作本进程窗口与定向消息）")
    p.add_argument("--exe", help="花笺可执行文件绝对路径")
    p.add_argument("--out", help="结果 JSON 路径（隔离空库建在同目录 latency_iso_root）")
    p.add_argument("--count", type=int, default=30, help="冷 / 热各测次数（默认 30）")
    p.add_argument("--selftest", action="store_true", help="离线自检（不启动 GUI）")
    args = p.parse_args(argv)
    if args.selftest:
        return selftest()
    if not args.exe or not args.out:
        print("必须提供 --exe 与 --out（或使用 --selftest）", file=sys.stderr)
        return 2
    out = Path(args.out).resolve()
    out.parent.mkdir(parents=True, exist_ok=True)
    result = LatencyRunner(Path(args.exe), out, max(1, args.count)).run()
    out.write_text(json.dumps(result, ensure_ascii=False, indent=2), encoding="utf-8")
    cold = result.get("cold", {})
    hot = result.get("hot", {})
    print(f"[latency] 冷 打开 P95={cold.get('open_ms', {}).get('p95')}ms 首字重绘 P95={cold.get('char_ms', {}).get('p95')}ms 打开到首字重绘 P95={cold.get('open_to_char_ms', {}).get('p95')}ms", flush=True)
    print(f"[latency] 热 打开 P95={hot.get('open_ms', {}).get('p95')}ms 首字重绘 P95={hot.get('char_ms', {}).get('p95')}ms 打开到首字重绘 P95={hot.get('open_to_char_ms', {}).get('p95')}ms", flush=True)
    print(f"[latency] 结果写入 {out} 通过={result.get('passed')}", flush=True)
    for err in result.get("errors", []):
        print(f"[latency] 错误: {err}", file=sys.stderr)
    return 0 if result.get("passed") else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
