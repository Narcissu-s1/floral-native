# -*- coding: utf-8 -*-
"""
花笺验收工具 · Win32 底层封装
================================

只做三件事，全部基于标准库 ctypes，不依赖第三方包：
  1. 进程枚举与归属（Toolhelp 快照 + 进程创建时间 + 可选命令行兜底）。
  2. 进程内存/句柄/CPU/峰值采样（K32GetProcessMemoryInfo 的 EX2 结构体）。
  3. 按 PID 枚举顶层窗口并用 PrintWindow 做单窗截图（不截取桌面）。

另外提供两个可选能力：
  - PDH 读取 GPU Process Memory 计数器（按 PID 汇总 Dedicated/Shared）。
  - 只读检查 HKCU Run 注册表项（仅用于报告，不写系统配置）。

所有结构体字段与 Win32 SDK 对齐，x64 下句柄均为 8 字节。
"""

from __future__ import annotations

import ctypes
import ctypes.wintypes as wt
import re
import struct
import zlib
from pathlib import Path

# ---------------------------------------------------------------------------
# 常量
# ---------------------------------------------------------------------------

PROCESS_QUERY_INFORMATION = 0x0400
PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
PROCESS_TERMINATE = 0x0001

# Job Object：仅用于收纳本次启动的进程树，按 Job 身份而非进程名识别
JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE = 0x00002000
JobObjectExtendedLimitInformation = 9

TH32CS_SNAPPROCESS = 0x00000002
MAX_PATH = 260
INVALID_HANDLE_VALUE = ctypes.c_void_p(-1).value

GWL_STYLE = -16
GWL_EXSTYLE = -20
WS_EX_TOPMOST = 0x00000008
WS_EX_TOOLWINDOW = 0x00000080
GW_OWNER = 4

PW_RENDERFULLCONTENT = 2
DIB_RGB_COLORS = 0
BI_RGB = 0
SRCCOPY = 0x00CC0020

PDH_FMT_LARGE = 0x00000400
PDH_MORE_DATA = 0x800007D2

# K32GetProcessMemoryInfo 在 Win7+ 由 kernel32 导出；psapi.dll 为兼容兜底
_kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
_psapi = ctypes.WinDLL("psapi", use_last_error=True)
_user32 = ctypes.WinDLL("user32", use_last_error=True)
_gdi32 = ctypes.WinDLL("gdi32", use_last_error=True)
_try_pdh = None
try:
    _try_pdh = ctypes.WinDLL("pdh", use_last_error=True)
except OSError:
    _try_pdh = None


# ---------------------------------------------------------------------------
# 结构体
# ---------------------------------------------------------------------------


class PROCESSENTRY32W(ctypes.Structure):
    """Toolhelp 进程快照条目（x64 对齐）。"""

    _fields_ = [
        ("dwSize", wt.DWORD),
        ("cntUsage", wt.DWORD),
        ("th32ProcessID", wt.DWORD),
        ("th32DefaultHeapID", ctypes.c_size_t),
        ("th32ModuleID", wt.DWORD),
        ("cntThreads", wt.DWORD),
        ("th32ParentProcessID", wt.DWORD),
        ("pcPriClassBase", wt.LONG),
        ("dwFlags", wt.DWORD),
        ("szExeFile", wt.WCHAR * MAX_PATH),
    ]


class FILETIME(ctypes.Structure):
    _fields_ = [("dwLowDateTime", wt.DWORD), ("dwHighDateTime", wt.DWORD)]


class PROCESS_MEMORY_COUNTERS_EX2(ctypes.Structure):
    """
    PROCESS_MEMORY_COUNTERS_EX2（Windows 8.1+）。
    比 EX 多出 PrivateWorkingSetSize（私有工作集）与 SharedCommitUsage。
    PrivateUsage 即私有提交（Private Bytes）。
    """

    _fields_ = [
        ("cb", wt.DWORD),
        ("PageFaultCount", wt.DWORD),
        ("PeakWorkingSetSize", ctypes.c_size_t),
        ("WorkingSetSize", ctypes.c_size_t),
        ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
        ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
        ("PagefileUsage", ctypes.c_size_t),
        ("PeakPagefileUsage", ctypes.c_size_t),
        ("PrivateUsage", ctypes.c_size_t),
        ("PrivateWorkingSetSize", ctypes.c_size_t),
        ("SharedCommitUsage", ctypes.c_size_t),
    ]


class JOBOBJECT_BASIC_LIMIT_INFORMATION(ctypes.Structure):
    _fields_ = [
        ("PerProcessUserTimeLimit", ctypes.c_longlong),
        ("PerJobUserTimeLimit", ctypes.c_longlong),
        ("LimitFlags", wt.DWORD),
        ("MinimumWorkingSetSize", ctypes.c_size_t),
        ("MaximumWorkingSetSize", ctypes.c_size_t),
        ("ActiveProcessLimit", wt.DWORD),
        ("Affinity", ctypes.c_size_t),
        ("PriorityClass", wt.DWORD),
        ("SchedulingClass", wt.DWORD),
    ]


class IO_COUNTERS(ctypes.Structure):
    _fields_ = [
        ("ReadOperationCount", ctypes.c_ulonglong),
        ("WriteOperationCount", ctypes.c_ulonglong),
        ("OtherOperationCount", ctypes.c_ulonglong),
        ("ReadTransferCount", ctypes.c_ulonglong),
        ("WriteTransferCount", ctypes.c_ulonglong),
        ("OtherTransferCount", ctypes.c_ulonglong),
    ]


class JOBOBJECT_EXTENDED_LIMIT_INFORMATION(ctypes.Structure):
    _fields_ = [
        ("BasicLimitInformation", JOBOBJECT_BASIC_LIMIT_INFORMATION),
        ("IoInfo", IO_COUNTERS),
        ("ProcessMemoryLimit", ctypes.c_size_t),
        ("JobMemoryLimit", ctypes.c_size_t),
        ("PeakProcessMemoryUsed", ctypes.c_size_t),
        ("PeakJobMemoryUsed", ctypes.c_size_t),
    ]


class RECT(ctypes.Structure):
    _fields_ = [
        ("left", wt.LONG),
        ("top", wt.LONG),
        ("right", wt.LONG),
        ("bottom", wt.LONG),
    ]


class BITMAPINFOHEADER(ctypes.Structure):
    _fields_ = [
        ("biSize", wt.DWORD),
        ("biWidth", wt.LONG),
        ("biHeight", wt.LONG),
        ("biPlanes", wt.WORD),
        ("biBitCount", wt.WORD),
        ("biCompression", wt.DWORD),
        ("biSizeImage", wt.DWORD),
        ("biXPelsPerMeter", wt.LONG),
        ("biYPelsPerMeter", wt.LONG),
        ("biClrUsed", wt.DWORD),
        ("biClrImportant", wt.DWORD),
    ]


class BITMAPINFO(ctypes.Structure):
    _fields_ = [
        ("bmiHeader", BITMAPINFOHEADER),
        ("bmiColors", wt.DWORD * 1),
    ]


class _PDH_VALUE_UNION(ctypes.Union):
    _fields_ = [
        ("longValue", wt.LONG),
        ("doubleValue", ctypes.c_double),
        ("largeValue", ctypes.c_longlong),
        ("AnsiStringValue", ctypes.c_char_p),
        ("WideStringValue", ctypes.c_wchar_p),
    ]


class PDH_FMT_COUNTERVALUE(ctypes.Structure):
    _fields_ = [
        ("CStatus", wt.DWORD),
        ("val", _PDH_VALUE_UNION),
    ]


class PDH_FMT_COUNTERVALUE_ITEM_W(ctypes.Structure):
    _fields_ = [
        ("szName", wt.LPWSTR),
        ("FmtValue", PDH_FMT_COUNTERVALUE),
    ]


# ---------------------------------------------------------------------------
# 函数签名（显式声明，避免 x64 句柄被截断成 32 位）
# ---------------------------------------------------------------------------

_kernel32.CreateToolhelp32Snapshot.argtypes = [wt.DWORD, wt.DWORD]
_kernel32.CreateToolhelp32Snapshot.restype = wt.HANDLE
_kernel32.Process32FirstW.argtypes = [wt.HANDLE, ctypes.POINTER(PROCESSENTRY32W)]
_kernel32.Process32FirstW.restype = wt.BOOL
_kernel32.Process32NextW.argtypes = [wt.HANDLE, ctypes.POINTER(PROCESSENTRY32W)]
_kernel32.Process32NextW.restype = wt.BOOL
_kernel32.CloseHandle.argtypes = [wt.HANDLE]
_kernel32.CloseHandle.restype = wt.BOOL

_kernel32.OpenProcess.argtypes = [wt.DWORD, wt.BOOL, wt.DWORD]
_kernel32.OpenProcess.restype = wt.HANDLE
_kernel32.TerminateProcess.argtypes = [wt.HANDLE, wt.UINT]
_kernel32.TerminateProcess.restype = wt.BOOL
_kernel32.GetProcessTimes.argtypes = [
    wt.HANDLE,
    ctypes.POINTER(FILETIME),
    ctypes.POINTER(FILETIME),
    ctypes.POINTER(FILETIME),
    ctypes.POINTER(FILETIME),
]
_kernel32.GetProcessTimes.restype = wt.BOOL
_kernel32.GetProcessHandleCount.argtypes = [wt.HANDLE, ctypes.POINTER(wt.DWORD)]
_kernel32.GetProcessHandleCount.restype = wt.BOOL
_kernel32.QueryFullProcessImageNameW.argtypes = [
    wt.HANDLE,
    wt.DWORD,
    wt.LPWSTR,
    ctypes.POINTER(wt.DWORD),
]
_kernel32.QueryFullProcessImageNameW.restype = wt.BOOL
_kernel32.ReadProcessMemory.argtypes = [
    wt.HANDLE,
    ctypes.c_void_p,
    ctypes.c_void_p,
    ctypes.c_size_t,
    ctypes.POINTER(ctypes.c_size_t),
]
_kernel32.ReadProcessMemory.restype = wt.BOOL
_kernel32.K32GetProcessMemoryInfo.argtypes = [wt.HANDLE, ctypes.c_void_p, wt.DWORD]
_kernel32.K32GetProcessMemoryInfo.restype = wt.BOOL
_psapi.GetProcessMemoryInfo.argtypes = [wt.HANDLE, ctypes.c_void_p, wt.DWORD]
_psapi.GetProcessMemoryInfo.restype = wt.BOOL
_kernel32.WaitForSingleObject.argtypes = [wt.HANDLE, wt.DWORD]
_kernel32.WaitForSingleObject.restype = wt.DWORD

_kernel32.CreateJobObjectW.argtypes = [ctypes.c_void_p, wt.LPCWSTR]
_kernel32.CreateJobObjectW.restype = wt.HANDLE
_kernel32.SetInformationJobObject.argtypes = [wt.HANDLE, ctypes.c_int, ctypes.c_void_p, wt.DWORD]
_kernel32.SetInformationJobObject.restype = wt.BOOL
_kernel32.AssignProcessToJobObject.argtypes = [wt.HANDLE, wt.HANDLE]
_kernel32.AssignProcessToJobObject.restype = wt.BOOL
_kernel32.TerminateJobObject.argtypes = [wt.HANDLE, wt.UINT]
_kernel32.TerminateJobObject.restype = wt.BOOL

_user32.EnumWindows.argtypes = [ctypes.c_void_p, wt.LPARAM]
_user32.EnumWindows.restype = wt.BOOL
_user32.GetWindowThreadProcessId.argtypes = [wt.HWND, ctypes.POINTER(wt.DWORD)]
_user32.GetWindowThreadProcessId.restype = wt.DWORD
_user32.IsWindowVisible.argtypes = [wt.HWND]
_user32.IsWindowVisible.restype = wt.BOOL
_user32.IsIconic.argtypes = [wt.HWND]
_user32.IsIconic.restype = wt.BOOL
_user32.GetWindowRect.argtypes = [wt.HWND, ctypes.POINTER(RECT)]
_user32.GetWindowRect.restype = wt.BOOL
_user32.GetWindowLongW.argtypes = [wt.HWND, ctypes.c_int]
_user32.GetWindowLongW.restype = wt.LONG
_user32.GetWindow.argtypes = [wt.HWND, wt.UINT]
_user32.GetWindow.restype = wt.HWND
_user32.GetWindowTextLengthW.argtypes = [wt.HWND]
_user32.GetWindowTextLengthW.restype = ctypes.c_int
_user32.GetWindowTextW.argtypes = [wt.HWND, wt.LPWSTR, ctypes.c_int]
_user32.GetWindowTextW.restype = ctypes.c_int
_user32.GetClassNameW.argtypes = [wt.HWND, wt.LPWSTR, ctypes.c_int]
_user32.GetClassNameW.restype = ctypes.c_int
_user32.PrintWindow.argtypes = [wt.HWND, wt.HDC, wt.UINT]
_user32.PrintWindow.restype = wt.BOOL
_user32.GetWindowDC.argtypes = [wt.HWND]
_user32.GetWindowDC.restype = wt.HDC
_user32.ReleaseDC.argtypes = [wt.HWND, wt.HDC]
_user32.ReleaseDC.restype = ctypes.c_int
_user32.PostMessageW.argtypes = [wt.HWND, wt.UINT, wt.WPARAM, wt.LPARAM]
_user32.PostMessageW.restype = wt.BOOL

_gdi32.CreateCompatibleDC.argtypes = [wt.HDC]
_gdi32.CreateCompatibleDC.restype = wt.HDC
_gdi32.CreateCompatibleBitmap.argtypes = [wt.HDC, ctypes.c_int, ctypes.c_int]
_gdi32.CreateCompatibleBitmap.restype = wt.HBITMAP
_gdi32.SelectObject.argtypes = [wt.HDC, wt.HGDIOBJ]
_gdi32.SelectObject.restype = wt.HGDIOBJ
_gdi32.DeleteObject.argtypes = [wt.HGDIOBJ]
_gdi32.DeleteObject.restype = wt.BOOL
_gdi32.DeleteDC.argtypes = [wt.HDC]
_gdi32.DeleteDC.restype = wt.BOOL
_gdi32.GetDIBits.argtypes = [
    wt.HDC,
    wt.HBITMAP,
    wt.UINT,
    wt.UINT,
    ctypes.c_void_p,
    ctypes.POINTER(BITMAPINFO),
    wt.UINT,
]
_gdi32.GetDIBits.restype = ctypes.c_int
_gdi32.BitBlt.argtypes = [
    wt.HDC,
    ctypes.c_int,
    ctypes.c_int,
    ctypes.c_int,
    ctypes.c_int,
    wt.HDC,
    ctypes.c_int,
    ctypes.c_int,
    wt.DWORD,
]
_gdi32.BitBlt.restype = wt.BOOL

if _try_pdh is not None:
    _try_pdh.PdhOpenQueryW.argtypes = [wt.LPCWSTR, ctypes.c_size_t, ctypes.POINTER(ctypes.c_void_p)]
    _try_pdh.PdhOpenQueryW.restype = wt.LONG
    _try_pdh.PdhAddEnglishCounterW.argtypes = [
        ctypes.c_void_p,
        wt.LPCWSTR,
        ctypes.c_size_t,
        ctypes.POINTER(ctypes.c_void_p),
    ]
    _try_pdh.PdhAddEnglishCounterW.restype = wt.LONG
    _try_pdh.PdhCollectQueryData.argtypes = [ctypes.c_void_p]
    _try_pdh.PdhCollectQueryData.restype = wt.LONG
    _try_pdh.PdhGetFormattedCounterArrayW.argtypes = [
        ctypes.c_void_p,
        wt.DWORD,
        ctypes.POINTER(wt.DWORD),
        ctypes.POINTER(wt.DWORD),
        ctypes.c_void_p,
    ]
    _try_pdh.PdhGetFormattedCounterArrayW.restype = wt.LONG
    _try_pdh.PdhCloseQuery.argtypes = [ctypes.c_void_p]
    _try_pdh.PdhCloseQuery.restype = wt.LONG


# ---------------------------------------------------------------------------
# 进程工具
# ---------------------------------------------------------------------------


def list_processes() -> dict[int, dict]:
    """
    通过 Toolhelp 快照列出系统全部进程（轻量，不打开进程句柄）。
    返回 {pid: {pid, ppid, name, threads}}。
    """
    result: dict[int, dict] = {}
    snap = _kernel32.CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
    if not snap or snap == INVALID_HANDLE_VALUE:
        return result
    try:
        entry = PROCESSENTRY32W()
        entry.dwSize = ctypes.sizeof(PROCESSENTRY32W)
        ok = _kernel32.Process32FirstW(snap, ctypes.byref(entry))
        while ok:
            result[int(entry.th32ProcessID)] = {
                "pid": int(entry.th32ProcessID),
                "ppid": int(entry.th32ParentProcessID),
                "name": entry.szExeFile,
                "threads": int(entry.cntThreads),
            }
            ok = _kernel32.Process32NextW(snap, ctypes.byref(entry))
    finally:
        _kernel32.CloseHandle(snap)
    return result


def _open_process(pid: int, access: int):
    """打开进程句柄；失败返回 None。"""
    handle = _kernel32.OpenProcess(access, False, int(pid))
    if not handle:
        return None
    return handle


def _filetime_to_int(ft: FILETIME) -> int:
    return (int(ft.dwHighDateTime) << 32) | int(ft.dwLowDateTime)


def get_create_time(pid: int) -> int | None:
    """返回进程创建时间（自 1601 起的 100ns 计数）；无法读取时返回 None。"""
    handle = _open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION)
    if not handle:
        return None
    try:
        created = FILETIME()
        exited = FILETIME()
        kernel = FILETIME()
        user = FILETIME()
        if not _kernel32.GetProcessTimes(
            handle,
            ctypes.byref(created),
            ctypes.byref(exited),
            ctypes.byref(kernel),
            ctypes.byref(user),
        ):
            return None
        return _filetime_to_int(created)
    finally:
        _kernel32.CloseHandle(handle)


def get_process_name(pid: int) -> str:
    """读取进程可执行文件名（不含路径）；失败返回空串。"""
    handle = _open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION)
    if not handle:
        return ""
    try:
        buf = ctypes.create_unicode_buffer(MAX_PATH + 1)
        size = wt.DWORD(MAX_PATH + 1)
        if _kernel32.QueryFullProcessImageNameW(handle, 0, buf, ctypes.byref(size)):
            return Path(buf.value).name
        return ""
    finally:
        _kernel32.CloseHandle(handle)


def find_processes(exe_path: str) -> list[int]:
    """按可执行文件完整路径查找正在运行的进程 PID 列表（仅匹配同路径，不误伤同名程序）。"""
    target = Path(exe_path).resolve()
    name = target.name.lower()
    result: list[int] = []
    for pid, info in list_processes().items():
        if pid in (0, 4) or info["name"].lower() != name:
            continue
        q = query_process(pid)
        if not q or not q.get("exe"):
            continue
        try:
            if Path(q["exe"]).resolve() == target:
                result.append(pid)
        except OSError:
            continue
    return result


def visible_windows_of_pids(pids: set[int]) -> dict[int, dict]:
    """返回指定 PID 集合当前所有可见顶层窗口 {hwnd: 信息}。"""
    result: dict[int, dict] = {}

    def callback(hwnd, _lparam):
        owner_pid = wt.DWORD(0)
        _user32.GetWindowThreadProcessId(hwnd, ctypes.byref(owner_pid))
        if owner_pid.value in pids and _user32.IsWindowVisible(hwnd):
            info = _window_info(int(hwnd))
            if info["width"] > 0 and info["height"] > 0:
                result[int(hwnd)] = info
        return True

    callback_ptr = ctypes.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)(callback)
    _user32.EnumWindows(callback_ptr, 0)
    return result


class JobObject:
    """
    本次启动专用的 Windows Job Object。
    只收纳由本工具创建的根进程及其后代；按 Job 身份识别与结束，
    不按进程名或命令行猜测，也不会波及系统上其他同名实例。
    """

    def __init__(self, kill_on_close: bool = True):
        self.handle = _kernel32.CreateJobObjectW(None, None)
        self.valid = bool(self.handle)
        if self.valid:
            info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION()
            info.BasicLimitInformation.LimitFlags = (
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE if kill_on_close else 0
            )
            _kernel32.SetInformationJobObject(
                self.handle, JobObjectExtendedLimitInformation,
                ctypes.byref(info), ctypes.sizeof(info),
            )

    def assign(self, process_handle: int) -> bool:
        """把已创建的进程（Popen._handle）加入本 Job。"""
        if not self.valid or not process_handle:
            return False
        return bool(_kernel32.AssignProcessToJobObject(self.handle, process_handle))

    def terminate(self, exit_code: int = 1) -> bool:
        """结束本 Job 内的全部进程（仅本次启动的进程树）。"""
        if not self.valid:
            return False
        return bool(_kernel32.TerminateJobObject(self.handle, exit_code))

    def close(self) -> None:
        if self.valid and self.handle:
            _kernel32.CloseHandle(self.handle)
            self.handle = None
            self.valid = False


def query_process(pid: int, name_hint: str = "", threads: int | None = None) -> dict | None:
    """
    读取单个进程的内存、句柄、CPU 信息。进程不存在或无权访问时返回 None。
    字段：
      private_ws_mib   私有工作集（PrivateWorkingSetSize）
      private_commit_mib 私有提交（PrivateUsage）
      working_set_mib  工作集总量（WorkingSetSize）
      peak_ws_mib      进程生命周期工作集峰值（OS 记录）
      peak_commit_mib  进程生命周期提交峰值（OS 记录）
      handles          句柄数（可能为 None）
      cpu_seconds      内核 + 用户态累计 CPU 秒
      threads          线程数（来自快照）
      exe              可执行文件完整路径（可能为空）
      create_time      创建时间（100ns 计数，可能为 None）
    """
    handle = _open_process(pid, PROCESS_QUERY_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION)
    limited = False
    if not handle:
        handle = _open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION)
        limited = True
    if not handle:
        return None
    try:
        counters = PROCESS_MEMORY_COUNTERS_EX2()
        counters.cb = ctypes.sizeof(PROCESS_MEMORY_COUNTERS_EX2)
        ok = _kernel32.K32GetProcessMemoryInfo(
            handle, ctypes.byref(counters), ctypes.sizeof(counters)
        )
        if not ok:
            ok = _psapi.GetProcessMemoryInfo(
                handle, ctypes.byref(counters), ctypes.sizeof(counters)
            )
        if not ok:
            return None

        created = FILETIME()
        exited = FILETIME()
        kernel = FILETIME()
        user = FILETIME()
        cpu_seconds = None
        create_time = None
        if _kernel32.GetProcessTimes(
            handle,
            ctypes.byref(created),
            ctypes.byref(exited),
            ctypes.byref(kernel),
            ctypes.byref(user),
        ):
            cpu_seconds = (_filetime_to_int(kernel) + _filetime_to_int(user)) / 1e7
            create_time = _filetime_to_int(created)

        handles = None
        count = wt.DWORD(0)
        if _kernel32.GetProcessHandleCount(handle, ctypes.byref(count)):
            handles = int(count.value)

        exe = ""
        buf = ctypes.create_unicode_buffer(MAX_PATH + 1)
        size = wt.DWORD(MAX_PATH + 1)
        if _kernel32.QueryFullProcessImageNameW(handle, 0, buf, ctypes.byref(size)):
            exe = buf.value

        mib = 1024.0 * 1024.0
        return {
            "pid": int(pid),
            "name": name_hint or (Path(exe).name if exe else ""),
            "exe": exe,
            "threads": threads,
            "private_ws_mib": counters.PrivateWorkingSetSize / mib,
            "private_commit_mib": counters.PrivateUsage / mib,
            "working_set_mib": counters.WorkingSetSize / mib,
            "peak_ws_mib": counters.PeakWorkingSetSize / mib,
            "peak_commit_mib": counters.PeakPagefileUsage / mib,
            "handles": handles,
            "cpu_seconds": cpu_seconds,
            "create_time": create_time,
            "limited_access": limited,
        }
    finally:
        _kernel32.CloseHandle(handle)


def terminate_process(pid: int, expected_create_time: int | None = None, exit_code: int = 1) -> bool:
    """
    终止指定进程。若提供 expected_create_time，先核对创建时间，防止 PID 复用误杀。
    只应由运行器对自己启动的进程树调用。
    """
    if expected_create_time is not None:
        actual = get_create_time(pid)
        if actual != expected_create_time:
            return False
    handle = _open_process(pid, PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION)
    if not handle:
        return False
    try:
        return bool(_kernel32.TerminateProcess(handle, exit_code))
    finally:
        _kernel32.CloseHandle(handle)


# ---------------------------------------------------------------------------
# GPU 计数器（PDH，可选）
# ---------------------------------------------------------------------------


def _pdh_read_counter_array(counter) -> list[tuple[str, int]]:
    """读取 PDH 计数器的全部实例值（LARGE 格式，字节）。失败返回空列表。"""
    size = wt.DWORD(0)
    count = wt.DWORD(0)
    status = _try_pdh.PdhGetFormattedCounterArrayW(
        counter, PDH_FMT_LARGE, ctypes.byref(size), ctypes.byref(count), None
    )
    if status != PDH_MORE_DATA and status != 0:
        return []
    if size.value == 0 or count.value == 0:
        return []
    buffer = ctypes.create_string_buffer(size.value + 16)
    status = _try_pdh.PdhGetFormattedCounterArrayW(
        counter, PDH_FMT_LARGE, ctypes.byref(size), ctypes.byref(count), buffer
    )
    if status != 0:
        return []
    items = ctypes.cast(buffer, ctypes.POINTER(PDH_FMT_COUNTERVALUE_ITEM_W))
    result: list[tuple[str, int]] = []
    for index in range(count.value):
        item = items[index]
        name = item.szName or ""
        value = int(item.FmtValue.val.largeValue)
        result.append((name, value))
    return result


def read_gpu_memory() -> dict[int, dict] | None:
    """
    读取 GPU Process Memory 的 Dedicated/Shared 占用，按 PID 汇总为 MiB。
    返回 {pid: {"gpu_dedicated_mib": x, "gpu_shared_mib": y}}；
    PDH 不可用或计数器不存在时返回 None（不影响主流程）。
    """
    if _try_pdh is None:
        return None
    query = ctypes.c_void_p()
    try:
        if _try_pdh.PdhOpenQueryW(None, 0, ctypes.byref(query)) != 0:
            return None
        counters = []
        for path in (
            r"\GPU Process Memory(*)\Dedicated Usage",
            r"\GPU Process Memory(*)\Shared Usage",
        ):
            counter = ctypes.c_void_p()
            if _try_pdh.PdhAddEnglishCounterW(query, path, 0, ctypes.byref(counter)) == 0:
                counters.append((path, counter))
        if not counters:
            return None
        if _try_pdh.PdhCollectQueryData(query) != 0:
            return None
        result: dict[int, dict] = {}
        for path, counter in counters:
            key = "gpu_dedicated_mib" if "Dedicated" in path else "gpu_shared_mib"
            for instance, value in _pdh_read_counter_array(counter):
                match = re.match(r"pid_(\d+)_", instance)
                if not match:
                    continue
                pid = int(match.group(1))
                entry = result.setdefault(pid, {"gpu_dedicated_mib": 0.0, "gpu_shared_mib": 0.0})
                entry[key] = value / (1024.0 * 1024.0)
        return result
    except Exception:
        return None
    finally:
        if query:
            try:
                _try_pdh.PdhCloseQuery(query)
            except Exception:
                pass


# ---------------------------------------------------------------------------
# 窗口枚举与单窗截图
# ---------------------------------------------------------------------------


def enable_dpi_awareness() -> None:
    """让当前验收进程按物理像素获取窗口尺寸与截图（每显示器 DPI 感知）。"""
    try:
        _user32.SetProcessDpiAwarenessContext.argtypes = [ctypes.c_void_p]
        _user32.SetProcessDpiAwarenessContext.restype = wt.BOOL
        _user32.SetProcessDpiAwarenessContext(ctypes.c_void_p(0xFFFFFFFFFFFFFFFC))
        return
    except Exception:
        pass
    try:
        _user32.SetProcessDPIAware()
    except Exception:
        pass


def _window_info(hwnd: int) -> dict:
    """收集单个窗口的基本信息（标题、类名、矩形、样式）。"""
    pid = wt.DWORD(0)
    _user32.GetWindowThreadProcessId(wt.HWND(hwnd), ctypes.byref(pid))

    length = _user32.GetWindowTextLengthW(wt.HWND(hwnd))
    title_buf = ctypes.create_unicode_buffer(max(length + 1, 2))
    _user32.GetWindowTextW(wt.HWND(hwnd), title_buf, len(title_buf))
    class_buf = ctypes.create_unicode_buffer(256)
    _user32.GetClassNameW(wt.HWND(hwnd), class_buf, len(class_buf))

    rect = RECT()
    _user32.GetWindowRect(wt.HWND(hwnd), ctypes.byref(rect))
    exstyle = _user32.GetWindowLongW(wt.HWND(hwnd), GWL_EXSTYLE)
    style = _user32.GetWindowLongW(wt.HWND(hwnd), GWL_STYLE)
    owner = _user32.GetWindow(wt.HWND(hwnd), GW_OWNER)

    return {
        "hwnd": int(hwnd),
        "hwnd_hex": f"0x{int(hwnd):X}",
        "pid": int(pid.value),
        "title": title_buf.value,
        "class": class_buf.value,
        "rect": [int(rect.left), int(rect.top), int(rect.right), int(rect.bottom)],
        "width": int(rect.right - rect.left),
        "height": int(rect.bottom - rect.top),
        "visible": bool(_user32.IsWindowVisible(wt.HWND(hwnd))),
        "minimized": bool(_user32.IsIconic(wt.HWND(hwnd))),
        "topmost": bool(exstyle & WS_EX_TOPMOST),
        "toolwindow": bool(exstyle & WS_EX_TOOLWINDOW),
        "owner": int(owner) if owner else 0,
        "style_hex": f"0x{style & 0xFFFFFFFF:08X}",
    }


def list_windows(pid: int, include_hidden: bool = False) -> list[dict]:
    """枚举指定 PID 的全部顶层窗口（可按可见性过滤），按可见、面积从大到小排序。"""
    windows: list[dict] = []

    def callback(hwnd, _lparam):
        owner_pid = wt.DWORD(0)
        _user32.GetWindowThreadProcessId(hwnd, ctypes.byref(owner_pid))
        if owner_pid.value != pid:
            return True
        info = _window_info(int(hwnd))
        if not include_hidden and not info["visible"]:
            return True
        windows.append(info)
        return True

    callback_ptr = ctypes.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)(callback)
    _user32.EnumWindows(callback_ptr, 0)
    windows.sort(key=lambda w: (w["visible"], w["width"] * w["height"]), reverse=True)
    return windows


def _png_chunk(tag: bytes, data: bytes) -> bytes:
    return (
        struct.pack(">I", len(data))
        + tag
        + data
        + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
    )


def write_png_rgb(path: Path, width: int, height: int, rgb: bytes) -> None:
    """把 RGB 连续像素写成 PNG（标准库 zlib，无第三方依赖）。"""
    stride = width * 3
    raw = bytearray()
    for y in range(height):
        raw.append(0)  # 过滤类型 0（None）
        raw.extend(rgb[y * stride : (y + 1) * stride])
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    png = (
        b"\x89PNG\r\n\x1a\n"
        + _png_chunk(b"IHDR", ihdr)
        + _png_chunk(b"IDAT", zlib.compress(bytes(raw), 6))
        + _png_chunk(b"IEND", b"")
    )
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(png)


def capture_window(hwnd: int, out_png: Path) -> dict:
    """
    对单个窗口做离屏截图：
      优先 PrintWindow(PW_RENDERFULLCONTENT)，失败再试 PrintWindow(0)，
      最后退回从窗口 DC 做 BitBlt（仍是窗口自身内容，不读取桌面 DC）。
    返回截图元数据；失败时带 error 字段。
    """
    info = _window_info(hwnd)
    width, height = info["width"], info["height"]
    if width <= 0 or height <= 0 or width > 20000 or height > 20000:
        return {"ok": False, "error": f"窗口尺寸无效: {width}x{height}", "window": info}
    if info["minimized"]:
        return {"ok": False, "error": "窗口已最小化，跳过截图", "window": info}

    hdc_win = _user32.GetWindowDC(wt.HWND(hwnd))
    if not hdc_win:
        return {"ok": False, "error": "GetWindowDC 失败", "window": info}
    hdc_mem = _gdi32.CreateCompatibleDC(hdc_win)
    hbmp = _gdi32.CreateCompatibleBitmap(hdc_win, width, height)
    if not hdc_mem or not hbmp:
        if hbmp:
            _gdi32.DeleteObject(hbmp)
        if hdc_mem:
            _gdi32.DeleteDC(hdc_mem)
        _user32.ReleaseDC(wt.HWND(hwnd), hdc_win)
        return {"ok": False, "error": "创建兼容位图失败", "window": info}

    method = ""
    try:
        old = _gdi32.SelectObject(hdc_mem, hbmp)
        if _user32.PrintWindow(wt.HWND(hwnd), hdc_mem, PW_RENDERFULLCONTENT):
            method = "PrintWindow(PW_RENDERFULLCONTENT)"
        elif _user32.PrintWindow(wt.HWND(hwnd), hdc_mem, 0):
            method = "PrintWindow(0)"
        elif _gdi32.BitBlt(hdc_mem, 0, 0, width, height, hdc_win, 0, 0, SRCCOPY):
            method = "BitBlt(window DC)"
        else:
            return {
                "ok": False,
                "error": "PrintWindow 与 BitBlt 均失败",
                "window": info,
            }

        bmi = BITMAPINFO()
        bmi.bmiHeader.biSize = ctypes.sizeof(BITMAPINFOHEADER)
        bmi.bmiHeader.biWidth = width
        bmi.bmiHeader.biHeight = -height  # 负数表示自上而下
        bmi.bmiHeader.biPlanes = 1
        bmi.bmiHeader.biBitCount = 32
        bmi.bmiHeader.biCompression = BI_RGB
        buffer = ctypes.create_string_buffer(width * height * 4)
        lines = _gdi32.GetDIBits(
            hdc_mem, hbmp, 0, height, buffer, ctypes.byref(bmi), DIB_RGB_COLORS
        )
        if lines != height:
            return {
                "ok": False,
                "error": f"GetDIBits 行数不符: {lines}/{height}",
                "window": info,
                "method": method,
            }

        bgra = buffer.raw
        rgb = bytearray(width * height * 3)
        stride = width * 4
        for y in range(height):
            row = bgra[y * stride : (y + 1) * stride]
            out_offset = y * width * 3
            rgb[out_offset : out_offset + width * 3 : 3] = row[2::4]
            rgb[out_offset + 1 : out_offset + width * 3 : 3] = row[1::4]
            rgb[out_offset + 2 : out_offset + width * 3 : 3] = row[0::4]

        write_png_rgb(out_png, width, height, bytes(rgb))
        non_zero = (len(rgb) - rgb.count(0)) / max(len(rgb), 1)
        return {
            "ok": True,
            "path": str(out_png),
            "width": width,
            "height": height,
            "method": method,
            "non_zero_ratio": round(non_zero, 6),
            "window": info,
        }
    finally:
        try:
            _gdi32.SelectObject(hdc_mem, old)
        except Exception:
            pass
        _gdi32.DeleteObject(hbmp)
        _gdi32.DeleteDC(hdc_mem)
        _user32.ReleaseDC(wt.HWND(hwnd), hdc_win)


def post_close(hwnd: int) -> bool:
    """向窗口投递 WM_CLOSE（0x0010），不模拟键鼠输入。"""
    return bool(_user32.PostMessageW(wt.HWND(hwnd), 0x0010, 0, 0))


def snap_pid(pid: int, out_dir: Path, tag: str = "", include_hidden: bool = False) -> dict:
    """
    对指定 PID 的顶层窗口逐个截图，返回清单（同时写入 manifest.json）。
    文件名：<tag>_<hwnd十六进制>_<类名>_<序号>.png
    """
    enable_dpi_awareness()
    out_dir.mkdir(parents=True, exist_ok=True)
    windows = list_windows(pid, include_hidden=include_hidden)
    captures: list[dict] = []
    for index, info in enumerate(windows):
        if not info["visible"]:
            continue  # 隐藏窗口不截图，只记录在窗口清单里
        safe_class = re.sub(r"[^A-Za-z0-9_.-]+", "_", info["class"])[:32] or "win"
        prefix = f"{tag}_" if tag else ""
        name = f"{prefix}{info['hwnd_hex']}_{safe_class}_{index:02d}.png"
        result = capture_window(info["hwnd"], out_dir / name)
        result.setdefault("window", info)
        captures.append(result)

    manifest = {
        "pid": int(pid),
        "tag": tag,
        "captured_at": __import__("datetime").datetime.now().astimezone().isoformat(timespec="seconds"),
        "window_count": len(windows),
        "visible_count": sum(1 for w in windows if w["visible"]),
        "capture_count": sum(1 for c in captures if c.get("ok")),
        "windows": windows,
        "captures": captures,
    }
    manifest_path = out_dir / (f"manifest_{tag}.json" if tag else "manifest.json")
    manifest_path.write_text(
        __import__("json").dumps(manifest, ensure_ascii=False, indent=2), encoding="utf-8"
    )
    return manifest


# ---------------------------------------------------------------------------
# 只读系统检查
# ---------------------------------------------------------------------------


def check_run_entries() -> list[dict]:
    """只读列出 HKCU Run 中与花笺相关的自启动项（不修改注册表）。"""
    entries: list[dict] = []
    try:
        import winreg

        with winreg.OpenKey(
            winreg.HKEY_CURRENT_USER,
            r"Software\Microsoft\Windows\CurrentVersion\Run",
            0,
            winreg.KEY_READ,
        ) as key:
            index = 0
            while True:
                try:
                    name, value, _kind = winreg.EnumValue(key, index)
                except OSError:
                    break
                index += 1
                text = f"{name} {value}".lower()
                if "floral" in text or "花笺" in text:
                    entries.append({"name": name, "value": str(value)})
    except OSError:
        return entries
    return entries
