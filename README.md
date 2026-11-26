<h1 align="center">Sovereign Swarm</h1>

<p align="center">
  A native Windows engine for running coding subagents in parallel.<br>
  Dependency-ordered task plans on a bounded worker pool, every process inside a Win32 Job Object,<br>
  isolated git worktrees with real merges back, and an MCP server so your agent can drive all of it.
</p>

<p align="center">
  <a href="https://github.com/nvdlove/sovereign-swarm/actions/workflows/ci.yml"><img src="https://github.com/nvdlove/sovereign-swarm/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://discord.com/invite/loaders"><img src="https://img.shields.io/badge/Discord-Join%20the%20server-5865F2?logo=discord&amp;logoColor=white" alt="Join the Discord"></a>
</p>

<p align="center">
  <b>Questions, help and updates: <a href="https://discord.com/invite/loaders">join the Discord</a>.</b>
</p>

`swarm.exe` is one small Rust binary (serde and serde_json are its only dependencies) that does
four jobs:

- **Runs task plans.** A JSON plan of up to 1000 tasks is checked for cycles and missing
  dependencies, then executed on 1 to 1000 workers. A task starts the moment its last dependency
  finishes; there are no wave barriers. A failed task skips everything downstream of it.
- **Sandboxes every process.** Each command runs inside its own Win32 Job Object with a memory cap
  and a timeout; on timeout the whole process tree is terminated. Crash exit codes are decoded
  (`STATUS_ACCESS_VIOLATION`, `STATUS_STACK_BUFFER_OVERRUN`, `STATUS_HEAP_CORRUPTION`, ...).
- **Dispatches subagents.** Agent tasks run Google Antigravity's `agy` CLI with a role, a task,
  and a compact interface contract of the target file, sliced down to under 800 tokens.
- **Speaks MCP.** `swarm mcp` exposes planning, execution, worktree provisioning, merge
  reconciliation, stub auditing, slicing and a shared blackboard as tools.

## Requirements

- Windows 10 or 11, x64
- Rust stable with the MSVC toolchain, to build
- [Git](https://git-scm.com/) 2.38 or newer, for worktrees and merges
- Python 3.10+ on `PATH`, for the blackboard tool and Python syntax checks
- Antigravity's `agy` CLI on `PATH`, only for agent tasks

## Build

```powershell
git clone https://github.com/nvdlove/sovereign-swarm
cd sovereign-swarm
cargo build --release
```

The binary is `target\release\swarm.exe`. Every CI run also uploads it as a workflow artifact.

## Command line

| Command | What it does |
| --- | --- |
| `swarm run --plan <file> [--repo <dir>] [--workers 4]` | Executes a plan and prints a JSON report; exits 1 unless every task completed or was skipped. |
| `swarm agent --prompt <text> [--role scout] [--target <file>] [--model <id>] [--timeout 180]` | Runs one sandboxed `agy` subagent. |
| `swarm crucible [--timeout 60] [--memory 2560] -- <cmd...>` | Runs any command in a Job Object and reports exit code, crash decoding and output. |
| `swarm slice --file <path> [--budget 800]` | Prints the interface contract a subagent would receive for a file. |
| `swarm mutex [--name <name>] [--timeout 10]` | Acquires the named kernel mutex used to serialize git worktree operations. |
| `swarm mcp` | Serves the MCP tools over stdio. |
| `swarm status` | Lists the engine's capabilities. |

Running the bundled example, which uses only PowerShell commands:

```console
> swarm run --plan examples\test_plan.json --workers 4
{
  "status": "COMPLETED",
  "total_duration_seconds": 0.708816,
  "waves_executed": 3,
  "node_states": {
    "builder_exec": "completed",
    "scout_alpha": "completed",
    "scout_beta": "completed",
    "synthesize_plan": "completed"
  },
  "workers_requested": 4,
  "pool_size": 4,
  "peak_concurrency": 2,
  "waves": [ ... ]
}
```

The full report also lists every task with its worker, duration and captured output.

## Plans

A plan is `{"tasks": [...]}`. Each task runs a `command`, or an agent when it has an
`agent_prompt`, or completes immediately when it has neither.

| Field | Default | Meaning |
| --- | --- | --- |
| `task_id` | required | Unique name. |
| `depends_on` | `[]` | Task ids that must complete first. |
| `command` | | Program and arguments, run in the repository directory. |
| `agent_prompt` | | Task text for an `agy` subagent. |
| `target_file` | | File to slice into the agent's interface contract, relative to the repository. |
| `role`, `task_type` | `builder`, `codegen` | Labels passed to the agent and kept in the report. |
| `model` | `gemini-3.8-flash-low` | Model passed to `agy --model`. |
| `timeout_seconds` | `180` | Per-task wall-clock limit. |
| `memory_limit_mb` | `2560` | Job Object memory cap for the task's whole process tree. |

`retry_limit` and `retry_count` are accepted and echoed in the report, but the Rust scheduler does
not retry tasks. Plans over 1000 tasks are trimmed from the deepest waves first, and worker counts
over 1000 are clamped; the report says so in `tasks_clamped_to` and `clamped_to`.

## MCP server

Register the binary with any MCP client as a stdio server. For Claude Code:

```powershell
claude mcp add swarm -- C:\tools\swarm.exe mcp
```

Or in a JSON configuration:

```json
{
  "mcpServers": {
    "swarm": { "command": "C:\\tools\\swarm.exe", "args": ["mcp"] }
  }
}
```

| Tool | What it does |
| --- | --- |
| `swarm_plan` | Turns a task description into a plan: a scout task that slices the first target, N builder agent tasks (a number in the description sets N), then a closing crucible task that runs `swarm status`. |
| `swarm_dag_execute` | Runs a plan with the bounded worker pool and returns the execution report. |
| `swarm_worktree_provision` | Creates `.worktrees/<worker_id>` on branch `swarm/<worker_id>` under the git mutex. |
| `swarm_reconcile_merge` | Commits the worker's changes and merges its branch into the target (details below). |
| `swarm_verify_code` | Flags stubs (`pass`, `...`, `NotImplementedError`, `todo!()`, `unimplemented!()`, `TODO:`, `FIXME:`) and runs `py_compile` on Python files. |
| `swarm_slice_context` | Returns a file's interface declarations within a token budget, optionally filtered to one symbol. |
| `swarm_blackboard_query` | Lists tasks, dumps state or polls events from the shared SQLite blackboard. |

### Merging worker branches

`swarm_reconcile_merge` commits any pending work in the worker's worktree, then:

1. refuses to continue if the root checkout has uncommitted changes to tracked files;
2. checks out the target branch (default `main`, or the current branch if `main` does not exist);
3. dry-runs the merge with `git merge-tree --write-tree` and, on conflicts, returns
   `"status": "CONFLICT"` with the conflicted files and rebase instructions, leaving the root
   checkout untouched;
4. merges with `git merge --no-ff`, aborting the merge if git still fails;
5. removes the worktree and deletes the merged `swarm/<worker_id>` branch.

A successful merge returns the merge commit, the worker's commit and a diff summary.

### Blackboard

`swarm_blackboard_query` runs `python\swarm_blackboard.py`, found through `SWARM_BLACKBOARD_PY`
or a `python` folder next to the executable, one level up (a `bin\` install), or two levels up
(a cargo `target\release` build). The database lives at
`%USERPROFILE%\.gemini\antigravity-cli\swarm_blackboard.db`.

## Python reference modules

`python\` holds the Python implementations the Rust engine grew out of. Each one is also a
command-line tool (`python python\<module>.py --help`):

| Module | Role |
| --- | --- |
| `agy_swarm.py` | Worktree manager with transactional merges. |
| `swarm_engine.py` | DAG scheduler with a thread pool. |
| `swarm_crucible.py` | Job Object sandbox runner. |
| `swarm_bus.py` | Named mutex and event primitives over ctypes. |
| `swarm_slicer.py` | Interface slicer and task contracts. |
| `swarm_verify.py` | AST-based stub auditor with remediation contracts. |
| `swarm_blackboard.py` | SQLite blackboard used by the MCP tool. |

## Security notes

- **Plans run arbitrary programs.** `command` is executed as given, and the MCP server executes
  whatever plan its client sends. Register it only with agents you trust to run commands.
- **Subagents run without approval prompts.** Agent tasks pass `--dangerously-skip-permissions`
  to `agy`, inside the repository directory.
- **A Job Object is not a security boundary.** It caps memory, enforces timeouts and kills the
  whole process tree, but it does not restrict file or network access. Processes are assigned to
  the job right after they start.
- **Merges change your checkout.** Reconciling switches the root checkout to the target branch
  when needed and creates a merge commit there.

## Development

```powershell
cargo fmt -- --check
cargo clippy --release --all-targets -- -D warnings
cargo test --release
```

The tests create throwaway git repositories and spawn `cmd.exe`, so they need Windows, `git` and
`python` on `PATH`.

Release builds embed dependency source paths, which include your Windows user folder. To publish
an executable built on your own machine, remap that prefix first:

```powershell
$env:RUSTFLAGS = "--remap-path-prefix=$env:USERPROFILE=~"
cargo build --release
```

```text
src/main.rs       command line
src/dag.rs        plan validation, worker pool, agent command lines
src/crucible.rs   Job Object runner, invariants, crash decoding
src/win32.rs      kernel32 bindings: named mutex, Job Objects
src/slicer.rs     interface slicing and token-budget contracts
src/mcp.rs        MCP stdio server and its tools
python/           Python reference modules and the blackboard
examples/         sample plans
```

## Community

Questions, setup help, bug reports and updates all go through Discord:
**[join the server](https://discord.com/invite/loaders)**.

## License

[MIT](LICENSE)
