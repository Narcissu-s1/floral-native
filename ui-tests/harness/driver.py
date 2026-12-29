"""被测进程启动、窗口发现与定向消息驱动。

核心安全约束：
- 只启动调用方指定路径的可执行文件，并记录启动后的 PID、镜像路径与创建时间。
- 所有消息只发送给 PID 严格等于本次启动 PID 的顶层/子窗口。
- 不调用全局键鼠、不操作剪贴板、不改注册表、不访问个人目录。
- 退出清理只结束本工具启动的那个进程 PID（若仍存活）。
"""

from __future__ import annotations

import os
import subprocess
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Dict, List, Optional, Tuple

from . import win32
from .workspace import IsolatedWorkspace


class LaunchError(RuntimeError):
    """启动被测程序失败。"""


class WindowNotFoundError(RuntimeError):
    """在限定时间内没有找到符合条件的被测窗口。"""


@dataclass
class WindowRecord:
    """被测进程的一个窗口快照。"""

    hwnd: int
    pid: int
    class_name: str
    title: str
    visible: bool
    style: int
    ex_style: int
    rect: Optional[Tuple[int, int, int, int]]
    owner: int

    @classmethod
    def from_info(cls, info: dict) -> "WindowRecord":
        return cls(
            hwnd=info["hwnd"],
            pid=info["pid"],
            class_name=info["class_name"],
            title=info["title"],
            visible=info["visible"],
            style=info["style"],
            ex_style=info["ex_style"],
            rect=info["rect"],
            owner=info["owner"],
        )

    def to_dict(self) -> dict:
        return {
            "hwnd": self.hwnd,
            "pid": self.pid,
            "class_name": self.class_name,
            "title": self.title,
            "visible": self.visible,
            "style": hex(self.style),
            "ex_style": hex(self.ex_style),
            "rect": self.rect,
            "owner": self.owner,
        }

    @property
    def is_tool_window(self) -> bool:
        return bool(self.ex_style & win32.WS_EX_TOOLWINDOW)

    @property
    def is_topmost(self) -> bool:
        return bool(self.ex_style & win32.WS_EX_TOPMOST)

    @property
    def has_caption(self) -> bool:
        return (self.style & win32.WS_CAPTION) == win32.WS_CAPTION


class FloralApp:
    """管理一个被测 floral-native.exe 进程及其窗口。"""

    def __init__(
        self,
        exe_path: Path,
        workspace: IsolatedWorkspace,
        *,
        extra_args: Optional[List[str]] = None,
        launch_timeout_ms: int = 15000,
        window_poll_ms: int = 50,
        command: Optional[List[str]] = None,
    ) -> None:
        self.exe_path = Path(exe_path).resolve()
        self.workspace = workspace
        self.extra_args = list(extra_args or [])
        # 离线自检用：允许用任意命令行启动模拟目标（默认直接启动 exe_path）
        self.command = list(command) if command else None
        self.launch_timeout_ms = launch_timeout_ms
        self.window_poll_ms = window_poll_ms
        self.process: Optional[subprocess.Popen] = None
        self.pid: Optional[int] = None
        self._creation_filetime: Optional[int] = None
        self._launch_started: Optional[float] = None
        self._launched: Optional[float] = None
        self._window_cache: Dict[int, WindowRecord] = {}

    # ------------------------------------------------------------------
    # 启动与身份核对
    # ------------------------------------------------------------------

    def start(self, *, extra_args: Optional[List[str]] = None) -> int:
        """启动被测程序并核对 PID/镜像路径/创建时间，返回 PID。"""
        if not self.exe_path.is_file():
            raise LaunchError(f"被测程序不存在: {self.exe_path}")
        args = [str(self.exe_path)] + self.extra_args
        if self.command is not None:
            args = list(self.command) + self.extra_args
        if extra_args:
            args.extend(extra_args)
        env = self.workspace.environment()
        self._launch_started = time.perf_counter()
        cwd = str(self.exe_path.parent) if self.command is None else str(self.workspace.root)
        try:
            self.process = subprocess.Popen(
                args,
                cwd=cwd,
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                stdin=subprocess.DEVNULL,
                creationflags=subprocess.CREATE_NEW_PROCESS_GROUP,
            )
        except OSError as exc:
            raise LaunchError(f"启动被测程序失败: {exc}") from exc
        self.pid = int(self.process.pid)
        self._launched = time.perf_counter()
        try:
            self._verify_identity()
        except LaunchError:
            # 身份核对失败时立即结束刚启动的进程，避免遗留
            self.stop()
            raise
        return self.pid

    def _verify_identity(self) -> None:
        """核对被测进程的镜像路径与创建时间，防止 PID 复用或误操作。"""
        if self.pid is None:
            raise LaunchError("进程尚未启动")
        image = win32.get_process_image_path(self.pid)
        if image is None:
            raise LaunchError(f"无法读取 PID {self.pid} 的镜像路径")
        try:
            same = os.path.normcase(os.path.realpath(image)) == os.path.normcase(
                os.path.realpath(str(self.exe_path))
            )
        except OSError:
            same = os.path.normcase(image) == os.path.normcase(str(self.exe_path))
        if not same:
            raise LaunchError(
                f"PID {self.pid} 镜像路径不符：期望 {self.exe_path}，实际 {image}"
            )
        times = win32.get_process_times(self.pid)
        if times:
            self._creation_filetime = times["creation_filetime"]

    def identity(self) -> dict:
        """返回当前进程身份信息，供报告核验。"""
        times = win32.get_process_times(self.pid) if self.pid else None
        return {
            "pid": self.pid,
            "exe_path": str(self.exe_path),
            "image_path": win32.get_process_image_path(self.pid) if self.pid else None,
            "creation_filetime": times["creation_filetime"] if times else None,
            "matches_launch_creation": (
                times is not None
                and self._creation_filetime is not None
                and times["creation_filetime"] == self._creation_filetime
            ),
        }

    def is_alive(self) -> bool:
        if self.process is not None and self.process.poll() is not None:
            return False
        return bool(self.pid and win32.is_process_alive(self.pid))

    def returncode(self) -> Optional[int]:
        if self.process is None:
            return None
        return self.process.poll()

    def stop(self) -> dict:
        """退出清理：只结束本工具启动的 PID，并等待退出。"""
        outcome = {"pid": self.pid, "was_alive": self.is_alive(), "terminated": False}
        if self.process is None:
            return outcome
        if self.process.poll() is None:
            try:
                self.process.terminate()
                outcome["terminated"] = True
            except OSError:
                pass
            try:
                self.process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                try:
                    self.process.kill()
                    self.process.wait(timeout=5)
                except (OSError, subprocess.TimeoutExpired):
                    pass
        # 关闭管道，避免资源泄漏
        for stream in (self.process.stdout, self.process.stderr):
            if stream is not None:
                try:
                    stream.close()
                except OSError:
                    pass
        return outcome

    # ------------------------------------------------------------------
    # 窗口发现
    # ------------------------------------------------------------------

    def windows(self) -> List[WindowRecord]:
        """返回当前属于被测 PID 的全部顶层窗口（实时查询）。"""
        if self.pid is None:
            return []
        records: List[WindowRecord] = []
        for info in win32.enum_process_windows(self.pid):
            record = WindowRecord.from_info(info)
            records.append(record)
            self._window_cache[record.hwnd] = record
        return records

    def visible_windows(self) -> List[WindowRecord]:
        return [w for w in self.windows() if w.visible]

    def window(self, hwnd: int) -> WindowRecord:
        """读取单个窗口最新状态，仍核对 PID。"""
        if self.pid is None:
            raise WindowNotFoundError("进程未启动")
        if win32.get_window_pid(hwnd) != self.pid:
            raise win32.TargetProcessError(f"HWND {hwnd} 不属于被测进程 {self.pid}")
        return WindowRecord.from_info(win32.get_window_info(hwnd))

    def wait_for_window(
        self,
        predicate,
        timeout_ms: int = 8000,
        *,
        description: str = "目标窗口",
    ) -> WindowRecord:
        """轮询直到出现满足条件的可见窗口。"""
        found: List[WindowRecord] = []

        def _check() -> bool:
            for record in self.visible_windows():
                if predicate(record):
                    found[:] = [record]
                    return True
            return False

        if not win32.wait_until(_check, timeout_ms, self.window_poll_ms):
            raise WindowNotFoundError(
                f"等待{description}超时（{timeout_ms} ms），当前可见窗口: "
                f"{[w.to_dict() for w in self.visible_windows()]}"
            )
        return found[0]

    def wait_for_any_window(self, timeout_ms: int = 8000) -> WindowRecord:
        return self.wait_for_window(lambda _w: True, timeout_ms, description="任意可见窗口")

    def wait_for_window_count(
        self, count: int, timeout_ms: int = 8000, *, visible_only: bool = True
    ) -> List[WindowRecord]:
        """等待可见顶层窗口数量达到 count。"""
        result: List[WindowRecord] = []

        def _check() -> bool:
            current = self.visible_windows() if visible_only else self.windows()
            if len(current) >= count:
                result[:] = current
                return True
            return False

        win32.wait_until(_check, timeout_ms, self.window_poll_ms)
        return list(result)

    def wait_window_closed(self, hwnd: int, timeout_ms: int = 5000) -> bool:
        """等待指定 HWND 被销毁或隐藏；返回最终是否已不可见/不存在。"""
        def _closed() -> bool:
            if not win32.is_window(hwnd):
                return True
            return not win32.is_window_visible(hwnd)

        return win32.wait_until(_closed, timeout_ms, self.window_poll_ms)

    def windows_snapshot(self) -> List[dict]:
        return [w.to_dict() for w in self.windows()]

    # ------------------------------------------------------------------
    # 定向消息封装（全部核对 PID）
    # ------------------------------------------------------------------

    def _target(self, hwnd: int) -> int:
        if self.pid is None:
            raise win32.TargetProcessError("进程未启动")
        win32._ensure_target(hwnd, self.pid)
        return self.pid

    def send(self, hwnd: int, msg: int, wparam: int = 0, lparam: int = 0,
             timeout_ms: int = 5000) -> Tuple[bool, int]:
        return win32.send_message(hwnd, self._target(hwnd), msg, wparam, lparam, timeout_ms)

    def post(self, hwnd: int, msg: int, wparam: int = 0, lparam: int = 0) -> bool:
        return win32.post_message(hwnd, self._target(hwnd), msg, wparam, lparam)

    def set_text(self, hwnd: int, text: str, timeout_ms: int = 5000) -> Tuple[bool, int]:
        return win32.set_window_text(hwnd, self._target(hwnd), text, timeout_ms)

    def get_text(self, hwnd: int, timeout_ms: int = 3000) -> Optional[str]:
        return win32.get_window_text_message(hwnd, self._target(hwnd), timeout_ms)

    def type_text(self, hwnd: int, text: str, timeout_ms: int = 3000) -> int:
        return win32.send_text_as_chars(hwnd, self._target(hwnd), text, timeout_ms)

    def close_window(self, hwnd: int, timeout_ms: int = 5000) -> bool:
        """定向发送 WM_CLOSE（不强制销毁，由程序自行决定隐藏/退出/保存）。"""
        ok, _ = self.send(hwnd, win32.WM_CLOSE, 0, 0, timeout_ms)
        return ok

    def child_windows(self, parent: int) -> List[int]:
        self._target(parent)
        return win32.enum_child_windows(parent)

    # ------------------------------------------------------------------
    # 采样
    # ------------------------------------------------------------------

    def sample_resources(self) -> dict:
        """采样被测进程树资源与窗口句柄数。"""
        if self.pid is None:
            return {"error": "进程未启动"}
        tree = win32.sample_process_tree(self.pid)
        windows = self.windows()
        return {
            "timestamp": time.perf_counter(),
            "tree": tree,
            "top_level_windows": len(windows),
            "visible_top_level_windows": sum(1 for w in windows if w.visible),
            "handle_count": win32.get_process_handle_count(self.pid),
            "windows": [w.to_dict() for w in windows],
        }


def resolve_exe_path(user_path: Optional[str]) -> Optional[Path]:
    """按调用方显式给出的路径解析被测程序（禁止自动猜测个人安装目录）。"""
    if not user_path:
        return None
    path = Path(user_path).expanduser().resolve()
    return path if path.is_file() else None
