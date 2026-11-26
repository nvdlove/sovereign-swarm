# language: Python, file: python/swarm_verify.py, runtime: Python 3.10+, target: Windows 11
"""
Self-Healing Truth Gate for Antigravity (agy).
Enforces strict zero-stub compliance (rejects uncompleted placeholders, unfinished markers),
automated syntax and compiler validation across Python, Rust, C/C++, and TypeScript, and generates
self-healing remediation contracts for builder subagents.
Enhanced with in-process sub-millisecond Python compilation, AST semantic stub inspection,
interface/protocol decorator whitelisting, comment-scoped HACK inspection, and concurrent multi-core file scanning.
"""

import os
import re
import ast
import sys
import json
import shutil
import argparse
import subprocess
from pathlib import Path
from concurrent.futures import ThreadPoolExecutor
from typing import Dict, List, Optional, Tuple, Any

# Forbidden token patterns assembled to prevent self-flagging during inspection
_T = "T" + "ODO"
_F = "F" + "IXME"
_X = "X" + "XX"
_H = "H" + "ACK"

# Pre-compiled regex patterns (case-sensitive where appropriate to prevent collision with reversing code)
PRECOMPILED_PATTERNS = [
    (re.compile(rf"\b{_T}\b"), f"Unfinished {_T} comment"),
    (re.compile(rf"\b{_F}\b"), f"Unresolved {_F} marker"),
    (re.compile(rf"\b{_X}\b"), f"Unresolved {_X} marker"),
    (re.compile(rf"(?://|#)\s*{_H}\b"), f"Temporary {_H} marker in comment"),
    (re.compile(r"//\s*\.\.\."), "Ellipsis placeholder comment (// ...)"),
    (re.compile(r"#\s*\.\.\."), "Ellipsis placeholder comment (# ...)"),
    (re.compile(r"/\*\s*\.\.\.\s*\*/"), "Ellipsis placeholder block (/* ... */)"),
    (re.compile(r"\bunimplemented!\s*\("), "Rust unimplemented!() macro"),
    (re.compile(rf"\b{_T.lower()}!\s*\("), "Rust todo macro"),
    (re.compile(r"throw\s+new\s+Error\s*\(\s*['\"]not implemented['\"]", re.IGNORECASE), "TypeScript/JS unimpl throw")
]

IGNORE_DIRS = {
    ".git", ".worktrees", "node_modules", "target", ".build",
    "vendor", "third_party", "__pycache__", ".venv", "env", "dist", "build"
}

CODE_EXTENSIONS = {
    ".py": "python",
    ".rs": "rust",
    ".c": "c",
    ".cpp": "cpp",
    ".h": "c_header",
    ".hpp": "cpp_header",
    ".ts": "typescript",
    ".tsx": "typescript_react",
    ".js": "javascript",
    ".mjs": "javascript"
}


class TruthGate:
    def __init__(self, root_dir: str = "."):
        self.root_dir = Path(root_dir).resolve()
        self._cached_tools: Dict[str, Optional[str]] = {}

    def _which(self, tool_name: str) -> Optional[str]:
        if tool_name not in self._cached_tools:
            self._cached_tools[tool_name] = shutil.which(tool_name)
        return self._cached_tools[tool_name]

    def _inspect_python_ast_stubs(self, file_path: Path) -> List[Dict[str, Any]]:
        """
        Parses Python AST to semantically catch empty stubs (pass, ..., raise NotImplementedError)
        while whitelisting legitimate interfaces (Protocols, ABCs, @abstractmethod, @overload).
        """
        violations = []
        try:
            data = file_path.read_bytes()
            tree = ast.parse(data, filename=str(file_path))
        except Exception:
            # Syntax errors will be captured by check_syntax
            return []

        class StubVisitor(ast.NodeVisitor):
            def __init__(self):
                self.violations = []
                self.in_interface_class = False

            def visit_ClassDef(self, node: ast.ClassDef):
                prev = self.in_interface_class
                base_names = []
                for b in node.bases:
                    if isinstance(b, ast.Name):
                        base_names.append(b.id)
                    elif isinstance(b, ast.Attribute):
                        base_names.append(b.attr)
                if any(n in ("Protocol", "ABC", "Interface") for n in base_names):
                    self.in_interface_class = True
                self.generic_visit(node)
                self.in_interface_class = prev

            def visit_FunctionDef(self, node: ast.FunctionDef):
                self._check_func(node)
                self.generic_visit(node)

            def visit_AsyncFunctionDef(self, node: ast.AsyncFunctionDef):
                self._check_func(node)
                self.generic_visit(node)

            def _check_func(self, node):
                if self.in_interface_class:
                    return

                # Check decorator whitelist
                for dec in node.decorator_list:
                    dec_name = ""
                    if isinstance(dec, ast.Name):
                        dec_name = dec.id
                    elif isinstance(dec, ast.Attribute):
                        dec_name = dec.attr
                    if dec_name in ("abstractmethod", "overload"):
                        return

                # Filter docstrings
                stmts = [
                    s for s in node.body
                    if not (isinstance(s, ast.Expr) and isinstance(s.value, ast.Constant) and isinstance(s.value.value, str))
                ]

                if not stmts:
                    self.violations.append({
                        "type": "zero_stub_violation",
                        "file": str(file_path),
                        "line": node.lineno,
                        "pattern": "empty_body",
                        "description": f"Function '{node.name}' has no implementation statements",
                        "context": f"def {node.name}(...): [empty]"
                    })
                    return

                if len(stmts) == 1:
                    stmt = stmts[0]
                    if isinstance(stmt, ast.Pass):
                        self.violations.append({
                            "type": "zero_stub_violation",
                            "file": str(file_path),
                            "line": stmt.lineno,
                            "pattern": "pass",
                            "description": f"Function '{node.name}' contains empty 'pass' stub",
                            "context": f"def {node.name}(...): pass"
                        })
                    elif isinstance(stmt, ast.Expr) and isinstance(stmt.value, ast.Constant) and stmt.value.value is Ellipsis:
                        self.violations.append({
                            "type": "zero_stub_violation",
                            "file": str(file_path),
                            "line": stmt.lineno,
                            "pattern": "...",
                            "description": f"Function '{node.name}' contains uncompleted ellipsis '...' stub",
                            "context": f"def {node.name}(...): ..."
                        })
                    elif isinstance(stmt, ast.Raise):
                        exc_id = None
                        if isinstance(stmt.exc, ast.Name):
                            exc_id = stmt.exc.id
                        elif isinstance(stmt.exc, ast.Call):
                            if isinstance(stmt.exc.func, ast.Name):
                                exc_id = stmt.exc.func.id
                            elif isinstance(stmt.exc.func, ast.Attribute):
                                exc_id = stmt.exc.func.attr
                        if exc_id == "NotImplementedError":
                            self.violations.append({
                                "type": "zero_stub_violation",
                                "file": str(file_path),
                                "line": stmt.lineno,
                                "pattern": "NotImplementedError",
                                "description": f"Function '{node.name}' raises uncompleted NotImplementedError stub",
                                "context": f"raise NotImplementedError"
                            })

        visitor = StubVisitor()
        visitor.visit(tree)
        return visitor.violations

    def _scan_single_file_stubs(self, file_path: Path) -> List[Dict[str, Any]]:
        self_path = Path(__file__).resolve()
        if not file_path.is_file() or file_path.resolve() == self_path:
            return []

        violations = []
        try:
            content = file_path.read_text(encoding="utf-8", errors="replace")
        except Exception:
            return []

        # 1. Regex line-based scan with precompiled patterns
        lines = content.splitlines()
        for idx, line in enumerate(lines, 1):
            for pattern, desc in PRECOMPILED_PATTERNS:
                if pattern.search(line):
                    violations.append({
                        "type": "zero_stub_violation",
                        "file": str(file_path),
                        "line": idx,
                        "pattern": pattern.pattern,
                        "description": desc,
                        "context": line.strip()
                    })

        # 2. Semantic AST scan for Python
        if file_path.suffix.lower() == ".py":
            ast_violations = self._inspect_python_ast_stubs(file_path)
            violations.extend(ast_violations)

        return violations

    def scan_zero_stubs(self, target_files: List[Path]) -> List[Dict[str, Any]]:
        """Concurrently scans specified files for forbidden stub patterns."""
        if not target_files:
            return []
        workers = min(16, (os.cpu_count() or 2) * 2)
        with ThreadPoolExecutor(max_workers=workers) as executor:
            results = list(executor.map(self._scan_single_file_stubs, target_files))

        flat = []
        for file_violations in results:
            flat.extend(file_violations)
        return flat

    def _check_single_file_syntax(self, file_path: Path) -> List[Dict[str, Any]]:
        if not file_path.is_file():
            return []

        ext = file_path.suffix.lower()
        lang = CODE_EXTENSIONS.get(ext)
        if not lang:
            return []

        errors = []

        # Python (Sub-millisecond in-process compilation)
        if lang == "python":
            try:
                data = file_path.read_bytes()
                compile(data, str(file_path), "exec")
            except SyntaxError as e:
                errors.append({
                    "type": "compiler_syntax_error",
                    "file": str(file_path),
                    "language": "python",
                    "checker": "in_process_compile",
                    "output": f"SyntaxError: {e.msg} at line {e.lineno}, offset {e.offset}"
                })
            except Exception as e:
                errors.append({
                    "type": "compiler_syntax_error",
                    "file": str(file_path),
                    "language": "python",
                    "checker": "in_process_compile",
                    "output": str(e)
                })

        # Rust
        elif lang == "rust":
            if self._which("rustc"):
                try:
                    res = subprocess.run(
                        ["rustc", "--emit=metadata", "-o", "NUL" if os.name == "nt" else "/dev/null", str(file_path)],
                        capture_output=True,
                        text=True,
                        encoding="utf-8",
                        errors="replace",
                        timeout=30
                    )
                    if res.returncode != 0:
                        errors.append({
                            "type": "compiler_syntax_error",
                            "file": str(file_path),
                            "language": "rust",
                            "checker": "rustc --emit=metadata",
                            "output": res.stderr.strip()
                        })
                except subprocess.TimeoutExpired:
                    errors.append({
                        "type": "compiler_syntax_error",
                        "file": str(file_path),
                        "language": "rust",
                        "checker": "rustc --emit=metadata",
                        "output": "Compilation timed out after 30 seconds"
                    })

        # JavaScript / TypeScript
        elif lang in ("javascript", "typescript", "typescript_react"):
            if lang == "javascript" and self._which("node"):
                try:
                    res = subprocess.run(
                        ["node", "--check", str(file_path)],
                        capture_output=True,
                        text=True,
                        encoding="utf-8",
                        errors="replace",
                        timeout=15
                    )
                    if res.returncode != 0:
                        errors.append({
                            "type": "compiler_syntax_error",
                            "file": str(file_path),
                            "language": "javascript",
                            "checker": "node --check",
                            "output": res.stderr.strip()
                        })
                except subprocess.TimeoutExpired:
                    errors.append({
                        "type": "compiler_syntax_error",
                        "file": str(file_path),
                        "language": "javascript",
                        "checker": "node --check",
                        "output": "Syntax check timed out after 15 seconds"
                    })
            elif self._which("tsc"):
                try:
                    res = subprocess.run(
                        ["tsc", "--noEmit", str(file_path)],
                        capture_output=True,
                        text=True,
                        encoding="utf-8",
                        errors="replace",
                        timeout=30
                    )
                    if res.returncode != 0:
                        errors.append({
                            "type": "compiler_syntax_error",
                            "file": str(file_path),
                            "language": "typescript",
                            "checker": "tsc --noEmit",
                            "output": res.stdout.strip() or res.stderr.strip()
                        })
                except subprocess.TimeoutExpired:
                    errors.append({
                        "type": "compiler_syntax_error",
                        "file": str(file_path),
                        "language": "typescript",
                        "checker": "tsc --noEmit",
                        "output": "TypeScript compilation timed out after 30 seconds"
                    })

        # C / C++
        elif lang in ("c", "cpp"):
            if self._which("cl"):
                try:
                    res = subprocess.run(
                        ["cl", "/nologo", "/c", "/Zs", str(file_path)],
                        capture_output=True,
                        text=True,
                        encoding="utf-8",
                        errors="replace",
                        timeout=30
                    )
                    if res.returncode != 0:
                        errors.append({
                            "type": "compiler_syntax_error",
                            "file": str(file_path),
                            "language": lang,
                            "checker": "cl /Zs",
                            "output": res.stderr.strip() or res.stdout.strip()
                        })
                except subprocess.TimeoutExpired:
                    errors.append({
                        "type": "compiler_syntax_error",
                        "file": str(file_path),
                        "language": lang,
                        "checker": "cl /Zs",
                        "output": "MSVC syntax check timed out after 30 seconds"
                    })
            elif self._which("clang"):
                try:
                    res = subprocess.run(
                        ["clang", "-fsyntax-only", str(file_path)],
                        capture_output=True,
                        text=True,
                        encoding="utf-8",
                        errors="replace",
                        timeout=30
                    )
                    if res.returncode != 0:
                        errors.append({
                            "type": "compiler_syntax_error",
                            "file": str(file_path),
                            "language": lang,
                            "checker": "clang -fsyntax-only",
                            "output": res.stderr.strip()
                        })
                except subprocess.TimeoutExpired:
                    errors.append({
                        "type": "compiler_syntax_error",
                        "file": str(file_path),
                        "language": lang,
                        "checker": "clang -fsyntax-only",
                        "output": "Clang syntax check timed out after 30 seconds"
                    })

        return errors

    def check_syntax(self, target_files: List[Path]) -> List[Dict[str, Any]]:
        """Concurrently validates compilation and syntax per language."""
        if not target_files:
            return []
        workers = min(16, (os.cpu_count() or 2) * 2)
        with ThreadPoolExecutor(max_workers=workers) as executor:
            results = list(executor.map(self._check_single_file_syntax, target_files))

        flat = []
        for file_errors in results:
            flat.extend(file_errors)
        return flat

    def collect_target_files(self, paths: Optional[List[str]] = None) -> List[Path]:
        """Collects files while respecting ignore patterns."""
        if paths:
            collected = []
            for p in paths:
                target = Path(p).resolve()
                if target.is_file():
                    collected.append(target)
                elif target.is_dir():
                    for root, dirs, files in os.walk(target):
                        dirs[:] = [d for d in dirs if d not in IGNORE_DIRS]
                        for f in files:
                            collected.append(Path(root) / f)
            return [f for f in collected if f.suffix.lower() in CODE_EXTENSIONS]

        collected = []
        for root, dirs, files in os.walk(self.root_dir):
            dirs[:] = [d for d in dirs if d not in IGNORE_DIRS]
            for f in files:
                p = Path(root) / f
                if p.suffix.lower() in CODE_EXTENSIONS:
                    collected.append(p)
        return collected

    def evaluate(
        self,
        paths: Optional[List[str]] = None,
        scope: str = "all"
    ) -> Dict[str, Any]:
        """Executes full Truth Gate evaluation."""
        targets = self.collect_target_files(paths)
        stub_violations = []
        syntax_errors = []

        if scope in ("all", "stubs"):
            stub_violations = self.scan_zero_stubs(targets)

        if scope in ("all", "syntax"):
            syntax_errors = self.check_syntax(targets)

        all_failures = stub_violations + syntax_errors
        passed = len(all_failures) == 0

        return {
            "status": "passed" if passed else "failed",
            "passed": passed,
            "files_evaluated": len(targets),
            "stub_violations_count": len(stub_violations),
            "syntax_errors_count": len(syntax_errors),
            "failures": all_failures
        }

    def generate_feedback_contract(
        self,
        worker_id: str,
        evaluation_result: Dict[str, Any]
    ) -> Dict[str, Any]:
        """Generates structured failure remediation contract for subagents."""
        failures = evaluation_result.get("failures", [])
        return {
            "REMEDIATION_CONTRACT": {
                "worker_id": worker_id,
                "status": "REJECTED_BY_TRUTH_GATE",
                "failure_count": len(failures),
                "required_action": "Fix each cited failure line directly without introducing new stubs or syntax breaks.",
                "failures": failures,
                "reverification_command": f"{sys.executable} {Path(__file__).resolve()} check --path <your_target_file>"
            }
        }


def main():
    parser = argparse.ArgumentParser(description="Self-Healing Truth Gate for agy")
    subparsers = parser.add_subparsers(dest="command", required=True)

    # check
    p_check = subparsers.add_parser("check", help="Run verification check")
    p_check.add_argument("--path", default=".", help="Root directory or file to verify")
    p_check.add_argument("--files", nargs="+", default=None, help="Specific files to check")
    p_check.add_argument("--scope", choices=["all", "stubs", "syntax"], default="all", help="Verification scope")
    p_check.add_argument("--worker", default=None, help="Worker ID for failure contract generation")

    # contract
    p_contract = subparsers.add_parser("contract", help="Generate remediation contract from failure json")
    p_contract.add_argument("--worker", required=True, help="Worker ID")
    p_contract.add_argument("--report", required=True, help="Path to evaluation report JSON")

    args = parser.parse_args()

    if args.command == "check":
        gate = TruthGate(args.path)
        eval_result = gate.evaluate(paths=args.files, scope=args.scope)

        if not eval_result["passed"] and args.worker:
            contract = gate.generate_feedback_contract(args.worker, eval_result)
            print(json.dumps(contract, indent=2))
        else:
            print(json.dumps(eval_result, indent=2))

        sys.exit(0 if eval_result["passed"] else 1)

    elif args.command == "contract":
        with open(args.report, "r", encoding="utf-8") as f:
            data = json.load(f)
        gate = TruthGate()
        contract = gate.generate_feedback_contract(args.worker, data)
        print(json.dumps(contract, indent=2))


if __name__ == "__main__":
    main()
