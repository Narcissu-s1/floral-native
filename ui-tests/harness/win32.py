"""Win32 定向消息与只读系统查询的轻量封装。

设计约束（与任务要求一一对应）：
1. 只通过 ctypes 调用 Windows 系统 DLL，不引入第三方依赖。
2. 只对「本工具自己启动的进程」的 HWND 发送消息，且每次操作前严格核对 PID。
3. 不使用全局键鼠注入（SendInput/keybd_event/mouse_event），不操作剪贴板，
   不修改注册表，不访问个人数据目录，不终止无关进程。
4. 所有跨进程缓冲区使用 ctypes 分配，显式释放，避免句柄/内存泄漏。

注释中的常量值均来自 Windows SDK 头文件（WinUser.h 等）。
"""

from __future__ import annotations

import ctypes
import ctypes.wintypes as wt
import time
from typing import Callable, Iterable, List, Optional, Sequence, Tuple

# ---------------------------------------------------------------------------
# DLL 与常用常量
# ---------------------------------------------------------------------------

user32 = ctypes.WinDLL("user32", use_last_error=True)
kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
psapi = ctypes.WinDLL("psapi", use_last_error=True)
shell32 = ctypes.WinDLL("shell32", use_last_error=True)

# 窗口消息（WinUser.h）
WM_NULL = 0x0000
WM_CREATE = 0x0001
WM_DESTROY = 0x0002
WM_MOVE = 0x0003
WM_SIZE = 0x0005
WM_ACTIVATE = 0x0006
WM_SETFOCUS = 0x0007
WM_KILLFOCUS = 0x0008
WM_SETTEXT = 0x000C
WM_GETTEXT = 0x000D
WM_GETTEXTLENGTH = 0x000E
WM_PAINT = 0x000F
WM_CLOSE = 0x0010
WM_QUIT = 0x0012
WM_QUERYENDSESSION = 0x0011
WM_SHOWWINDOW = 0x0018
WM_GETMINMAXINFO = 0x0024
WM_DRAWITEM = 0x002B
WM_SETICON = 0x0080
WM_NCDESTROY = 0x0082
WM_GETDLGCODE = 0x0087
WM_KEYDOWN = 0x0100
WM_KEYUP = 0x0101
WM_CHAR = 0x0102
# 鼠标消息（WinUser.h）：仅用于向目标 HWND 定向投递，不涉及全局鼠标状态
WM_MOUSEMOVE = 0x0200
WM_LBUTTONDOWN = 0x0201
WM_LBUTTONUP = 0x0202
WM_LBUTTONDBLCLK = 0x0203
WM_RBUTTONDOWN = 0x0204
WM_RBUTTONUP = 0x0205
WM_COMMAND = 0x0111
WM_COPYDATA = 0x004A
EM_SETSEL = 0x00B1  # 编辑控件：选中 [wParam, lParam) 文本范围（-1,-1 为全选）
WM_SYSCOMMAND = 0x0112
WM_TIMER = 0x0113
WM_IME_STARTCOMPOSITION = 0x010D
WM_IME_COMPOSITION = 0x010F
WM_IME_ENDCOMPOSITION = 0x010E
WM_CTLCOLOREDIT = 0x0133
WM_APP = 0x8000
WM_APP_CHANGED = WM_APP + 10       # 跨窗笔记变更通知
WM_APP_CONFIG = WM_APP + 11        # 配置变更通知
WM_APP_CAN_QUIT = WM_APP + 12      # 退出前同步询问
WM_APP_DO_QUIT = WM_APP + 13       # 要求销毁
WM_APP_PREVIEW_TASK = WM_APP + 40  # 预览任务点击
WM_APP_PREVIEW_SCROLL = WM_APP + 41  # 预览用户滚动

# 窗口样式（WinUser.h）
GWL_STYLE = -16
GWL_EXSTYLE = -20
WS_VISIBLE = 0x10000000
WS_CAPTION = 0x00C00000
WS_CHILD = 0x40000000
WS_POPUP = 0x80000000
WS_EX_TOOLWINDOW = 0x00000080
WS_EX_TOPMOST = 0x00000008
WS_EX_APPWINDOW = 0x00040000
GWL_HWNDPARENT = -8

# ShowWindow
SW_HIDE = 0
SW_SHOWNORMAL = 1
SW_SHOW = 5
SW_RESTORE = 9

# 进程访问权限
PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
PROCESS_QUERY_INFORMATION = 0x0400
PROCESS_VM_READ = 0x0010
PROCESS_SET_QUOTA = 0x0100
PROCESS_TERMINATE = 0x0001
SYNCHRONIZE = 0x00100000
THREAD_QUERY_INFORMATION = 0x0040

# OpenProcess 失败时 GetLastError 常见值
ERROR_INVALID_PARAMETER = 87
ERROR_ACCESS_DENIED = 5

# 等待
WAIT_OBJECT_0 = 0x00000000
WAIT_TIMEOUT = 0x00000102

# SMTO_* 发送消息超时选项
SMTO_ABORTIFHUNG = 0x0002
SMTO_BLOCK = 0x0001
SMTO_NORMAL = 0x0000

# GetWindow 命令
GW_HWNDFIRST = 0
GW_HWNDLAST = 1
GW_HWNDNEXT = 2
GW_HWNDPREV = 3
GW_OWNER = 4
GW_CHILD = 5
GW_ENABLEDPOPUP = 6

# 进程快照
TH32CS_SNAPPROCESS = 0x00000002
INVALID_HANDLE_VALUE = ctypes.c_void_p(-1).value
MAX_PATH = 260
MAX_PATH_LONG = 32768


class FILETIME(ctypes.Structure):
    _fields_ = [("dwLowDateTime", wt.DWORD), ("dwHighDateTime", wt.DWORD)]


class PROCESSENTRY32W(ctypes.Structure):
    _fields_ = [
        ("dwSize", wt.DWORD),
        ("cntUsage", wt.DWORD),
        ("th32ProcessID", wt.DWORD),
        ("th32DefaultHeapID", ctypes.c_void_p),
        ("th32ModuleID", wt.DWORD),
        ("cntThreads", wt.DWORD),
        ("th32ParentProcessID", wt.DWORD),
        ("pcPriClassBase", wt.LONG),
        ("dwFlags", wt.DWORD),
        ("szExeFile", wt.WCHAR * MAX_PATH),
    ]


class PROCESS_MEMORY_COUNTERS_EX(ctypes.Structure):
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
    ]


class RECT(ctypes.Structure):
    _fields_ = [("left", wt.LONG), ("top", wt.LONG), ("right", wt.LONG), ("bottom", wt.LONG)]


class POINT(ctypes.Structure):
    _fields_ = [("x", wt.LONG), ("y", wt.LONG)]


class WINDOWPLACEMENT(ctypes.Structure):
    _fields_ = [
        ("length", wt.UINT),
        ("flags", wt.UINT),
        ("showCmd", wt.UINT),
        ("ptMinPosition", POINT),
        ("ptMaxPosition", POINT),
        ("rcNormalPosition", RECT),
    ]


class MSG(ctypes.Structure):
    _fields_ = [
        ("hwnd", wt.HWND),
        ("message", wt.UINT),
        ("wParam", ctypes.c_size_t),
        ("lParam", ctypes.c_ssize_t),
        ("time", wt.DWORD),
        ("pt", POINT),
    ]


class GUITHREADINFO(ctypes.Structure):
    _fields_ = [
        ("cbSize", wt.DWORD),
        ("flags", wt.DWORD),
        ("hwndActive", wt.HWND),
        ("hwndFocus", wt.HWND),
        ("hwndCapture", wt.HWND),
        ("hwndMenuOwner", wt.HWND),
        ("hwndMoveSize", wt.HWND),
        ("hwndCaret", wt.HWND),
        ("rcCaret", RECT),
    ]


class COPYDATASTRUCT(ctypes.Structure):
    _fields_ = [
        ("dwData", ctypes.c_size_t),
        ("cbData", wt.DWORD),
        ("lpData", ctypes.c_void_p),
    ]


class CREATESTRUCTW(ctypes.Structure):
    _fields_ = [
        ("lpCreateParams", ctypes.c_void_p),
        ("hInstance", wt.HINSTANCE),
        ("hMenu", wt.HMENU),
        ("hwndParent", wt.HWND),
        ("cy", ctypes.c_int),
        ("cx", ctypes.c_int),
        ("y", ctypes.c_int),
        ("x", ctypes.c_int),
        ("style", wt.LONG),
        ("lpszName", wt.LPCWSTR),
        ("lpszClass", wt.LPCWSTR),
        ("dwExStyle", wt.DWORD),
    ]


# ---------------------------------------------------------------------------
# 函数原型声明（显式设置 argtypes/restype，避免 64 位下指针截断）
# ---------------------------------------------------------------------------

user32.EnumWindows.argtypes = [ctypes.c_void_p, wt.LPARAM]
user32.EnumWindows.restype = wt.BOOL
user32.EnumChildWindows.argtypes = [wt.HWND, ctypes.c_void_p, wt.LPARAM]
user32.EnumChildWindows.restype = wt.BOOL
user32.IsWindow.argtypes = [wt.HWND]
user32.IsWindow.restype = wt.BOOL
user32.IsWindowVisible.argtypes = [wt.HWND]
user32.IsWindowVisible.restype = wt.BOOL
user32.IsWindowEnabled.argtypes = [wt.HWND]
user32.IsWindowEnabled.restype = wt.BOOL
user32.IsIconic.argtypes = [wt.HWND]
user32.IsIconic.restype = wt.BOOL
user32.IsZoomed.argtypes = [wt.HWND]
user32.IsZoomed.restype = wt.BOOL
user32.GetWindow.argtypes = [wt.HWND, wt.UINT]
user32.GetWindow.restype = wt.HWND
user32.GetParent.argtypes = [wt.HWND]
user32.GetParent.restype = wt.HWND
user32.GetWindowLongPtrW.argtypes = [wt.HWND, ctypes.c_int]
user32.GetWindowLongPtrW.restype = ctypes.c_ssize_t
user32.GetClassNameW.argtypes = [wt.HWND, wt.LPWSTR, ctypes.c_int]
user32.GetClassNameW.restype = ctypes.c_int
user32.GetWindowTextW.argtypes = [wt.HWND, wt.LPWSTR, ctypes.c_int]
user32.GetWindowTextW.restype = ctypes.c_int
user32.GetWindowTextLengthW.argtypes = [wt.HWND]
user32.GetWindowTextLengthW.restype = ctypes.c_int
user32.GetWindowRect.argtypes = [wt.HWND, ctypes.POINTER(RECT)]
user32.GetWindowRect.restype = wt.BOOL
user32.GetClientRect.argtypes = [wt.HWND, ctypes.POINTER(RECT)]
user32.GetClientRect.restype = wt.BOOL
user32.GetWindowThreadProcessId.argtypes = [wt.HWND, ctypes.POINTER(wt.DWORD)]
user32.GetWindowThreadProcessId.restype = wt.DWORD
user32.GetWindowPlacement.argtypes = [wt.HWND, ctypes.POINTER(WINDOWPLACEMENT)]
user32.GetWindowPlacement.restype = wt.BOOL
user32.GetGUIThreadInfo.argtypes = [wt.DWORD, ctypes.POINTER(GUITHREADINFO)]
user32.GetGUIThreadInfo.restype = wt.BOOL
user32.SendMessageTimeoutW.argtypes = [
    wt.HWND,
    wt.UINT,
    ctypes.c_size_t,
    ctypes.c_ssize_t,
    wt.UINT,
    wt.UINT,
    ctypes.POINTER(ctypes.c_size_t),
]
user32.SendMessageTimeoutW.restype = ctypes.c_ssize_t
user32.PostMessageW.argtypes = [wt.HWND, wt.UINT, ctypes.c_size_t, ctypes.c_ssize_t]
user32.PostMessageW.restype = wt.BOOL
user32.GetWindowThreadProcessId.restype = wt.DWORD
user32.GetDesktopWindow.restype = wt.HWND
user32.GetShellWindow.restype = wt.HWND
user32.GetForegroundWindow.restype = wt.HWND

kernel32.OpenProcess.argtypes = [wt.DWORD, wt.BOOL, wt.DWORD]
kernel32.OpenProcess.restype = wt.HANDLE
kernel32.CloseHandle.argtypes = [wt.HANDLE]
kernel32.CloseHandle.restype = wt.BOOL
kernel32.WaitForSingleObject.argtypes = [wt.HANDLE, wt.DWORD]
kernel32.WaitForSingleObject.restype = wt.DWORD
kernel32.GetProcessTimes.argtypes = [
    wt.HANDLE,
    ctypes.POINTER(FILETIME),
    ctypes.POINTER(FILETIME),
    ctypes.POINTER(FILETIME),
    ctypes.POINTER(FILETIME),
]
kernel32.GetProcessTimes.restype = wt.BOOL
kernel32.GetExitCodeProcess.argtypes = [wt.HANDLE, ctypes.POINTER(wt.DWORD)]
kernel32.GetExitCodeProcess.restype = wt.BOOL
kernel32.QueryFullProcessImageNameW.argtypes = [
    wt.HANDLE,
    wt.DWORD,
    wt.LPWSTR,
    ctypes.POINTER(wt.DWORD),
]
kernel32.QueryFullProcessImageNameW.restype = wt.BOOL
kernel32.CreateToolhelp32Snapshot.argtypes = [wt.DWORD, wt.DWORD]
kernel32.CreateToolhelp32Snapshot.restype = wt.HANDLE
kernel32.Process32FirstW.argtypes = [wt.HANDLE, ctypes.POINTER(PROCESSENTRY32W)]
kernel32.Process32FirstW.restype = wt.BOOL
kernel32.Process32NextW.argtypes = [wt.HANDLE, ctypes.POINTER(PROCESSENTRY32W)]
kernel32.Process32NextW.restype = wt.BOOL
kernel32.GetCurrentProcessId.restype = wt.DWORD
kernel32.GetCurrentThreadId.restype = wt.DWORD
kernel32.GetProcessHandleCount.argtypes = [wt.HANDLE, ctypes.POINTER(wt.DWORD)]
kernel32.GetProcessHandleCount.restype = wt.BOOL
kernel32.LocalFree.argtypes = [wt.HLOCAL]
kernel32.LocalFree.restype = wt.HLOCAL

psapi.GetProcessMemoryInfo.argtypes = [
    wt.HANDLE,
    ctypes.POINTER(PROCESS_MEMORY_COUNTERS_EX),
    wt.DWORD,
]
psapi.GetProcessMemoryInfo.restype = wt.BOOL

user32.GetGuiResources.argtypes = [wt.HANDLE, wt.DWORD]
user32.GetGuiResources.restype = wt.DWORD
kernel32.OpenProcess.restype = wt.HANDLE

# GetGuiResources 的 flags
GR_GDIOBJECTS = 0
GR_USEROBJECTS = 1


def get_gui_resources(pid: int) -> dict:
    """采样进程当前 GDI/USER 对象数量（用于判断位图、窗口句柄是否持续增长）。"""
    handle = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
    if not handle:
        return {"gdi_objects": None, "user_objects": None}
    try:
        gdi = user32.GetGuiResources(handle, GR_GDIOBJECTS)
        user = user32.GetGuiResources(handle, GR_USEROBJECTS)
        return {"gdi_objects": int(gdi), "user_objects": int(user)}
    finally:
        kernel32.CloseHandle(handle)


# ---------------------------------------------------------------------------
# 基础工具
# ---------------------------------------------------------------------------

def _last_error() -> int:
    return ctypes.get_last_error()


def get_class_name(hwnd: int) -> str:
    buf = ctypes.create_unicode_buffer(256)
    length = user32.GetClassNameW(hwnd, buf, len(buf))
    return buf.value[:length] if length > 0 else ""


def get_window_text(hwnd: int) -> str:
    """读取窗口标题（WM_GETTEXT 由系统内部完成，不会向目标窗口重入发送消息）。"""
    length = user32.GetWindowTextLengthW(hwnd)
    buf = ctypes.create_unicode_buffer(max(length + 1, 1))
    user32.GetWindowTextW(hwnd, buf, len(buf))
    return buf.value


def get_window_pid(hwnd: int) -> int:
    pid = wt.DWORD(0)
    user32.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
    return int(pid.value)


def get_window_thread_id(hwnd: int) -> int:
    pid = wt.DWORD(0)
    return int(user32.GetWindowThreadProcessId(hwnd, ctypes.byref(pid)))


def is_window(hwnd: int) -> bool:
    return bool(hwnd) and bool(user32.IsWindow(hwnd))


def is_window_visible(hwnd: int) -> bool:
    return bool(user32.IsWindowVisible(hwnd))


def get_window_rect(hwnd: int) -> Optional[Tuple[int, int, int, int]]:
    rect = RECT()
    if not user32.GetWindowRect(hwnd, ctypes.byref(rect)):
        return None
    return (rect.left, rect.top, rect.right, rect.bottom)


def get_dpi_for_window(hwnd: int) -> int:
    """读取窗口 DPI（Win10 1607+ 的 GetDpiForWindow；失败回退 96）。只读查询。"""
    try:
        func = user32.GetDpiForWindow
        func.argtypes = [wt.HWND]
        func.restype = wt.UINT
        dpi = int(func(wt.HWND(hwnd)))
        return dpi if dpi > 0 else 96
    except Exception:
        return 96


def get_client_rect(hwnd: int) -> Optional[Tuple[int, int, int, int]]:
    rect = RECT()
    if not user32.GetClientRect(hwnd, ctypes.byref(rect)):
        return None
    return (rect.left, rect.top, rect.right, rect.bottom)


def get_style(hwnd: int) -> int:
    return int(user32.GetWindowLongPtrW(hwnd, GWL_STYLE))


def get_ex_style(hwnd: int) -> int:
    return int(user32.GetWindowLongPtrW(hwnd, GWL_EXSTYLE))


def get_owner(hwnd: int) -> int:
    return int(user32.GetWindow(hwnd, GW_OWNER) or 0)


def get_parent(hwnd: int) -> int:
    return int(user32.GetParent(hwnd) or 0)


def get_window_placement(hwnd: int) -> Optional[dict]:
    placement = WINDOWPLACEMENT()
    placement.length = ctypes.sizeof(WINDOWPLACEMENT)
    if not user32.GetWindowPlacement(hwnd, ctypes.byref(placement)):
        return None
    return {
        "flags": placement.flags,
        "show_cmd": placement.showCmd,
        "min": (placement.ptMinPosition.x, placement.ptMinPosition.y),
        "max": (placement.ptMaxPosition.x, placement.ptMaxPosition.y),
        "normal": (
            placement.rcNormalPosition.left,
            placement.rcNormalPosition.top,
            placement.rcNormalPosition.right,
            placement.rcNormalPosition.bottom,
        ),
    }


# ---------------------------------------------------------------------------
# 枚举
# ---------------------------------------------------------------------------

def enum_top_windows() -> List[int]:
    result: List[int] = []

    @ctypes.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)
    def _callback(hwnd, _lparam):
        result.append(int(hwnd))
        return True

    user32.EnumWindows(_callback, 0)
    return result


def enum_child_windows(parent: int) -> List[int]:
    result: List[int] = []

    @ctypes.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)
    def _callback(hwnd, _lparam):
        result.append(int(hwnd))
        return True

    user32.EnumChildWindows(parent, _callback, 0)
    return result


def enum_process_windows(pid: int) -> List[dict]:
    """返回属于指定 PID 的全部顶层窗口快照（只读查询，不向窗口发消息）。"""
    windows: List[dict] = []
    for hwnd in enum_top_windows():
        if get_window_pid(hwnd) != pid:
            continue
        rect = get_window_rect(hwnd)
        windows.append(
            {
                "hwnd": hwnd,
                "class_name": get_class_name(hwnd),
                "title": get_window_text(hwnd),
                "visible": is_window_visible(hwnd),
                "style": get_style(hwnd),
                "ex_style": get_ex_style(hwnd),
                "owner": get_owner(hwnd),
                "rect": rect,
                "pid": pid,
            }
        )
    return windows


def list_process_children(pid: int) -> List[dict]:
    """通过 Toolhelp 快照列出指定 PID 的直接子进程（仅查询，不操作）。"""
    snapshot = kernel32.CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
    if snapshot == INVALID_HANDLE_VALUE:
        return []
    children: List[dict] = []
    try:
        entry = PROCESSENTRY32W()
        entry.dwSize = ctypes.sizeof(PROCESSENTRY32W)
        if not kernel32.Process32FirstW(snapshot, ctypes.byref(entry)):
            return []
        while True:
            if entry.th32ParentProcessID == pid:
                children.append(
                    {
                        "pid": int(entry.th32ProcessID),
                        "exe": entry.szExeFile,
                    }
                )
            if not kernel32.Process32NextW(snapshot, ctypes.byref(entry)):
                break
    finally:
        kernel32.CloseHandle(snapshot)
    return children


def get_process_image_path(pid: int) -> Optional[str]:
    handle = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
    if not handle:
        return None
    try:
        size = wt.DWORD(MAX_PATH_LONG)
        buf = ctypes.create_unicode_buffer(size.value)
        if kernel32.QueryFullProcessImageNameW(handle, 0, buf, ctypes.byref(size)):
            return buf.value
        return None
    finally:
        kernel32.CloseHandle(handle)


# ---------------------------------------------------------------------------
# 进程与资源采样
# ---------------------------------------------------------------------------

def get_process_times(pid: int) -> Optional[dict]:
    """读取进程创建时间（100ns 单位）与内核/用户时间，用于核对进程身份。"""
    handle = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
    if not handle:
        return None
    try:
        creation, exit_time, kernel, user = FILETIME(), FILETIME(), FILETIME(), FILETIME()
        if not kernel32.GetProcessTimes(
            handle,
            ctypes.byref(creation),
            ctypes.byref(exit_time),
            ctypes.byref(kernel),
            ctypes.byref(user),
        ):
            return None
        creation_value = (creation.dwHighDateTime << 32) | creation.dwLowDateTime
        kernel_value = (kernel.dwHighDateTime << 32) | kernel.dwLowDateTime
        user_value = (user.dwHighDateTime << 32) | user.dwLowDateTime
        return {
            "creation_filetime": creation_value,
            "kernel_seconds": kernel_value / 1e7,
            "user_seconds": user_value / 1e7,
        }
    finally:
        kernel32.CloseHandle(handle)


def sample_process(pid: int) -> Optional[dict]:
    """采集单个进程的内存、句柄与 CPU 时间。"""
    handle = kernel32.OpenProcess(
        PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_QUERY_INFORMATION | PROCESS_VM_READ,
        False,
        pid,
    )
    if not handle:
        return None
    try:
        counters = PROCESS_MEMORY_COUNTERS_EX()
        counters.cb = ctypes.sizeof(PROCESS_MEMORY_COUNTERS_EX)
        memory_ok = bool(
            psapi.GetProcessMemoryInfo(handle, ctypes.byref(counters), counters.cb)
        )
        handle_count = wt.DWORD(0)
        handles_ok = bool(kernel32.GetProcessHandleCount(handle, ctypes.byref(handle_count)))
        times = get_process_times(pid) or {}
        return {
            "pid": pid,
            "working_set_bytes": int(counters.WorkingSetSize) if memory_ok else None,
            "peak_working_set_bytes": int(counters.PeakWorkingSetSize) if memory_ok else None,
            "private_working_set_bytes": int(counters.PrivateUsage) if memory_ok else None,
            "pagefile_bytes": int(counters.PagefileUsage) if memory_ok else None,
            "handle_count": int(handle_count.value) if handles_ok else None,
            "kernel_seconds": times.get("kernel_seconds"),
            "user_seconds": times.get("user_seconds"),
            "timestamp": time.perf_counter(),
        }
    finally:
        kernel32.CloseHandle(handle)


def sample_process_tree(root_pid: int) -> dict:
    """采样被测进程及其直接/间接子进程（只读，不主动终止任何进程）。"""
    pids: List[int] = [root_pid]
    index = 0
    while index < len(pids):
        current = pids[index]
        index += 1
        for child in list_process_children(current):
            if child["pid"] not in pids:
                pids.append(child["pid"])
    samples = []
    for pid in pids:
        sample = sample_process(pid)
        if sample is not None:
            samples.append(sample)
    return {
        "root_pid": root_pid,
        "pids": pids,
        "processes": samples,
        "process_count": len(samples),
    }


def get_process_handle_count(pid: int) -> Optional[int]:
    handle = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
    if not handle:
        return None
    try:
        count = wt.DWORD(0)
        if kernel32.GetProcessHandleCount(handle, ctypes.byref(count)):
            return int(count.value)
        return None
    finally:
        kernel32.CloseHandle(handle)


def is_process_alive(pid: int) -> bool:
    handle = kernel32.OpenProcess(
        PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, False, pid
    )
    if not handle:
        return False
    try:
        return kernel32.WaitForSingleObject(handle, 0) == WAIT_TIMEOUT
    finally:
        kernel32.CloseHandle(handle)


# ---------------------------------------------------------------------------
# 定向消息发送（全部经过 PID 校验）
# ---------------------------------------------------------------------------

class TargetProcessError(RuntimeError):
    """目标 HWND 不属于本工具启动的被测进程时抛出。"""


def _ensure_target(hwnd: int, expected_pid: int) -> None:
    """发送任何消息前核对 HWND 有效且 PID 完全一致。"""
    if not hwnd or not is_window(hwnd):
        raise TargetProcessError(f"HWND 无效或已销毁: {hwnd}")
    actual_pid = get_window_pid(hwnd)
    if actual_pid != expected_pid:
        raise TargetProcessError(
            f"PID 不匹配，拒绝发送消息：期望 {expected_pid}，实际 {actual_pid}（HWND {hwnd}）"
        )


def send_message(hwnd: int, expected_pid: int, msg: int, wparam: int = 0, lparam: int = 0,
                 timeout_ms: int = 5000) -> Tuple[bool, int]:
    """同步定向发送消息并带超时，返回 (是否成功, 返回值)。

    使用 SendMessageTimeoutW 避免目标窗口卡死时无限阻塞；超时后返回 (False, 0)。
    """
    _ensure_target(hwnd, expected_pid)
    result = ctypes.c_size_t(0)
    flags = SMTO_ABORTIFHUNG | SMTO_BLOCK
    ok = user32.SendMessageTimeoutW(
        hwnd,
        msg,
        ctypes.c_size_t(wparam),
        ctypes.c_ssize_t(lparam),
        flags,
        timeout_ms,
        ctypes.byref(result),
    )
    return bool(ok), int(result.value)


def post_message(hwnd: int, expected_pid: int, msg: int, wparam: int = 0, lparam: int = 0) -> bool:
    """异步定向投递消息（不等待目标处理），仍先核对 PID。"""
    _ensure_target(hwnd, expected_pid)
    return bool(
        user32.PostMessageW(hwnd, msg, ctypes.c_size_t(wparam), ctypes.c_ssize_t(lparam))
    )


def set_window_text(hwnd: int, expected_pid: int, text: str, timeout_ms: int = 5000) -> Tuple[bool, int]:
    """通过 WM_SETTEXT 写入窗口文本（定向，不经全局键盘/剪贴板）。"""
    _ensure_target(hwnd, expected_pid)
    buf = ctypes.create_unicode_buffer(text)
    return send_message(hwnd, expected_pid, WM_SETTEXT, 0, ctypes.addressof(buf), timeout_ms)


def get_window_text_message(hwnd: int, expected_pid: int, timeout_ms: int = 3000) -> Optional[str]:
    """通过 WM_GETTEXT 读取目标窗口文本（用于 RichEdit/Edit 等子控件）。"""
    _ensure_target(hwnd, expected_pid)
    length = send_message(hwnd, expected_pid, WM_GETTEXTLENGTH, 0, 0, timeout_ms)
    if not length[0]:
        return None
    size = max(int(length[1]) + 1, 2)
    buf = ctypes.create_unicode_buffer(size)
    ok, _ = send_message(hwnd, expected_pid, WM_GETTEXT, size, ctypes.addressof(buf), timeout_ms)
    if not ok:
        return None
    # 标准 EDIT 与 RichEdit 的 WM_GETTEXT 返回 CRLF 换行，统一归一化为 LF
    return normalize_newlines(buf.value)


def send_char(hwnd: int, expected_pid: int, char: str, timeout_ms: int = 3000) -> bool:
    """定向投递 WM_CHAR（UTF-16 码元），模拟文本输入；不依赖全局键盘状态。

    注意：这里只向目标 HWND 发送 WM_CHAR，适用于标准 Edit/RichEdit 等控件；
    对于自绘窗口，程序可自行处理 WM_CHAR 或忽略它。
    `char` 必须是单个 UTF-16 码元（BMP 字符或代理项），由 `send_text_as_chars` 负责拆分。
    """
    if len(char) != 1:
        raise ValueError("send_char 每次只接受一个 UTF-16 码元")
    code_unit = ord(char)
    if code_unit > 0xFFFF:
        raise ValueError("send_char 不接受非 BMP 字符，请先拆分为 UTF-16 代理项")
    ok, _ = send_message(
        hwnd, expected_pid, WM_CHAR, code_unit, 1, timeout_ms
    )
    return ok


def send_enter(hwnd: int, expected_pid: int, timeout_ms: int = 3000) -> bool:
    """定向发送一次回车：WM_KEYDOWN(13) → WM_CHAR(13) → WM_KEYUP(13)。

    实测 RichEdit 只收到单个 WM_CHAR(13) 不会换行：Enter 在 WM_KEYDOWN(VK_RETURN)
    里处理，RichEdit 随后会忽略重复的 WM_CHAR(13)，因此按真实键盘顺序三连发送，
    对普通 EDIT / 自定义子类（依赖 WM_CHAR 插入换行）同样有效。
    """
    _ensure_target(hwnd, expected_pid)
    vk = 0x0D  # VK_RETURN
    scan = 0x1C
    lparam_down = 1 | (scan << 16)  # repeat=1, scan code
    lparam_up = 1 | (scan << 16) | (1 << 30) | (1 << 31)
    ok_down, _ = send_message(hwnd, expected_pid, WM_KEYDOWN, vk, lparam_down, timeout_ms)
    if not ok_down:
        return False
    send_message(hwnd, expected_pid, WM_CHAR, 0x0D, 1, timeout_ms)
    ok_up, _ = send_message(hwnd, expected_pid, WM_KEYUP, vk, lparam_up, timeout_ms)
    return ok_up


def send_text_as_chars(hwnd: int, expected_pid: int, text: str, timeout_ms: int = 3000) -> int:
    """逐码元定向发送 WM_CHAR，返回成功发送的码元数。

    与原版 Windows 编辑控件行为对齐：
      - 换行符 `\n`、`\r\n`、`\r` 统一通过 `send_enter` 发送
        （WM_KEYDOWN(VK_RETURN) → WM_CHAR(13) → WM_KEYUP(VK_RETURN)）：RichEdit 的 Enter
        在 WM_KEYDOWN 中处理，单发 WM_CHAR(13) 无效；返回值按 1 个码元计；
      - 非 BMP 字符（emoji 等）按 UTF-16 拆成两个代理项分别发送，
        RichEdit/Edit 收到一对高/低代理项后自动合成为一个字符。
    返回值按发送的码元计数（非 BMP 字符计 2）。
    """
    sent = 0
    i = 0
    n = len(text)
    while i < n:
        ch = text[i]
        if ch == "\r":
            # CR 或 CRLF 都只发一次回车
            if i + 1 < n and text[i + 1] == "\n":
                i += 1
            if send_enter(hwnd, expected_pid, timeout_ms):
                sent += 1
            else:
                return sent
            i += 1
            continue
        if ch == "\n":
            if send_enter(hwnd, expected_pid, timeout_ms):
                sent += 1
            else:
                return sent
            i += 1
            continue
        code = ord(ch)
        if code > 0xFFFF:
            # UTF-16 代理项对
            code -= 0x10000
            units = [0xD800 + (code >> 10), 0xDC00 + (code & 0x3FF)]
        else:
            units = [code]
        for unit in units:
            if send_char(hwnd, expected_pid, chr(unit), timeout_ms):
                sent += 1
            else:
                return sent
        i += 1
    return sent


def normalize_newlines(text: Optional[str]) -> Optional[str]:
    """把 CRLF / CR 统一为 LF，便于跨控件比较回读文本。"""
    if text is None:
        return None
    return text.replace("\r\n", "\n").replace("\r", "\n")


def send_ime_composition(hwnd: int, expected_pid: int, composing: str = "", result: str = "") -> bool:
    """定向发送 IME 合成开始/更新/结束消息。

    通过 WM_IME_STARTCOMPOSITION / WM_IME_COMPOSITION / WM_IME_ENDCOMPOSITION
    通知目标窗口进入或退出合成状态，用于验证「输入法合成期间不重设正文」。
    """
    _ensure_target(hwnd, expected_pid)
    ok1, _ = send_message(hwnd, expected_pid, WM_IME_STARTCOMPOSITION, 0, 0)
    ok2, _ = send_message(
        hwnd, expected_pid, WM_IME_COMPOSITION, 0, 0x0008  # GCS_COMPSTR
    )
    if result:
        ok3, _ = send_message(
            hwnd, expected_pid, WM_IME_COMPOSITION, 0, 0x0800  # GCS_RESULTSTR
        )
    else:
        ok3 = True
    ok4, _ = send_message(hwnd, expected_pid, WM_IME_ENDCOMPOSITION, 0, 0)
    return ok1 and ok2 and ok3 and ok4


def wait_until(predicate: Callable[[], bool], timeout_ms: int, interval_ms: int = 20) -> bool:
    """轮询等待条件成立，超时返回 False。"""
    deadline = time.perf_counter() + timeout_ms / 1000.0
    while time.perf_counter() < deadline:
        try:
            if predicate():
                return True
        except Exception:
            pass
        time.sleep(interval_ms / 1000.0)
    try:
        return bool(predicate())
    except Exception:
        return False


def get_window_info(hwnd: int) -> dict:
    """读取窗口的只读描述信息。"""
    rect = get_window_rect(hwnd)
    client = get_client_rect(hwnd)
    style = get_style(hwnd)
    ex_style = get_ex_style(hwnd)
    return {
        "hwnd": hwnd,
        "pid": get_window_pid(hwnd),
        "class_name": get_class_name(hwnd),
        "title": get_window_text(hwnd),
        "visible": is_window_visible(hwnd),
        "enabled": bool(user32.IsWindowEnabled(hwnd)),
        "iconic": bool(user32.IsIconic(hwnd)),
        "zoomed": bool(user32.IsZoomed(hwnd)),
        "style": style,
        "ex_style": ex_style,
        "has_caption": bool(style & WS_CAPTION) == WS_CAPTION,
        "is_tool_window": bool(ex_style & WS_EX_TOOLWINDOW),
        "is_topmost": bool(ex_style & WS_EX_TOPMOST),
        "rect": rect,
        "client": client,
        "owner": get_owner(hwnd),
        "parent": get_parent(hwnd),
    }


def send_mouse_click(hwnd: int, expected_pid: int, x: int, y: int, *,
                     button: str = "left", timeout_ms: int = 3000) -> Tuple[bool, bool]:
    """向指定窗口定向发送客户区鼠标按下/抬起消息（WM_LBUTTONDOWN/WM_LBUTTONUP 等）。

    仅投递消息到目标 HWND，不移动系统光标、不注入全局输入；用于操作自绘按钮
    （如便签的图钉按钮）。x/y 为客户区像素坐标，lParam = MAKELPARAM(x, y)。
    返回 (按下是否成功, 抬起是否成功)。
    """
    _ensure_target(hwnd, expected_pid)
    if button == "left":
        down, up, wparam = WM_LBUTTONDOWN, WM_LBUTTONUP, 0x0001  # MK_LBUTTON
    elif button == "right":
        down, up, wparam = WM_RBUTTONDOWN, WM_RBUTTONUP, 0x0002  # MK_RBUTTON
    else:
        raise ValueError(f"不支持的鼠标按键: {button}")
    lparam = ((y & 0xFFFF) << 16) | (x & 0xFFFF)
    ok_down, _ = send_message(hwnd, expected_pid, down, wparam, lparam, timeout_ms)
    ok_up, _ = send_message(hwnd, expected_pid, up, 0, lparam, timeout_ms)
    return ok_down, ok_up


def send_double_click(hwnd: int, expected_pid: int, x: int, y: int, *,
                      timeout_ms: int = 3000) -> bool:
    """向指定窗口定向发送左键双击（WM_LBUTTONDBLCLK）消息，用于钉屏双击回到编辑。"""
    _ensure_target(hwnd, expected_pid)
    lparam = ((y & 0xFFFF) << 16) | (x & 0xFFFF)
    ok, _ = send_message(hwnd, expected_pid, WM_LBUTTONDBLCLK, 0x0001, lparam, timeout_ms)
    return ok


def client_to_screen_point(hwnd: int, x: int, y: int) -> Tuple[int, int]:
    """把窗口客户区坐标转换为屏幕坐标（只读换算，不移动光标）。"""
    pt = POINT(x, y)
    user32.ClientToScreen(hwnd, ctypes.byref(pt))
    return pt.x, pt.y


def send_copydata(hwnd: int, expected_pid: int, magic: int, text: str,
                  timeout_ms: int = 3000) -> Tuple[bool, int]:
    """定向发送 WM_COPYDATA（UTF-16 文本 + 自定义标识），用于单实例转发协议。

    WM_COPYDATA 要求 lParam 指向发送进程内有效缓冲区；SendMessageTimeoutW 在
    同步调用期间缓冲区保持有效，跨进程由系统复制。调用前同样核对 PID。
    """
    _ensure_target(hwnd, expected_pid)
    encoded = text.encode("utf-16-le") + b"\x00\x00"
    buffer = ctypes.create_string_buffer(encoded, len(encoded))
    cds = COPYDATASTRUCT()
    cds.dwData = magic
    cds.cbData = len(encoded)
    cds.lpData = ctypes.cast(buffer, ctypes.c_void_p)
    result = ctypes.c_size_t(0)
    ok = user32.SendMessageTimeoutW(
        hwnd,
        WM_COPYDATA,
        ctypes.c_size_t(0),
        ctypes.addressof(cds),
        SMTO_ABORTIFHUNG | SMTO_BLOCK,
        timeout_ms,
        ctypes.byref(result),
    )
    return bool(ok), int(result.value)


def set_foreground_window(hwnd: int, expected_pid: int) -> bool:
    """定向把目标窗口设为前台（仅用于满足键盘焦点前置条件，仍核对 PID）。

    注意：这只是让目标窗口成为前台窗口以便其获得键盘焦点，不注入任何键鼠输入。
    """
    _ensure_target(hwnd, expected_pid)
    return bool(user32.SetForegroundWindow(hwnd))


def get_focus_info(pid: int) -> Optional[dict]:
    """查询目标进程 GUI 线程的焦点窗口（只读）。"""
    thread_id = None
    for hwnd in enum_process_windows(pid):
        thread_id = get_window_thread_id(hwnd["hwnd"])
        break
    if thread_id is None:
        return None
    info = GUITHREADINFO()
    info.cbSize = ctypes.sizeof(GUITHREADINFO)
    if not user32.GetGUIThreadInfo(thread_id, ctypes.byref(info)):
        return None
    return {
        "flags": info.flags,
        "hwnd_active": int(info.hwndActive or 0),
        "hwnd_focus": int(info.hwndFocus or 0),
        "hwnd_caret": int(info.hwndCaret or 0),
        "thread_id": thread_id,
    }
