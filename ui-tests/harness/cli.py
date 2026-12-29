"""命令行入口：单选/多选场景执行、结果输出与退出清理。

用法示例（在 floral-native 目录下）：
    python ui-tests/run.py --exe target/release/floral-native.exe --scenario main_write
    python ui-tests/run.py --exe target/release/floral-native.exe --all --out target/ui-tests/r1
    python ui-tests/run.py --list
    python ui-tests/run.py --self-test

安全约束：
- --exe 必须显式指定，工具不会自动猜测个人安装目录。
- 每次场景使用全新的系统临时工作区，退出后清理；仅保留 --out 指定的报告。
- 只结束本工具启动的进程 PID，绝不终止无关进程。
"""

from __future__ import annotations

import argparse
import hashlib
import sys
import time
import uuid
from pathlib import Path
from typing import List, Optional

# 允许以 `python ui-tests/run.py` 或 `python -m harness.cli` 两种方式运行
_THIS_FILE = Path(__file__).resolve()
_UI_TESTS_DIR = _THIS_FILE.parents[1]
_FLORAL_NATIVE_DIR = _UI_TESTS_DIR.parent
if str(_UI_TESTS_DIR) not in sys.path:
    sys.path.insert(0, str(_UI_TESTS_DIR))

from harness import metrics, win32  # noqa: E402
from harness.profile import UiProfile  # noqa: E402
from harness.report import RunReport, ScenarioResult, environment_info, now_iso  # noqa: E402
from harness.scenarios import SCENARIOS, ScenarioContext, list_scenarios  # noqa: E402
from harness.selfcheck import run_self_test  # noqa: E402


def _sha256(path: Path) -> str:
    if not path.is_file():
        return ""
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _print_result(result: ScenarioResult) -> None:
    icon = {"pass": "通过", "fail": "失败", "blocked": "受阻", "skipped": "跳过", "error": "错误"}.get(
        result.status, result.status
    )
    print(f"[{icon}] {result.name} ({result.scenario_id})  耗时 {result.duration_ms:.1f} ms", flush=True)
    for check in result.checks:
        mark = "  ✓" if check.ok else "  ✗"
        detail = ""
        if not check.ok:
            detail = f"  期望={check.expected!r} 实际={check.actual!r}"
        print(f"{mark} {check.name}{detail}", flush=True)
    if result.error:
        print(f"  说明: {result.error}", flush=True)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="floral-ui-tests",
        description="花笺原生程序黑盒交互验收工具（定向 Win32 消息，仅操作自己启动的进程）",
    )
    parser.add_argument("--exe", help="被测 floral-native.exe 的显式路径")
    parser.add_argument("--scenario", action="append", default=[],
                        help="单选场景 ID，可重复；与 --all 互斥")
    parser.add_argument("--all", action="store_true", help="运行全部场景")
    parser.add_argument("--list", action="store_true", help="列出全部场景 ID 与说明")
    parser.add_argument("--self-test", action="store_true", help="仅做离线自检，不启动任何桌面程序")
    parser.add_argument("--self-test-gui", action="store_true",
                        help="可选链路自检：启动最小合成窗口验证定向消息（会短暂弹出窗口）")
    parser.add_argument("--src", default=str(_FLORAL_NATIVE_DIR / "src"),
                        help="源码目录（默认 floral-native/src，用于自动扫描界面线索）")
    parser.add_argument("--out", default="", help="报告输出目录（默认 target/ui-tests/<run_id>）")
    parser.add_argument("--args", default="", help="附加给被测程序的命令行参数（空格分隔）")
    parser.add_argument("--launch-timeout-ms", type=int, default=15000, help="等待主窗出现的超时毫秒数")
    parser.add_argument("--keep-workspace", action="store_true", help="保留临时工作区（仅调试用，不自动删除）")
    return parser


def main(argv: Optional[List[str]] = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    if args.list:
        for sid, desc in list_scenarios():
            print(f"{sid:<16} {desc}")
        return 0

    if args.self_test:
        return run_self_test(with_gui_target=False)
    if args.self_test_gui:
        return run_self_test(with_gui_target=True)

    if not args.exe:
        parser.error("必须通过 --exe 显式指定被测 floral-native.exe 路径（工具不会自动猜测安装位置）")
    exe_path = Path(args.exe).expanduser().resolve()
    if not exe_path.is_file():
        parser.error(f"被测程序不存在: {exe_path}")

    selected: List[str] = []
    if args.all:
        selected = list(SCENARIOS.keys())
    elif args.scenario:
        for sid in args.scenario:
            if sid not in SCENARIOS:
                parser.error(f"未知场景: {sid}（可用: {', '.join(SCENARIOS)}）")
            if sid not in selected:
                selected.append(sid)
    if not selected:
        parser.error("请用 --scenario 指定场景，或使用 --all 运行全部场景")

    src_dir = Path(args.src).expanduser().resolve()
    profile = UiProfile.from_source(src_dir)
    extra_args = [part for part in args.args.split() if part]
    ctx = ScenarioContext(
        exe_path=exe_path,
        src_dir=src_dir,
        profile=profile,
        keep_workspace=args.keep_workspace,
        extra_args=extra_args,
        launch_timeout_ms=args.launch_timeout_ms,
    )

    run_id = time.strftime("%Y%m%d-%H%M%S") + "-" + uuid.uuid4().hex[:6]
    report = RunReport(
        run_id=run_id,
        exe_path=str(exe_path),
        exe_sha256=_sha256(exe_path),
        source_hints=profile.hints_dict(),
        qa_reuse=metrics.qa_sources(),
        environment=environment_info(),
    )
    print(f"运行 {run_id}：被测程序 {exe_path}", flush=True)
    print(f"源码线索：{profile.describe()}", flush=True)
    print(f"复用 qa/：{report.qa_reuse}", flush=True)

    for sid in selected:
        _desc, func = SCENARIOS[sid]
        try:
            result = func(ctx)
        except Exception as exc:  # 场景内部异常不吞掉，落盘为 error
            result = ScenarioResult(sid, SCENARIOS[sid][0], error=f"{type(exc).__name__}: {exc}")
            result.finish()
        if sid == selected[0]:
            report.identity = result.evidence.get("identity", {})
        report.add(result)
        _print_result(result)

    report.finished_at = now_iso()
    out_dir = Path(args.out).expanduser().resolve() if args.out else (
        _FLORAL_NATIVE_DIR / "target" / "ui-tests" / run_id
    )
    paths = report.write(out_dir)
    summary = report.summary()
    print(f"汇总：{summary['by_status']}（共 {summary['total']} 项）", flush=True)
    print(f"报告：{paths['markdown']}", flush=True)
    print(f"数据：{paths['json']}", flush=True)
    # 退出码：全部通过或受阻不算失败？按严格口径：有 fail/error 返回 1
    failed = summary["by_status"].get("fail", 0) + summary["by_status"].get("error", 0)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
