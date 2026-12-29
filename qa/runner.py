# -*- coding: utf-8 -*-
"""
花笺验收工具 · 进程树采样与运行器
==================================

功能：
  1. 启动指定可执行文件（原版/新版），注入隔离环境变量，不迁移任何用户数据。
  2. 以固定间隔采样本次启动的进程树（只按父子关系归属；不读其它进程内存或命令行，
     不按进程名猜测“孤儿”进程）：
       私有工作集、私有提交、工作集、句柄数、CPU、线程数、GPU（可选 PDH）、
       进程生命周期峰值（OS 记录）。
  3. 每个采样点输出 CSV；结束时输出 summary.json（含各时刻快照、中位数、峰值、回落）。
  4. 结束进程只针对本次启动的根 Popen 句柄或本次创建的 Job 对象（TerminateJobObject），
     绝不按名称扫描系统上的同名进程；子进程若残留只报告不误杀。
  5. 启动前只读预检：同名实例在运行、HKCU Run 存在花笺自启动项时，明确提示并跳过。
  6. 可选：运行期间按需对指定 PID 做单窗截图（由 qa_cli.py 调用 qa_win.snap_pid）。

注意：
  - 本模块只启动目标程序并采样，不发送任何键鼠输入，不截取桌面。
  - 默认启动参数为 --silent；可通过 --args 覆盖（例如外部文件路径）。
"""

from __future__ import annotations

import csv
import datetime as _dt
import json
import os
import statistics
import subprocess
import sys
import threading
import time
from pathlib import Path

# 允许从同目录导入
_THIS_DIR = Path(__file__).resolve().parent
if str(_THIS_DIR) not in sys.path:
    sys.path.insert(0, str(_THIS_DIR))

import qa_win  # noqa: E402
import samples  # noqa: E402

# 默认采样间隔（秒）
DEFAULT_INTERVAL = 1.0

# 结果 CSV 列
CSV_FIELDS = [
    "elapsed_s",
    "timestamp",
    "pid",
    "ppid",
    "name",
    "role",
    "in_tree",
    "private_ws_mib",
    "private_commit_mib",
    "working_set_mib",
    "handles",
    "threads",
    "cpu_seconds",
    "cpu_delta",
    "gpu_dedicated_mib",
    "gpu_shared_mib",
    "create_time",
]

# 原版 WebView2 子进程的角色归类（仅用于报告可读性）
_ROLE_RULES = [
    ("msedgewebview2.exe", "webview2"),
    ("floral-notepaper", "host"),
    ("floral-native", "host"),
    ("花笺", "host"),
]


def _role_of(name: str, exe: str = "") -> str:
    lower_name = name.lower()
    lower_exe = exe.lower()
    if "msedgewebview2" in lower_name or "msedgewebview2" in lower_exe:
        return "webview2"
    if "floral-notepaper" in lower_name or "floral-notepaper" in lower_exe or "花笺" in name:
        return "host"
    if "floral-native" in lower_name or "floral-native" in lower_exe:
        return "host"
    return "other"


def _now_iso() -> str:
    return _dt.datetime.now().astimezone().isoformat(timespec="milliseconds")


def build_env(env_vars: dict[str, str], base_env: dict[str, str] | None = None) -> dict[str, str]:
    """在现有环境基础上覆盖隔离变量，返回子进程环境。"""
    env = dict(os.environ if base_env is None else base_env)
    env.update(env_vars)
    return env


def launch(exe: Path, args: list[str], env: dict[str, str], cwd: Path | None = None,
           job: qa_win.JobObject | None = None) -> subprocess.Popen:
    """
    启动目标程序（不经过 shell，参数原样传递）。
    使用 DETACHED_PROCESS 避免继承控制台，CREATE_NEW_PROCESS_GROUP 便于整体管理。
    若提供 JobObject，则把根进程立即加入该 Job，后续子进程自动继承归属。
    """
    exe = Path(exe)
    if not exe.exists():
        raise FileNotFoundError(f"可执行文件不存在: {exe}")
    creationflags = 0
    if os.name == "nt":
        creationflags = subprocess.DETACHED_PROCESS | subprocess.CREATE_NEW_PROCESS_GROUP
    proc = subprocess.Popen(
        [str(exe), *args],
        env=env,
        cwd=str(cwd) if cwd else None,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        stdin=subprocess.DEVNULL,
        creationflags=creationflags,
    )
    if job is not None and job.valid:
        # Popen._handle 即进程句柄（Windows）；加入 Job 后子进程自动继承
        handle = getattr(proc, "_handle", None)
        assigned = job.assign(int(handle)) if handle else False
        proc._qa_job_assigned = assigned  # type: ignore[attr-defined]
    return proc


def check_preconditions(exe: Path) -> dict:
    """
    启动前只读预检（不修改任何系统配置、不结束任何进程）：
      1. 同名可执行文件是否已有实例在运行（按完整路径匹配，避免误判其他程序）。
         原版/新版均使用单实例机制，若已有实例运行，新启动会转交给旧实例，
         导致本次隔离运行被旧实例污染，因此必须提示并跳过。
      2. HKCU Run 中是否存在花笺自启动项（原版启动时会 sync autostart=false，
         理论上只读检查并关闭自身项，但为了不触碰任何系统配置，存在即提示）。
    返回 {"safe_to_run": bool, "problems": [...], "running_pids": [...], "run_entries": [...]}。
    """
    exe = Path(exe).resolve()
    problems: list[str] = []
    running = qa_win.find_processes(str(exe))
    if running:
        problems.append(
            f"检测到同名实例正在运行（{exe.name}, PID {running}）：单实例机制会使本次启动转交给旧实例，"
            "请先由用户自行关闭该实例后再运行"
        )
    run_entries = qa_win.check_run_entries()
    if run_entries:
        problems.append(
            "检测到 HKCU Run 中存在花笺自启动项："
            + "; ".join(f"{e.get('name')}={e.get('value')}" for e in run_entries)
            + "（为避免触碰系统配置，已跳过启动；请由用户自行确认或清理）"
        )
    return {
        "safe_to_run": not problems,
        "problems": problems,
        "running_pids": running,
        "run_entries": run_entries,
    }


def _is_descendant(pid: int, root_pid: int, procs: dict[int, dict]) -> bool:
    """判断 pid 是否属于 root_pid 的进程树：自身相等，或沿父链向上可到达 root_pid。"""
    if pid == root_pid:
        return True
    seen = set()
    cur = pid
    while cur and cur not in seen:
        seen.add(cur)
        info = procs.get(cur)
        if not info:
            break
        ppid = info["ppid"]
        if ppid == root_pid:
            return True
        cur = ppid
    return False


def _collect_tree(root_pid: int, root_create_time: int | None, procs: dict[int, dict]) -> list[dict]:
    """
    汇总进程树成员：只按父子关系归属（排除系统空闲进程 PID 0/4）。
    不再按进程名或命令行猜测“孤儿”进程，也不跨进程读取内存；
    原版若出现父进程已退出的 WebView2 残留，仅作为报告提示（orphan_hint），
    既不计入统计，也不会被本工具结束。
    """
    members: list[dict] = []
    for pid in sorted(procs):
        if pid in (0, 4):
            continue
        info = procs[pid]
        # conhost.exe 是 Windows 为控制台程序分配的系统宿主，不属于被测程序自身成本；
        # 花笺原版与新版均为 GUI 子系统，正常不会产生 conhost。
        if info["name"].lower() == "conhost.exe":
            continue
        if _is_descendant(pid, root_pid, procs):
            members.append({"pid": pid, "ppid": info["ppid"], "name": info["name"]})
    return members


def find_orphan_webview2_hint(procs: dict[int, dict], root_create_time: int | None) -> list[dict]:
    """
    只读提示：列出根进程创建之后新出现的 msedgewebview2.exe（父进程已退出、无法归属到本次树）。
    仅用于报告中提醒“可能有未计入的残留”，不参与统计，不结束。
    """
    hints: list[dict] = []
    for pid, info in procs.items():
        if pid in (0, 4) or "msedgewebview2" not in info["name"].lower():
            continue
        ctime = qa_win.get_create_time(pid)
        if root_create_time is not None and ctime is not None and ctime >= root_create_time:
            hints.append({"pid": pid, "ppid": info["ppid"], "name": info["name"]})
    return hints


class TreeSampler:
    """
    进程树采样器：后台线程按固定间隔采样，写入 CSV 与内存记录。
    线程安全：start/stop 由调用线程控制，snapshot() 可随时取当前累计值。
    """

    def __init__(self, root_pid: int, out_csv: Path, env_vars: dict[str, str],
                 interval: float = DEFAULT_INTERVAL, enable_gpu: bool = True):
        self.root_pid = int(root_pid)
        self.out_csv = Path(out_csv)
        self.env_vars = env_vars
        self.interval = float(interval)
        self.enable_gpu = enable_gpu
        self._stop = threading.Event()
        self._thread: threading.Thread | None = None
        self._lock = threading.Lock()
        self._cpu_last: dict[int, tuple[float, float]] = {}  # pid -> (timestamp, cpu_seconds)
        self.root_create_time: int | None = None
        self.rows: list[dict] = []
        self.snapshots: list[dict] = []  # 每次采样的聚合快照
        self.started_wall = time.time()
        self._csv_file = None
        self._writer = None

    # -- 生命周期 ---------------------------------------------------------

    def start(self) -> None:
        self.root_create_time = qa_win.get_create_time(self.root_pid)
        self.out_csv.parent.mkdir(parents=True, exist_ok=True)
        self._csv_file = self.out_csv.open("w", encoding="utf-8-sig", newline="")
        self._writer = csv.DictWriter(self._csv_file, fieldnames=CSV_FIELDS)
        self._writer.writeheader()
        self._thread = threading.Thread(target=self._loop, name="qa-tree-sampler", daemon=True)
        self._thread.start()

    def stop(self) -> None:
        self._stop.set()
        if self._thread is not None:
            self._thread.join(timeout=max(5.0, self.interval * 3))
        if self._csv_file is not None:
            try:
                self._csv_file.flush()
                self._csv_file.close()
            except Exception:
                pass
            self._csv_file = None

    def _loop(self) -> None:
        while not self._stop.is_set():
            try:
                self.sample_once()
            except Exception as exc:  # 采样失败不终止运行
                print(f"[runner] 采样异常: {exc}", file=sys.stderr, flush=True)
            self._stop.wait(self.interval)

    # -- 采样核心 ---------------------------------------------------------

    def sample_once(self) -> dict | None:
        """采集一次进程树快照，返回聚合结果。"""
        now = time.time()
        elapsed = now - self.started_wall
        procs = qa_win.list_processes()
        if self.root_pid not in procs:
            # 根进程已退出：记录一条空快照后继续（可能还有子进程残留）
            snapshot = {
                "elapsed_s": round(elapsed, 3),
                "timestamp": _now_iso(),
                "root_alive": False,
                "process_count": 0,
                "private_ws_mib": 0.0,
                "private_commit_mib": 0.0,
                "working_set_mib": 0.0,
                "handles": 0,
                "cpu_seconds": 0.0,
                "gpu_dedicated_mib": 0.0,
                "gpu_shared_mib": 0.0,
                "processes": [],
            }
            with self._lock:
                self.snapshots.append(snapshot)
            return snapshot

        # 仅按父子关系归属，不读其它进程命令行/内存
        members = _collect_tree(self.root_pid, self.root_create_time, procs)
        gpu_map = qa_win.read_gpu_memory() if self.enable_gpu else None

        snapshot_procs: list[dict] = []
        totals = {
            "private_ws_mib": 0.0,
            "private_commit_mib": 0.0,
            "working_set_mib": 0.0,
            "handles": 0,
            "cpu_seconds": 0.0,
            "gpu_dedicated_mib": 0.0,
            "gpu_shared_mib": 0.0,
        }
        rows_to_write: list[dict] = []
        for member in members:
            pid = member["pid"]
            info = qa_win.query_process(pid, name_hint=member["name"], threads=procs[pid]["threads"])
            if info is None:
                continue
            # CPU 增量（相对上一次采样）
            prev = self._cpu_last.get(pid)
            cpu_delta = 0.0
            if prev is not None and info["cpu_seconds"] is not None:
                cpu_delta = max(0.0, info["cpu_seconds"] - prev[1])
            if info["cpu_seconds"] is not None:
                self._cpu_last[pid] = (now, info["cpu_seconds"])

            gpu = gpu_map.get(pid, {}) if gpu_map else {}
            gpu_d = float(gpu.get("gpu_dedicated_mib", 0.0))
            gpu_s = float(gpu.get("gpu_shared_mib", 0.0))
            role = _role_of(info["name"], info.get("exe", ""))

            totals["private_ws_mib"] += info["private_ws_mib"]
            totals["private_commit_mib"] += info["private_commit_mib"]
            totals["working_set_mib"] += info["working_set_mib"]
            totals["handles"] += info["handles"] or 0
            totals["cpu_seconds"] += info["cpu_seconds"] or 0.0
            totals["gpu_dedicated_mib"] += gpu_d
            totals["gpu_shared_mib"] += gpu_s

            row = {
                "elapsed_s": round(elapsed, 3),
                "timestamp": _now_iso(),
                "pid": pid,
                "ppid": member["ppid"],
                "name": info["name"],
                "role": role,
                "in_tree": True,
                "private_ws_mib": round(info["private_ws_mib"], 3),
                "private_commit_mib": round(info["private_commit_mib"], 3),
                "working_set_mib": round(info["working_set_mib"], 3),
                "handles": info["handles"] if info["handles"] is not None else "",
                "threads": info["threads"] if info["threads"] is not None else "",
                "cpu_seconds": round(info["cpu_seconds"], 4) if info["cpu_seconds"] is not None else "",
                "cpu_delta": round(cpu_delta, 4),
                "gpu_dedicated_mib": round(gpu_d, 3) if gpu_map else "",
                "gpu_shared_mib": round(gpu_s, 3) if gpu_map else "",
                "create_time": info["create_time"] or "",
            }
            rows_to_write.append(row)
            snapshot_procs.append(
                {
                    "pid": pid,
                    "ppid": member["ppid"],
                    "name": info["name"],
                    "role": role,
                    "private_ws_mib": round(info["private_ws_mib"], 3),
                    "private_commit_mib": round(info["private_commit_mib"], 3),
                    "working_set_mib": round(info["working_set_mib"], 3),
                    "peak_ws_mib": round(info["peak_ws_mib"], 3),
                    "peak_commit_mib": round(info["peak_commit_mib"], 3),
                    "handles": info["handles"],
                    "threads": info["threads"],
                    "cpu_seconds": round(info["cpu_seconds"], 4) if info["cpu_seconds"] is not None else None,
                    "gpu_dedicated_mib": round(gpu_d, 3) if gpu_map else None,
                    "gpu_shared_mib": round(gpu_s, 3) if gpu_map else None,
                }
            )

        snapshot = {
            "elapsed_s": round(elapsed, 3),
            "timestamp": _now_iso(),
            "root_alive": True,
            "process_count": len(snapshot_procs),
            "private_ws_mib": round(totals["private_ws_mib"], 3),
            "private_commit_mib": round(totals["private_commit_mib"], 3),
            "working_set_mib": round(totals["working_set_mib"], 3),
            "handles": totals["handles"],
            "cpu_seconds": round(totals["cpu_seconds"], 4),
            "gpu_dedicated_mib": round(totals["gpu_dedicated_mib"], 3) if gpu_map else None,
            "gpu_shared_mib": round(totals["gpu_shared_mib"], 3) if gpu_map else None,
            "processes": snapshot_procs,
            "orphan_hint": find_orphan_webview2_hint(procs, self.root_create_time),
        }
        with self._lock:
            self.snapshots.append(snapshot)
            self.rows.extend(rows_to_write)
            if self._writer is not None:
                for row in rows_to_write:
                    self._writer.writerow(row)
                self._csv_file.flush()
        return snapshot

    # -- 查询 -------------------------------------------------------------

    def latest(self) -> dict | None:
        with self._lock:
            return self.snapshots[-1] if self.snapshots else None

    def summary(self, extra: dict | None = None) -> dict:
        """生成汇总：分位数、峰值、回落等。"""
        with self._lock:
            snaps = list(self.snapshots)
        if not snaps:
            return {"error": "无采样数据", **(extra or {})}
        # 仅统计根进程存活的采样点
        alive = [s for s in snaps if s["root_alive"]]
        pws = [s["private_ws_mib"] for s in alive]
        pcom = [s["private_commit_mib"] for s in alive]
        handles = [s["handles"] for s in alive]
        procs = [s["process_count"] for s in alive]

        def stat(values: list[float]) -> dict:
            if not values:
                return {"min": None, "median": None, "max": None}
            return {
                "min": round(min(values), 3),
                "median": round(statistics.median(values), 3),
                "max": round(max(values), 3),
            }

        # 按角色（host / webview2 / other）汇总最后一次采样的占用，便于原版与新版对照
        last_by_role: dict[str, dict] = {}
        if alive:
            for proc in alive[-1]["processes"]:
                role = proc.get("role", "other")
                entry = last_by_role.setdefault(
                    role, {"count": 0, "private_ws_mib": 0.0, "private_commit_mib": 0.0}
                )
                entry["count"] += 1
                entry["private_ws_mib"] = round(entry["private_ws_mib"] + proc["private_ws_mib"], 3)
                entry["private_commit_mib"] = round(entry["private_commit_mib"] + proc["private_commit_mib"], 3)

        result = {
            "root_pid": self.root_pid,
            "sample_count": len(snaps),
            "alive_sample_count": len(alive),
            "duration_s": snaps[-1]["elapsed_s"] if snaps else 0.0,
            "private_ws_mib": stat(pws),
            "private_commit_mib": stat(pcom),
            "handles": stat(handles),
            "process_count": stat(procs),
            "by_role_last": last_by_role,
            "first_snapshot": alive[0] if alive else None,
            "last_snapshot": alive[-1] if alive else None,
            "peak_snapshot": max(alive, key=lambda s: s["private_ws_mib"]) if alive else None,
            "timeline": [
                {
                    "elapsed_s": s["elapsed_s"],
                    "root_alive": s["root_alive"],
                    "process_count": s["process_count"],
                    "private_ws_mib": s["private_ws_mib"],
                    "private_commit_mib": s["private_commit_mib"],
                    "handles": s["handles"],
                    "cpu_seconds": s["cpu_seconds"],
                    "gpu_dedicated_mib": s.get("gpu_dedicated_mib"),
                    "gpu_shared_mib": s.get("gpu_shared_mib"),
                }
                for s in snaps
            ],
        }
        if extra:
            result.update(extra)
        return result

    def snapshot_at(self, elapsed_target: float) -> dict | None:
        """取最接近指定秒数的快照。"""
        with self._lock:
            snaps = list(self.snapshots)
        if not snaps:
            return None
        return min(snaps, key=lambda s: abs(s["elapsed_s"] - elapsed_target))


def kill_job(job: qa_win.JobObject | None, proc: subprocess.Popen | None = None,
             timeout: float = 5.0) -> dict:
    """
    结束本次启动的进程树：优先 TerminateJobObject（只作用于本工具创建并加入 Job 的进程树）；
    若 Job 不可用，退化为只终止根 Popen 句柄（proc.terminate），绝不按名称扫描其它进程。
    """
    result: dict = {"method": "", "terminated": False, "job": bool(job and job.valid)}
    if job is not None and job.valid:
        result["method"] = "TerminateJobObject"
        result["terminated"] = job.terminate(1)
    elif proc is not None:
        result["method"] = "Popen.terminate(root only)"
        try:
            proc.terminate()
            result["terminated"] = True
        except Exception as exc:
            result["error"] = str(exc)
    if proc is not None:
        try:
            proc.wait(timeout=timeout)
            result["root_exit_code"] = proc.returncode
        except Exception:
            result["root_exit_code"] = None
    return result


def run_session(
    exe: Path,
    library: str,
    *,
    run_root: Path,
    args: list[str] | None = None,
    duration: float = 120.0,
    interval: float = DEFAULT_INTERVAL,
    theme: str = "light",
    hotkey: str = samples.DEFAULT_HOTKEY,
    snap_at: list[float] | None = None,
    snap_dir: Path | None = None,
    force_samples: bool = False,
    enable_gpu: bool = True,
    label: str = "",
    keep_running: bool = False,
    stop_when_root_exits: bool = True,
) -> dict:
    """
    执行一次完整会话：
      1. 准备隔离环境与样本库（root/config, root/data, root/webview2, root/external）
      2. 启动目标程序（默认 --silent，可传 args 覆盖）
      3. 采样进程树，持续 duration 秒（若根进程提前退出且 stop_when_root_exits=True 则提前结束）
      4. 在 snap_at 指定的时间点对根 PID 的窗口做单窗截图
      5. 结束进程树（除非 keep_running=True）
      6. 写出 summary.json 与 samples.csv，返回汇总
    """
    run_root = Path(run_root).resolve()
    exe = Path(exe)
    if not exe.exists():
        raise FileNotFoundError(f"可执行文件不存在: {exe}")

    prepared = samples.prepare_run_root(run_root, library, force_samples=force_samples,
                                        theme=theme, hotkey=hotkey)
    env_vars = prepared["env"]
    problems = samples.verify_isolation(env_vars, run_root)
    if problems:
        raise RuntimeError("隔离自检失败: " + "; ".join(problems))

    out_dir = run_root / "results" / (label or f"{exe.stem}_{library}_{int(time.time())}")
    out_dir.mkdir(parents=True, exist_ok=True)
    csv_path = out_dir / "samples.csv"

    # 启动前只读预检：同名实例 / 自启动项；存在即提示并跳过，避免污染
    precheck = check_preconditions(exe)
    if not precheck["safe_to_run"]:
        message = "启动前预检未通过，已跳过本次运行：\n  - " + "\n  - ".join(precheck["problems"])
        print(f"[runner] {message}", file=sys.stderr, flush=True)
        skipped = {
            "skipped": True,
            "reason": "precheck_failed",
            "problems": precheck["problems"],
            "running_pids": precheck["running_pids"],
            "run_entries": precheck["run_entries"],
            "exe": str(exe),
            "library": library,
            "run_root": str(run_root),
            "out_dir": str(out_dir),
        }
        summary_path = out_dir / "summary.json"
        summary_path.write_text(json.dumps(skipped, ensure_ascii=False, indent=2), encoding="utf-8")
        skipped["summary_path"] = str(summary_path)
        return skipped

    run_args = list(args) if args is not None else ["--silent"]
    env = build_env(env_vars)
    job = qa_win.JobObject(kill_on_close=True) if os.name == "nt" else None
    launch_wall = time.time()
    proc = launch(exe, run_args, env, cwd=run_root, job=job)
    print(f"[runner] 已启动 {exe.name} pid={proc.pid} 参数={run_args} 隔离根={run_root} "
          f"Job={'已加入' if (job and job.valid and getattr(proc, '_qa_job_assigned', False)) else '未加入'}", flush=True)

    sampler = TreeSampler(proc.pid, csv_path, env_vars, interval=interval, enable_gpu=enable_gpu)
    sampler.start()

    snap_points = sorted(snap_at or [])
    snap_results: list[dict] = []
    snap_done: set[float] = set()
    try:
        end_at = launch_wall + duration
        while True:
            now = time.time()
            # 截图时间点
            for point in snap_points:
                if point not in snap_done and now - launch_wall >= point:
                    snap_done.add(point)
                    target_dir = (Path(snap_dir) if snap_dir else out_dir / "snapshots") / f"t{int(point):04d}s"
                    try:
                        manifest = qa_win.snap_pid(proc.pid, target_dir, tag=f"t{int(point):04d}s")
                        snap_results.append({"elapsed_s": round(now - launch_wall, 2), "dir": str(target_dir),
                                             "manifest": manifest})
                        print(f"[runner] t={point}s 截图完成: {manifest['capture_count']}/{manifest['visible_count']} 可见窗口",
                              flush=True)
                    except Exception as exc:
                        snap_results.append({"elapsed_s": round(now - launch_wall, 2), "dir": str(target_dir),
                                             "error": str(exc)})
            if now >= end_at:
                break
            if stop_when_root_exits and proc.poll() is not None:
                # 根进程已退出：再采一次后提前结束
                sampler.sample_once()
                break
            time.sleep(0.05)
    finally:
        # 结束时再采一次，保证覆盖尾部
        try:
            sampler.sample_once()
        except Exception:
            pass
        sampler.stop()
        root_alive_at_end = proc.poll() is None
        kill_info = None
        if not keep_running:
            # 先尝试让根进程自然退出（仅投递 WM_CLOSE 不够可靠，这里直接等待极短时间）；
            # 若仍未退出，仅结束本次 Job / 根 Popen 句柄，绝不按名称扫描其它进程
            if root_alive_at_end:
                try:
                    proc.wait(timeout=1.0)
                    root_alive_at_end = False
                except Exception:
                    pass
            kill_info = kill_job(job, proc)
        if job is not None:
            job.close()

    run_entries_after = qa_win.check_run_entries()

    summary = sampler.summary(
        extra={
            "skipped": False,
            "exe": str(exe),
            "exe_sha256": _sha256(exe),
            "args": run_args,
            "library": library,
            "run_root": str(run_root),
            "out_dir": str(out_dir),
            "csv": str(csv_path),
            "duration_requested_s": duration,
            "interval_s": interval,
            "launch_wall": _dt.datetime.fromtimestamp(launch_wall).astimezone().isoformat(timespec="seconds"),
            "root_alive_at_end": root_alive_at_end,
            "root_exit_code": proc.poll(),
            "kill": kill_info,
            "precheck": precheck,
            "snapshots": [
                {
                    "elapsed_s": item.get("elapsed_s"),
                    "dir": item.get("dir"),
                    "capture_count": item.get("manifest", {}).get("capture_count"),
                    "visible_count": item.get("manifest", {}).get("visible_count"),
                    "error": item.get("error"),
                }
                for item in snap_results
            ],
            "env": env_vars,
            "config": prepared["config"],
            "isolation_verified": True,
            "hkcu_run_entries_before": precheck["run_entries"],
            "hkcu_run_entries_after": run_entries_after,
            "samples_manifest": prepared["samples"],
        }
    )
    summary_path = out_dir / "summary.json"
    summary_path.write_text(json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8")
    summary["summary_path"] = str(summary_path)
    return summary


def _sha256(path: Path) -> str:
    import hashlib

    h = hashlib.sha256()
    with Path(path).open("rb") as fh:
        for chunk in iter(lambda: fh.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def main(argv: list[str]) -> int:
    import argparse

    parser = argparse.ArgumentParser(description="花笺验收工具 · 运行器（采样进程树 + 单窗截图）")
    sub = parser.add_subparsers(dest="cmd", required=True)

    def add_common(p: argparse.ArgumentParser):
        p.add_argument("--exe", help="可执行文件路径（原版或新版）")
        p.add_argument("--which", choices=["orig", "new"], help="快捷选择：orig=原版 1.2.0，new=新版 floral-native")
        p.add_argument("--library", default="empty", choices=list(samples.LIBRARY_SPECS))
        p.add_argument("--root", required=True, help="隔离运行根目录")
        p.add_argument("--duration", type=float, default=120.0, help="采样总时长（秒）")
        p.add_argument("--interval", type=float, default=DEFAULT_INTERVAL, help="采样间隔（秒）")
        p.add_argument("--label", default="", help="结果子目录标签")
        p.add_argument("--theme", default="light")
        p.add_argument("--hotkey", default=samples.DEFAULT_HOTKEY)
        p.add_argument("--force-samples", action="store_true")
        p.add_argument("--no-gpu", action="store_true", help="跳过 PDH GPU 计数器")
        p.add_argument("--args", nargs=argparse.REMAINDER, default=None,
                       help="覆盖默认启动参数（默认 --silent）；例如 --args C:\\path\\file.md")

    p_sess = sub.add_parser("session", help="运行一次采样会话（默认 --silent，启动后按设定时长采样并结束）")
    add_common(p_sess)
    p_sess.add_argument("--snap-at", default="", help="逗号分隔的截图时间点（秒），如 15,30")

    p_launch = sub.add_parser("launch", help="启动目标程序并保持运行（由调用方后续手动结束；默认 --silent）")
    add_common(p_launch)

    p_orig = sub.add_parser("orig", help="运行原版基线会话（默认空库静默 120 秒）")
    add_common(p_orig)

    p_new = sub.add_parser("new", help="运行新版基线会话（默认空库静默 120 秒）")
    add_common(p_new)

    p_help = sub.add_parser("launch-help", help="打印各程序默认路径")

    args = parser.parse_args(argv)

    if args.cmd == "launch-help":
        print(f"原版路径: {default_exe('orig')}")
        print(f"新版路径: {default_exe('new')}")
        print("用法: python qa/runner.py orig --root qa/runs/orig_empty --library empty --duration 120")
        print("      python qa/runner.py new  --root qa/runs/new_empty  --library empty --duration 120")
        return 0

    exe = _resolve_exe(args)
    snap_at: list[float] = []
    if getattr(args, "snap_at", ""):
        snap_at = [float(x) for x in args.snap_at.split(",") if x.strip()]
    run_args = args.args if args.args is not None else ["--silent"]
    if run_args and run_args[0] == "--":
        run_args = run_args[1:]

    if args.cmd == "launch":
        # 仅启动并返回 PID；采样由调用方用 watch 子命令进行
        precheck = check_preconditions(exe)
        if not precheck["safe_to_run"]:
            print("[runner] 启动前预检未通过，已跳过：\n  - " + "\n  - ".join(precheck["problems"]),
                  file=sys.stderr, flush=True)
            return 3
        prepared = samples.prepare_run_root(Path(args.root), args.library,
                                            force_samples=args.force_samples,
                                            theme=args.theme, hotkey=args.hotkey)
        problems = samples.verify_isolation(prepared["env"], Path(args.root))
        if problems:
            print("隔离自检失败: " + "; ".join(problems), file=sys.stderr)
            return 1
        proc = launch(exe, run_args, build_env(prepared["env"]), cwd=Path(args.root))
        print(json.dumps({"pid": proc.pid, "exe": str(exe), "args": run_args,
                          "root": str(Path(args.root).resolve()), "env": prepared["env"]},
                         ensure_ascii=False))
        return 0

    summary = run_session(
        exe, args.library, run_root=Path(args.root), args=run_args,
        duration=args.duration, interval=args.interval, theme=args.theme,
        hotkey=args.hotkey, snap_at=snap_at, force_samples=args.force_samples,
        enable_gpu=not args.no_gpu, label=args.label or f"{args.cmd}_{args.library}",
    )
    if summary.get("skipped"):
        print("[runner] 已按预检提示跳过：", "; ".join(summary.get("problems", [])), flush=True)
        return 3
    _print_summary(summary)
    return 0


def default_exe(which: str) -> Path:
    """默认从项目 target 目录读取被测程序，命令行 --exe 可指定其他位置。"""
    if which == "orig":
        return _THIS_DIR.parent / "target" / "original" / "floral-notepaper.exe"
    if which == "new":
        return _THIS_DIR.parent / "target" / "release" / "floral-native.exe"
    raise ValueError(which)


def _resolve_exe(args) -> Path:
    if getattr(args, "exe", None):
        return Path(args.exe)
    which = getattr(args, "which", None)
    if which:
        return default_exe(which)
    # orig/new 子命令隐含 which
    if args.cmd in ("orig", "new"):
        return default_exe(args.cmd)
    raise SystemExit("需要 --exe 或 --which orig/new")


def _print_summary(summary: dict) -> None:
    print("\n===== 会话汇总 =====", flush=True)
    print(f"程序: {summary.get('exe')}")
    print(f"库: {summary.get('library')}  参数: {summary.get('args')}")
    print(f"采样点数: {summary.get('sample_count')}  时长: {summary.get('duration_s')} s")
    print(f"私有工作集 MiB: {summary.get('private_ws_mib')}")
    print(f"私有提交 MiB: {summary.get('private_commit_mib')}")
    print(f"句柄数: {summary.get('handles')}  进程数: {summary.get('process_count')}")
    peak = summary.get("peak_snapshot")
    if peak:
        print(f"峰值快照 t={peak['elapsed_s']}s: 私有工作集 {peak['private_ws_mib']} MiB, 进程数 {peak['process_count']}")
    print(f"结果目录: {summary.get('out_dir')}")
    print(f"汇总文件: {summary.get('summary_path')}")


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
