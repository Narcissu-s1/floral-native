"""离线自检：不启动任何桌面程序，验证工具链本身是否正确。

默认 `--self-test` 只做纯离线检查（不创建任何窗口、不启动任何子进程）：
1. 导入与语法：全部模块可导入，场景注册表完整。
2. 隔离工作区：config.json / metadata.json 字段正确、路径全部位于临时根目录内。
3. Win32 封装：本进程自身可被查询、PID 校验拒绝向非本进程窗口发消息。
4. 源码扫描：对 src 目录（若存在）执行扫描并打印线索，不修改源码。
5. 报告渲染：ScenarioResult / RunReport 可正常落盘为 JSON 与 Markdown。

`--self-test-gui` 是可选链路自检：启动一个由本工具临时生成的最小合成窗口
（System.Windows.Forms 多行文本框，900ms 后写盘），验证定向消息与磁盘核对
链路。该模式会短暂弹出合成窗口，由使用者显式选择是否运行。
"""

from __future__ import annotations

import json
import subprocess
import tempfile
import time
import uuid
from pathlib import Path
from typing import List, Tuple

from . import metrics, win32
from .contract import scan_contract
from .driver import FloralApp, WindowNotFoundError
from .profile import UiProfile
from .report import RunReport, ScenarioResult, now_iso
from .scenarios import SCENARIOS
from .workspace import IsolatedWorkspace, make_note

FLORAL_NATIVE_DIR = Path(__file__).resolve().parents[2]

# 最小 WinForms 合成目标（仅 --self-test-gui 使用）：
# 窗口标题「花笺」，含多行 TextBox，900ms 防抖后把正文与 metadata.json 写入隔离目录。
_FAKE_TARGET_PS = r"""
param([string]$DataDir, [string]$Title)
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$form = New-Object System.Windows.Forms.Form
$form.Text = $Title
$form.Width = 800
$form.Height = 600
$form.StartPosition = 'Manual'
$form.Left = 40
$form.Top = 40
$edit = New-Object System.Windows.Forms.TextBox
$edit.Multiline = $true
$edit.AcceptsReturn = $true
$edit.ScrollBars = 'Vertical'
$edit.Dock = 'Fill'
$edit.Font = New-Object System.Drawing.Font('Microsoft YaHei UI', 14)
$form.Controls.Add($edit)
$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 900
$timer.Add_Tick({
    $text = $edit.Text
    if ([string]::IsNullOrEmpty($text)) { return }
    $dir = Join-Path $DataDir 'notes'
    if (-not (Test-Path $dir)) { New-Item -ItemType Directory -Path $dir -Force | Out-Null }
    $id = 'fake-note-1'
    $file = Join-Path $dir "$id.md"
    [System.IO.File]::WriteAllText($file, $text, (New-Object System.Text.UTF8Encoding($false)))
    $meta = @{ notes = @(@{ id = $id; title = 'fake'; fileName = "$id.md"; category = ''; createdAt = '2026-01-01T00:00:00Z'; updatedAt = '2026-01-01T00:00:00Z'; wordCount = $text.Length; preview = $text }) } | ConvertTo-Json -Depth 5
    [System.IO.File]::WriteAllText((Join-Path $DataDir 'metadata.json'), $meta, (New-Object System.Text.UTF8Encoding($false)))
})
$timer.Start()
[System.Windows.Forms.Application]::Run($form)
"""


class SelfCheck:
    def __init__(self) -> None:
        self.results: List[Tuple[str, bool, str]] = []

    def check(self, name: str, ok: bool, detail: str = "") -> bool:
        self.results.append((name, bool(ok), detail))
        mark = "通过" if ok else "失败"
        line = f"[{mark}] {name}" + (f" — {detail}" if detail else "")
        print(line, flush=True)
        return bool(ok)

    def ok(self) -> bool:
        return all(item[1] for item in self.results)


def _check_imports(sc: SelfCheck) -> None:
    sc.check("场景注册表完整", set(SCENARIOS) == {
        "main_write", "pad_pin", "cross_window", "reopen",
        "open_external", "draft_conflict", "cycle_100", "resident_tiles",
    }, f"共 {len(SCENARIOS)} 个场景")


def _check_workspace(sc: SelfCheck) -> None:
    with IsolatedWorkspace() as ws:
        note = make_note("合成标题", "第一行\n第二行")
        ws.initialize(notes=[note])
        cfg = ws.read_config()
        meta = ws.read_metadata()
        sc.check("工作区位于系统临时目录",
                 str(ws.root).lower().startswith(str(Path(tempfile.gettempdir()).resolve()).lower()),
                 str(ws.root))
        sc.check("config.json 的 dataDir 指向隔离数据目录", Path(cfg["dataDir"]) == ws.data_dir)
        sc.check("metadata.json 含合成笔记", len(meta["notes"]) == 1 and meta["notes"][0]["id"] == note.id)
        sc.check("合成笔记正文可读", ws.read_note_content(note.file_name) == "第一行\n第二行")
        env = ws.environment()
        sc.check("隔离环境变量已设置",
                 env["FLORAL_NOTEPAPER_CONFIG_DIR"] == str(ws.config_dir)
                 and env["FLORAL_NOTEPAPER_DATA_DIR"] == str(ws.data_dir))
        try:
            ws.assert_inside(Path.home() / "outside.txt")
            outside_rejected = False
        except ValueError:
            outside_rejected = True
        sc.check("工作区拒绝外部路径", outside_rejected)
        snapshot = ws.snapshot_tree()
        sc.check("数据目录快照可生成", any(k.endswith(".md") for k in snapshot), f"{len(snapshot)} 个文件")
        root = ws.root
    sc.check("退出后临时工作区已清理", not root.exists(), str(root))


def _check_win32_basics(sc: SelfCheck) -> None:
    me = win32.kernel32.GetCurrentProcessId()
    image = win32.get_process_image_path(me)
    sc.check("可读取本进程镜像路径", bool(image), image or "")
    times = win32.get_process_times(me)
    sc.check("可读取本进程创建时间", times is not None and times["creation_filetime"] > 0)
    sample = metrics.sample_process_rich(me)
    sc.check("可采样本进程资源",
             sample is not None and sample.get("working_set_mib") is not None,
             f"working_set={sample.get('working_set_mib') if sample else None} MiB")
    windows = win32.enum_process_windows(me)
    sc.check("可枚举本进程窗口", isinstance(windows, list), f"{len(windows)} 个")
    # PID 校验：桌面窗口不属于本进程，必须被拒绝（只做本地校验，不实际发送）
    desktop = win32.user32.GetDesktopWindow()
    try:
        win32.send_message(desktop, me, win32.WM_NULL)
        rejected = False
    except win32.TargetProcessError:
        rejected = True
    sc.check("PID 不匹配时拒绝发送消息", rejected)
    sc.check("进程存活检测正确", win32.is_process_alive(me))
    # 结构体大小核对（x64 下指针 8 字节）
    import ctypes

    sc.check(
        "结构体大小符合 x64 布局",
        ctypes.sizeof(win32.PROCESSENTRY32W) >= 560 and ctypes.sizeof(win32.PROCESS_MEMORY_COUNTERS_EX) >= 80,
        f"PROCESSENTRY32W={ctypes.sizeof(win32.PROCESSENTRY32W)} "
        f"PROCESS_MEMORY_COUNTERS_EX={ctypes.sizeof(win32.PROCESS_MEMORY_COUNTERS_EX)} bytes",
    )


def _check_source_scan(sc: SelfCheck) -> dict:
    src_dir = FLORAL_NATIVE_DIR / "src"
    contract = scan_contract(src_dir)
    sc.check("源码契约扫描可执行（src 缺失时返回空契约）", contract is not None)
    print(f"    契约摘要：{contract.summary()}", flush=True)
    if contract.files_scanned:
        sc.check("契约扫描发现宿主/主窗类名之一",
                 bool(contract.host_class or contract.main_class or contract.pad_class),
                 f"host={contract.host_class} main={contract.main_class} pad={contract.pad_class}")
        sc.check("契约扫描识别到自定义消息", len(contract.messages) >= 1,
                 f"{sorted(contract.messages)}")
        profile = UiProfile.from_source(src_dir)
        sc.check("UiProfile 可由契约构建", profile.message("WM_CHANGED") is not None,
                 f"WM_CHANGED={profile.message('WM_CHANGED')}")
    return contract.to_dict()


def _check_report(sc: SelfCheck) -> None:
    result = ScenarioResult("selfcheck", "报告渲染自检")
    result.check("示例检查", True, expected=1, actual=1)
    result.finish()
    report = RunReport(run_id="selfcheck", exe_path="<none>")
    report.add(result)
    report.finished_at = now_iso()
    with tempfile.TemporaryDirectory(prefix="floral-ui-report-") as tmp:
        paths = report.write(Path(tmp))
        payload = json.loads(Path(paths["json"]).read_text(encoding="utf-8"))
        md = Path(paths["markdown"]).read_text(encoding="utf-8")
        sc.check("报告 JSON 可解析", payload["summary"]["by_status"].get("pass") == 1)
        sc.check("报告 Markdown 含场景名", "报告渲染自检" in md)


def _check_fake_target(sc: SelfCheck) -> None:
    """可选链路自检：启动最小的合成 WinForms 目标，验证定向消息与 900ms 磁盘核对。

    该检查会短暂弹出合成窗口；仅当调用方显式传入 --self-test-gui 时执行。
    启动方式为 `powershell.exe -NoProfile -STA -Command <脚本>`，不绕过执行策略。
    """
    with IsolatedWorkspace() as ws:
        ws.initialize()
        title = "花笺"
        powershell = "powershell.exe"
        command = [
            powershell, "-NoProfile", "-STA", "-Command",
            _FAKE_TARGET_PS, "-DataDir", str(ws.data_dir), "-Title", title,
        ]
        app = FloralApp(Path(powershell), ws, command=command, launch_timeout_ms=15000)
        try:
            app.start()
            identity = app.identity()
            sc.check("合成目标进程身份核对", identity["matches_launch_creation"], f"pid={app.pid}")
            profile = UiProfile()
            try:
                main = app.wait_for_window(profile.is_main, 12000, description="合成主窗")
            except WindowNotFoundError as exc:
                sc.check("发现合成主窗", False, str(exc)[:200])
                return
            sc.check("合成主窗可见且 PID 一致", main.visible and main.pid == app.pid,
                     f"hwnd={main.hwnd} title={main.title!r} class={main.class_name}")
            children = profile.find_children(app, main.hwnd)
            classes = sorted({c["class_name"] for c in children})
            sc.check("合成主窗含子控件", len(children) >= 1, f"类名: {classes}")

            def _area(info: dict) -> int:
                rect = info.get("rect") or (0, 0, 0, 0)
                return (rect[2] - rect[0]) * (rect[3] - rect[1])

            editor = max(children, key=_area)["hwnd"]
            text = f"离线自检中文第一行 {uuid.uuid4().hex[:6]}\n第二行 mixed 123"
            ok_set, _ = app.set_text(editor, text)
            readback = app.get_text(editor)
            sc.check("WM_SETTEXT 写入中文多行并回读", ok_set and readback == text,
                     f"ok={ok_set} readback={readback!r}")
            app.type_text(editor, "。")
            after_char = app.get_text(editor)
            sc.check("WM_CHAR 定向追加字符", after_char == text + "。", repr(after_char))
            started = time.perf_counter()
            saved = ws.wait_for_note_file(
                lambda m: ws.read_note_content(m.get("fileName", ""), m.get("category", "")) == text + "。",
                timeout_ms=4000,
            )
            sc.check("900ms 后从磁盘核对到一致正文", saved is not None,
                     f"耗时 {(time.perf_counter() - started) * 1000:.0f} ms")
            stats = metrics.collect_window_and_handle_stats(app)
            sc.check("资源采样含句柄与窗口数",
                     stats.get("handle_count") is not None and stats.get("window_count", 0) >= 1,
                     f"handles={stats.get('handle_count')} windows={stats.get('window_count')} "
                     f"gdi={stats.get('gdi_objects')} ws={stats['memory'].get('sum_working_set_mib')}")
            try:
                app.send(win32.user32.GetDesktopWindow(), win32.WM_NULL)
                rejected = False
            except win32.TargetProcessError:
                rejected = True
            sc.check("驱动层拒绝向非被测进程窗口发消息", rejected)
            app.close_window(main.hwnd, timeout_ms=2000)
            wait_closed = win32.wait_until(
                lambda: not win32.is_window(main.hwnd) or not win32.is_window_visible(main.hwnd), 4000
            )
            sc.check("WM_CLOSE 关闭合成主窗", wait_closed)
        finally:
            outcome = app.stop()
            sc.check("退出清理只结束本次启动的 PID", outcome.get("pid") == app.pid,
                     f"pid={outcome.get('pid')} terminated={outcome.get('terminated')}")
            sc.check("退出后进程不再存活", not app.is_alive())


def run_self_test(with_gui_target: bool = False) -> int:
    print("== 花笺原生交互验收工具 · 离线自检 ==", flush=True)
    sc = SelfCheck()
    _check_imports(sc)
    _check_workspace(sc)
    _check_win32_basics(sc)
    _check_source_scan(sc)
    _check_report(sc)
    if with_gui_target:
        print("-- 可选链路自检（启动最小合成窗口）--", flush=True)
        _check_fake_target(sc)
    else:
        print("（未启动任何窗口；链路自检请显式使用 --self-test-gui）", flush=True)
    total = len(sc.results)
    passed = sum(1 for _, ok, _ in sc.results if ok)
    print(f"自检结果：{passed}/{total} 通过", flush=True)
    return 0 if sc.ok() else 1
