# language: Python, file: python/swarm_bus.py, runtime: Python 3.10+, target: Windows 11
"""
Win32 Kernel Fast IPC & Synchronization Primitive for Antigravity (agy).
Provides:
  1. Win32KernelMutex: True Windows Kernel Named Mutex (CreateMutexW) eliminating
     NTFS file sharing violations (PermissionError [Errno 13]) across processes.
  2. Win32DoorbellEvent: Win32 Named Event (CreateEventW / SetEvent) waking waiting
     workers instantly with zero CPU polling overhead.
"""

import os
import sys
import time
import ctypes
from ctypes import wintypes
from pathlib import Path
from typing import Optional

# Win32 Constants
WAIT_OBJECT_0 = 0x00000000
WAIT_TIMEOUT = 0x00000102
WAIT_ABANDONED = 0x00000080
WAIT_FAILED = 0xFFFFFFFF
INFINITE = 0xFFFFFFFF

# Windows Error Codes
ERROR_ALREADY_EXISTS = 183

kernel32 = ctypes.windll.kernel32

# Setup ctypes signatures
kernel32.CreateMutexW.argtypes = [ctypes.c_void_p, wintypes.BOOL, wintypes.LPCWSTR]
kernel32.CreateMutexW.restype = wintypes.HANDLE

kernel32.OpenMutexW.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.LPCWSTR]
kernel32.OpenMutexW.restype = wintypes.HANDLE

kernel32.ReleaseMutex.argtypes = [wintypes.HANDLE]
kernel32.ReleaseMutex.restype = wintypes.BOOL

kernel32.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
kernel32.WaitForSingleObject.restype = wintypes.DWORD

kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
kernel32.CloseHandle.restype = wintypes.BOOL

kernel32.CreateEventW.argtypes = [ctypes.c_void_p, wintypes.BOOL, wintypes.BOOL, wintypes.LPCWSTR]
kernel32.CreateEventW.restype = wintypes.HANDLE

kernel32.SetEvent.argtypes = [wintypes.HANDLE]
kernel32.SetEvent.restype = wintypes.BOOL

kernel32.ResetEvent.argtypes = [wintypes.HANDLE]
kernel32.ResetEvent.restype = wintypes.BOOL


class Win32KernelMutex:
    """
    True Windows Kernel Named Mutex.
    Re-entrant within the owning process/thread and eliminates all NTFS file sharing violations.
    """
    def __init__(self, name: str = r"Local\AgySwarmGitMutex", timeout_seconds: float = 30.0):
        self.name = name
        self.timeout_ms = int(timeout_seconds * 1000)
        self.handle: Optional[int] = None
        self._owned = False

    def acquire(self, timeout_ms: Optional[int] = None) -> bool:
        t_ms = self.timeout_ms if timeout_ms is None else timeout_ms
        if not self.handle:
            self.handle = kernel32.CreateMutexW(None, False, self.name)
            if not self.handle:
                raise OSError(f"CreateMutexW failed with error {ctypes.GetLastError()}")

        wait_res = kernel32.WaitForSingleObject(self.handle, t_ms)
        if wait_res in (WAIT_OBJECT_0, WAIT_ABANDONED):
            self._owned = True
            return True
        elif wait_res == WAIT_TIMEOUT:
            return False
        else:
            raise OSError(f"WaitForSingleObject failed on mutex {self.name} with code {wait_res} (err {ctypes.GetLastError()})")

    def release(self):
        if self.handle and self._owned:
            kernel32.ReleaseMutex(self.handle)
            self._owned = False

    def close(self):
        self.release()
        if self.handle:
            kernel32.CloseHandle(self.handle)
            self.handle = None

    def __enter__(self):
        if not self.acquire():
            raise TimeoutError(f"Timed out acquiring Win32 Kernel Mutex '{self.name}' after {self.timeout_ms}ms")
        return self

    def __exit__(self, exc_type, exc_val, exc_tb):
        self.release()

    def __del__(self):
        self.close()


class Win32DoorbellEvent:
    """
    Win32 Auto-Reset Named Event.
    Allows producer threads/processes to signal waiting workers instantly with 0% CPU usage.
    """
    def __init__(self, name: str = r"Local\AgySwarmDoorbell"):
        self.name = name
        # bManualReset = False (auto-reset on wait completion), bInitialState = False
        self.handle = kernel32.CreateEventW(None, False, False, self.name)
        if not self.handle:
            raise OSError(f"CreateEventW failed with error {ctypes.GetLastError()}")

    def ring(self):
        """Signals the event, waking one waiting thread/process."""
        if self.handle:
            kernel32.SetEvent(self.handle)

    def wait(self, timeout_seconds: float = 1.0) -> bool:
        """Waits for a doorbell signal. Returns True if signaled, False on timeout."""
        if not self.handle:
            return False
        t_ms = int(timeout_seconds * 1000) if timeout_seconds >= 0 else INFINITE
        res = kernel32.WaitForSingleObject(self.handle, t_ms)
        return res == WAIT_OBJECT_0

    def close(self):
        if self.handle:
            kernel32.CloseHandle(self.handle)
            self.handle = None

    def __del__(self):
        self.close()


def main():
    import argparse
    parser = argparse.ArgumentParser(description="Win32 Kernel Mutex & Doorbell Primitive for agy")
    subparsers = parser.add_subparsers(dest="command", required=True)

    p_test = subparsers.add_parser("test", help="Test mutex acquisition and release")
    p_test.add_argument("--name", default=r"Local\AgySwarmTestMutex")
    p_test.add_argument("--timeout", type=float, default=5.0)

    p_ring = subparsers.add_parser("ring", help="Signal doorbell event")
    p_ring.add_argument("--name", default=r"Local\AgySwarmTestDoorbell")

    p_wait = subparsers.add_parser("wait", help="Wait on doorbell event")
    p_wait.add_argument("--name", default=r"Local\AgySwarmTestDoorbell")
    p_wait.add_argument("--timeout", type=float, default=2.0)

    args = parser.parse_args()

    if args.command == "test":
        with Win32KernelMutex(args.name, args.timeout) as m1:
            # Reentrancy check within same thread
            with Win32KernelMutex(args.name, args.timeout) as m2:
                print(f'{{"success": true, "mutex": "{args.name}", "reentrant": true}}')

    elif args.command == "ring":
        db = Win32DoorbellEvent(args.name)
        db.ring()
        print(f'{{"success": true, "signaled": "{args.name}"}}')

    elif args.command == "wait":
        db = Win32DoorbellEvent(args.name)
        signaled = db.wait(args.timeout)
        print(f'{{"success": true, "signaled": {str(signaled).lower()}}}')


if __name__ == "__main__":
    main()
