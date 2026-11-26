// language: Rust, file: src/mcp.rs, target: Windows 11
use crate::dag::{DAGPlan, TaskDAG, MAX_TASKS};
use crate::slicer::Slicer;
use crate::win32::KernelMutex;

use serde_json::{json, Value};
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub fn get_tools_manifest() -> Value {
    json!([
        {
            "name": "swarm_plan",
            "description": "Deconstructs a high-level task into a structured, dependency-validated DAG plan for parallel swarm execution. If the description mentions a count N, fans out N parallel builder tasks (capped so the plan stays within 1000 tasks) between the scout and crucible nodes.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_description": {
                        "type": "string",
                        "description": "Clear statement of the objective to achieve. Mention a count (e.g. '24 agents') to fan out that many builder tasks."
                    },
                    "target_files": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "List of files to mutate or inspect."
                    },
                    "repo_path": {
                        "type": "string",
                        "description": "Path to target repository (defaults to current directory)."
                    }
                },
                "required": ["task_description", "target_files"]
            }
        },
        {
            "name": "swarm_dag_execute",
            "description": "Executes a dynamic DAG task plan (1-1000 tasks) using the Swarm Engine with a truly bounded worker pool (1-1000 slots), isolated worktrees, and reactive ready-queue scheduling: tasks dispatch the instant their dependencies complete, never waiting on wave barriers.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "plan": {
                        "type": "object",
                        "description": "The DAG plan dictionary with a 'tasks' list (1-1000 tasks; excess tasks are skipped and reported as tasks_clamped_to). Per-task overrides: timeout_seconds (default 180), memory_limit_mb (default 2560)."
                    },
                    "repo_path": {
                        "type": "string",
                        "description": "Target repository path (defaults to current directory)."
                    },
                    "workers": {
                        "type": "integer",
                        "description": "Max parallel worker slots, 1-1000 (default: 4). Values above 1000 are clamped and reported as clamped_to."
                    }
                },
                "required": ["plan"]
            }
        },
        {
            "name": "swarm_worktree_provision",
            "description": "Provisions an isolated git worktree (.worktrees/<worker_id>) with dedicated build environments (CARGO_TARGET_DIR, PYTHONPYCACHEPREFIX) to prevent file-locking collisions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "worker_id": {
                        "type": "string",
                        "description": "Unique worker identifier (e.g. worker-01, builder-02)."
                    },
                    "branch": {
                        "type": "string",
                        "description": "Custom branch name (defaults to swarm/<worker_id>)."
                    },
                    "repo_path": {
                        "type": "string",
                        "description": "Repository path (defaults to current directory)."
                    }
                },
                "required": ["worker_id"]
            }
        },
        {
            "name": "swarm_reconcile_merge",
            "description": "Reconciles, commits, and safely merges changes from an isolated worker worktree back into the target branch with diff telemetry and transactional rollback.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "worker_id": {
                        "type": "string",
                        "description": "Worker ID whose worktree is being reconciled."
                    },
                    "target_branch": {
                        "type": "string",
                        "description": "Branch to merge into (default: main)."
                    },
                    "commit_message": {
                        "type": "string",
                        "description": "Optional commit message."
                    },
                    "repo_path": {
                        "type": "string",
                        "description": "Repository path (defaults to current directory)."
                    }
                },
                "required": ["worker_id"]
            }
        },
        {
            "name": "swarm_verify_code",
            "description": "Runs TruthGate zero-stub inspection across specified files (rejecting pass, ..., NotImplementedError, todo!()/unimplemented!() and TODO:/FIXME: markers), plus a py_compile syntax check for Python files. Relative paths resolve against repo_path.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target_files": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "File paths to audit."
                    },
                    "repo_path": {
                        "type": "string",
                        "description": "Repository root (defaults to current directory)."
                    }
                },
                "required": ["target_files"]
            }
        },
        {
            "name": "swarm_slice_context",
            "description": "Extracts clean AST interface declarations from source files (stripping implementation bodies) to produce compact <800 token prompts.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "file_path": {
                        "type": "string",
                        "description": "Path of file to slice."
                    },
                    "target_symbol": {
                        "type": "string",
                        "description": "Optional specific function/class symbol to isolate."
                    },
                    "budget": {
                        "type": "integer",
                        "description": "Max token budget (default: 800)."
                    }
                },
                "required": ["file_path"]
            }
        },
        {
            "name": "swarm_blackboard_query",
            "description": "Queries the shared Astral Blackboard for registered symbols, binary offsets, events, and task states across subagents.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list_tasks", "dump_all", "poll_events"],
                        "description": "Query action to perform."
                    },
                    "since_id": {
                        "type": "integer",
                        "description": "For poll_events: event ID offset (default: 0)."
                    }
                },
                "required": ["action"]
            }
        }
    ])
}

/// Resolves swarm_blackboard.py: the SWARM_BLACKBOARD_PY override when set,
/// otherwise the first `python\swarm_blackboard.py` found next to a `bin\`
/// install (`<exe_dir>\..`), beside the executable, or at the root of a cargo
/// checkout (`target\release\..\..`).
fn resolve_blackboard_script() -> Result<PathBuf, String> {
    if let Ok(p) = std::env::var("SWARM_BLACKBOARD_PY") {
        let p = p.trim();
        if !p.is_empty() {
            let path = PathBuf::from(p);
            return if path.is_file() {
                Ok(path)
            } else {
                Err(format!(
                    "SWARM_BLACKBOARD_PY points to {}, which does not exist",
                    path.display()
                ))
            };
        }
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let candidates: Vec<PathBuf> = exe_dir
        .iter()
        .flat_map(|dir| [dir.join(".."), dir.clone(), dir.join("..").join("..")])
        .map(|base| base.join("python").join("swarm_blackboard.py"))
        .collect();
    candidates
        .iter()
        .find(|c| c.is_file())
        .cloned()
        .ok_or_else(|| {
            let checked: Vec<String> = candidates.iter().map(|c| c.display().to_string()).collect();
            format!(
                "swarm_blackboard.py not found (checked {}); set SWARM_BLACKBOARD_PY to its path",
                checked.join(", ")
            )
        })
}

/// The running executable, so generated plans work without swarm.exe on PATH.
fn swarm_exe() -> String {
    std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "swarm.exe".to_string())
}

/// Runs git in `dir` and returns (exit code, stdout, stderr).
fn git(dir: &Path, args: &[&str]) -> Result<(i32, String, String), String> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .map_err(|e| format!("Failed to run git {}: {}", args.join(" "), e))?;
    Ok((
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    ))
}

/// Commits the worker worktree, merges its branch into `requested_target`
/// with `--no-ff`, then removes the worktree and the merged branch. The root
/// checkout must have no uncommitted tracked changes, so a failed merge can be
/// aborted back to exactly where it was; `git merge-tree --write-tree` reports
/// conflicts first without touching the root at all.
fn reconcile_merge(
    repo_dir: &Path,
    worker_id: &str,
    requested_target: &str,
    commit_msg: &str,
) -> Result<Value, String> {
    let worktrees_root = repo_dir.join(".worktrees");
    let worktree_path = worktrees_root.join(worker_id);
    if !worktree_path.exists() {
        return Err(format!("Worktree not found for worker: {}", worker_id));
    }

    let (_, current, _) = git(&worktree_path, &["branch", "--show-current"])?;
    let worker_branch = match current.trim() {
        "" => format!("swarm/{}", worker_id),
        name => name.to_string(),
    };

    let (_, pending, _) = git(&worktree_path, &["status", "--porcelain"])?;
    if !pending.trim().is_empty() {
        let (code, _, err) = git(&worktree_path, &["add", "-A"])?;
        if code != 0 {
            return Err(format!("git add failed in worker worktree: {}", err.trim()));
        }
        let (code, out, err) = git(&worktree_path, &["commit", "-m", commit_msg])?;
        if code != 0 && !out.contains("nothing to commit") && !err.contains("nothing to commit") {
            return Err(format!(
                "Failed to commit in worker worktree: {}",
                err.trim()
            ));
        }
    }
    let worker_commit = git(&worktree_path, &["rev-parse", "HEAD"])?
        .1
        .trim()
        .to_string();

    let (_, root_branch, _) = git(repo_dir, &["branch", "--show-current"])?;
    let root_branch = root_branch.trim().to_string();
    let target_ref = format!("refs/heads/{}", requested_target);
    let target_branch = if git(repo_dir, &["show-ref", "--verify", "--quiet", &target_ref])?.0 == 0
    {
        requested_target.to_string()
    } else if !root_branch.is_empty() {
        root_branch.clone()
    } else {
        return Err(format!(
            "Target branch '{}' does not exist and the root checkout is detached",
            requested_target
        ));
    };

    let (_, dirty, _) = git(repo_dir, &["status", "--porcelain", "--untracked-files=no"])?;
    if !dirty.trim().is_empty() {
        return Err(format!(
            "Root repo has uncommitted changes on '{}'; commit or stash them before merging into '{}'",
            root_branch, target_branch
        ));
    }
    if root_branch != target_branch {
        let (code, _, err) = git(repo_dir, &["checkout", &target_branch])?;
        if code != 0 {
            return Err(format!(
                "Failed to check out {}: {}",
                target_branch,
                err.trim()
            ));
        }
    }

    let range = format!("{}...{}", target_branch, worker_branch);
    let shortstat = git(repo_dir, &["diff", "--shortstat", &range])?.1;
    let name_status = git(repo_dir, &["diff", "--name-status", &range])?.1;
    let files_modified: Vec<Vec<String>> = name_status
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| l.split('\t').map(str::to_string).collect())
        .collect();

    let rebase_contract = json!({
        "worker_id": worker_id,
        "action": "rebase_required",
        "instructions": format!(
            "Rebase {} onto {} in {} and resolve the conflicts, then reconcile again.",
            worker_branch, target_branch, worktree_path.display()
        ),
        "target_branch": target_branch
    });

    // Exit 1 means conflicts; anything above 1 is an error (e.g. a git
    // without --write-tree), and the real merge below still guards itself.
    let (tree_code, tree_out, _) = git(
        repo_dir,
        &[
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            &target_branch,
            &worker_branch,
        ],
    )?;
    if tree_code == 1 {
        let conflicted: Vec<&str> = tree_out.lines().skip(1).filter(|l| !l.is_empty()).collect();
        return Ok(json!({
            "status": "CONFLICT",
            "merged": false,
            "worker_id": worker_id,
            "worker_branch": worker_branch,
            "target_branch": target_branch,
            "conflicted_files": conflicted,
            "REBASE_CONTRACT": rebase_contract
        }));
    }

    let merge_msg = format!("Merge swarm worker {}", worker_id);
    let (code, _, err) = git(
        repo_dir,
        &["merge", "--no-ff", "-m", &merge_msg, &worker_branch],
    )?;
    if code != 0 {
        let _ = git(repo_dir, &["merge", "--abort"]);
        return Err(format!(
            "Merge of {} into {} failed and was aborted: {}",
            worker_branch,
            target_branch,
            err.trim()
        ));
    }
    let merge_commit = git(repo_dir, &["rev-parse", "HEAD"])?.1.trim().to_string();

    let worktree_arg = worktree_path.to_string_lossy().to_string();
    let _ = git(repo_dir, &["worktree", "remove", "--force", &worktree_arg]);
    if worktree_path.exists() {
        let trash_dir = worktrees_root.join(format!(".trash_reconcile_{}", worker_id));
        let _ = fs::rename(&worktree_path, &trash_dir);
    }
    let _ = git(repo_dir, &["worktree", "prune", "--expire", "now"]);
    let _ = git(repo_dir, &["branch", "-d", &worker_branch]);

    Ok(json!({
        "status": "MERGED",
        "merged": true,
        "worker_id": worker_id,
        "merged_branch": worker_branch,
        "target_branch": target_branch,
        "worker_commit": worker_commit,
        "commit": merge_commit,
        "worktree_recycled": true,
        "telemetry": {
            "diff_summary": if shortstat.trim().is_empty() { "0 files changed" } else { shortstat.trim() },
            "files_modified": files_modified
        }
    }))
}

fn handle_tool_call(name: &str, arguments: &Value) -> Result<Value, String> {
    let repo_path = arguments
        .get("repo_path")
        .and_then(|v| v.as_str())
        .unwrap_or(".");

    match name {
        "swarm_plan" => {
            let desc = arguments
                .get("task_description")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "Missing task_description".to_string())?;

            let targets: Vec<String> = arguments
                .get("target_files")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();

            let first_target = targets
                .first()
                .cloned()
                .unwrap_or_else(|| "src/main.rs".to_string());

            // Scale detection: the first integer in the description is the
            // requested builder fan-out (e.g. "build 24 agents"). Scout and
            // crucible nodes reserve two slots of the 1000-task ceiling.
            let requested_n = desc
                .split(|c: char| !c.is_ascii_digit())
                .find(|t| !t.is_empty())
                .and_then(|t| t.parse::<usize>().ok());

            let builder_cap = MAX_TASKS.saturating_sub(2);
            let (builder_count, clamped_note) = match requested_n {
                Some(n) if n >= 2 => {
                    if n > builder_cap {
                        (builder_cap, Some(builder_cap))
                    } else {
                        (n, None)
                    }
                }
                _ => (1, None),
            };

            let mut tasks = Vec::new();
            tasks.push(json!({
                "task_id": "scout-recon-01",
                "role": "scout",
                "task_type": "recon",
                "depends_on": [],
                "target_paths": targets,
                "command": [swarm_exe(), "slice", "--file", &first_target],
                "retry_limit": 1
            }));

            let mut builder_ids = Vec::new();
            for i in 0..builder_count {
                let bid = format!("builder-codegen-{:02}", i + 2);
                builder_ids.push(bid.clone());
                let tfile = if targets.is_empty() {
                    first_target.clone()
                } else {
                    targets[i % targets.len()].clone()
                };
                let prompt = if builder_count == 1 {
                    format!("Synthesize robust solution for: {}", desc)
                } else {
                    format!(
                        "Synthesize robust solution for: {} (shard {}/{})",
                        desc,
                        i + 1,
                        builder_count
                    )
                };
                tasks.push(json!({
                    "task_id": bid,
                    "role": "builder",
                    "task_type": "codegen",
                    "depends_on": ["scout-recon-01"],
                    "target_paths": targets,
                    "agent_prompt": prompt,
                    "target_file": tfile,
                    "retry_limit": 3
                }));
            }

            let crucible_id = format!("crucible-certify-{:02}", builder_count + 2);
            tasks.push(json!({
                "task_id": crucible_id,
                "role": "crucible",
                "task_type": "test",
                "depends_on": builder_ids,
                "target_paths": targets,
                "command": [swarm_exe(), "status"],
                "retry_limit": 2
            }));

            let mut resp = json!({
                "success": true,
                "objective": desc,
                "scale": builder_count,
                "plan": { "tasks": tasks }
            });
            if let Some(cap) = clamped_note {
                resp["clamped_to"] = json!(cap);
            }

            Ok(resp)
        }

        "swarm_dag_execute" => {
            let plan_val = arguments
                .get("plan")
                .ok_or_else(|| "Missing plan argument".to_string())?;

            let workers = arguments
                .get("workers")
                .and_then(|v| v.as_u64())
                .unwrap_or(4) as usize;

            let plan: DAGPlan = serde_json::from_value(plan_val.clone())
                .map_err(|e| format!("Invalid DAG plan format: {}", e))?;

            let dag = TaskDAG::from_nodes(plan.tasks);
            let report = dag
                .execute(Path::new(repo_path), workers)
                .map_err(|e| format!("DAG execution error: {}", e))?;

            serde_json::to_value(&report).map_err(|e| e.to_string())
        }

        "swarm_worktree_provision" => {
            let worker_id = arguments
                .get("worker_id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "Missing worker_id".to_string())?;

            let default_branch = format!("swarm/{}", worker_id);
            let branch = arguments
                .get("branch")
                .and_then(|v| v.as_str())
                .unwrap_or(&default_branch);

            // Win32 Kernel Named Mutex isolation
            let _lock = KernelMutex::acquire(r"Local\AgySwarmGitMutex", Duration::from_secs(10))
                .map_err(|e| format!("Failed to acquire git mutex: {}", e))?;

            let repo_dir = Path::new(repo_path);
            let worktrees_root = repo_dir.join(".worktrees");
            fs::create_dir_all(&worktrees_root)
                .map_err(|e| format!("Cannot create .worktrees root: {}", e))?;

            let worktree_path = worktrees_root.join(worker_id);

            // Clean up old worktree if present
            if worktree_path.exists() {
                let _ = Command::new("git")
                    .current_dir(repo_dir)
                    .args([
                        "worktree",
                        "remove",
                        "--force",
                        worktree_path.to_str().unwrap(),
                    ])
                    .output();

                if worktree_path.exists() {
                    let trash_dir = worktrees_root.join(format!(
                        ".trash_{}_{}",
                        worker_id,
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap()
                            .as_millis()
                    ));
                    let _ = fs::rename(&worktree_path, &trash_dir);
                }
            }

            let _ = Command::new("git")
                .current_dir(repo_dir)
                .args(["worktree", "prune", "--expire", "now"])
                .output();

            let add_res = Command::new("git")
                .current_dir(repo_dir)
                .args([
                    "worktree",
                    "add",
                    "-B",
                    branch,
                    worktree_path.to_str().unwrap(),
                    "HEAD",
                ])
                .output()
                .map_err(|e| format!("Failed to spawn git worktree add: {}", e))?;

            if !add_res.status.success() {
                let err_msg = String::from_utf8_lossy(&add_res.stderr);
                return Err(format!("git worktree add failed: {}", err_msg));
            }

            let target_build = worktree_path.join(".target");
            let pycache_build = worktree_path.join(".pycache");
            let _ = fs::create_dir_all(&target_build);
            let _ = fs::create_dir_all(&pycache_build);

            Ok(json!({
                "status": "READY",
                "worker_id": worker_id,
                "worktree_path": worktree_path.to_string_lossy(),
                "branch": branch,
                "build_isolation": {
                    "CARGO_TARGET_DIR": target_build.to_string_lossy(),
                    "PYTHONPYCACHEPREFIX": pycache_build.to_string_lossy()
                }
            }))
        }

        "swarm_reconcile_merge" => {
            let worker_id = arguments
                .get("worker_id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "Missing worker_id".to_string())?;

            let target_branch = arguments
                .get("target_branch")
                .and_then(|v| v.as_str())
                .unwrap_or("main");

            let default_commit = format!("Swarm commit: {}", worker_id);
            let commit_msg = arguments
                .get("commit_message")
                .and_then(|v| v.as_str())
                .unwrap_or(&default_commit);

            let _lock = KernelMutex::acquire(r"Local\AgySwarmGitMutex", Duration::from_secs(10))
                .map_err(|e| format!("Failed to acquire git mutex: {}", e))?;

            reconcile_merge(Path::new(repo_path), worker_id, target_branch, commit_msg)
        }

        "swarm_verify_code" => {
            let targets: Vec<String> = arguments
                .get("target_files")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();

            let mut stub_violations = Vec::new();
            let mut syntax_errors = Vec::new();

            for target in &targets {
                // Relative paths are relative to the repository, as documented.
                let resolved = Path::new(repo_path).join(target);
                let p = resolved.as_path();
                if !p.exists() {
                    syntax_errors.push(format!("File does not exist: {}", target));
                    continue;
                }

                let content = match fs::read_to_string(p) {
                    Ok(c) => c,
                    Err(e) => {
                        syntax_errors.push(format!("Cannot read {}: {}", target, e));
                        continue;
                    }
                };

                let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");
                let lines: Vec<&str> = content.lines().collect();

                for (idx, line) in lines.iter().enumerate() {
                    let trimmed = line.trim();
                    let line_no = idx + 1;

                    // Stub detection
                    if ext == "py" {
                        if trimmed == "pass" || trimmed == "..." {
                            stub_violations.push(format!(
                                "{}:{}: Unimplemented stub `{}`",
                                target, line_no, trimmed
                            ));
                        } else if trimmed.contains("raise NotImplementedError") {
                            stub_violations.push(format!(
                                "{}:{}: NotImplementedError placeholder",
                                target, line_no
                            ));
                        }
                    } else if ext == "rs"
                        && (trimmed.contains("todo!()") || trimmed.contains("unimplemented!()"))
                    {
                        stub_violations
                            .push(format!("{}:{}: Unimplemented stub macro", target, line_no));
                    }

                    if trimmed.contains("TODO:") || trimmed.contains("FIXME:") {
                        stub_violations.push(format!(
                            "{}:{}: Unresolved marker `{}`",
                            target, line_no, trimmed
                        ));
                    }
                }

                // Basic syntax check for Python files
                if ext == "py" {
                    let py_res = Command::new("python")
                        .args(["-m", "py_compile"])
                        .arg(p)
                        .output();
                    if let Ok(res) = py_res {
                        if !res.status.success() {
                            syntax_errors.push(format!(
                                "{}: Python compilation syntax error: {}",
                                target,
                                String::from_utf8_lossy(&res.stderr)
                            ));
                        }
                    }
                }
            }

            let passed = stub_violations.is_empty() && syntax_errors.is_empty();
            Ok(json!({
                "passed": passed,
                "zero_stubs_enforced": stub_violations.is_empty(),
                "syntax_valid": syntax_errors.is_empty(),
                "stub_violations": stub_violations,
                "syntax_errors": syntax_errors
            }))
        }

        "swarm_slice_context" => {
            let fpath = arguments
                .get("file_path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "Missing file_path".to_string())?;

            let target_sym = arguments.get("target_symbol").and_then(|v| v.as_str());

            let budget = arguments
                .get("budget")
                .and_then(|v| v.as_u64())
                .unwrap_or(800) as usize;

            let path = Path::new(fpath);
            let sliced = Slicer::slice_file(path).map_err(|e| format!("Slice error: {}", e))?;

            let mut final_output = if let Some(sym) = target_sym {
                let matched_lines: Vec<&str> = sliced.lines().filter(|l| l.contains(sym)).collect();
                if matched_lines.is_empty() {
                    sliced
                } else {
                    matched_lines.join("\n")
                }
            } else {
                sliced
            };

            let max_chars = budget.saturating_sub(50) * 4;
            if final_output.len() > max_chars {
                final_output = Slicer::truncate_to_boundary(&final_output, max_chars).to_string();
                final_output.push_str("\n... [truncated to maintain token budget]");
            }

            let est_tokens = Slicer::estimate_tokens(&final_output);

            Ok(json!({
                "file": fpath,
                "target_symbol": target_sym,
                "estimated_tokens": est_tokens,
                "sliced_interfaces": final_output
            }))
        }

        "swarm_blackboard_query" => {
            let action = arguments
                .get("action")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "Missing action".to_string())?;

            let bin_script = resolve_blackboard_script()?;

            let mut cmd = Command::new("python");
            cmd.arg(&bin_script);

            match action {
                "list_tasks" => {
                    cmd.arg("task-list");
                }
                "dump_all" => {
                    cmd.arg("dump");
                }
                "poll_events" => {
                    let since = arguments
                        .get("since_id")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    cmd.args(["poll-events", "--since", &since.to_string()]);
                }
                _ => return Err(format!("Unknown blackboard action: {}", action)),
            }

            let output = cmd
                .output()
                .map_err(|e| format!("Failed to run blackboard command: {}", e))?;
            let stdout_str = String::from_utf8_lossy(&output.stdout);
            let val: Value = serde_json::from_str(&stdout_str)
                .unwrap_or_else(|_| json!({"raw_output": stdout_str.trim()}));

            Ok(val)
        }

        unknown => Err(format!("Tool '{}' not recognized by Swarm MCP", unknown)),
    }
}

pub fn run_mcp_server() {
    let stdin = io::stdin();
    let mut stdout = io::stdout();

    let mut send_response = |resp: Value| {
        let mut bytes = serde_json::to_vec(&resp).unwrap_or_default();
        bytes.push(b'\n');
        let _ = stdout.write_all(&bytes);
        let _ = stdout.flush();
    };

    for line_res in stdin.lock().lines() {
        let line = match line_res {
            Ok(l) => l,
            Err(_) => break,
        };

        let trimmed = line.trim().trim_start_matches('\u{feff}');
        if trimmed.is_empty() {
            continue;
        }

        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                send_response(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": {
                        "code": -32700,
                        "message": format!("Parse error: {}", e)
                    }
                }));
                continue;
            }
        };

        let req_id = req.get("id").cloned();
        let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or(json!({}));

        // Notifications without id do not require a response
        if req_id.is_none() {
            continue;
        }
        let id_val = req_id.unwrap();

        match method {
            "initialize" => {
                send_response(json!({
                    "jsonrpc": "2.0",
                    "id": id_val,
                    "result": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": {
                            "tools": {}
                        },
                        "serverInfo": {
                            "name": "Sovereign Swarm Engine MCP (Native Rust)",
                            "version": "2.0.0"
                        },
                        "instructions": "Sovereign Swarm MCP provides autonomous parallel git worktrees, dynamic DAG scheduling (1-1000 bounded workers over plans of up to 1000 tasks), TruthGate zero-stub audits, and AST context slicing directly via native Rust machine code."
                    }
                }));
            }

            "ping" => {
                send_response(json!({
                    "jsonrpc": "2.0",
                    "id": id_val,
                    "result": {}
                }));
            }

            "tools/list" => {
                send_response(json!({
                    "jsonrpc": "2.0",
                    "id": id_val,
                    "result": {
                        "tools": get_tools_manifest()
                    }
                }));
            }

            "tools/call" => {
                let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));

                match handle_tool_call(tool_name, &args) {
                    Ok(res_val) => {
                        let text_out = serde_json::to_string_pretty(&res_val).unwrap_or_default();
                        send_response(json!({
                            "jsonrpc": "2.0",
                            "id": id_val,
                            "result": {
                                "content": [
                                    {
                                        "type": "text",
                                        "text": text_out
                                    }
                                ],
                                "isError": false
                            }
                        }));
                    }
                    Err(err_msg) => {
                        send_response(json!({
                            "jsonrpc": "2.0",
                            "id": id_val,
                            "result": {
                                "content": [
                                    {
                                        "type": "text",
                                        "text": json!({"error": err_msg}).to_string()
                                    }
                                ],
                                "isError": true
                            }
                        }));
                    }
                }
            }

            _ => {
                send_response(json!({
                    "jsonrpc": "2.0",
                    "id": id_val,
                    "error": {
                        "code": -32601,
                        "message": format!("Method '{}' not found", method)
                    }
                }));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// A throwaway git repository on `main` with one commit; deleted on drop.
    struct TempRepo(PathBuf);

    impl TempRepo {
        fn new(name: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "swarm-{}-{}-{}",
                name,
                std::process::id(),
                nanos
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn init(name: &str) -> Self {
            let repo = Self::new(name);
            repo.git(&["init", "-q", "-b", "main"]);
            // Repo-local settings keep the test independent of the machine's
            // git identity, signing and line-ending configuration.
            repo.git(&["config", "user.name", "swarm-test"]);
            repo.git(&["config", "user.email", "swarm-test@example.invalid"]);
            repo.git(&["config", "commit.gpgsign", "false"]);
            repo.git(&["config", "core.autocrlf", "false"]);
            fs::write(repo.0.join("README.md"), "base\n").unwrap();
            repo.git(&["add", "README.md"]);
            repo.git(&["commit", "-q", "-m", "base"]);
            repo
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn git(&self, args: &[&str]) -> String {
            let (code, out, err) = git(&self.0, args).unwrap();
            assert_eq!(code, 0, "git {:?} failed: {}", args, err);
            out
        }
    }

    impl Drop for TempRepo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn call(name: &str, args: Value) -> Result<Value, String> {
        handle_tool_call(name, &args)
    }

    fn provision(repo: &TempRepo, worker: &str) -> PathBuf {
        let res = call(
            "swarm_worktree_provision",
            json!({"worker_id": worker, "repo_path": repo.path()}),
        )
        .expect("worktree provisioned");
        PathBuf::from(res["worktree_path"].as_str().unwrap())
    }

    #[test]
    fn manifest_lists_every_tool_with_a_schema() {
        let tools = get_tools_manifest();
        let names: Vec<&str> = tools
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "swarm_plan",
                "swarm_dag_execute",
                "swarm_worktree_provision",
                "swarm_reconcile_merge",
                "swarm_verify_code",
                "swarm_slice_context",
                "swarm_blackboard_query"
            ]
        );
        assert!(tools
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["inputSchema"]["type"] == "object"));
    }

    #[test]
    fn plan_fans_out_builders_and_points_at_this_executable() {
        let plan = call(
            "swarm_plan",
            json!({"task_description": "Port the parser with 3 agents", "target_files": ["a.rs", "b.rs"]}),
        )
        .unwrap();
        let tasks = plan["plan"]["tasks"].as_array().unwrap();
        assert_eq!(plan["scale"], 3);
        assert_eq!(tasks.len(), 5);
        assert_eq!(tasks[0]["command"][0], swarm_exe());
        assert_eq!(tasks[1]["target_file"], "a.rs");
        assert_eq!(tasks[2]["target_file"], "b.rs");
        assert_eq!(tasks[4]["depends_on"].as_array().unwrap().len(), 3);
        let parsed: DAGPlan = serde_json::from_value(plan["plan"].clone()).unwrap();
        assert!(TaskDAG::from_nodes(parsed.tasks).compute_waves().is_ok());
    }

    #[test]
    fn verify_resolves_relative_paths_against_repo_path() {
        let repo = TempRepo::new("verify");
        fs::write(repo.path().join("stub.py"), "def later():\n    pass\n").unwrap();
        fs::write(repo.path().join("done.rs"), "fn main() {}\n").unwrap();
        let report = call(
            "swarm_verify_code",
            json!({"repo_path": repo.path(), "target_files": ["stub.py", "done.rs", "missing.rs"]}),
        )
        .unwrap();
        assert_eq!(report["passed"], false);
        let stubs = report["stub_violations"].as_array().unwrap();
        assert_eq!(stubs.len(), 1);
        assert!(stubs[0].as_str().unwrap().starts_with("stub.py:2:"));
        let errors = report["syntax_errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1);
        assert!(errors[0].as_str().unwrap().contains("missing.rs"));
    }

    #[test]
    fn slice_context_cuts_multibyte_output_safely() {
        let repo = TempRepo::new("slice");
        let file = repo.path().join("notes.txt");
        // The one-byte prefix puts every "é" on an odd offset, so a cut at
        // (61 - 50) * 4 = 44 bytes lands inside a character.
        fs::write(&file, format!("x{}", "é".repeat(500))).unwrap();
        let out = call(
            "swarm_slice_context",
            json!({"file_path": file, "budget": 61}),
        )
        .unwrap();
        let text = out["sliced_interfaces"].as_str().unwrap();
        assert!(text.starts_with('x'));
        assert!(text.ends_with("[truncated to maintain token budget]"));
    }

    #[test]
    fn reconcile_commits_merges_and_recycles_the_worker() {
        let repo = TempRepo::init("merge");
        let worktree = provision(&repo, "w1");
        fs::write(worktree.join("feature.txt"), "from the worker\n").unwrap();

        let result = call(
            "swarm_reconcile_merge",
            json!({"worker_id": "w1", "repo_path": repo.path(), "commit_message": "worker change"}),
        )
        .unwrap();
        assert_eq!(result["status"], "MERGED");
        assert_eq!(result["target_branch"], "main");
        assert_eq!(result["merged_branch"], "swarm/w1");
        assert_eq!(
            fs::read_to_string(repo.path().join("feature.txt")).unwrap(),
            "from the worker\n"
        );
        let parents = repo.git(&["rev-list", "--parents", "-n", "1", "HEAD"]);
        assert_eq!(
            parents.split_whitespace().count(),
            3,
            "a --no-ff merge commit heads main"
        );
        assert_eq!(result["commit"], repo.git(&["rev-parse", "HEAD"]).trim());
        assert_eq!(result["telemetry"]["files_modified"][0][1], "feature.txt");
        assert!(!worktree.exists());
        assert!(repo
            .git(&["branch", "--list", "swarm/w1"])
            .trim()
            .is_empty());
    }

    #[test]
    fn reconcile_reports_conflicts_and_leaves_the_root_untouched() {
        let repo = TempRepo::init("conflict");
        let worktree = provision(&repo, "w2");
        fs::write(worktree.join("README.md"), "worker version\n").unwrap();
        fs::write(repo.path().join("README.md"), "main version\n").unwrap();
        repo.git(&["commit", "-q", "-am", "main edits the same line"]);
        let head_before = repo.git(&["rev-parse", "HEAD"]);

        let result = call(
            "swarm_reconcile_merge",
            json!({"worker_id": "w2", "repo_path": repo.path()}),
        )
        .unwrap();
        assert_eq!(result["status"], "CONFLICT");
        assert_eq!(result["merged"], false);
        assert_eq!(result["conflicted_files"][0], "README.md");
        assert_eq!(repo.git(&["rev-parse", "HEAD"]), head_before);
        assert!(repo
            .git(&["status", "--porcelain", "--untracked-files=no"])
            .trim()
            .is_empty());
        assert!(
            worktree.exists(),
            "the worker keeps its worktree so it can rebase"
        );
    }

    #[test]
    fn reconcile_refuses_a_dirty_root() {
        let repo = TempRepo::init("dirty");
        let worktree = provision(&repo, "w3");
        fs::write(worktree.join("feature.txt"), "work\n").unwrap();
        fs::write(repo.path().join("README.md"), "uncommitted\n").unwrap();

        let err = call(
            "swarm_reconcile_merge",
            json!({"worker_id": "w3", "repo_path": repo.path()}),
        )
        .unwrap_err();
        assert!(err.contains("uncommitted changes"), "{err}");
        assert_eq!(
            fs::read_to_string(repo.path().join("README.md")).unwrap(),
            "uncommitted\n"
        );
        assert!(!repo.path().join("feature.txt").exists());
    }
}
