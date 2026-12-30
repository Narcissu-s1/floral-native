# -*- coding: utf-8 -*-
"""花笺验收 · 预览任务勾选（可撤销）/ 撤销 / 预览与正文双向滚动（preview_check）。
仅标准库 + 同目录 qa 辅助模块；只向本次启动进程的窗口定向发消息，不用全局输入。
用法：python qa/preview_check.py --exe <exe绝对路径> --out <输出目录>
报告：<输出目录>/preview_check_report.json（0 通过，1 失败，3 预检跳过）。
"""
from __future__ import annotations

import argparse
import ctypes
import ctypes.wintypes as wt
import hashlib
import json
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import combo  # noqa: E402
import conflicts  # noqa: E402
import qa_win  # noqa: E402
import runner  # noqa: E402

WM_VSCROLL, SB_TOP, SB_BOTTOM = 0x0115, 6, 7
EM_GETFIRSTVISIBLELINE = 0x00CE
EM_UNDO, EM_CANUNDO = 0x00C7, 0x00C6  # RichEdit 撤销 / 可撤销查询
PREVIEW_CLASS = "FloralNativePreview"
_u32 = ctypes.WinDLL("user32", use_last_error=True)
_u32.GetClassNameW.argtypes = [wt.HWND, wt.LPWSTR, ctypes.c_int]


def find_preview(main: int) -> int:
    """在主窗子窗口中按类名查找预览子窗口。"""
    found: list[int] = []

    def cb(hwnd, _lp):
        buf = ctypes.create_unicode_buffer(128)
        _u32.GetClassNameW(hwnd, buf, 128)
        if buf.value == PREVIEW_CLASS:
            found.append(int(hwnd))
        return True

    _u32.EnumChildWindows(main, ctypes.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)(cb), 0)
    return found[0] if found else 0


def preview_frame(preview: int, path: Path) -> str:
    """预览使用自绘滚动条，直接比较窗口内容。"""
    result = qa_win.capture_window(preview, path)
    if not result["ok"]:
        raise RuntimeError(result["error"])
    return hashlib.sha256(path.read_bytes()).hexdigest()


def make_md() -> tuple[str, int]:
    """外部 md：emoji + 中文 + 两个同名任务 + 长文；返回 (内容, 第二个 [ 的 UTF-8 字节偏移)。"""
    long_text = "\n\n".join(f"第 {i} 段长文，含 emoji 😀 与中文，用于把预览撑得足够长以便滚动核对。" for i in range(1, 61))
    content = "# 预览验收 🚀\n\n- [ ] 复核实验数据\n- [ ] 复核实验数据\n\n" + long_text + "\n"
    content += "\n" + "".join(f"- 列表项 {i:03d}\n" for i in range(180))
    first = content.index("- [ ] 复核实验数据")
    second = content.index("- [ ] 复核实验数据", first + 1)
    return content, len(content[:second].encode("utf-8")) + 2


def run(exe: Path, out_dir: Path) -> dict:
    report: dict = {"checks": {}, "detail": {}, "errors": []}

    def record(name: str, ok: bool, detail: str = "") -> None:
        report["checks"][name] = bool(ok)
        print(f"[preview_check] {'PASS' if ok else 'FAIL'} {name}" + (f"：{detail}" if detail and not ok else ""), flush=True)
        if not ok:
            report["errors"].append(f"{name}: {detail}")

    out_dir.mkdir(parents=True, exist_ok=True)
    root = Path(tempfile.mkdtemp(prefix="floral-preview-", dir=str(out_dir))).resolve()
    env_vars, ext_dir = conflicts.prepare_isolated(root, external_auto_save=True)
    content, second_bracket = make_md()
    md_path = conflicts.write_external(ext_dir / "preview.md", content)
    report["detail"].update(md=str(md_path), second_bracket_utf8=second_bracket)
    job = qa_win.JobObject(kill_on_close=True)
    proc = runner.launch(exe, [str(md_path)], runner.build_env(env_vars), cwd=root, job=job)
    try:
        pid = proc.pid
        combo.wait_until(lambda: combo.enum_top_windows(pid, combo.HOST_CLASS), 20.0)
        main, _ = combo.wait_until(lambda: (combo.enum_top_windows(pid, combo.MAIN_CLASS, visible_only=True) or [0])[0], 20.0)
        if not main:
            raise RuntimeError("主窗未出现")
        main = int(main)
        body, _ = combo.wait_until(lambda: int(ctypes.windll.user32.GetDlgItem(main, combo.ID_BODY) or 0), 10.0)
        body = int(body or 0)
        if not body:
            raise RuntimeError("缺少 ID_BODY 子控件")
        ok_open, _ = combo.wait_until(lambda: conflicts.get_text(body, pid) == content, 8.0)
        record("external_md_loaded", bool(ok_open), "ID_BODY 正文与外部 md 不一致")

        # ---- 1. 任务：向主窗直接发 WM_APP+40，仅第二个 [x] ----
        conflicts.send_message(main, pid, 0x8000 + 40, second_bracket, 1)
        time.sleep(1.5)
        disk = md_path.read_text(encoding="utf-8")
        expected = content.replace("- [ ] 复核实验数据\n- [ ] 复核实验数据", "- [ ] 复核实验数据\n- [x] 复核实验数据", 1)
        report["detail"]["disk_after_task"] = disk
        record("disk_only_second_checked", disk == expected and disk.count("- [x]") == 1, "磁盘未只把第二个任务改为 [x]")
        record("body_only_second_checked", conflicts.get_text(body, pid) == expected, "RichEdit 正文未只把第二个任务改为 [x]")

        # ---- 2. 撤销：RichEdit 发 EM_UNDO，一次撤销即复原；记录 EM_CANUNDO 与返回值 ----
        can_before = conflicts.send_message(body, pid, EM_CANUNDO)
        undo_ret = conflicts.send_message(body, pid, EM_UNDO)
        can_after = conflicts.send_message(body, pid, EM_CANUNDO)
        time.sleep(1.5)
        body_undo = conflicts.get_text(body, pid)
        disk_undo = md_path.read_text(encoding="utf-8")
        report["detail"].update(can_undo_before=can_before, undo_ret=undo_ret, can_undo_after=can_after,
                                body_undo=body_undo, disk_undo=disk_undo)
        record("undo_once_restores_body", body_undo == content, f"一次 EM_UNDO 未复原（can前={can_before} 返回={undo_ret} 后={can_after}）")
        record("undo_restores_disk", disk_undo == content, "EM_UNDO 后磁盘未恢复原样")

        # ---- 3. 预览子窗口：存在，试双向滚动并记录实际变化 ----
        preview = find_preview(main)
        report["detail"]["preview_hwnd"] = preview
        record("preview_child_exists", bool(preview), "未找到 FloralNativePreview 子窗口")
        if preview:
            # 预览 -> 正文：子窗口滚到底，父窗 on_preview_scroll 驱动正文滚动
            conflicts.send_message(preview, pid, WM_VSCROLL, SB_TOP, 0)
            time.sleep(0.2)
            initial = preview_frame(preview, out_dir / "initial.png")
            b0 = conflicts.send_message(body, pid, EM_GETFIRSTVISIBLELINE)
            conflicts.send_message(preview, pid, WM_VSCROLL, SB_BOTTOM, 0)
            time.sleep(0.3)
            b1 = conflicts.send_message(body, pid, EM_GETFIRSTVISIBLELINE)
            report["detail"]["preview_to_body"] = {"before": b0, "after": b1}
            record("preview_scroll_drives_body", b1 != b0, f"正文首可见行未变化: {b0} -> {b1}")
            # 正文 -> 预览：正文滚到顶（EN_VSCROLL），父窗 on_body_scrolled 调预览 scroll_to
            p0 = preview_frame(preview, out_dir / "bottom.png")
            pages = [b1]
            for _ in range(3):
                conflicts.send_message(preview, pid, WM_VSCROLL, 2, 0)  # SB_PAGEUP
                time.sleep(0.2)
                pages.append(conflicts.send_message(body, pid, EM_GETFIRSTVISIBLELINE))
            report["detail"]["list_pages"] = pages
            record("long_list_preview_to_body", all(a > b > 0 for a, b in zip(pages, pages[1:])), str(pages))

            frames = []
            for index in range(3):
                conflicts.send_message(body, pid, WM_VSCROLL, 2, 0)
                time.sleep(0.2)
                frames.append(preview_frame(preview, out_dir / f"page-{index}.png"))
            record("long_list_body_to_preview", len(set(frames)) == len(frames), "连续翻页预览未变化")
            conflicts.send_message(body, pid, WM_VSCROLL, SB_TOP, 0)
            time.sleep(0.3)
            p1 = preview_frame(preview, out_dir / "top.png")
            report["detail"]["body_to_preview"] = {"before": p0, "after": p1}
            record("body_scroll_drives_preview", p1 == initial and p1 != p0, "回到顶部后预览未恢复初始内容")
    except Exception as exc:
        report["errors"].append(f"{type(exc).__name__}: {exc}")
    finally:
        conflicts.stop_process(job, proc)
    report["passed"] = bool(report["checks"]) and not report["errors"] and all(report["checks"].values())
    return report


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="预览任务勾选 / 撤销 / 双向滚动验收（仅定向消息）")
    parser.add_argument("--exe", required=True)
    parser.add_argument("--out", required=True)
    args = parser.parse_args(argv)
    exe = Path(args.exe).expanduser().resolve()
    out_dir = Path(args.out).expanduser().resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    if not exe.exists():
        print(f"[preview_check] 跳过：可执行文件不存在 {exe}", file=sys.stderr)
        return 3
    qa_win.enable_dpi_awareness()
    report = run(exe, out_dir)
    path = out_dir / "preview_check_report.json"
    path.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"[preview_check] 报告：{path} 通过={report['passed']}", flush=True)
    for err in report["errors"]:
        print(f"[preview_check] 错误：{err}", file=sys.stderr)
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
