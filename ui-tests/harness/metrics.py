"""资源采样适配层：优先复用 qa/ 的采样实现，缺失时退回内置 Win32 采样。

与 qa/ 的分工：
- qa/qa_win.py 负责原版对照、进程树内存/GPU 采样与单窗截图；
- qa/samples.py 负责合成笔记库（empty/k1/k10/stress）；
- 本工具负责新程序专用的定向消息交互验收。
为了不重复造轮子，这里在 qa/ 存在时直接复用其进程内存采样与样本库生成；
qa/ 不存在或接口变化时，退回 ui-tests 自己的实现，保证工具独立可用。
"""

from __future__ import annotations

import importlib.util
import sys
from pathlib import Path
from typing import Dict, List, Optional

from . import win32

MIB = 1024.0 * 1024.0


def _load_qa_module(module_name: str):
    """按文件路径加载 floral-native/qa/<module_name>.py；不存在时返回 None。"""
    qa_dir = Path(__file__).resolve().parents[2] / "qa"
    module_path = qa_dir / f"{module_name}.py"
    if not module_path.is_file():
        return None
    if str(qa_dir) not in sys.path:
        sys.path.insert(0, str(qa_dir))
    try:
        spec = importlib.util.spec_from_file_location(f"floral_qa_{module_name}", module_path)
        if spec is None or spec.loader is None:
            return None
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module
    except Exception:
        return None


_qa_win = None
_qa_samples = None
_loaded = False


def _qa():
    """惰性加载 qa 模块，只尝试一次。"""
    global _qa_win, _qa_samples, _loaded
    if not _loaded:
        _qa_win = _load_qa_module("qa_win")
        _qa_samples = _load_qa_module("samples")
        _loaded = True
    return _qa_win, _qa_samples


def sample_process_rich(pid: int) -> Optional[dict]:
    """采集单进程资源：优先 qa.qa_win.query_process（含私有工作集），否则内置采样。

    返回统一字段（MiB 与计数）：
      private_ws_mib, private_commit_mib, working_set_mib, peak_ws_mib,
      peak_commit_mib, handles, cpu_seconds, threads, source
    """
    qa_win, _ = _qa()
    if qa_win is not None and hasattr(qa_win, "query_process"):
        try:
            info = qa_win.query_process(pid)
            if info:
                return {
                    "pid": pid,
                    "private_ws_mib": round(info.get("private_ws_mib") or 0.0, 3),
                    "private_commit_mib": round(info.get("private_commit_mib") or 0.0, 3),
                    "working_set_mib": round(info.get("working_set_mib") or 0.0, 3),
                    "peak_ws_mib": round(info.get("peak_ws_mib") or 0.0, 3),
                    "peak_commit_mib": round(info.get("peak_commit_mib") or 0.0, 3),
                    "handles": info.get("handles"),
                    "cpu_seconds": info.get("cpu_seconds"),
                    "threads": info.get("threads"),
                    "source": "qa.qa_win.query_process",
                }
        except Exception:
            pass
    sample = win32.sample_process(pid)
    if sample is None:
        return None
    gui = win32.get_gui_resources(pid)
    return {
        "pid": pid,
        "private_ws_mib": None,
        "private_commit_mib": (
            round(sample["private_working_set_bytes"] / MIB, 3)
            if sample.get("private_working_set_bytes") is not None
            else None
        ),
        "working_set_mib": (
            round(sample["working_set_bytes"] / MIB, 3)
            if sample.get("working_set_bytes") is not None
            else None
        ),
        "peak_ws_mib": (
            round(sample["peak_working_set_bytes"] / MIB, 3)
            if sample.get("peak_working_set_bytes") is not None
            else None
        ),
        "peak_commit_mib": None,
        "handles": sample.get("handle_count"),
        "cpu_seconds": (
            (sample.get("kernel_seconds") or 0.0) + (sample.get("user_seconds") or 0.0)
            if sample.get("kernel_seconds") is not None
            else None
        ),
        "threads": None,
        "gdi_objects": gui.get("gdi_objects"),
        "user_objects": gui.get("user_objects"),
        "source": "ui_tests.win32.sample_process",
    }


def sample_tree_rich(root_pid: int) -> dict:
    """采样被测进程及其子进程（新版应为单进程；若出现子进程也全部计入）。"""
    pids: List[int] = [root_pid]
    index = 0
    while index < len(pids):
        current = pids[index]
        index += 1
        for child in win32.list_process_children(current):
            if child["pid"] not in pids:
                pids.append(child["pid"])
    processes = []
    for pid in pids:
        info = sample_process_rich(pid)
        if info is not None:
            processes.append(info)

    def _sum(key: str) -> Optional[float]:
        values = [p.get(key) for p in processes if p.get(key) is not None]
        if not values:
            return None
        return round(sum(values), 3)

    return {
        "root_pid": root_pid,
        "pids": pids,
        "process_count": len(processes),
        "processes": processes,
        "sum_private_ws_mib": _sum("private_ws_mib"),
        "sum_private_commit_mib": _sum("private_commit_mib"),
        "sum_working_set_mib": _sum("working_set_mib"),
        "sum_peak_ws_mib": _sum("peak_ws_mib"),
        "handles": processes[0].get("handles") if processes else None,
        "gdi_objects": processes[0].get("gdi_objects") if processes else None,
        "user_objects": processes[0].get("user_objects") if processes else None,
        "cpu_seconds": _sum("cpu_seconds"),
    }


def collect_window_and_handle_stats(app) -> dict:
    """采样被测进程的窗口数、句柄数、GDI/USER 对象与内存（一次快照）。"""
    if app.pid is None:
        return {"error": "进程未启动"}
    tree = sample_tree_rich(app.pid)
    windows = app.windows()
    gui = win32.get_gui_resources(app.pid)
    return {
        "pid": app.pid,
        "window_count": len(windows),
        "visible_window_count": sum(1 for w in windows if w.visible),
        "top_level_windows": [w.to_dict() for w in windows],
        "handle_count": win32.get_process_handle_count(app.pid),
        "gdi_objects": gui.get("gdi_objects"),
        "user_objects": gui.get("user_objects"),
        "memory": tree,
    }


def build_qa_library(data_dir: Path, library: str) -> Optional[dict]:
    """复用 qa/samples.py 的合成笔记库生成；qa 不可用时返回 None。"""
    _, qa_samples = _qa()
    if qa_samples is None or not hasattr(qa_samples, "build_library"):
        return None
    try:
        return qa_samples.build_library(Path(data_dir), library, verbose=False)
    except Exception:
        return None


def qa_sources() -> dict:
    """报告 qa/ 复用情况。"""
    qa_win, qa_samples = _qa()
    return {
        "qa_win_available": qa_win is not None,
        "qa_samples_available": qa_samples is not None,
    }
