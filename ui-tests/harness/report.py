"""验收结果模型与落盘（JSON + 可读 Markdown 摘要）。

每个场景输出可核验数据：
- status: pass / fail / blocked / skipped / error
- checks: 断言列表（名称、期望、实际、是否通过、说明）
- metrics: 时延、内存、句柄等原始样本
- evidence: 窗口快照、磁盘内容摘要、PID 身份核对等
- steps: 操作步骤与耗时（便于复现）
"""

from __future__ import annotations

import datetime as _dt
import json
import platform
import sys
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Dict, List, Optional

TOOL_NAME = "floral-native ui-tests"
TOOL_VERSION = "1.0.0"


def now_iso() -> str:
    return _dt.datetime.now().astimezone().isoformat(timespec="milliseconds")


@dataclass
class Check:
    name: str
    ok: bool
    expected: Any = None
    actual: Any = None
    note: str = ""

    def to_dict(self) -> dict:
        return {
            "name": self.name,
            "ok": self.ok,
            "expected": self.expected,
            "actual": self.actual,
            "note": self.note,
        }


@dataclass
class ScenarioResult:
    scenario_id: str
    name: str
    status: str = "pass"  # pass / fail / blocked / skipped / error
    started_at: str = field(default_factory=now_iso)
    duration_ms: float = 0.0
    checks: List[Check] = field(default_factory=list)
    metrics: Dict[str, Any] = field(default_factory=dict)
    evidence: Dict[str, Any] = field(default_factory=dict)
    steps: List[dict] = field(default_factory=list)
    error: str = ""

    def check(self, name: str, ok: bool, expected: Any = None, actual: Any = None, note: str = "") -> bool:
        self.checks.append(Check(name=name, ok=bool(ok), expected=expected, actual=actual, note=note))
        return bool(ok)

    def step(self, action: str, ok: bool = True, **extra) -> None:
        entry = {"action": action, "ok": ok, **extra}
        self.steps.append(entry)

    def block(self, reason: str) -> "ScenarioResult":
        """标记为 blocked：缺少可编程接口或前置条件，不算通过也不算失败。"""
        self.status = "blocked"
        self.error = reason
        return self

    def finish(self) -> "ScenarioResult":
        """根据 checks 计算最终状态；blocked 状态保持不变。"""
        if self.status == "blocked":
            return self
        if self.error:
            self.status = "error"
            return self
        if not self.checks:
            self.status = "fail"
            return self
        self.status = "pass" if all(c.ok for c in self.checks) else "fail"
        return self

    def to_dict(self) -> dict:
        return {
            "id": self.scenario_id,
            "name": self.name,
            "status": self.status,
            "started_at": self.started_at,
            "duration_ms": round(self.duration_ms, 2),
            "checks": [c.to_dict() for c in self.checks],
            "metrics": self.metrics,
            "evidence": self.evidence,
            "steps": self.steps,
            "error": self.error,
        }


@dataclass
class RunReport:
    """一次运行的全部结果。"""

    run_id: str
    started_at: str = field(default_factory=now_iso)
    finished_at: str = ""
    exe_path: str = ""
    exe_sha256: str = ""
    workspace_root: str = ""
    source_hints: dict = field(default_factory=dict)
    qa_reuse: dict = field(default_factory=dict)
    identity: dict = field(default_factory=dict)
    scenarios: List[ScenarioResult] = field(default_factory=list)
    environment: dict = field(default_factory=dict)
    cleanup: dict = field(default_factory=dict)

    def add(self, result: ScenarioResult) -> None:
        self.scenarios.append(result)

    def summary(self) -> dict:
        counts: Dict[str, int] = {}
        for item in self.scenarios:
            counts[item.status] = counts.get(item.status, 0) + 1
        return {"total": len(self.scenarios), "by_status": counts}

    def to_dict(self) -> dict:
        return {
            "tool": {"name": TOOL_NAME, "version": TOOL_VERSION},
            "run_id": self.run_id,
            "started_at": self.started_at,
            "finished_at": self.finished_at,
            "exe_path": self.exe_path,
            "exe_sha256": self.exe_sha256,
            "workspace_root": self.workspace_root,
            "environment": self.environment,
            "source_hints": self.source_hints,
            "qa_reuse": self.qa_reuse,
            "identity": self.identity,
            "summary": self.summary(),
            "cleanup": self.cleanup,
            "scenarios": [s.to_dict() for s in self.scenarios],
        }

    def write(self, out_dir: Path, stem: str = "report") -> Dict[str, str]:
        """写出 report.json、report.md 与 summary.json，返回路径字典。"""
        out_dir.mkdir(parents=True, exist_ok=True)
        json_path = out_dir / f"{stem}.json"
        md_path = out_dir / f"{stem}.md"
        summary_path = out_dir / f"{stem}.summary.json"
        payload = self.to_dict()
        json_path.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        summary_path.write_text(
            json.dumps(
                {
                    "run_id": self.run_id,
                    "summary": payload["summary"],
                    "scenarios": [
                        {
                            "id": s.scenario_id,
                            "status": s.status,
                            "duration_ms": round(s.duration_ms, 2),
                            "error": s.error,
                        }
                        for s in self.scenarios
                    ],
                },
                ensure_ascii=False,
                indent=2,
            )
            + "\n",
            encoding="utf-8",
        )
        md_path.write_text(render_markdown(payload), encoding="utf-8")
        return {"json": str(json_path), "markdown": str(md_path), "summary": str(summary_path)}


def _format_value(value: Any, limit: int = 160) -> str:
    if isinstance(value, (dict, list)):
        text = json.dumps(value, ensure_ascii=False)
    else:
        text = str(value)
    text = text.replace("\n", "\\n").replace("\r", "")
    if len(text) > limit:
        text = text[: limit - 3] + "..."
    return text


def render_markdown(payload: dict) -> str:
    """把报告渲染成中文 Markdown 摘要（全部数据仍以 JSON 为准）。"""
    lines: List[str] = []
    lines.append(f"# 花笺原生交互验收报告（{payload['run_id']}）\n")
    lines.append(f"- 工具：{payload['tool']['name']} {payload['tool']['version']}")
    lines.append(f"- 开始：{payload['started_at']}　结束：{payload['finished_at']}")
    lines.append(f"- 被测程序：`{payload['exe_path']}`")
    lines.append(f"- SHA-256：`{payload['exe_sha256'] or '未计算'}`")
    lines.append(f"- 隔离工作区：`{payload['workspace_root']}`")
    lines.append(f"- 源码线索：{_format_value(payload.get('source_hints', {}), 400)}")
    lines.append(f"- 复用 qa/：{_format_value(payload.get('qa_reuse', {}))}")
    identity = payload.get("identity") or {}
    if identity:
        lines.append(
            f"- PID 身份：pid={identity.get('pid')}，镜像一致={identity.get('image_path') is not None}，"
            f"创建时间核对={identity.get('matches_launch_creation')}"
        )
    summary = payload.get("summary", {})
    lines.append(f"- 汇总：{_format_value(summary.get('by_status', {}))}（共 {summary.get('total', 0)} 项）\n")

    lines.append("## 场景结果\n")
    lines.append("| 场景 | 状态 | 耗时(ms) | 说明 |")
    lines.append("|---|---|---:|---|")
    for item in payload.get("scenarios", []):
        note = item.get("error") or ""
        if not note:
            failed = [c["name"] for c in item.get("checks", []) if not c["ok"]]
            note = "未通过检查：" + "、".join(failed) if failed else "全部检查通过"
        lines.append(
            f"| {item['name']} (`{item['id']}`) | {item['status']} | {item['duration_ms']} | {note} |"
        )
    lines.append("")

    for item in payload.get("scenarios", []):
        lines.append(f"### {item['name']} (`{item['id']}`) — {item['status']}\n")
        if item.get("error"):
            lines.append(f"- 说明：{item['error']}")
        if item.get("checks"):
            lines.append("")
            lines.append("| 检查项 | 结果 | 期望 | 实际 |")
            lines.append("|---|---|---|---|")
            for check in item["checks"]:
                lines.append(
                    f"| {check['name']} | {'通过' if check['ok'] else '未通过'} | "
                    f"{_format_value(check.get('expected'))} | {_format_value(check.get('actual'))} |"
                )
        if item.get("metrics"):
            lines.append("")
            lines.append("指标（原始样本见 report.json）：")
            lines.append("```json")
            lines.append(json.dumps(item["metrics"], ensure_ascii=False, indent=2)[:4000])
            lines.append("```")
        if item.get("evidence"):
            lines.append("证据摘要（原始样本见 report.json）：")
            lines.append("```json")
            lines.append(json.dumps(item["evidence"], ensure_ascii=False, indent=2)[:3000])
            lines.append("```")
        lines.append("")
    cleanup = payload.get("cleanup") or {}
    if cleanup:
        lines.append("## 退出清理\n")
        lines.append("```json")
        lines.append(json.dumps(cleanup, ensure_ascii=False, indent=2))
        lines.append("```")
    return "\n".join(lines) + "\n"


def environment_info() -> dict:
    return {
        "python": sys.version.split()[0],
        "platform": platform.platform(),
        "machine": platform.machine(),
    }
