# language: Python, file: python/swarm_crucible.py, runtime: Python 3.10+, target: Windows 11
"""
Sandboxed Execution Crucible & Dynamic Test Runner for Antigravity (agy).
Executes commands inside a hardened Win32 Job Object sandbox:
  - JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: Zero orphaned compiler or worker zombies
  - JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK: Compilers / Git spawn child workers without permission faults
  - Memory Quota: Enforced 2.5GB limit to prevent system RAM starvation
  - NTSTATUS Crash Decoder: Diagnoses segfaults (0xC0000005), stack overruns (0xC0000409), heap corruption (0xC0000374)
  - Dynamic Invariant Engine: Asserts exit codes, latency bounds, and stdout/stderr patterns
  - Self-Healing Contract Generator: Emits structured remediation contracts for builder subagents
"""

import os
import re
import sys
import json
import time
import ctypes
import argparse
import subprocess
from pathlib import Path
from ctypes import wintypes
from typing import Dict, List, Optional, Tuple, Any

kernel32 = ctypes.windll.kernel32

# Win32 Job Object Constants
JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE      = 0x00002000
JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK    = 0x00001000
JOB_OBJECT_LIMIT_JOB_MEMORY             = 0x00000200
JOB_OBJECT_LIMIT_PROCESS_MEMORY         = 0x00000100

JobObjectExtendedLimitInformation = 9

class IO_COUNTERS(ctypes.Structure):
    _fields_ = [(name, ctypes.c_uint64) for name in [
        "ReadOperationCount", "WriteOperationCount", "OtherOperationCount",
        "ReadTransferCount", "WriteTransferCount", "OtherTransferCount"
    ]]

class JOBOBJECT_BASIC_LIMIT_INFORMATION(ctypes.Structure):
    _fields_ = [
        ("PerProcessUserTimeLimit", wintypes.LARGE_INTEGER),
        ("PerJobUserTimeLimit", wintypes.LARGE_INTEGER),
        ("LimitFlags", wintypes.DWORD),
        ("MinimumWorkingSetSize", ctypes.c_size_t),
        ("MaximumWorkingSetSize", ctypes.c_size_t),
        ("ActiveProcessLimit", wintypes.DWORD),
        ("Affinity", ctypes.c_size_t),
        ("PriorityClass", wintypes.DWORD),
        ("SchedulingClass", wintypes.DWORD),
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

# Setup ctypes signatures
kernel32.CreateJobObjectW.argtypes = [ctypes.c_void_p, wintypes.LPCWSTR]
kernel32.CreateJobObjectW.restype = wintypes.HANDLE

kernel32.SetInformationJobObject.argtypes = [wintypes.HANDLE, wintypes.DWORD, ctypes.c_void_p, wintypes.DWORD]
kernel32.SetInformationJobObject.restype = wintypes.BOOL

kernel32.AssignProcessToJobObject.argtypes = [wintypes.HANDLE, wintypes.HANDLE]
kernel32.AssignProcessToJobObject.restype = wintypes.BOOL

kernel32.TerminateJobObject.argtypes = [wintypes.HANDLE, wintypes.UINT]
kernel32.TerminateJobObject.restype = wintypes.BOOL


NTSTATUS_MAP = {
    0xC0000005: ("STATUS_ACCESS_VIOLATION", "Segmentation fault / invalid memory dereference"),
    0xC00000FD: ("STATUS_STACK_OVERFLOW", "Recursive stack allocation exceeded limit"),
    0x80000003: ("STATUS_BREAKPOINT", "Assertion failed or __debugbreak() hit"),
    0xC0000409: ("STATUS_STACK_BUFFER_OVERRUN", "Security check failure (__fastfail / stack canary)"),
    0xC0000017: ("STATUS_NO_MEMORY", "Virtual memory allocation exhausted"),
    0xC0000374: ("STATUS_HEAP_CORRUPTION", "Heap corruption or use-after-free detected"),
    0xC0000008: ("STATUS_INVALID_HANDLE", "Invalid Win32 handle referenced")
}


class CrucibleSandbox:
    def __init__(self, memory_limit_mb: int = 2560):
        self.memory_limit_bytes = memory_limit_mb * 1024 * 1024

    def run_sandboxed(
        self,
        command: List[str],
        cwd: Optional[Path] = None,
        timeout_seconds: float = 60.0,
        env: Optional[Dict[str, str]] = None,
        invariants: Optional[List[Dict[str, Any]]] = None
    ) -> Dict[str, Any]:
        """
        Executes command inside a hardened Win32 Job Object sandbox.
        Terminates the entire process tree on timeout and evaluates dynamic invariants.
        """
        h_job = kernel32.CreateJobObjectW(None, None)
        if not h_job:
            raise OSError(f"CreateJobObjectW failed with WinError {ctypes.GetLastError()}")

        try:
            # Configure Job limits
            info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION()
            info.BasicLimitInformation.LimitFlags = (
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE |
                JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK |
                JOB_OBJECT_LIMIT_JOB_MEMORY
            )
            info.JobMemoryLimit = self.memory_limit_bytes

            res = kernel32.SetInformationJobObject(
                h_job,
                JobObjectExtendedLimitInformation,
                ctypes.byref(info),
                ctypes.sizeof(info)
            )
            if not res:
                raise OSError(f"SetInformationJobObject failed with WinError {ctypes.GetLastError()}")

            start_time = time.perf_counter()
            proc = subprocess.Popen(
                command,
                cwd=str(cwd) if cwd else None,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                encoding="utf-8",
                errors="replace",
                env=env or os.environ.copy()
            )

            # Assign process to Job Object
            kernel32.AssignProcessToJobObject(h_job, int(proc._handle))

            timed_out = False
            try:
                stdout, stderr = proc.communicate(timeout=timeout_seconds)
                exit_code = proc.returncode
            except subprocess.TimeoutExpired:
                timed_out = True
                kernel32.TerminateJobObject(h_job, 1)
                subprocess.run(["taskkill", "/F", "/T", "/PID", str(proc.pid)], capture_output=True)
                stdout, stderr = proc.communicate()
                exit_code = -1

            duration_ms = round((time.perf_counter() - start_time) * 1000, 2)

            # Decode exit code / crash status
            crashed = False
            crash_symbol = None
            crash_desc = None
            raw_unsigned = exit_code & 0xFFFFFFFF

            if raw_unsigned in NTSTATUS_MAP:
                crashed = True
                crash_symbol, crash_desc = NTSTATUS_MAP[raw_unsigned]

            # Invariant assertions
            failed_invariants = []
            if invariants:
                for rule in invariants:
                    rtype = rule.get("type")
                    if rtype == "exit_code":
                        if exit_code != rule.get("expected", 0):
                            failed_invariants.append(f"Expected exit_code {rule.get('expected')} but got {exit_code}")
                    elif rtype == "max_duration_ms":
                        if duration_ms > rule.get("max_ms", 10000):
                            failed_invariants.append(f"Execution took {duration_ms}ms exceeding limit {rule.get('max_ms')}ms")
                    elif rtype == "stdout_regex":
                        pattern = rule.get("pattern", "")
                        if not re.search(pattern, stdout):
                            failed_invariants.append(f"stdout missing required pattern '{pattern}'")
                    elif rtype == "stderr_absence":
                        pattern = rule.get("pattern", "")
                        if re.search(pattern, stderr):
                            failed_invariants.append(f"stderr contained forbidden pattern '{pattern}'")

            passed = (exit_code == 0) and (not timed_out) and (not crashed) and (len(failed_invariants) == 0)

            return {
                "status": "PASSED" if passed else "FAILED",
                "passed": passed,
                "command": command,
                "exit_code": exit_code,
                "timed_out": timed_out,
                "duration_ms": duration_ms,
                "crashed": crashed,
                "crash_diagnosis": {
                    "symbol": crash_symbol,
                    "description": crash_desc,
                    "hex_code": hex(raw_unsigned)
                } if crashed else None,
                "failed_invariants": failed_invariants,
                "stdout": stdout.strip(),
                "stderr": stderr.strip()
            }

        finally:
            kernel32.CloseHandle(h_job)

    def generate_remediation_contract(
        self,
        worker_id: str,
        task_id: str,
        crucible_result: Dict[str, Any]
    ) -> Dict[str, Any]:
        """Generates structured failure remediation contract for subagents."""
        return {
            "CRUCIBLE_CONTRACT": {
                "worker_id": worker_id,
                "task_id": task_id,
                "status": "REJECTED_BY_CRUCIBLE",
                "exit_code": crucible_result.get("exit_code"),
                "timed_out": crucible_result.get("timed_out"),
                "crashed": crucible_result.get("crashed"),
                "crash_diagnosis": crucible_result.get("crash_diagnosis"),
                "failed_invariants": crucible_result.get("failed_invariants", []),
                "stderr_snippet": crucible_result.get("stderr", "")[:2000],
                "action_required": "Resolve each cited runtime failure or invariant breach. Ensure code executes with exit code 0 under memory and timeout bounds."
            }
        }


def main():
    parser = argparse.ArgumentParser(description="Sandboxed Execution Crucible for agy")
    subparsers = parser.add_subparsers(dest="command", required=True)

    # run command
    p_run = subparsers.add_parser("run", help="Run command inside sandboxed crucible")
    p_run.add_argument("--cwd", default=None, help="Working directory")
    p_run.add_argument("--timeout", type=float, default=60.0, help="Timeout in seconds")
    p_run.add_argument("--memory-mb", type=int, default=2560, help="Memory cap in MB")
    p_run.add_argument("--invariants", default=None, help="JSON list of invariant rules")
    p_run.add_argument("cmd", nargs=argparse.REMAINDER, help="Command to execute")

    args = parser.parse_args()

    if args.command == "run":
        if not args.cmd:
            print(json.dumps({"status": "FAILED", "error": "No command provided"}))
            sys.exit(1)

        invariants_list = None
        if args.invariants:
            invariants_list = json.loads(args.invariants)

        sandbox = CrucibleSandbox(memory_limit_mb=args.memory_mb)
        res = sandbox.run_sandboxed(
            command=args.cmd,
            cwd=Path(args.cwd) if args.cwd else None,
            timeout_seconds=args.timeout,
            invariants=invariants_list
        )
        print(json.dumps(res, indent=2))
        sys.exit(0 if res.get("passed") else 1)


if __name__ == "__main__":
    main()
