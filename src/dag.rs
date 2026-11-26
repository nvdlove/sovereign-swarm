// language: Rust, file: src/dag.rs, target: Windows 11
use crate::crucible::Crucible;
use crate::slicer::Slicer;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Hard ceilings for sovereign-scale dispatch: 1000 subagents / 1000 tasks per plan.
pub const MAX_WORKERS: usize = 1000;
pub const MAX_TASKS: usize = 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskNode {
    pub task_id: String,
    #[serde(default = "default_role")]
    pub role: String,
    #[serde(default = "default_type")]
    pub task_type: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub command: Option<Vec<String>>,
    #[serde(default)]
    pub agent_prompt: Option<String>,
    #[serde(default)]
    pub target_file: Option<String>,
    #[serde(default = "default_model")]
    pub model: String,
    #[serde(default = "default_retry_limit")]
    pub retry_limit: usize,
    #[serde(default)]
    pub retry_count: usize,
    #[serde(default = "default_status")]
    pub status: String, // "pending", "ready", "running", "completed", "failed", "skipped"
    #[serde(default)]
    pub worker_id: Option<String>,
    #[serde(default)]
    pub duration_seconds: Option<f64>,
    #[serde(default)]
    pub agent_output: Option<String>,
    #[serde(default = "default_timeout_seconds")]
    pub timeout_seconds: u64,
    #[serde(default = "default_memory_limit_mb")]
    pub memory_limit_mb: usize,
}

fn default_role() -> String {
    "builder".to_string()
}
fn default_type() -> String {
    "codegen".to_string()
}
fn default_model() -> String {
    "gemini-3.8-flash-low".to_string()
}
fn default_retry_limit() -> usize {
    3
}
fn default_status() -> String {
    "pending".to_string()
}
fn default_timeout_seconds() -> u64 {
    180
}
fn default_memory_limit_mb() -> usize {
    2560
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DAGPlan {
    pub tasks: Vec<TaskNode>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WaveReport {
    pub wave_index: usize,
    pub tasks_executed: Vec<TaskNode>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DAGExecutionReport {
    pub status: String,
    pub total_duration_seconds: f64,
    pub waves_executed: usize,
    pub waves: Vec<WaveReport>,
    pub node_states: HashMap<String, String>,
    pub workers_requested: usize,
    pub pool_size: usize,
    pub peak_concurrency: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clamped_to: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tasks_clamped_to: Option<usize>,
}

pub struct TaskDAG {
    pub nodes: HashMap<String, TaskNode>,
    pub adj: HashMap<String, Vec<String>>,
}

/// Shared scheduler state behind the pool lock: workers pull ready tasks
/// reactively as dependencies complete instead of waiting on wave barriers.
struct PoolShared {
    nodes: HashMap<String, TaskNode>,
    adj: HashMap<String, Vec<String>>,
    in_degree: HashMap<String, usize>,
    ready: VecDeque<String>,
    running: usize,
    peak: usize,
    remaining: usize,
    finished: Vec<TaskNode>,
}

/// Marks every still-runnable transitive dependent of a failed node as skipped.
/// Returns the number of nodes newly transitioned so the scheduler can keep
/// its remaining-task ledger exact.
fn mark_downstream_skipped(
    adj: &HashMap<String, Vec<String>>,
    nodes: &mut HashMap<String, TaskNode>,
    failed_id: &str,
) -> usize {
    let mut newly = 0;
    let mut queue = VecDeque::new();
    queue.push_back(failed_id.to_string());

    while let Some(curr) = queue.pop_front() {
        if let Some(neighbors) = adj.get(&curr) {
            for next in neighbors {
                if let Some(node) = nodes.get_mut(next) {
                    if node.status == "pending" || node.status == "ready" {
                        node.status = "skipped".to_string();
                        newly += 1;
                        queue.push_back(next.clone());
                    }
                }
            }
        }
    }
    newly
}

/// Subagent CLI (Antigravity's `agy`) that agent tasks run through.
pub const AGENT_CLI: &str = "agy.exe";

/// Builds the subagent command line shared by `swarm agent` and DAG agent
/// tasks: role and task, the sliced interface contract of `target_file` when
/// one is given, and the completion requirements.
pub fn agent_command(
    worker_slot: &str,
    role: &str,
    prompt: &str,
    target_file: Option<&Path>,
    model: &str,
) -> Vec<String> {
    let mut full_prompt = format!("Role: {}\nTask: {}\n", role, prompt);
    if let Some(target) = target_file {
        let contract = Slicer::format_contract(
            worker_slot,
            role,
            prompt,
            target,
            "swarm crucible -- cargo test",
            800,
        );
        full_prompt.push_str(&format!(
            "\nTarget File: {}\nInterface Contract (<800 tokens):\n{}\n",
            contract.target_file, contract.interfaces
        ));
    }
    full_prompt.push_str("\nRequirements: Complete, rigorous, no stubs. Output verified results.");
    vec![
        AGENT_CLI.to_string(),
        "--dangerously-skip-permissions".to_string(),
        "--model".to_string(),
        model.to_string(),
        "-p".to_string(),
        full_prompt,
    ]
}

/// Runs a single task inside the Win32 Job Object crucible, honoring the
/// per-task timeout_seconds / memory_limit_mb overrides.
fn run_task(mut current: TaskNode, repo_path: &Path, worker_slot: &str) -> TaskNode {
    current.worker_id = Some(worker_slot.to_string());
    current.status = "running".to_string();

    let timeout = Duration::from_secs(current.timeout_seconds.max(1));
    let memory_mb = current.memory_limit_mb.max(1);
    let start = Instant::now();

    let (success, output) = if let Some(ref prompt) = current.agent_prompt {
        // The subagent runs inside repo_path, so a relative target file is
        // sliced from there too, not from this process's working directory.
        let target = current.target_file.as_deref().map(|tf| repo_path.join(tf));
        let agy_cmd = agent_command(
            worker_slot,
            &current.role,
            prompt,
            target.as_deref(),
            &current.model,
        );

        let res = Crucible::run_sandboxed(&agy_cmd, Some(repo_path), timeout, memory_mb, &[]);

        let out = if !res.stdout.is_empty() {
            res.stdout
        } else {
            res.stderr
        };

        (res.passed, Some(out))
    } else if let Some(ref cmd) = current.command {
        let res = Crucible::run_sandboxed(cmd, Some(repo_path), timeout, memory_mb, &[]);
        let out = if !res.stdout.is_empty() {
            res.stdout
        } else {
            res.stderr
        };
        (res.passed, Some(out))
    } else {
        (true, None)
    };

    let dur = start.elapsed().as_secs_f64();
    current.duration_seconds = Some(dur);
    current.agent_output = output;
    current.status = if success { "completed" } else { "failed" }.to_string();
    current
}

impl TaskDAG {
    pub fn from_nodes(nodes_list: Vec<TaskNode>) -> Self {
        let mut nodes = HashMap::new();
        let mut adj: HashMap<String, Vec<String>> = HashMap::new();

        for node in nodes_list {
            nodes.insert(node.task_id.clone(), node);
        }

        for (id, node) in &nodes {
            adj.entry(id.clone()).or_default();
            for dep in &node.depends_on {
                adj.entry(dep.clone()).or_default().push(id.clone());
            }
        }

        Self { nodes, adj }
    }

    pub fn compute_waves(&self) -> Result<Vec<Vec<String>>, String> {
        let mut in_degree: HashMap<String, usize> = HashMap::new();
        for id in self.nodes.keys() {
            in_degree.insert(id.clone(), 0);
        }

        for dependents in self.adj.values() {
            for dep in dependents {
                if let Some(deg) = in_degree.get_mut(dep) {
                    *deg += 1;
                }
            }
        }

        let mut waves = Vec::new();
        let mut visited_count = 0;

        let mut current_wave: Vec<String> = in_degree
            .iter()
            .filter(|(_, &deg)| deg == 0)
            .map(|(id, _)| id.clone())
            .collect();

        while !current_wave.is_empty() {
            waves.push(current_wave.clone());
            visited_count += current_wave.len();
            let mut next_wave = Vec::new();

            for u in &current_wave {
                if let Some(neighbors) = self.adj.get(u) {
                    for v in neighbors {
                        if let Some(deg) = in_degree.get_mut(v) {
                            *deg = deg.saturating_sub(1);
                            if *deg == 0 {
                                next_wave.push(v.clone());
                            }
                        }
                    }
                }
            }

            current_wave = next_wave;
        }

        if visited_count != self.nodes.len() {
            Err("Cycle or unresolvable dependency detected in task DAG!".to_string())
        } else {
            Ok(waves)
        }
    }

    pub fn execute(
        mut self,
        repo_dir: &Path,
        max_workers: usize,
    ) -> Result<DAGExecutionReport, String> {
        let total_start = Instant::now();

        // Validate topology first: cycle / dangling dependency rejection is unchanged.
        let waves = self.compute_waves()?;

        // Task-count clamp: excess tasks are evicted from the deepest waves first
        // (dependents always live in strictly later waves, so late-wave eviction
        // minimizes skip cascade) and marked skipped with their downstream.
        let mut tasks_clamped_to = None;
        if self.nodes.len() > MAX_TASKS {
            let excess = self.nodes.len() - MAX_TASKS;
            let mut evicted = 0;
            'clamp: for wave in waves.iter().rev() {
                let mut ids = wave.clone();
                ids.sort();
                for id in ids {
                    if let Some(node) = self.nodes.get_mut(&id) {
                        if node.status == "pending" {
                            node.status = "skipped".to_string();
                            mark_downstream_skipped(&self.adj, &mut self.nodes, &id);
                            evicted += 1;
                            if evicted >= excess {
                                break 'clamp;
                            }
                        }
                    }
                }
            }
            tasks_clamped_to = Some(MAX_TASKS);
        }

        // Worker clamp: default 4 from callers, floor 1, hard ceiling 1000.
        let clamped_to = if max_workers > MAX_WORKERS {
            Some(MAX_WORKERS)
        } else {
            None
        };

        // In-degree ledger over runnable (pending) tasks only. Plans arrive
        // all-pending in practice; pre-terminal dependencies count as satisfied.
        let mut in_degree: HashMap<String, usize> = HashMap::new();
        let mut ready: VecDeque<String> = VecDeque::new();
        let mut remaining = 0usize;

        // Count every in-degree before marking anything ready: flipping a root
        // to "ready" mid-pass would stop it counting as an unmet dependency for
        // tasks visited later, letting them start before it finished.
        let node_ids: Vec<String> = self.nodes.keys().cloned().collect();
        for id in &node_ids {
            if self.nodes[id].status != "pending" {
                continue;
            }
            remaining += 1;
            let deg = self.nodes[id]
                .depends_on
                .iter()
                .filter(|d| {
                    self.nodes
                        .get(*d)
                        .map(|n| n.status == "pending")
                        .unwrap_or(false)
                })
                .count();
            in_degree.insert(id.clone(), deg);
        }
        for id in &node_ids {
            if in_degree.get(id) == Some(&0) {
                if let Some(node) = self.nodes.get_mut(id) {
                    node.status = "ready".to_string();
                }
                ready.push_back(id.clone());
            }
        }

        let pool_size = if remaining == 0 {
            0
        } else {
            max_workers.clamp(1, MAX_WORKERS).min(remaining)
        };

        let shared = Arc::new(Mutex::new(PoolShared {
            nodes: self.nodes,
            adj: self.adj,
            in_degree,
            ready,
            running: 0,
            peak: 0,
            remaining,
            finished: Vec::new(),
        }));
        let condvar = Arc::new(Condvar::new());

        let mut handles = Vec::with_capacity(pool_size);
        for w in 0..pool_size {
            let shared_c = Arc::clone(&shared);
            let cond_c = Arc::clone(&condvar);
            let repo_path = repo_dir.to_path_buf();
            let worker_slot = format!("worker-{:02}", w + 1);

            handles.push(thread::spawn(move || {
                loop {
                    let task_opt = {
                        let mut sh = shared_c.lock().unwrap();
                        loop {
                            let mut found: Option<TaskNode> = None;
                            while let Some(id) = sh.ready.pop_front() {
                                // Skip-cascade may have terminalized a queued id; discard those.
                                let st = sh.nodes.get(&id).map(|n| n.status.as_str()).unwrap_or("");
                                if st == "ready" {
                                    sh.running += 1;
                                    if sh.running > sh.peak {
                                        sh.peak = sh.running;
                                    }
                                    if let Some(n) = sh.nodes.get_mut(&id) {
                                        n.status = "running".to_string();
                                        found = Some(n.clone());
                                    }
                                    break;
                                }
                            }
                            if found.is_some() {
                                break found;
                            }
                            // remaining == 0 implies every queued id is stale, so exit is safe.
                            if sh.remaining == 0 {
                                break None;
                            }
                            sh = cond_c.wait(sh).unwrap();
                        }
                    };

                    let task = match task_opt {
                        Some(t) => t,
                        None => break,
                    };

                    let finished = run_task(task, &repo_path, &worker_slot);

                    let mut sh = shared_c.lock().unwrap();
                    sh.running = sh.running.saturating_sub(1);
                    sh.remaining = sh.remaining.saturating_sub(1);
                    let fid = finished.task_id.clone();
                    let fstatus = finished.status.clone();
                    sh.nodes.insert(fid.clone(), finished.clone());
                    sh.finished.push(finished);

                    if fstatus == "failed" {
                        // Short-circuit downstream tasks
                        let shref = &mut *sh;
                        let newly = mark_downstream_skipped(&shref.adj, &mut shref.nodes, &fid);
                        sh.remaining = sh.remaining.saturating_sub(newly);
                    } else if fstatus == "completed" {
                        if let Some(dependents) = sh.adj.get(&fid).cloned() {
                            for dep_id in dependents {
                                if let Some(deg) = sh.in_degree.get_mut(&dep_id) {
                                    *deg = deg.saturating_sub(1);
                                    if *deg == 0 {
                                        if let Some(n) = sh.nodes.get_mut(&dep_id) {
                                            if n.status == "pending" {
                                                n.status = "ready".to_string();
                                                sh.ready.push_back(dep_id.clone());
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }

                    drop(sh);
                    cond_c.notify_all();
                }
            }));
        }

        for h in handles {
            let _ = h.join();
        }

        let total_duration_seconds = total_start.elapsed().as_secs_f64();

        let sh = shared.lock().unwrap();
        let all_ok = sh
            .nodes
            .values()
            .all(|n| n.status == "completed" || n.status == "skipped");

        let node_states = sh
            .nodes
            .iter()
            .map(|(k, v)| (k.clone(), v.status.clone()))
            .collect();

        // Backward-compatible wave view: finished tasks are grouped by their
        // original Kahn wave index even though execution was fully reactive.
        let mut wave_of: HashMap<String, usize> = HashMap::new();
        for (idx, wave) in waves.iter().enumerate() {
            for id in wave {
                wave_of.insert(id.clone(), idx + 1);
            }
        }

        let mut grouped: BTreeMap<usize, Vec<TaskNode>> = BTreeMap::new();
        for t in sh.finished.iter() {
            let w = wave_of.get(&t.task_id).copied().unwrap_or(0);
            grouped.entry(w).or_default().push(t.clone());
        }

        let peak = sh.peak;
        drop(sh);

        let wave_reports: Vec<WaveReport> = grouped
            .into_iter()
            .map(|(idx, tasks)| WaveReport {
                wave_index: idx,
                tasks_executed: tasks,
            })
            .collect();

        Ok(DAGExecutionReport {
            status: if all_ok { "COMPLETED" } else { "FAILED" }.to_string(),
            total_duration_seconds,
            waves_executed: wave_reports.len(),
            waves: wave_reports,
            node_states,
            workers_requested: max_workers,
            pool_size,
            peak_concurrency: peak,
            clamped_to,
            tasks_clamped_to,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn node(spec: serde_json::Value) -> TaskNode {
        serde_json::from_value(spec).expect("task fixture")
    }

    fn cmd_task(id: &str, deps: &[&str], command: &[&str]) -> TaskNode {
        node(json!({"task_id": id, "depends_on": deps, "command": command}))
    }

    fn sorted_waves(dag: &TaskDAG) -> Result<Vec<Vec<String>>, String> {
        dag.compute_waves().map(|waves| {
            waves
                .into_iter()
                .map(|mut wave| {
                    wave.sort();
                    wave
                })
                .collect()
        })
    }

    #[test]
    fn waves_follow_dependencies_and_reject_bad_topology() {
        let diamond = TaskDAG::from_nodes(vec![
            node(json!({"task_id": "a"})),
            node(json!({"task_id": "b", "depends_on": ["a"]})),
            node(json!({"task_id": "c", "depends_on": ["a"]})),
            node(json!({"task_id": "d", "depends_on": ["b", "c"]})),
        ]);
        assert_eq!(
            sorted_waves(&diamond).unwrap(),
            vec![vec!["a"], vec!["b", "c"], vec!["d"]]
        );

        let cycle = TaskDAG::from_nodes(vec![
            node(json!({"task_id": "a", "depends_on": ["b"]})),
            node(json!({"task_id": "b", "depends_on": ["a"]})),
        ]);
        assert!(cycle.compute_waves().is_err());

        let dangling = TaskDAG::from_nodes(vec![node(
            json!({"task_id": "a", "depends_on": ["missing-task"]}),
        )]);
        assert!(dangling.compute_waves().is_err());
    }

    #[test]
    fn execute_runs_commands_after_their_dependencies() {
        let dir = std::env::temp_dir();
        let dag = TaskDAG::from_nodes(vec![
            cmd_task("first", &[], &["cmd.exe", "/c", "echo first"]),
            cmd_task("second", &["first"], &["cmd.exe", "/c", "echo second"]),
            cmd_task("third", &["first"], &["cmd.exe", "/c", "echo third"]),
        ]);
        let report = dag.execute(&dir, 2).expect("plan runs");
        assert_eq!(report.status, "COMPLETED");
        assert_eq!(report.pool_size, 2);
        assert!(report.peak_concurrency >= 1 && report.peak_concurrency <= 2);
        assert_eq!(report.waves.len(), 2);
        assert_eq!(report.waves[0].tasks_executed[0].task_id, "first");
        assert_eq!(
            report.waves[0].tasks_executed[0].agent_output.as_deref(),
            Some("first")
        );
        assert!(report.node_states.values().all(|s| s == "completed"));
    }

    #[test]
    fn dependents_never_start_before_their_dependencies_finish() {
        // Regression: in-degrees used to be counted while roots were being
        // flipped to "ready", so in about half of all hash orders a child was
        // queued at start-up next to its root. Roots wait a second before
        // writing their marker and every task gets its own worker, so a child
        // started early always finds the marker missing; with 16 pairs the old
        // scheduler mis-queued at least one in all but 1 of 65536 orders.
        let dir = std::env::temp_dir().join(format!("swarm-order-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut tasks = Vec::new();
        for i in 0..16 {
            let root = format!("root-{i}");
            let write = format!("ping -n 2 127.0.0.1 >nul & echo done>marker-{i}.txt");
            let check = format!("if exist marker-{i}.txt (exit 0) else (exit 1)");
            tasks.push(cmd_task(&root, &[], &["cmd.exe", "/c", write.as_str()]));
            tasks.push(cmd_task(
                &format!("child-{i}"),
                &[root.as_str()],
                &["cmd.exe", "/c", check.as_str()],
            ));
        }
        let report = TaskDAG::from_nodes(tasks)
            .execute(&dir, 32)
            .expect("plan runs");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(report.status, "COMPLETED", "{:?}", report.node_states);
    }

    #[test]
    fn a_failed_task_skips_everything_downstream() {
        let dir = std::env::temp_dir();
        let dag = TaskDAG::from_nodes(vec![
            cmd_task("breaks", &[], &["cmd.exe", "/c", "exit 3"]),
            cmd_task("child", &["breaks"], &["cmd.exe", "/c", "echo never"]),
            cmd_task("grandchild", &["child"], &["cmd.exe", "/c", "echo never"]),
            cmd_task("independent", &[], &["cmd.exe", "/c", "echo fine"]),
        ]);
        let report = dag.execute(&dir, 4).expect("plan runs");
        assert_eq!(report.status, "FAILED");
        assert_eq!(report.node_states["breaks"], "failed");
        assert_eq!(report.node_states["child"], "skipped");
        assert_eq!(report.node_states["grandchild"], "skipped");
        assert_eq!(report.node_states["independent"], "completed");
    }

    #[test]
    fn worker_and_task_ceilings_are_clamped_and_reported() {
        // Tasks without a command or prompt complete instantly, so a
        // 1001-task plan exercises the task clamp without spawning anything.
        let tasks = (0..=MAX_TASKS)
            .map(|i| node(json!({"task_id": format!("t{i:04}")})))
            .collect();
        let report = TaskDAG::from_nodes(tasks)
            .execute(&std::env::temp_dir(), MAX_WORKERS + 500)
            .expect("plan runs");
        assert_eq!(report.clamped_to, Some(MAX_WORKERS));
        assert_eq!(report.tasks_clamped_to, Some(MAX_TASKS));
        assert_eq!(report.workers_requested, MAX_WORKERS + 500);
        let skipped = report
            .node_states
            .values()
            .filter(|s| *s == "skipped")
            .count();
        assert_eq!(skipped, 1);
        assert_eq!(report.status, "COMPLETED");
    }

    #[test]
    fn agent_command_carries_role_task_and_sliced_contract() {
        let dir = std::env::temp_dir().join(format!("swarm-agent-cmd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("worker.py");
        std::fs::write(&target, "def handle(job):\n    return job * 2\n").unwrap();

        let cmd = agent_command(
            "worker-07",
            "scout",
            "Audit handle()",
            Some(target.as_path()),
            "some-model",
        );
        assert_eq!(
            &cmd[..5],
            &[
                AGENT_CLI,
                "--dangerously-skip-permissions",
                "--model",
                "some-model",
                "-p"
            ]
        );
        let prompt = &cmd[5];
        assert!(prompt.starts_with("Role: scout\nTask: Audit handle()\n"));
        assert!(prompt.contains("Interface Contract (<800 tokens):"));
        assert!(prompt.contains("def handle(job):"));
        assert!(!prompt.contains("return job * 2"), "bodies are sliced away");
        assert!(prompt.ends_with("Output verified results."));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
