# language: Python, file: python/agy_swarm.py, runtime: Python 3.10+, target: Windows 11
"""
Autonomous Swarm Dispatcher for Antigravity (agy).
Orchestrates isolated git worktrees, compiler output routing, subagent contract generation,
and safe multi-branch merge reconciliation.
Hardened with cross-process Git mutexes (msvcrt.locking), Windows transient file lock backoff,
transactional merge safety (automatic git merge --abort on conflict), diff telemetry,
and self-healing rebase contracts for subagents.
"""

import os
import sys
import json
import stat
import time
import shutil
import argparse
import threading
import subprocess
from pathlib import Path
from typing import Dict, List, Optional, Tuple, Any

from swarm_bus import Win32KernelMutex


class GitCrossProcessMutex:
    """
    Windows Kernel Named Mutex adapter for agy-swarm.
    Eliminates all NTFS file-sharing violations (PermissionError [Errno 13]) across processes.
    """
    def __init__(self, lock_file: Optional[Path] = None, timeout: float = 30.0):
        self.mutex = Win32KernelMutex(r"Local\AgySwarmGitMutex", timeout_seconds=timeout)

    def __enter__(self):
        return self.mutex.__enter__()

    def __exit__(self, exc_type, exc_val, exc_tb):
        return self.mutex.__exit__(exc_type, exc_val, exc_tb)


def safe_rmtree_windows(target_path: Path, max_attempts: int = 5):
    """
    Safely removes a directory tree on Windows, clearing read-only attributes
    (e.g. git pack/objects) and retrying against transient handle locks.
    """
    if not target_path.exists():
        return

    def _clear_readonly(func, path, exc_info):
        try:
            os.chmod(path, stat.S_IWRITE | stat.S_IREAD)
            func(path)
        except Exception:
            pass

    delay = 0.1
    for _ in range(max_attempts):
        try:
            shutil.rmtree(target_path, onerror=_clear_readonly)
            if not target_path.exists():
                return
        except Exception:
            pass
        time.sleep(delay)
        delay = min(delay * 2.0, 1.0)

    # Final attempt with ignore_errors
    if target_path.exists():
        shutil.rmtree(target_path, ignore_errors=True)


class SwarmDispatcher:
    def __init__(self, repo_dir: str):
        self.repo_dir = Path(repo_dir).resolve()
        self.worktrees_root = self.repo_dir / ".worktrees"
        self.git_lock_path = self.worktrees_root / ".git_mutex.lock"

    def _run_git(self, args: List[str], cwd: Optional[Path] = None, timeout: float = 30.0) -> Tuple[int, str, str]:
        work_dir = str(cwd or self.repo_dir)
        try:
            res = subprocess.run(
                ["git"] + args,
                cwd=work_dir,
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=timeout
            )
            return res.returncode, res.stdout.strip(), res.stderr.strip()
        except subprocess.TimeoutExpired:
            return 124, "", f"Git command timed out after {timeout} seconds: git {' '.join(args)}"
        except Exception as e:
            return 1, "", str(e)

    def is_git_repo(self) -> bool:
        code, out, _ = self._run_git(["rev-parse", "--is-inside-work-tree"])
        return code == 0 and out == "true"

    def provision_worktree(self, worker_id: str, branch: Optional[str] = None) -> Dict[str, Any]:
        """
        Provisions an isolated worktree under .worktrees/<worker_id> branched from HEAD.
        Protected by GitCrossProcessMutex to eliminate index lock collisions.
        """
        if not self.is_git_repo():
            return {"success": False, "error": f"{self.repo_dir} is not a valid git repository"}

        worker_branch = branch or f"swarm/{worker_id}"
        worktree_path = self.worktrees_root / worker_id

        with GitCrossProcessMutex(self.git_lock_path):
            # Clean existing worktree if stale
            if worktree_path.exists():
                self.remove_worktree(worker_id, force=True)

            self.worktrees_root.mkdir(parents=True, exist_ok=True)

            # Check if branch exists
            code, _, _ = self._run_git(["show-ref", "--verify", f"refs/heads/{worker_branch}"])
            if code == 0:
                # Recreate branch from current HEAD
                code, out, err = self._run_git(["worktree", "add", "-B", worker_branch, str(worktree_path), "HEAD"])
            else:
                code, out, err = self._run_git(["worktree", "add", "-b", worker_branch, str(worktree_path), "HEAD"])

            if code != 0:
                return {"success": False, "error": f"Failed to provision worktree: {err}"}

            # Provision isolated build output directories
            build_dirs = {
                "cargo_target": worktree_path / ".build" / "cargo",
                "msvc_obj": worktree_path / ".build" / "msvc",
                "cmake_build": worktree_path / ".build" / "cmake",
                "pycache": worktree_path / ".build" / "pycache"
            }
            for path in build_dirs.values():
                path.mkdir(parents=True, exist_ok=True)

            env_exports = self.get_isolated_build_env(worker_id)

            return {
                "success": True,
                "worker_id": worker_id,
                "branch": worker_branch,
                "worktree_path": str(worktree_path),
                "isolated_env": env_exports
            }

    def get_isolated_build_env(self, worker_id: str) -> Dict[str, str]:
        """
        Returns environment variables routing compilers to worker-isolated output directories.
        Eliminates Windows sharing violations (LNK1104, lock conflicts).
        """
        worktree_path = self.worktrees_root / worker_id
        build_root = worktree_path / ".build"
        return {
            "CARGO_TARGET_DIR": str(build_root / "cargo"),
            "CMAKE_BUILD_DIR": str(build_root / "cmake"),
            "PYTHONPYCACHEPREFIX": str(build_root / "pycache"),
            "SWARM_WORKER_ID": worker_id,
            "SWARM_WORKTREE_PATH": str(worktree_path)
        }

    def list_worktrees(self) -> List[Dict[str, str]]:
        """Lists active worktrees registered in git."""
        code, out, err = self._run_git(["worktree", "list", "--porcelain"])
        if code != 0 or not out:
            return []

        worktrees = []
        current: Dict[str, str] = {}
        for line in out.splitlines():
            if line.startswith("worktree "):
                if current:
                    worktrees.append(current)
                current = {"path": line.split(" ", 1)[1].strip()}
            elif line.startswith("branch "):
                current["branch"] = line.split(" ", 1)[1].strip()
            elif line.startswith("HEAD "):
                current["head"] = line.split(" ", 1)[1].strip()
        if current:
            worktrees.append(current)

        return worktrees

    def remove_worktree(self, worker_id: str, force: bool = True, delete_branch: bool = True) -> Dict[str, Any]:
        """Removes a worktree and cleanly deletes its worker branch under mutex protection."""
        worktree_path = self.worktrees_root / worker_id
        worker_branch = f"swarm/{worker_id}"

        with GitCrossProcessMutex(self.git_lock_path):
            args = ["worktree", "remove", str(worktree_path)]
            if force:
                args.append("--force")

            self._run_git(args)
            safe_rmtree_windows(worktree_path)

            if delete_branch:
                self._run_git(["branch", "-D", worker_branch])

            # Prune dead references
            self._run_git(["worktree", "prune"])

            return {
                "success": True,
                "worker_id": worker_id,
                "message": f"Removed worktree at {worktree_path}"
            }

    def generate_task_contract(
        self,
        worker_id: str,
        role: str,
        task_description: str,
        target_paths: List[str],
        verification_cmd: str,
        constraints: Optional[List[str]] = None
    ) -> str:
        """
        Generates a surgical, self-contained subagent contract prompt.
        Prevents prompt leakage, bounds the operational scope, and enforces self-verification.
        """
        worktree_path = self.worktrees_root / worker_id
        contract = {
            "SWARM_CONTRACT": {
                "worker_id": worker_id,
                "role": role,
                "isolated_root": str(worktree_path),
                "target_paths": target_paths,
                "task": task_description,
                "constraints": constraints or [
                    "Modify only assigned paths under isolated_root.",
                    "No stubs, TODOs, or placeholders; production-ready code only.",
                    "Execute self-verification command before signaling completion."
                ],
                "verification_command": verification_cmd,
                "report_format": "JSON: { status: 'passed'|'failed', files_modified: [], check_output: '' }"
            }
        }
        return json.dumps(contract, indent=2)

    def reconcile_and_merge(
        self,
        worker_id: str,
        target_branch: str = "main",
        commit_msg: Optional[str] = None
    ) -> Dict[str, Any]:
        """
        Safely reconciles and merges the worker branch back into target_branch.
        Protected by GitCrossProcessMutex. Enforces target checkout, diff telemetry,
        and automatic git merge --abort on failure to ensure root repo stays pristine.
        """
        worktree_path = self.worktrees_root / worker_id
        worker_branch = f"swarm/{worker_id}"

        with GitCrossProcessMutex(self.git_lock_path):
            if not worktree_path.exists():
                return {"success": False, "error": f"Worktree path does not exist: {worktree_path}"}

            # Determine actual branch checked out in worker worktree
            code_br, cur_b, _ = self._run_git(["branch", "--show-current"], cwd=worktree_path)
            if code_br == 0 and cur_b.strip():
                worker_branch = cur_b.strip()

            # 1. Verify and commit in worker worktree
            code_st, out_st, _ = self._run_git(["status", "--porcelain"], cwd=worktree_path)
            if out_st:
                msg = commit_msg or f"swarm({worker_id}): completed worker tasks"
                self._run_git(["add", "-A"], cwd=worktree_path)
                code_c, out_c, err_c = self._run_git(["commit", "-m", msg], cwd=worktree_path)
                if code_c != 0 and "nothing to commit" not in err_c and "nothing to commit" not in out_c:
                    return {"success": False, "error": f"Failed to commit in worker worktree: {err_c}"}

            # 2. Check if target branch exists
            code_t, _, _ = self._run_git(["show-ref", "--verify", f"refs/heads/{target_branch}"])
            if code_t != 0:
                code_cb, curr_branch, _ = self._run_git(["branch", "--show-current"])
                target_branch = curr_branch if code_cb == 0 and curr_branch else "HEAD"

            # 3. Ensure root repository has target branch checked out cleanly
            code_cur, cur_branch, _ = self._run_git(["branch", "--show-current"])
            if code_cur == 0 and cur_branch and cur_branch != target_branch:
                code_dirty, dirty_out, _ = self._run_git(["status", "--porcelain"])
                if dirty_out:
                    return {
                        "success": False,
                        "error": f"Root repo is dirty on branch '{cur_branch}'. Cannot safely checkout '{target_branch}' for merge."
                    }
                code_co, _, err_co = self._run_git(["checkout", target_branch])
                if code_co != 0:
                    return {"success": False, "error": f"Failed to checkout {target_branch}: {err_co}"}

            # 4. Check mergeability and extract diff telemetry
            code_base, merge_base, _ = self._run_git(["merge-base", target_branch, worker_branch])
            if code_base != 0:
                return {"success": False, "error": f"No common ancestor between {target_branch} and {worker_branch}"}

            code_stat, shortstat, _ = self._run_git(["diff", "--shortstat", f"{target_branch}...{worker_branch}"])
            code_files, name_status, _ = self._run_git(["diff", "--name-status", f"{target_branch}...{worker_branch}"])

            # 5. Dry run merge check using merge-tree
            code_tree, diff_out, err_tree = self._run_git(["merge-tree", merge_base, target_branch, worker_branch])
            if "+<<<<<<<" in diff_out:
                return {
                    "success": False,
                    "conflict": True,
                    "error": "Merge conflict detected during reconciliation",
                    "diff_preview": diff_out[:1000],
                    "REBASE_CONTRACT": {
                        "worker_id": worker_id,
                        "action": "rebase_required",
                        "instructions": f"Rebase worker branch against {target_branch} in {worktree_path} and resolve conflict markers.",
                        "target_branch": target_branch
                    }
                }

            # 6. Perform actual merge on target repo with rollback safety
            code_merge, merge_out, err_merge = self._run_git(["merge", "--no-ff", "-m", f"Merge swarm worker {worker_id}", worker_branch])
            if code_merge != 0:
                # Critical safety: abort the conflicted merge so repo is not left dirty
                self._run_git(["merge", "--abort"])
                return {
                    "success": False,
                    "conflict": True,
                    "error": f"Merge failed: {err_merge} (merge aborted to maintain repository integrity)",
                    "REBASE_CONTRACT": {
                        "worker_id": worker_id,
                        "action": "rebase_required",
                        "instructions": f"Rebase worker branch against {target_branch} in {worktree_path} and resolve conflict markers.",
                        "target_branch": target_branch
                    }
                }

            # 7. Clean worktree
            self.remove_worktree(worker_id, force=True, delete_branch=True)

            files_list = [line.split("\t") for line in name_status.splitlines() if line]

            return {
                "success": True,
                "merged_branch": worker_branch,
                "target_branch": target_branch,
                "message": f"Successfully reconciled and merged {worker_id} into {target_branch}",
                "telemetry": {
                    "diff_summary": shortstat or "0 files changed",
                    "files_modified": files_list
                }
            }


def main():
    parser = argparse.ArgumentParser(description="Autonomous Swarm Dispatcher for agy")
    subparsers = parser.add_subparsers(dest="command", required=True)

    # worktree create
    p_create = subparsers.add_parser("create", help="Provision isolated worktree and build dirs")
    p_create.add_argument("--repo", default=".", help="Repository directory")
    p_create.add_argument("--worker", required=True, help="Worker ID")
    p_create.add_argument("--branch", default=None, help="Custom branch name")

    # worktree list
    p_list = subparsers.add_parser("list", help="List active worktrees")
    p_list.add_argument("--repo", default=".", help="Repository directory")

    # worktree remove
    p_rm = subparsers.add_parser("remove", help="Remove worktree")
    p_rm.add_argument("--repo", default=".", help="Repository directory")
    p_rm.add_argument("--worker", required=True, help="Worker ID")

    # env
    p_env = subparsers.add_parser("env", help="Show isolated compiler env vars")
    p_env.add_argument("--repo", default=".", help="Repository directory")
    p_env.add_argument("--worker", required=True, help="Worker ID")

    # contract
    p_contract = subparsers.add_parser("contract", help="Generate subagent task contract")
    p_contract.add_argument("--repo", default=".", help="Repository directory")
    p_contract.add_argument("--worker", required=True, help="Worker ID")
    p_contract.add_argument("--role", required=True, help="Worker role")
    p_contract.add_argument("--task", required=True, help="Task description")
    p_contract.add_argument("--paths", nargs="+", default=[], help="Target paths")
    p_contract.add_argument("--verify", required=True, help="Verification command")

    # merge
    p_merge = subparsers.add_parser("merge", help="Reconcile and merge worker worktree")
    p_merge.add_argument("--repo", default=".", help="Repository directory")
    p_merge.add_argument("--worker", required=True, help="Worker ID")
    p_merge.add_argument("--target", default="main", help="Target branch")
    p_merge.add_argument("--message", default=None, help="Commit message")

    args = parser.parse_args()
    dispatcher = SwarmDispatcher(args.repo)

    if args.command == "create":
        res = dispatcher.provision_worktree(args.worker, args.branch)
        print(json.dumps(res, indent=2))
        sys.exit(0 if res.get("success") else 1)

    elif args.command == "list":
        res = dispatcher.list_worktrees()
        print(json.dumps(res, indent=2))

    elif args.command == "remove":
        res = dispatcher.remove_worktree(args.worker)
        print(json.dumps(res, indent=2))

    elif args.command == "env":
        res = dispatcher.get_isolated_build_env(args.worker)
        for k, v in res.items():
            print(f"{k}={v}")

    elif args.command == "contract":
        res = dispatcher.generate_task_contract(
            worker_id=args.worker,
            role=args.role,
            task_description=args.task,
            target_paths=args.paths,
            verification_cmd=args.verify
        )
        print(res)

    elif args.command == "merge":
        res = dispatcher.reconcile_and_merge(args.worker, args.target, args.message)
        print(json.dumps(res, indent=2))
        sys.exit(0 if res.get("success") else 1)


if __name__ == "__main__":
    main()
