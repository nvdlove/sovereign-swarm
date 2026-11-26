# language: Python, file: python/swarm_blackboard.py, runtime: Python 3.10+, target: Windows 11
"""
Shared Astral Blackboard for Antigravity (agy) subagents.
Backed by SQLite at ~/.gemini/antigravity-cli/swarm_blackboard.db (override with --db).
Provides high-performance inter-agent registry for discovered symbols, function signatures,
binary offsets, dependency trees, events, and shared task state without inflating LLM context tokens.
Optimized with lazy PRAGMA user_version schema checks, connection lifecycle closing,
bulk ingestion transactions, atomic CAS task claiming, and capped event streaming.
"""

import os
import sys
import json
import sqlite3
import argparse
from pathlib import Path
from datetime import datetime
from contextlib import contextmanager
from typing import Dict, List, Optional, Any, Generator

DEFAULT_DB_PATH = Path.home() / ".gemini" / "antigravity-cli" / "swarm_blackboard.db"


class AstralBlackboard:
    def __init__(self, db_path: Optional[Path] = None):
        self.db_path = Path(db_path or DEFAULT_DB_PATH).resolve()
        self.db_path.parent.mkdir(parents=True, exist_ok=True)
        self._init_schema()

    @contextmanager
    def connection_scope(self) -> Generator[sqlite3.Connection, None, None]:
        """Provides an isolated connection guaranteed to close upon scope exit."""
        conn = sqlite3.connect(str(self.db_path), timeout=30.0)
        conn.row_factory = sqlite3.Row
        try:
            yield conn
        finally:
            conn.close()

    def _init_schema(self):
        """Initializes schema once using PRAGMA user_version to prevent table lock storms."""
        with self.connection_scope() as conn:
            cur = conn.execute("PRAGMA user_version;")
            row = cur.fetchone()
            current_version = row[0] if row else 0

            if current_version < 2:
                conn.execute("PRAGMA journal_mode = WAL;")
                conn.execute("PRAGMA synchronous = NORMAL;")
                conn.executescript("""
                    CREATE TABLE IF NOT EXISTS symbols (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        name TEXT NOT NULL,
                        kind TEXT,
                        file_path TEXT,
                        line_number INTEGER,
                        signature TEXT,
                        discovered_by TEXT,
                        tags TEXT,
                        created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
                    );

                    CREATE TABLE IF NOT EXISTS offsets (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        binary_name TEXT NOT NULL,
                        label TEXT NOT NULL,
                        offset TEXT NOT NULL,
                        section TEXT,
                        pattern_sig TEXT,
                        discovered_by TEXT,
                        notes TEXT,
                        created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
                    );

                    CREATE TABLE IF NOT EXISTS dependencies (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        source_file TEXT NOT NULL,
                        target_module TEXT NOT NULL,
                        kind TEXT,
                        discovered_by TEXT,
                        created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
                    );

                    CREATE TABLE IF NOT EXISTS kv_state (
                        key TEXT PRIMARY KEY,
                        value TEXT NOT NULL,
                        updated_by TEXT,
                        updated_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
                    );

                    CREATE TABLE IF NOT EXISTS tasks (
                        task_id TEXT PRIMARY KEY,
                        worker_id TEXT,
                        status TEXT NOT NULL,
                        assigned_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                        completed_at TIMESTAMP,
                        result_summary TEXT
                    );

                    CREATE TABLE IF NOT EXISTS events (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        event_type TEXT NOT NULL,
                        worker_id TEXT,
                        payload TEXT,
                        created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
                    );

                    CREATE INDEX IF NOT EXISTS idx_symbols_name ON symbols(name);
                    CREATE INDEX IF NOT EXISTS idx_symbols_kind ON symbols(kind);
                    CREATE INDEX IF NOT EXISTS idx_offsets_bin ON offsets(binary_name);
                    CREATE INDEX IF NOT EXISTS idx_deps_source ON dependencies(source_file);
                    CREATE INDEX IF NOT EXISTS idx_events_type ON events(event_type);

                    PRAGMA user_version = 2;
                """)
                conn.commit()

    def register_symbol(
        self,
        name: str,
        kind: str,
        file_path: str,
        line_number: Optional[int] = None,
        signature: Optional[str] = None,
        discovered_by: str = "scout",
        tags: Optional[str] = None
    ) -> int:
        with self.connection_scope() as conn:
            cur = conn.execute(
                """
                INSERT INTO symbols (name, kind, file_path, line_number, signature, discovered_by, tags)
                VALUES (?, ?, ?, ?, ?, ?, ?)
                """,
                (name, kind, file_path, line_number, signature, discovered_by, tags)
            )
            conn.commit()
            return cur.lastrowid

    def register_symbols_batch(self, symbols: List[Dict[str, Any]]) -> int:
        """Bulk-registers symbols inside a single transaction to eliminate IO and process overhead."""
        if not symbols:
            return 0
        records = [
            (
                s.get("name"),
                s.get("kind", "function"),
                s.get("path") or s.get("file_path"),
                s.get("line") or s.get("line_number"),
                s.get("sig") or s.get("signature"),
                s.get("worker") or s.get("discovered_by", "scout"),
                s.get("tags")
            )
            for s in symbols
        ]
        with self.connection_scope() as conn:
            cur = conn.executemany(
                """
                INSERT INTO symbols (name, kind, file_path, line_number, signature, discovered_by, tags)
                VALUES (?, ?, ?, ?, ?, ?, ?)
                """,
                records
            )
            conn.commit()
            return cur.rowcount

    def query_symbols(
        self,
        name_pattern: Optional[str] = None,
        kind: Optional[str] = None,
        file_path: Optional[str] = None,
        tag: Optional[str] = None
    ) -> List[Dict[str, Any]]:
        query = "SELECT * FROM symbols WHERE 1=1"
        params = []
        if name_pattern:
            query += " AND name LIKE ?"
            params.append(f"%{name_pattern}%")
        if kind:
            query += " AND kind = ?"
            params.append(kind)
        if file_path:
            query += " AND file_path LIKE ?"
            params.append(f"%{file_path}%")
        if tag:
            query += " AND tags LIKE ?"
            params.append(f"%{tag}%")
        query += " ORDER BY id DESC"

        with self.connection_scope() as conn:
            rows = conn.execute(query, params).fetchall()
            return [dict(r) for r in rows]

    def register_offset(
        self,
        binary_name: str,
        label: str,
        offset: str,
        section: Optional[str] = ".text",
        pattern_sig: Optional[str] = None,
        discovered_by: str = "dissector",
        notes: Optional[str] = None
    ) -> int:
        with self.connection_scope() as conn:
            cur = conn.execute(
                """
                INSERT INTO offsets (binary_name, label, offset, section, pattern_sig, discovered_by, notes)
                VALUES (?, ?, ?, ?, ?, ?, ?)
                """,
                (binary_name, label, offset, section, pattern_sig, discovered_by, notes)
            )
            conn.commit()
            return cur.lastrowid

    def query_offsets(
        self,
        binary_name: Optional[str] = None,
        label_pattern: Optional[str] = None
    ) -> List[Dict[str, Any]]:
        query = "SELECT * FROM offsets WHERE 1=1"
        params = []
        if binary_name:
            query += " AND binary_name = ?"
            params.append(binary_name)
        if label_pattern:
            query += " AND label LIKE ?"
            params.append(f"%{label_pattern}%")
        query += " ORDER BY id DESC"

        with self.connection_scope() as conn:
            rows = conn.execute(query, params).fetchall()
            return [dict(r) for r in rows]

    def register_dependency(
        self,
        source_file: str,
        target_module: str,
        kind: str = "import",
        discovered_by: str = "scout"
    ) -> int:
        with self.connection_scope() as conn:
            cur = conn.execute(
                """
                INSERT INTO dependencies (source_file, target_module, kind, discovered_by)
                VALUES (?, ?, ?, ?)
                """,
                (source_file, target_module, kind, discovered_by)
            )
            conn.commit()
            return cur.lastrowid

    def register_dependencies_batch(self, dependencies: List[Dict[str, Any]]) -> int:
        """Bulk-registers dependencies inside a single transaction."""
        if not dependencies:
            return 0
        records = [
            (
                d.get("source") or d.get("source_file"),
                d.get("target") or d.get("target_module"),
                d.get("kind", "import"),
                d.get("worker") or d.get("discovered_by", "scout")
            )
            for d in dependencies
        ]
        with self.connection_scope() as conn:
            cur = conn.executemany(
                """
                INSERT INTO dependencies (source_file, target_module, kind, discovered_by)
                VALUES (?, ?, ?, ?)
                """,
                records
            )
            conn.commit()
            return cur.rowcount

    def query_dependencies(
        self,
        source_file: Optional[str] = None,
        target_module: Optional[str] = None
    ) -> List[Dict[str, Any]]:
        query = "SELECT * FROM dependencies WHERE 1=1"
        params = []
        if source_file:
            query += " AND source_file LIKE ?"
            params.append(f"%{source_file}%")
        if target_module:
            query += " AND target_module LIKE ?"
            params.append(f"%{target_module}%")
        query += " ORDER BY id DESC"

        with self.connection_scope() as conn:
            rows = conn.execute(query, params).fetchall()
            return [dict(r) for r in rows]

    def set_kv(self, key: str, value: str, worker_id: str = "agent"):
        with self.connection_scope() as conn:
            conn.execute(
                """
                INSERT INTO kv_state (key, value, updated_by, updated_at)
                VALUES (?, ?, ?, CURRENT_TIMESTAMP)
                ON CONFLICT(key) DO UPDATE SET
                    value = excluded.value,
                    updated_by = excluded.updated_by,
                    updated_at = CURRENT_TIMESTAMP
                """,
                (key, value, worker_id)
            )
            conn.commit()

    def get_kv(self, key: str) -> Optional[str]:
        with self.connection_scope() as conn:
            row = conn.execute("SELECT value FROM kv_state WHERE key = ?", (key,)).fetchone()
            return row["value"] if row else None

    def update_task(
        self,
        task_id: str,
        status: str,
        worker_id: Optional[str] = None,
        summary: Optional[str] = None
    ):
        completed_at = datetime.utcnow().isoformat() if status in ("passed", "failed", "completed") else None
        with self.connection_scope() as conn:
            conn.execute(
                """
                INSERT INTO tasks (task_id, worker_id, status, assigned_at, completed_at, result_summary)
                VALUES (?, ?, ?, CURRENT_TIMESTAMP, ?, ?)
                ON CONFLICT(task_id) DO UPDATE SET
                    status = excluded.status,
                    worker_id = COALESCE(excluded.worker_id, tasks.worker_id),
                    completed_at = excluded.completed_at,
                    result_summary = COALESCE(excluded.result_summary, tasks.result_summary)
                """,
                (task_id, worker_id, status, completed_at, summary)
            )
            conn.commit()

    def claim_task(
        self,
        task_id: str,
        worker_id: str,
        expected_status: str = "pending"
    ) -> bool:
        """
        Atomic Compare-And-Swap (CAS) task claiming.
        Returns True if the worker won the claim, False if another worker claimed it first.
        """
        with self.connection_scope() as conn:
            cur = conn.execute(
                """
                UPDATE tasks
                SET status = 'running', worker_id = ?, assigned_at = CURRENT_TIMESTAMP
                WHERE task_id = ? AND status = ?
                """,
                (worker_id, task_id, expected_status)
            )
            conn.commit()
            return cur.rowcount > 0

    def list_tasks(self, status: Optional[str] = None) -> List[Dict[str, Any]]:
        query = "SELECT * FROM tasks"
        params = []
        if status:
            query += " WHERE status = ?"
            params.append(status)
        query += " ORDER BY assigned_at DESC"

        with self.connection_scope() as conn:
            rows = conn.execute(query, params).fetchall()
            return [dict(r) for r in rows]

    def emit_event(
        self,
        event_type: str,
        worker_id: str,
        payload: Any,
        max_retention: int = 1000
    ) -> int:
        """Appends an event to the stream and automatically trims oldest rows beyond retention cap."""
        payload_str = json.dumps(payload) if not isinstance(payload, str) else payload
        with self.connection_scope() as conn:
            cur = conn.execute(
                "INSERT INTO events (event_type, worker_id, payload) VALUES (?, ?, ?)",
                (event_type, worker_id, payload_str)
            )
            conn.execute(
                """
                DELETE FROM events WHERE id NOT IN (
                    SELECT id FROM events ORDER BY id DESC LIMIT ?
                )
                """,
                (max_retention,)
            )
            conn.commit()
            return cur.lastrowid

    def poll_events(self, since_id: int = 0, limit: int = 100) -> List[Dict[str, Any]]:
        """Queries monotonically ordered events occurred after since_id."""
        with self.connection_scope() as conn:
            rows = conn.execute(
                "SELECT * FROM events WHERE id > ? ORDER BY id ASC LIMIT ?",
                (since_id, limit)
            ).fetchall()
            return [dict(r) for r in rows]

    def dump_all(self) -> Dict[str, Any]:
        with self.connection_scope() as conn:
            symbols = [dict(r) for r in conn.execute("SELECT * FROM symbols").fetchall()]
            offsets = [dict(r) for r in conn.execute("SELECT * FROM offsets").fetchall()]
            deps = [dict(r) for r in conn.execute("SELECT * FROM dependencies").fetchall()]
            kv = [dict(r) for r in conn.execute("SELECT * FROM kv_state").fetchall()]
            tasks = [dict(r) for r in conn.execute("SELECT * FROM tasks").fetchall()]
            events = [dict(r) for r in conn.execute("SELECT * FROM events ORDER BY id DESC LIMIT 50").fetchall()]
            return {
                "symbols": symbols,
                "offsets": offsets,
                "dependencies": deps,
                "kv_state": kv,
                "tasks": tasks,
                "events": events
            }

    def clear(self):
        with self.connection_scope() as conn:
            conn.execute("DELETE FROM symbols")
            conn.execute("DELETE FROM offsets")
            conn.execute("DELETE FROM dependencies")
            conn.execute("DELETE FROM kv_state")
            conn.execute("DELETE FROM tasks")
            conn.execute("DELETE FROM events")
            conn.commit()


def main():
    parser = argparse.ArgumentParser(description="Shared Astral Blackboard for agy subagents")
    parser.add_argument("--db", default=None, help="Custom database path")
    subparsers = parser.add_subparsers(dest="command", required=True)

    # Symbol commands
    p_reg_sym = subparsers.add_parser("register-symbol", help="Register a discovered symbol")
    p_reg_sym.add_argument("--name", required=True, help="Symbol name")
    p_reg_sym.add_argument("--kind", default="function", help="Kind (function, struct, class, var)")
    p_reg_sym.add_argument("--path", required=True, help="File path")
    p_reg_sym.add_argument("--line", type=int, default=None, help="Line number")
    p_reg_sym.add_argument("--sig", default=None, help="Type or function signature")
    p_reg_sym.add_argument("--worker", default="scout", help="Discovering subagent")
    p_reg_sym.add_argument("--tags", default=None, help="Comma-separated tags")

    p_batch_sym = subparsers.add_parser("batch-symbols", help="Bulk register symbols from JSON string or file")
    p_batch_sym.add_argument("--data", required=True, help="JSON array or @filename containing symbols")

    p_qry_sym = subparsers.add_parser("query-symbols", help="Query registered symbols")
    p_qry_sym.add_argument("--name", default=None, help="Name pattern")
    p_qry_sym.add_argument("--kind", default=None, help="Kind")
    p_qry_sym.add_argument("--path", default=None, help="File path pattern")
    p_qry_sym.add_argument("--tag", default=None, help="Tag pattern")

    # Offset commands
    p_reg_off = subparsers.add_parser("register-offset", help="Register binary offset")
    p_reg_off.add_argument("--binary", required=True, help="Binary or module name")
    p_reg_off.add_argument("--label", required=True, help="Export or function label")
    p_reg_off.add_argument("--offset", required=True, help="Offset or RVA (e.g. 0x140001000)")
    p_reg_off.add_argument("--section", default=".text", help="PE section")
    p_reg_off.add_argument("--sig", default=None, help="Byte pattern signature")
    p_reg_off.add_argument("--worker", default="dissector", help="Discovering subagent")
    p_reg_off.add_argument("--notes", default=None, help="Additional notes")

    p_qry_off = subparsers.add_parser("query-offsets", help="Query registered offsets")
    p_qry_off.add_argument("--binary", default=None, help="Binary name")
    p_qry_off.add_argument("--label", default=None, help="Label pattern")

    # Dependency commands
    p_reg_dep = subparsers.add_parser("register-dep", help="Register dependency")
    p_reg_dep.add_argument("--source", required=True, help="Source file")
    p_reg_dep.add_argument("--target", required=True, help="Target dependency")
    p_reg_dep.add_argument("--kind", default="import", help="Kind (import, include, link)")
    p_reg_dep.add_argument("--worker", default="scout", help="Worker ID")

    p_batch_dep = subparsers.add_parser("batch-deps", help="Bulk register dependencies from JSON")
    p_batch_dep.add_argument("--data", required=True, help="JSON array or @filename containing dependencies")

    p_qry_dep = subparsers.add_parser("query-deps", help="Query dependencies")
    p_qry_dep.add_argument("--source", default=None, help="Source file pattern")
    p_qry_dep.add_argument("--target", default=None, help="Target pattern")

    # KV State
    p_set_kv = subparsers.add_parser("set", help="Set key-value state")
    p_set_kv.add_argument("--key", required=True, help="State key")
    p_set_kv.add_argument("--value", required=True, help="State value")
    p_set_kv.add_argument("--worker", default="agent", help="Worker ID")

    p_get_kv = subparsers.add_parser("get", help="Get key-value state")
    p_get_kv.add_argument("--key", required=True, help="State key")

    # Task tracking
    p_up_task = subparsers.add_parser("task-update", help="Update task state")
    p_up_task.add_argument("--task", required=True, help="Task ID")
    p_up_task.add_argument("--status", required=True, choices=["pending", "running", "passed", "failed", "completed"], help="Status")
    p_up_task.add_argument("--worker", default=None, help="Worker ID")
    p_up_task.add_argument("--summary", default=None, help="Result summary")

    p_claim_task = subparsers.add_parser("claim-task", help="Atomically claim a pending task (CAS)")
    p_claim_task.add_argument("--task", required=True, help="Task ID")
    p_claim_task.add_argument("--worker", required=True, help="Worker ID")
    p_claim_task.add_argument("--expected", default="pending", help="Expected current status")

    p_ls_task = subparsers.add_parser("task-list", help="List tasks")
    p_ls_task.add_argument("--status", default=None, help="Status filter")

    # Event streaming
    p_emit_evt = subparsers.add_parser("emit-event", help="Emit event to append-only stream")
    p_emit_evt.add_argument("--type", required=True, help="Event type")
    p_emit_evt.add_argument("--worker", required=True, help="Worker ID")
    p_emit_evt.add_argument("--payload", required=True, help="JSON payload or string")

    p_poll_evt = subparsers.add_parser("poll-events", help="Poll events since monotonic ID")
    p_poll_evt.add_argument("--since", type=int, default=0, help="Monotonic event ID cursor")
    p_poll_evt.add_argument("--limit", type=int, default=100, help="Max events to fetch")

    # Utilities
    subparsers.add_parser("dump", help="Dump entire blackboard as JSON")
    subparsers.add_parser("clear", help="Clear all entries from blackboard")

    args = parser.parse_args()
    bb = AstralBlackboard(args.db)

    if args.command == "register-symbol":
        row_id = bb.register_symbol(
            args.name, args.kind, args.path, args.line, args.sig, args.worker, args.tags
        )
        print(json.dumps({"success": True, "id": row_id}))

    elif args.command == "batch-symbols":
        raw = args.data
        if raw.startswith("@"):
            raw = Path(raw[1:]).read_text(encoding="utf-8")
        items = json.loads(raw)
        count = bb.register_symbols_batch(items)
        print(json.dumps({"success": True, "count": count}))

    elif args.command == "query-symbols":
        res = bb.query_symbols(args.name, args.kind, args.path, args.tag)
        print(json.dumps(res, indent=2))

    elif args.command == "register-offset":
        row_id = bb.register_offset(
            args.binary, args.label, args.offset, args.section, args.sig, args.worker, args.notes
        )
        print(json.dumps({"success": True, "id": row_id}))

    elif args.command == "query-offsets":
        res = bb.query_offsets(args.binary, args.label)
        print(json.dumps(res, indent=2))

    elif args.command == "register-dep":
        row_id = bb.register_dependency(args.source, args.target, args.kind, args.worker)
        print(json.dumps({"success": True, "id": row_id}))

    elif args.command == "batch-deps":
        raw = args.data
        if raw.startswith("@"):
            raw = Path(raw[1:]).read_text(encoding="utf-8")
        items = json.loads(raw)
        count = bb.register_dependencies_batch(items)
        print(json.dumps({"success": True, "count": count}))

    elif args.command == "query-deps":
        res = bb.query_dependencies(args.source, args.target)
        print(json.dumps(res, indent=2))

    elif args.command == "set":
        bb.set_kv(args.key, args.value, args.worker)
        print(json.dumps({"success": True}))

    elif args.command == "get":
        val = bb.get_kv(args.key)
        print(json.dumps({"key": args.key, "value": val}))

    elif args.command == "task-update":
        bb.update_task(args.task, args.status, args.worker, args.summary)
        print(json.dumps({"success": True}))

    elif args.command == "claim-task":
        claimed = bb.claim_task(args.task, args.worker, args.expected)
        print(json.dumps({"success": True, "claimed": claimed}))

    elif args.command == "task-list":
        res = bb.list_tasks(args.status)
        print(json.dumps(res, indent=2))

    elif args.command == "emit-event":
        evt_id = bb.emit_event(args.type, args.worker, args.payload)
        print(json.dumps({"success": True, "event_id": evt_id}))

    elif args.command == "poll-events":
        events = bb.poll_events(args.since, args.limit)
        print(json.dumps(events, indent=2))

    elif args.command == "dump":
        print(json.dumps(bb.dump_all(), indent=2))

    elif args.command == "clear":
        bb.clear()
        print(json.dumps({"success": True}))


if __name__ == "__main__":
    main()
