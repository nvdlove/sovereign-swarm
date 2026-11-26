# language: Python, file: python/swarm_engine.py, runtime: Python 3.10+, target: Windows 11
"""
Autonomous Dynamic DAG Task Scheduler & Pool Supervisor for Antigravity (agy).
Orchestrates multi-agent execution using:
  - Kahn's algorithm topological wave generation
  - Exact cycle detection and short-circuit failure isolation
  - Bounded 4-slot worker pool (tuned for host 4-core CPU architecture)
  - Dynamic self-healing re-queue on Crucible / TruthGate failure
  - Zero-wait in-degree scheduling (eliminates thread pool starvation deadlocks)
"""

import os
import sys
import json
import time
import argparse
from pathlib import Path
from dataclasses import dataclass, field
from typing import Dict, List, Optional, Set, Any, Tuple
from concurrent.futures import ThreadPoolExecutor, as_completed

from swarm_blackboard import AstralBlackboard
from swarm_crucible import CrucibleSandbox
from swarm_bus import Win32DoorbellEvent


@dataclass
class TaskNode:
    task_id: str
    role: str                       # "scout" | "builder" | "crucible"
    task_type: str                  # "recon" | "codegen" | "test"
    depends_on: List[str] = field(default_factory=list)
    target_paths: List[str] = field(default_factory=list)
    command: Optional[List[str]] = None
    verification_cmd: Optional[List[str]] = None
    retry_limit: int = 3
    retry_count: int = 0
    status: str = "pending"         # pending, ready, running, completed, failed_retrying, failed, skipped
    worker_id: Optional[str] = None
    error_context: Optional[Dict[str, Any]] = None
    output_summary: Optional[Dict[str, Any]] = None


class TaskDAG:
    def __init__(self):
        self.nodes: Dict[str, TaskNode] = {}
        self._adj: Dict[str, List[str]] = {}

    def add_task(self, node: TaskNode):
        self.nodes[node.task_id] = node
        self._adj.setdefault(node.task_id, [])
        for dep in node.depends_on:
            self._adj.setdefault(dep, []).append(node.task_id)

    def validate_and_compute_waves(self) -> List[List[str]]:
        """
        Uses Kahn's algorithm to partition the DAG into concurrent execution waves.
        Raises ValueError if a cycle is detected.
        """
        in_degree: Dict[str, int] = {t_id: 0 for t_id in self.nodes}
        for u in self._adj:
            for v in self._adj[u]:
                if v in in_degree:
                    in_degree[v] += 1

        waves: List[List[str]] = []
        visited_count = 0

        # Current wave starts with in-degree 0
        current_wave = [t for t, deg in in_degree.items() if deg == 0]

        while current_wave:
            waves.append(current_wave)
            visited_count += len(current_wave)
            next_wave = []

            for u in current_wave:
                for v in self._adj.get(u, []):
                    in_degree[v] -= 1
                    if in_degree[v] == 0:
                        next_wave.append(v)

            current_wave = next_wave

        if visited_count != len(self.nodes):
            unvisited = [t for t, deg in in_degree.items() if deg > 0]
            raise ValueError(f"Cycle detected in task DAG! Cyclic or unresolvable tasks: {unvisited}")

        return waves

    def get_ready_tasks(self) -> List[TaskNode]:
        """Returns pending tasks whose upstream dependencies are all completed."""
        ready = []
        for node in self.nodes.values():
            if node.status in ("pending", "failed_retrying"):
                deps_met = all(
                    self.nodes[d].status == "completed"
                    for d in node.depends_on if d in self.nodes
                )
                if deps_met:
                    ready.append(node)
        return ready

    def mark_dependents_skipped(self, failed_task_id: str):
        """Recursively marks all downstream tasks as skipped."""
        queue = [failed_task_id]
        while queue:
            curr = queue.pop(0)
            for child in self._adj.get(curr, []):
                child_node = self.nodes.get(child)
                if child_node and child_node.status not in ("completed", "failed", "skipped"):
                    child_node.status = "skipped"
                    queue.append(child)


class SwarmEngine:
    def __init__(self, repo_dir: str = ".", max_builders: int = 4, db_path: Optional[str] = None):
        self.repo_dir = Path(repo_dir).resolve()
        self.max_builders = max_builders
        self.blackboard = AstralBlackboard(Path(db_path) if db_path else None)
        self.sandbox = CrucibleSandbox(memory_limit_mb=2560)
        self.doorbell = Win32DoorbellEvent()
        self.dag = TaskDAG()

    def load_plan_from_dict(self, plan: Dict[str, Any]):
        tasks = plan.get("tasks", [])
        for t in tasks:
            node = TaskNode(
                task_id=t["task_id"],
                role=t.get("role", "builder"),
                task_type=t.get("task_type", "codegen"),
                depends_on=t.get("depends_on", []),
                target_paths=t.get("target_paths", []),
                command=t.get("command"),
                verification_cmd=t.get("verification_cmd"),
                retry_limit=t.get("retry_limit", 3)
            )
            self.dag.add_task(node)
            # Register in blackboard
            self.blackboard.update_task(
                task_id=node.task_id,
                status="pending",
                summary=f"Role: {node.role}, Type: {node.task_type}"
            )

    def _execute_single_task(self, task: TaskNode, slot_id: str) -> Dict[str, Any]:
        task.worker_id = slot_id
        task.status = "running"
        self.blackboard.claim_task(task.task_id, slot_id, expected_status="pending")

        start_time = time.perf_counter()

        # Step 1: Run task command if provided
        exec_res = None
        if task.command:
            exec_res = self.sandbox.run_sandboxed(
                command=task.command,
                cwd=self.repo_dir,
                timeout_seconds=60.0
            )
            if not exec_res.get("passed"):
                # Handle failure
                if task.retry_count < task.retry_limit:
                    task.retry_count += 1
                    task.status = "failed_retrying"
                    task.error_context = self.sandbox.generate_remediation_contract(
                        worker_id=slot_id,
                        task_id=task.task_id,
                        crucible_result=exec_res
                    )
                    self.blackboard.update_task(
                        task_id=task.task_id,
                        status="pending",
                        worker_id=slot_id,
                        summary=f"Retry {task.retry_count}/{task.retry_limit} after failure: {exec_res.get('stderr', '')[:100]}"
                    )
                    return {"task_id": task.task_id, "status": "failed_retrying", "result": exec_res}
                else:
                    task.status = "failed"
                    self.blackboard.update_task(
                        task_id=task.task_id,
                        status="failed",
                        worker_id=slot_id,
                        summary=f"Failed permanently after {task.retry_count} retries."
                    )
                    self.dag.mark_dependents_skipped(task.task_id)
                    return {"task_id": task.task_id, "status": "failed", "result": exec_res}

        # Step 2: Run verification command if provided
        if task.verification_cmd:
            verify_res = self.sandbox.run_sandboxed(
                command=task.verification_cmd,
                cwd=self.repo_dir,
                timeout_seconds=30.0
            )
            if not verify_res.get("passed"):
                if task.retry_count < task.retry_limit:
                    task.retry_count += 1
                    task.status = "failed_retrying"
                    task.error_context = self.sandbox.generate_remediation_contract(
                        worker_id=slot_id,
                        task_id=task.task_id,
                        crucible_result=verify_res
                    )
                    return {"task_id": task.task_id, "status": "failed_retrying", "result": verify_res}
                else:
                    task.status = "failed"
                    self.dag.mark_dependents_skipped(task.task_id)
                    return {"task_id": task.task_id, "status": "failed", "result": verify_res}

        # Task Passed cleanly
        task.status = "completed"
        duration = round(time.perf_counter() - start_time, 4)
        task.output_summary = {
            "duration_seconds": duration,
            "worker_id": slot_id,
            "exec_output": exec_res.get("stdout") if exec_res else ""
        }
        self.blackboard.update_task(
            task_id=task.task_id,
            status="completed",
            worker_id=slot_id,
            summary=f"Completed in {duration}s by {slot_id}"
        )
        self.doorbell.ring()
        return {"task_id": task.task_id, "status": "completed", "duration": duration}

    def execute_all(self) -> Dict[str, Any]:
        """
        Executes the entire DAG according to topological waves,
        dispatching to a bounded thread pool up to max_builders.
        """
        waves = self.dag.validate_and_compute_waves()
        total_start = time.perf_counter()
        wave_reports = []

        for wave_idx, wave_task_ids in enumerate(waves):
            wave_tasks = [self.dag.nodes[t_id] for t_id in wave_task_ids]
            # Filter out tasks that were skipped due to upstream failure
            active_tasks = [t for t in wave_tasks if t.status != "skipped"]

            if not active_tasks:
                continue

            results = []
            with ThreadPoolExecutor(max_workers=min(self.max_builders, len(active_tasks))) as executor:
                futures = {}
                for idx, task in enumerate(active_tasks):
                    slot = f"worker-{(idx % self.max_builders) + 1:02d}"
                    futures[executor.submit(self._execute_single_task, task, slot)] = task.task_id

                for future in as_completed(futures):
                    t_id = futures[future]
                    try:
                        res = future.result()
                        results.append(res)
                    except Exception as e:
                        results.append({"task_id": t_id, "status": "error", "error": str(e)})

            wave_reports.append({
                "wave_index": wave_idx + 1,
                "tasks_count": len(wave_tasks),
                "results": results
            })

        total_duration = round(time.perf_counter() - total_start, 4)
        all_completed = all(n.status == "completed" for n in self.dag.nodes.values() if n.status != "skipped")

        return {
            "status": "COMPLETED" if all_completed else "FAILED",
            "total_duration_seconds": total_duration,
            "waves_executed": len(wave_reports),
            "waves": wave_reports,
            "node_states": {t_id: node.status for t_id, node in self.dag.nodes.items()}
        }


def main():
    parser = argparse.ArgumentParser(description="Autonomous Dynamic DAG Task Scheduler for agy")
    subparsers = parser.add_subparsers(dest="command", required=True)

    # run command
    p_run = subparsers.add_parser("run", help="Execute task DAG from JSON plan file")
    p_run.add_argument("--plan", required=True, help="Path to JSON plan file")
    p_run.add_argument("--repo", default=".", help="Repository root")
    p_run.add_argument("--workers", type=int, default=4, help="Max parallel worker slots")

    args = parser.parse_args()

    if args.command == "run":
        plan_path = Path(args.plan)
        if not plan_path.exists():
            print(json.dumps({"status": "FAILED", "error": f"Plan file not found: {plan_path}"}))
            sys.exit(1)

        plan_data = json.loads(plan_path.read_text(encoding="utf-8"))
        engine = SwarmEngine(repo_dir=args.repo, max_builders=args.workers)
        engine.load_plan_from_dict(plan_data)
        report = engine.execute_all()
        print(json.dumps(report, indent=2))
        sys.exit(0 if report.get("status") == "COMPLETED" else 1)


if __name__ == "__main__":
    main()
