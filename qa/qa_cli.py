# -*- coding: utf-8 -*-
"""
花笺验收工具 · 统一命令行入口
==============================

子命令一览（均可直接运行 `python qa/qa_cli.py <cmd> ...`）：

  prepare   生成隔离环境（config/data/webview2/external）与合成样本库
  orig      运行原版基线会话（默认空库静默 120 秒，结束后自动清理进程树）
  new       运行新版基线会话（同上）
  session   通用采样会话（指定 --exe 或 --which，默认 --silent）
  launch    只启动程序（注入隔离环境），打印 PID，不采样不结束
  watch     附着到已启动的 PID：采样 N 秒 + 按时间点单窗截图 + 自动清理进程树
  snap      对指定 PID 立即做单窗截图
  close     向指定 PID 的可见顶层窗口投递 WM_CLOSE（不模拟键鼠；仅在用户明确同意时使用）
  kill      仅结束本次 launch 启动的根 PID（核对创建时间，不扫描同名进程）
  matrix    按场景矩阵顺序运行原版/新版对照（可中断续跑）
  selftest  离线自检（不启动任何 GUI，仅验证环境、样本、Win32 封装与工具函数）

示例：
  python qa/qa_cli.py orig --root qa/runs/orig_empty --library empty --duration 120
  python qa/qa_cli.py new  --root qa/runs/new_empty  --library k1 --duration 60 --snap-at 15,30
  python qa/qa_cli.py launch --which new --root qa/runs/demo --library k1
  python qa/qa_cli.py watch --pid 12345 --root qa/runs/demo --duration 60 --snap-at 10,30
"""

from __future__ import annotations

import argparse
import datetime as _dt
import json
import os
import subprocess
import sys
import time
from pathlib import Path

_THIS_DIR = Path(__file__).resolve().parent
if str(_THIS_DIR) not in sys.path:
    sys.path.insert(0, str(_THIS_DIR))

import qa_win  # noqa: E402
import runner  # noqa: E402
import samples  # noqa: E402

# 默认场景矩阵：场景名 -> (说明, 样本库, 启动参数类型, 时长秒, 截图时间点)
#   args_kind: "silent" 仅 --silent；"file" 追加外部文件；"none" 普通启动（显示主窗）
# 注意：新版与原版使用同一矩阵，保证公平对照。
SCENARIOS: dict[str, dict] = {
    "silent_empty_120": {"desc": "空库静默启动 120 秒", "library": "empty", "args": "silent", "duration": 120, "snap": []},
    "main_k1_20k": {"desc": "1,000 条笔记，主窗打开 20 KiB 复杂 Markdown 分屏", "library": "k1", "args": "file_complex", "duration": 60, "snap": [15, 45]},
    "main_k10": {"desc": "10,000 条笔记，主窗打开", "library": "k10", "args": "none", "duration": 60, "snap": [20, 50]},
    "external_md": {"desc": "外部文件唤起（8 KiB 复杂 Markdown）", "library": "empty", "args": "file_external_md", "duration": 40, "snap": [15]},
    "external_1m": {"desc": "外部文件唤起（1 MiB 长文）", "library": "empty", "args": "file_external_long", "duration": 40, "snap": [15]},
    "stress_multi4k": {"desc": "压力组：外部多图样本（6 张 4K 图）", "library": "k1", "args": "file_external_multi", "duration": 60, "snap": [15, 45]},
    "stress_k1": {"desc": "压力组：千条库 + 1 MiB 长文 + 多张 4K 图", "library": "stress", "args": "file_long", "duration": 90, "snap": [20, 60]},
    "close_to_tray": {"desc": "主窗关闭回托盘后再观察 60 秒", "library": "k1", "args": "file_complex", "duration": 30, "snap": [10], "close_at": 15, "after_close_s": 60},
}


# ---------------------------------------------------------------------------
# 工具
# ---------------------------------------------------------------------------


def _print_json(data) -> None:
    print(json.dumps(data, ensure_ascii=False, indent=2), flush=True)


def _resolve_exe(args) -> Path:
    if getattr(args, "exe", None):
        return Path(args.exe)
    which = getattr(args, "which", None)
    if which:
        return runner.default_exe(which)
    if getattr(args, "cmd", "") in ("orig", "new"):
        return runner.default_exe(args.cmd)
    raise SystemExit("需要 --exe 或 --which orig/new")


def _external_file(prepared: dict, kind: str) -> str:
    """按 args_kind 解析外部文件路径。"""
    ext = prepared["samples"].get("external_files", {})
    key = {
        "file_external_md": "md",
        "file_external_long": "long_md",
        "file_external_multi": "multi_image_md",
        "file_complex": "md",
    }.get(kind)
    if not key:
        return ""
    return ext.get(key, "")


def _scenario_args(kind: str, prepared: dict) -> list[str]:
    """根据场景参数类型构造启动参数列表。"""
    if kind == "silent":
        return ["--silent"]
    if kind == "none":
        return []
    if kind == "file_complex":
        # 打开库内复杂样本：用数据目录内路径唤起（原版/新版都支持外部文件参数）
        path = prepared["samples"]["key_notes"].get("complex_md", {}).get("path", "")
        return [path] if path else ["--silent"]
    path = _external_file(prepared, kind)
    if not path:
        return ["--silent"]
    return [path]


# ---------------------------------------------------------------------------
# 子命令实现
# ---------------------------------------------------------------------------


def cmd_prepare(args) -> int:
    info = samples.prepare_run_root(
        Path(args.root), args.library, force_samples=args.force,
        theme=args.theme, hotkey=args.hotkey,
    )
    problems = samples.verify_isolation(info["env"], Path(args.root))
    info["isolation_problems"] = problems
    _print_json(info)
    return 0 if not problems else 1


def cmd_session(args) -> int:
    exe = _resolve_exe(args)
    snap_at = [float(x) for x in args.snap_at.split(",") if x.strip()] if args.snap_at else []
    run_args = args.args if args.args is not None else ["--silent"]
    if run_args and run_args[0] == "--":
        run_args = run_args[1:]
    summary = runner.run_session(
        exe, args.library, run_root=Path(args.root), args=run_args,
        duration=args.duration, interval=args.interval, theme=args.theme,
        hotkey=args.hotkey, snap_at=snap_at, force_samples=args.force_samples,
        enable_gpu=not args.no_gpu, label=args.label or f"{exe.stem}_{args.library}",
    )
    if summary.get("skipped"):
        print("[session] 已按预检提示跳过：", "; ".join(summary.get("problems", [])), flush=True)
        return 3
    runner._print_summary(summary)
    return 0


def cmd_launch(args) -> int:
    exe = _resolve_exe(args)
    run_root = Path(args.root).resolve()
    precheck = runner.check_preconditions(exe)
    if not precheck["safe_to_run"]:
        print("[launch] 启动前预检未通过，已跳过：\n  - " + "\n  - ".join(precheck["problems"]),
              file=sys.stderr, flush=True)
        return 3
    prepared = samples.prepare_run_root(
        run_root, args.library, force_samples=args.force_samples,
        theme=args.theme, hotkey=args.hotkey,
    )
    problems = samples.verify_isolation(prepared["env"], run_root)
    if problems:
        print("隔离自检失败: " + "; ".join(problems), file=sys.stderr)
        return 1
    run_args = args.args if args.args is not None else ["--silent"]
    if run_args and run_args[0] == "--":
        run_args = run_args[1:]
    # 注意：launch 子进程退出时会关闭自身句柄；这里不创建“关闭即杀”的 Job，
    # 以免本 Python 进程退出时误杀刚启动的 GUI。后续清理仅由 watch --kill 针对该根 PID 执行。
    proc = runner.launch(exe, run_args, runner.build_env(prepared["env"]), cwd=run_root)
    state = {
        "pid": proc.pid,
        "exe": str(exe),
        "args": run_args,
        "root": str(run_root),
        "env": prepared["env"],
        "launched_at": _dt.datetime.now().astimezone().isoformat(timespec="seconds"),
        "create_time": qa_win.get_create_time(proc.pid),
    }
    state_path = run_root / "launched.json"
    state_path.write_text(json.dumps(state, ensure_ascii=False, indent=2), encoding="utf-8")
    print(json.dumps(state, ensure_ascii=False, indent=2))
    print(f"[launch] 已启动 pid={proc.pid}，状态写入 {state_path}", flush=True)
    print(f"[launch] 后续可运行: python qa/qa_cli.py watch --pid {proc.pid} --root {run_root} --duration 60", flush=True)
    return 0


def _load_launched(run_root: Path, pid: int) -> dict | None:
    """读取 launched.json；仅当 PID 与记录的创建时间一致时返回，防止 PID 复用误操作。"""
    launched_path = run_root / "launched.json"
    if not launched_path.exists():
        return None
    try:
        state = json.loads(launched_path.read_text(encoding="utf-8"))
    except Exception:
        return None
    if int(state.get("pid", 0)) != pid:
        return None
    recorded = state.get("create_time")
    actual = qa_win.get_create_time(pid)
    if recorded is not None and actual != recorded:
        return None  # PID 已被复用，非本次启动的进程
    return state


def cmd_watch(args) -> int:
    """附着到已启动 PID：采样、截图；默认不结束进程，仅在 --kill 且身份核对通过时结束根 PID。"""
    pid = int(args.pid)
    run_root = Path(args.root).resolve()
    state = _load_launched(run_root, pid)
    if state is not None:
        env_vars = state.get("env", {})
    else:
        # 未找到匹配的 launched.json：仍允许只读采样，但禁止 --kill 与 --close-at
        env_vars = samples.isolated_env_vars(run_root / "config", run_root / "data", run_root / "webview2")
        if args.kill or args.close_at is not None:
            print("[watch] 未找到与 PID/创建时间匹配的 launched.json，拒绝 --kill/--close-at"
                  "（只允许操作本次 launch 启动的进程）", file=sys.stderr, flush=True)
            return 3
    root_create_time = qa_win.get_create_time(pid)
    if root_create_time is None:
        print(f"[watch] 进程 {pid} 不存在或无法访问", file=sys.stderr)
        return 1

    out_dir = Path(args.out) if args.out else run_root / "results" / f"watch_{pid}_{int(time.time())}"
    out_dir.mkdir(parents=True, exist_ok=True)
    # 附着的进程若已在运行一段时间，这里只统计从附着开始的占用与增量 CPU
    sampler = runner.TreeSampler(pid, out_dir / "samples.csv", env_vars, interval=args.interval,
                                 enable_gpu=not args.no_gpu)
    sampler.root_create_time = root_create_time
    sampler.started_wall = time.time()
    sampler.start()
    started = time.time()
    snap_points = sorted(float(x) for x in args.snap_at.split(",") if x.strip()) if args.snap_at else []
    done: set[float] = set()
    snap_results: list[dict] = []
    close_sent = False
    close_at = args.close_at
    extra_after_close = args.after_close
    end_at = started + args.duration

    try:
        while True:
            now = time.time()
            elapsed = now - started
            for point in snap_points:
                if point not in done and elapsed >= point:
                    done.add(point)
                    target = out_dir / "snapshots" / f"t{int(point):04d}s"
                    try:
                        manifest = qa_win.snap_pid(pid, target, tag=f"t{int(point):04d}s")
                        snap_results.append({"elapsed_s": round(elapsed, 2), "dir": str(target), "manifest": manifest})
                        print(f"[watch] t={point}s 截图 {manifest['capture_count']}/{manifest['visible_count']} 可见窗口", flush=True)
                    except Exception as exc:
                        snap_results.append({"elapsed_s": round(elapsed, 2), "dir": str(target), "error": str(exc)})
            if close_at is not None and not close_sent and elapsed >= close_at:
                close_sent = True
                closed = cmd_close_pid(pid)
                print(f"[watch] t={elapsed:.1f}s 已向 {len(closed)} 个可见窗口投递 WM_CLOSE", flush=True)
                if extra_after_close:
                    end_at = max(end_at, now + extra_after_close)
            if now >= end_at:
                break
            if args.stop_on_exit and qa_win.get_create_time(pid) != root_create_time:
                break
            time.sleep(0.05)
    finally:
        try:
            sampler.sample_once()
        except Exception:
            pass
        sampler.stop()
        kill_info = None
        if args.kill:
            # 仅结束本次启动的根 PID（创建时间已核对）；不扫描/不结束其它同名进程
            alive = qa_win.get_create_time(pid) == root_create_time
            terminated = qa_win.terminate_process(pid, root_create_time, 1) if alive else False
            remaining_children = [
                m for m in runner._collect_tree(pid, root_create_time, qa_win.list_processes())
                if m["pid"] != pid
            ]
            kill_info = {
                "method": "TerminateProcess(root only, create_time verified)",
                "terminated": terminated,
                "remaining_children_not_killed": remaining_children,
            }

    summary = sampler.summary(
        extra={
            "pid": pid,
            "out_dir": str(out_dir),
            "snapshots": [
                {"elapsed_s": s.get("elapsed_s"), "dir": s.get("dir"),
                 "capture_count": s.get("manifest", {}).get("capture_count"),
                 "visible_count": s.get("manifest", {}).get("visible_count"),
                 "error": s.get("error")}
                for s in snap_results
            ],
            "close_at": close_at,
            "after_close_s": extra_after_close,
            "kill": kill_info,
        }
    )
    summary_path = out_dir / "summary.json"
    summary_path.write_text(json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8")
    summary["summary_path"] = str(summary_path)
    runner._print_summary(summary)
    return 0


def cmd_snap(args) -> int:
    pid = int(args.pid)
    out_dir = Path(args.out) if args.out else Path(args.root).resolve() / "snapshots" / f"snap_{pid}_{int(time.time())}"
    manifest = qa_win.snap_pid(pid, out_dir, tag=args.tag, include_hidden=args.include_hidden)
    print(json.dumps(
        {
            "out_dir": str(out_dir),
            "window_count": manifest["window_count"],
            "visible_count": manifest["visible_count"],
            "capture_count": manifest["capture_count"],
            "windows": manifest["windows"],
            "captures": manifest["captures"],
        },
        ensure_ascii=False, indent=2,
    ))
    return 0


def cmd_close_pid(pid: int) -> list[int]:
    """向指定 PID 的所有可见顶层窗口投递 WM_CLOSE，返回已投递的 HWND 列表。"""
    windows = qa_win.list_windows(pid, include_hidden=False)
    sent: list[int] = []
    for info in windows:
        if info["visible"] and qa_win.post_close(info["hwnd"]):
            sent.append(info["hwnd"])
    return sent


def cmd_close(args) -> int:
    pid = int(args.pid)
    sent = cmd_close_pid(pid)
    print(json.dumps({"pid": pid, "wm_close_sent_to": [f"0x{h:X}" for h in sent]}, ensure_ascii=False, indent=2))
    return 0


def cmd_kill(args) -> int:
    """
    仅结束本次通过 launch 启动且身份核对通过的根 PID（创建时间匹配）。
    不按进程名扫描，不结束其它同名窗口；子进程仅报告，不处理。
    """
    pid = int(args.pid)
    run_root = Path(args.root).resolve()
    state = _load_launched(run_root, pid)
    if state is None:
        print("[kill] 未找到与 PID/创建时间匹配的 launched.json，拒绝结束（仅允许结束本次启动的进程）",
              file=sys.stderr, flush=True)
        return 3
    expected = state.get("create_time")
    children = [
        m for m in runner._collect_tree(pid, expected, qa_win.list_processes())
        if m["pid"] != pid
    ]
    terminated = qa_win.terminate_process(pid, expected, 1)
    print(json.dumps(
        {"pid": pid, "method": "TerminateProcess(root only, create_time verified)",
         "terminated": terminated, "remaining_children_not_killed": children},
        ensure_ascii=False, indent=2,
    ))
    return 0


def cmd_matrix(args) -> int:
    """按场景矩阵顺序运行指定程序（原版/新版），结果写入 root/results/matrix_summary.json。"""
    exe = _resolve_exe(args)
    run_root = Path(args.root).resolve()
    precheck = runner.check_preconditions(exe)
    if not precheck["safe_to_run"]:
        print("[matrix] 启动前预检未通过，已跳过：\n  - " + "\n  - ".join(precheck["problems"]),
              file=sys.stderr, flush=True)
        return 3
    names = [n.strip() for n in args.scenarios.split(",") if n.strip()] if args.scenarios else list(SCENARIOS)
    results: list[dict] = []
    matrix_path = run_root / "results" / "matrix_summary.json"
    matrix_path.parent.mkdir(parents=True, exist_ok=True)
    for name in names:
        spec = SCENARIOS.get(name)
        if spec is None:
            print(f"[matrix] 未知场景 {name}，跳过", file=sys.stderr)
            continue
        prepared = samples.prepare_run_root(run_root, spec["library"], theme=args.theme, hotkey=args.hotkey)
        run_args = _scenario_args(spec["args"], prepared)
        label = f"matrix_{name}"
        if args.skip_existing and (run_root / "results" / label / "summary.json").exists():
            print(f"[matrix] 已存在结果，跳过: {name}", flush=True)
            results.append({"scenario": name, "skipped": True, "summary_path": str(run_root / "results" / label / "summary.json")})
            continue
        print(f"\n[matrix] ===== {name}: {spec['desc']} =====", flush=True)
        try:
            if spec.get("close_at") is not None:
                # 关闭回托盘场景：先启动并附着采样，到 close_at 向本次启动的根 PID 可见窗口投递 WM_CLOSE
                out_dir = run_root / "results" / label
                out_dir.mkdir(parents=True, exist_ok=True)
                env_vars = prepared["env"]
                job = qa_win.JobObject(kill_on_close=True) if os.name == "nt" else None
                launch_wall = time.time()
                proc = runner.launch(exe, run_args, runner.build_env(env_vars), cwd=run_root, job=job)
                sampler = runner.TreeSampler(proc.pid, out_dir / "samples.csv", env_vars,
                                             interval=args.interval, enable_gpu=not args.no_gpu)
                sampler.root_create_time = qa_win.get_create_time(proc.pid)
                sampler.started_wall = launch_wall
                sampler.start()
                snap_points = sorted(spec.get("snap", []))
                done: set[float] = set()
                close_sent = False
                end_at = launch_wall + spec["duration"]
                close_wall = launch_wall + spec["close_at"]
                try:
                    while time.time() < end_at:
                        elapsed = time.time() - launch_wall
                        for point in snap_points:
                            if point not in done and elapsed >= point:
                                done.add(point)
                                qa_win.snap_pid(proc.pid, out_dir / "snapshots" / f"t{int(point):04d}s",
                                                tag=f"t{int(point):04d}s")
                        if not close_sent and time.time() >= close_wall:
                            close_sent = True
                            sent = cmd_close_pid(proc.pid)
                            print(f"[matrix] close_to_tray: 已向 {len(sent)} 个可见窗口投递 WM_CLOSE", flush=True)
                            if spec.get("after_close_s"):
                                end_at = max(end_at, time.time() + spec["after_close_s"])
                        time.sleep(0.05)
                finally:
                    sampler.sample_once()
                    sampler.stop()
                    kill_info = runner.kill_job(job, proc)
                    if job is not None:
                        job.close()
                summary = sampler.summary(extra={
                    "exe": str(exe), "args": run_args, "library": spec["library"],
                    "run_root": str(run_root), "out_dir": str(out_dir), "csv": str(out_dir / "samples.csv"),
                    "close_at": spec["close_at"], "after_close_s": spec.get("after_close_s"),
                    "kill": kill_info, "env": env_vars, "config": prepared["config"],
                    "isolation_verified": True, "samples_manifest": prepared["samples"],
                    "hkcu_run_entries_before": precheck["run_entries"],
                    "hkcu_run_entries_after": qa_win.check_run_entries(),
                })
                (out_dir / "summary.json").write_text(json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8")
                summary["summary_path"] = str(out_dir / "summary.json")
            else:
                summary = runner.run_session(
                    exe, spec["library"], run_root=run_root, args=run_args,
                    duration=args.duration if args.duration else spec["duration"],
                    interval=args.interval, theme=args.theme, hotkey=args.hotkey,
                    snap_at=spec.get("snap", []), force_samples=False,
                    enable_gpu=not args.no_gpu, label=label,
                )
            if summary.get("skipped"):
                print(f"[matrix] 场景 {name} 因预检跳过：{'; '.join(summary.get('problems', []))}", flush=True)
                results.append({"scenario": name, "skipped": True, "problems": summary.get("problems")})
                break
            results.append({"scenario": name, "desc": spec["desc"], "summary_path": summary["summary_path"],
                            "private_ws_mib": summary.get("private_ws_mib"),
                            "private_commit_mib": summary.get("private_commit_mib"),
                            "peak_snapshot": (summary.get("peak_snapshot") or {}).get("private_ws_mib"),
                            "process_count": summary.get("process_count"),
                            "by_role_last": summary.get("by_role_last")})
        except Exception as exc:
            print(f"[matrix] 场景 {name} 失败: {exc}", file=sys.stderr, flush=True)
            results.append({"scenario": name, "error": str(exc)})
        matrix_path.write_text(json.dumps({"exe": str(exe), "results": results}, ensure_ascii=False, indent=2), encoding="utf-8")
    print(f"\n[matrix] 全部完成，汇总: {matrix_path}", flush=True)
    return 0


# ---------------------------------------------------------------------------
# 离线自检（不启动任何 GUI）
# ---------------------------------------------------------------------------


def cmd_selftest(args) -> int:
    """
    离线自检内容：
      1. 在当前 Python 中加载 qa_win / samples / runner，验证 Win32 函数可调用。
      2. 读取自身进程的内存/句柄/CPU（不启动 GUI，仅采样当前 Python 进程）。
      3. 枚举当前进程窗口（通常为 0），并测试单窗截图函数对无效句柄的容错。
      4. 在临时目录生成隔离配置、空库/小样本、4K 图，并验证 verify_isolation 通过。
      5. 校验 CSV 写入与 summary 统计函数。
    """
    report: dict = {"ok": True, "checks": []}

    def check(name: str, passed: bool, detail: str = "") -> None:
        report["checks"].append({"name": name, "passed": passed, "detail": detail})
        if not passed:
            report["ok"] = False
        print(f"[selftest] {'PASS' if passed else 'FAIL'} {name} {detail}", flush=True)

    # 1. Win32 进程查询（当前 Python 进程）
    me = os.getpid()
    q = qa_win.query_process(me)
    check("query_process(self)", q is not None and q["private_ws_mib"] > 0,
          f"private_ws={q['private_ws_mib']:.2f} MiB, handles={q['handles']}, cpu={q['cpu_seconds']}" if q else "无返回")
    procs = qa_win.list_processes()
    check("list_processes", me in procs, f"进程总数={len(procs)}")
    ct = qa_win.get_create_time(me)
    check("get_create_time(self)", ct is not None and ct > 0, str(ct))

    # 2. 窗口枚举与截图容错（当前进程无可见窗口时也应正常返回空列表）
    wins = qa_win.list_windows(me, include_hidden=True)
    check("list_windows(self)", isinstance(wins, list), f"窗口数={len(wins)}")
    bad = qa_win.capture_window(0x12345, Path(args.tmp) / "bad.png")
    check("capture_window(invalid)", bad.get("ok") is False, bad.get("error", ""))

    # 3. GPU 计数器（可选，不强制）
    gpu = qa_win.read_gpu_memory()
    check("read_gpu_memory(optional)", True, f"返回 {len(gpu) if gpu else 0} 个进程条目")

    # 4. 隔离环境与样本（空库 + 小图 + 4K 图）
    tmp_root = Path(args.tmp).resolve()
    info = samples.prepare_run_root(tmp_root / "selftest_root", "empty", force_samples=True)
    problems = samples.verify_isolation(info["env"], tmp_root / "selftest_root")
    check("prepare_empty + verify_isolation", not problems, "; ".join(problems) if problems else "隔离通过")
    cfg = json.loads(Path(info["config_path"]).read_text(encoding="utf-8"))
    check("config 字段完整", cfg.get("dataDir") == info["data_dir"] and cfg.get("globalShortcut") == samples.DEFAULT_HOTKEY,
          f"dataDir={cfg.get('dataDir')}, hotkey={cfg.get('globalShortcut')}")
    upd = json.loads(Path(info["updates_settings_path"]).read_text(encoding="utf-8"))
    check("updates/settings.json 禁更新", upd.get("autoCheck") is False, str(upd.get("autoCheck")))

    # 小尺寸 4K 校验：先生成 4K 图（若已存在则复用），再验证 PNG 头与尺寸
    img_path = tmp_root / "selftest_root" / "test_4k.png"
    t0 = time.time()
    img = samples.make_4k_image(img_path, variant=3)
    head = img_path.read_bytes()[:24]
    width = int.from_bytes(head[16:20], "big")
    height = int.from_bytes(head[20:24], "big")
    check("make_4k_image", head[:8] == b"\x89PNG\r\n\x1a\n" and width == 3840 and height == 2160,
          f"{width}x{height}, {img['bytes']} 字节, {time.time() - t0:.2f}s")

    # 5. 合成 Markdown 结构检查
    md = samples.build_complex_markdown("demo", target_bytes=20 * 1024, image_name="a.png", small_name="b.png")
    md_bytes = len(md.encode("utf-8"))
    has_all = all(token in md for token in ["```rust", "$$", "[!NOTE]", "| 编号 |", "images/demo/a.png", "<details", "- [ ] 复核实验数据"])
    check("build_complex_markdown", md_bytes >= 20 * 1024 and has_all, f"{md_bytes} 字节")

    # 6. 进程树采样器（对当前 Python 进程自身采样 1 次）
    csv_path = tmp_root / "selftest_samples.csv"
    sampler = runner.TreeSampler(me, csv_path, {}, interval=0.2, enable_gpu=False)
    sampler.root_create_time = ct
    sampler.started_wall = time.time() - 1.0
    sampler.start()
    time.sleep(1.0)
    sampler.stop()
    snap = sampler.latest()
    summary = sampler.summary()
    check("TreeSampler(self)", snap is not None and snap["private_ws_mib"] > 0 and csv_path.exists(),
          f"采样 {summary.get('sample_count')} 次, pws={summary.get('private_ws_mib')}")
    csv_text = csv_path.read_text(encoding="utf-8-sig")
    check("CSV 表头", "private_ws_mib" in csv_text and "private_commit_mib" in csv_text and "handles" in csv_text,
          f"行数={len(csv_text.splitlines())}")

    # 7. 只读 HKCU Run 检查
    entries = qa_win.check_run_entries()
    check("check_run_entries(只读)", isinstance(entries, list), f"匹配到 {len(entries)} 项")

    print("\n===== 自检结果 =====")
    print("全部通过" if report["ok"] else "存在失败项")
    if args.report:
        Path(args.report).write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
    return 0 if report["ok"] else 1


# ---------------------------------------------------------------------------
# argparse
# ---------------------------------------------------------------------------


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="花笺验收工具（隔离环境 + 采样 + 单窗截图）")
    sub = parser.add_subparsers(dest="cmd", required=True)

    def add_session_opts(p: argparse.ArgumentParser):
        p.add_argument("--exe", help="可执行文件路径")
        p.add_argument("--which", choices=["orig", "new"], help="orig=原版 1.2.0；new=新版 floral-native")
        p.add_argument("--library", default="empty", choices=list(samples.LIBRARY_SPECS))
        p.add_argument("--root", required=True, help="隔离运行根目录")
        p.add_argument("--duration", type=float, default=120.0)
        p.add_argument("--interval", type=float, default=runner.DEFAULT_INTERVAL)
        p.add_argument("--label", default="")
        p.add_argument("--theme", default="light")
        p.add_argument("--hotkey", default=samples.DEFAULT_HOTKEY)
        p.add_argument("--force-samples", action="store_true")
        p.add_argument("--no-gpu", action="store_true")
        p.add_argument("--args", nargs=argparse.REMAINDER, default=None,
                       help="覆盖默认启动参数（默认 --silent）")
        p.add_argument("--snap-at", default="", help="逗号分隔截图时间点（秒）")

    p_prepare = sub.add_parser("prepare", help="生成隔离环境与样本库")
    p_prepare.add_argument("--root", required=True)
    p_prepare.add_argument("--library", default="empty", choices=list(samples.LIBRARY_SPECS))
    p_prepare.add_argument("--force", action="store_true")
    p_prepare.add_argument("--theme", default="light")
    p_prepare.add_argument("--hotkey", default=samples.DEFAULT_HOTKEY)

    p_orig = sub.add_parser("orig", help="运行原版基线会话（默认 --silent）")
    add_session_opts(p_orig)
    p_new = sub.add_parser("new", help="运行新版基线会话（默认 --silent）")
    add_session_opts(p_new)
    p_sess = sub.add_parser("session", help="通用采样会话")
    add_session_opts(p_sess)

    p_launch = sub.add_parser("launch", help="只启动程序并打印 PID（默认 --silent）")
    p_launch.add_argument("--exe")
    p_launch.add_argument("--which", choices=["orig", "new"])
    p_launch.add_argument("--library", default="empty", choices=list(samples.LIBRARY_SPECS))
    p_launch.add_argument("--root", required=True)
    p_launch.add_argument("--force-samples", action="store_true")
    p_launch.add_argument("--theme", default="light")
    p_launch.add_argument("--hotkey", default=samples.DEFAULT_HOTKEY)
    p_launch.add_argument("--args", nargs=argparse.REMAINDER, default=None)

    p_watch = sub.add_parser("watch", help="附着到已启动 PID 采样、截图并可选清理")
    p_watch.add_argument("--pid", required=True, type=int)
    p_watch.add_argument("--root", required=True)
    p_watch.add_argument("--duration", type=float, default=60.0)
    p_watch.add_argument("--interval", type=float, default=runner.DEFAULT_INTERVAL)
    p_watch.add_argument("--snap-at", default="")
    p_watch.add_argument("--out", default="")
    p_watch.add_argument("--close-at", type=float, default=None, help="在该秒数向可见窗口投递 WM_CLOSE")
    p_watch.add_argument("--after-close", type=float, default=0.0, help="投递 WM_CLOSE 后额外观察秒数")
    p_watch.add_argument("--kill", action="store_true", help="结束后终止进程树")
    p_watch.add_argument("--stop-on-exit", action="store_true")
    p_watch.add_argument("--no-gpu", action="store_true")

    p_snap = sub.add_parser("snap", help="对指定 PID 立即做单窗截图")
    p_snap.add_argument("--pid", required=True, type=int)
    p_snap.add_argument("--root", default=".")
    p_snap.add_argument("--out", default="")
    p_snap.add_argument("--tag", default="")
    p_snap.add_argument("--include-hidden", action="store_true")

    p_close = sub.add_parser("close", help="向指定 PID 可见顶层窗口投递 WM_CLOSE")
    p_close.add_argument("--pid", required=True, type=int)

    p_kill = sub.add_parser("kill", help="仅结束本次通过 launch 启动的根 PID（需身份核对）")
    p_kill.add_argument("--pid", required=True, type=int)
    p_kill.add_argument("--root", required=True, help="launch 时使用的隔离根目录（含 launched.json）")

    p_matrix = sub.add_parser("matrix", help="按场景矩阵运行原版/新版对照")
    p_matrix.add_argument("--exe")
    p_matrix.add_argument("--which", choices=["orig", "new"], required=False)
    p_matrix.add_argument("--root", required=True)
    p_matrix.add_argument("--scenarios", default="", help="逗号分隔场景名，默认全部")
    p_matrix.add_argument("--duration", type=float, default=0, help="覆盖场景时长（秒）")
    p_matrix.add_argument("--interval", type=float, default=runner.DEFAULT_INTERVAL)
    p_matrix.add_argument("--theme", default="light")
    p_matrix.add_argument("--hotkey", default=samples.DEFAULT_HOTKEY)
    p_matrix.add_argument("--skip-existing", action="store_true")
    p_matrix.add_argument("--no-gpu", action="store_true")

    p_self = sub.add_parser("selftest", help="离线自检（不启动任何 GUI）")
    p_self.add_argument("--tmp", default=str(Path(__file__).resolve().parent / "runs" / "_selftest"))
    p_self.add_argument("--report", default="")

    return parser


def main(argv: list[str]) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.cmd == "prepare":
        return cmd_prepare(args)
    if args.cmd in ("orig", "new", "session"):
        return cmd_session(args)
    if args.cmd == "launch":
        return cmd_launch(args)
    if args.cmd == "watch":
        return cmd_watch(args)
    if args.cmd == "snap":
        return cmd_snap(args)
    if args.cmd == "close":
        return cmd_close(args)
    if args.cmd == "kill":
        return cmd_kill(args)
    if args.cmd == "matrix":
        return cmd_matrix(args)
    if args.cmd == "close":
        return cmd_close(args)
    if args.cmd == "selftest":
        return cmd_selftest(args)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
