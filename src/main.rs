// language: Rust, file: src/main.rs, target: Windows 11
pub mod crucible;
pub mod dag;
pub mod mcp;
pub mod slicer;
pub mod win32;

use crucible::{Crucible, InvariantRule};
use dag::{DAGPlan, TaskDAG};
use slicer::Slicer;
use win32::KernelMutex;

use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

fn print_help() {
    println!(
        r#"Apex Sovereign Swarm v2 (The Void Engine) - Native Rust Systems Edition
Usage: swarm <command> [options]

Commands:
  run       --plan <path> [--repo <path>] [--workers 4]   Execute dynamic DAG plan (1-1000 bounded workers, up to 1000 tasks) with auto-subagents
  agent     --prompt <text> [--role <role>] [--target <f>] Dispatches sandboxed AST-sliced subagent
  crucible  [--timeout <sec>] [--memory <mb>] <cmd...>    Execute sandboxed process in Job Object
  slice     --file <path> [--budget <tokens>]             Slice AST interfaces (<800 tokens)
  mutex     [--name <name>] [--timeout <sec>]             Exercise Win32 Kernel Named Mutex
  mcp                                                     Run native stdio Model Context Protocol (MCP) server
  status                                                  Display host platform & engine telemetry
"#
    );
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        print_help();
        std::process::exit(0);
    }

    match args[1].as_str() {
        "run" => {
            let mut plan_path = None;
            let mut repo_path = PathBuf::from(".");
            let mut workers = 4;

            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--plan" if i + 1 < args.len() => {
                        plan_path = Some(PathBuf::from(&args[i + 1]));
                        i += 2;
                    }
                    "--repo" if i + 1 < args.len() => {
                        repo_path = PathBuf::from(&args[i + 1]);
                        i += 2;
                    }
                    "--workers" if i + 1 < args.len() => {
                        workers = args[i + 1].parse().unwrap_or(4);
                        i += 2;
                    }
                    _ => i += 1,
                }
            }

            let plan_file = match plan_path {
                Some(p) => p,
                None => {
                    eprintln!("{{\"status\": \"FAILED\", \"error\": \"Missing --plan argument\"}}");
                    std::process::exit(1);
                }
            };

            let content = match fs::read_to_string(&plan_file) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!(
                        "{{\"status\": \"FAILED\", \"error\": \"Cannot read plan file: {}\"}}",
                        e
                    );
                    std::process::exit(1);
                }
            };

            let plan: DAGPlan = match serde_json::from_str(&content) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!(
                        "{{\"status\": \"FAILED\", \"error\": \"Invalid JSON plan: {}\"}}",
                        e
                    );
                    std::process::exit(1);
                }
            };

            let dag = TaskDAG::from_nodes(plan.tasks);
            match dag.execute(&repo_path, workers) {
                Ok(report) => {
                    let json_out = serde_json::to_string_pretty(&report).unwrap();
                    println!("{}", json_out);
                    if report.status != "COMPLETED" {
                        std::process::exit(1);
                    }
                }
                Err(e) => {
                    eprintln!("{{\"status\": \"FAILED\", \"error\": \"{}\"}}", e);
                    std::process::exit(1);
                }
            }
        }

        "crucible" => {
            let mut timeout_sec = 60;
            let mut memory_mb = 2560;
            let mut cmd_start = 2;

            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--timeout" if i + 1 < args.len() => {
                        timeout_sec = args[i + 1].parse().unwrap_or(60);
                        i += 2;
                        cmd_start = i;
                    }
                    "--memory" if i + 1 < args.len() => {
                        memory_mb = args[i + 1].parse().unwrap_or(2560);
                        i += 2;
                        cmd_start = i;
                    }
                    "--" => {
                        cmd_start = i + 1;
                        break;
                    }
                    _ => {
                        cmd_start = i;
                        break;
                    }
                }
            }

            let cmd = &args[cmd_start..];
            if cmd.is_empty() {
                eprintln!(
                    "{{\"status\": \"FAILED\", \"error\": \"No command provided for crucible\"}}"
                );
                std::process::exit(1);
            }

            let invariants = vec![InvariantRule {
                rule_type: "exit_code".to_string(),
                expected_code: Some(0),
                pattern: None,
                max_ms: None,
            }];

            let res = Crucible::run_sandboxed(
                cmd,
                None,
                Duration::from_secs(timeout_sec),
                memory_mb,
                &invariants,
            );

            let json_out = serde_json::to_string_pretty(&res).unwrap();
            println!("{}", json_out);
            if !res.passed {
                std::process::exit(1);
            }
        }

        "slice" => {
            let mut file_path = None;
            let mut budget = 800;

            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--file" if i + 1 < args.len() => {
                        file_path = Some(PathBuf::from(&args[i + 1]));
                        i += 2;
                    }
                    "--budget" if i + 1 < args.len() => {
                        budget = args[i + 1].parse().unwrap_or(800);
                        i += 2;
                    }
                    _ => i += 1,
                }
            }

            let target = match file_path {
                Some(f) => f,
                None => {
                    eprintln!("{{\"error\": \"Missing --file argument\"}}");
                    std::process::exit(1);
                }
            };

            let contract = Slicer::format_contract(
                "builder-rs",
                "builder",
                "Synthesize implementation based on interface",
                &target,
                "swarm crucible -- cargo test",
                budget,
            );

            let json_out = serde_json::to_string_pretty(&contract).unwrap();
            println!("{}", json_out);
        }

        "mutex" => {
            let mut name = r"Local\AgySwarmGitMutex".to_string();
            let mut timeout_sec = 10;

            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--name" if i + 1 < args.len() => {
                        name = args[i + 1].clone();
                        i += 2;
                    }
                    "--timeout" if i + 1 < args.len() => {
                        timeout_sec = args[i + 1].parse().unwrap_or(10);
                        i += 2;
                    }
                    _ => i += 1,
                }
            }

            match KernelMutex::acquire(&name, Duration::from_secs(timeout_sec)) {
                Ok(_lock) => {
                    println!(
                        "{{\"success\": true, \"mutex\": \"{}\", \"acquired\": true}}",
                        name
                    );
                }
                Err(e) => {
                    eprintln!(
                        "{{\"success\": false, \"mutex\": \"{}\", \"error\": \"{}\"}}",
                        name, e
                    );
                    std::process::exit(1);
                }
            }
        }

        "agent" => {
            let mut role = "scout".to_string();
            let mut prompt = String::new();
            let mut target_file: Option<PathBuf> = None;
            let mut model = "gemini-3.8-flash-low".to_string();
            let mut timeout_sec = 180;

            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--role" if i + 1 < args.len() => {
                        role = args[i + 1].clone();
                        i += 2;
                    }
                    "--prompt" if i + 1 < args.len() => {
                        prompt = args[i + 1].clone();
                        i += 2;
                    }
                    "--target" if i + 1 < args.len() => {
                        target_file = Some(PathBuf::from(&args[i + 1]));
                        i += 2;
                    }
                    "--model" if i + 1 < args.len() => {
                        model = args[i + 1].clone();
                        i += 2;
                    }
                    "--timeout" if i + 1 < args.len() => {
                        timeout_sec = args[i + 1].parse().unwrap_or(180);
                        i += 2;
                    }
                    _ => i += 1,
                }
            }

            if prompt.is_empty() {
                eprintln!("{{\"status\": \"FAILED\", \"error\": \"Missing --prompt argument\"}}");
                std::process::exit(1);
            }

            let agy_cmd =
                dag::agent_command("worker-01", &role, &prompt, target_file.as_deref(), &model);

            let res = Crucible::run_sandboxed(
                &agy_cmd,
                None,
                Duration::from_secs(timeout_sec),
                2560,
                &[],
            );

            let json_out = serde_json::to_string_pretty(&res).unwrap();
            println!("{}", json_out);
            if !res.passed {
                std::process::exit(1);
            }
        }

        "mcp" => {
            mcp::run_mcp_server();
        }

        "status" => {
            println!(
                r#"{{
  "engine": "Apex Sovereign Swarm v2 (The Void Engine)",
  "language": "Rust 2021",
  "target": "Windows 11 x86_64",
  "capabilities": [
    "Win32 Kernel Named Mutex (zero sharing violation)",
    "Win32 Job Object Sandbox (zero zombie processes)",
    "Autonomous Subagent Dispatch (Sandboxed agy CLI Bridge)",
    "NTSTATUS Crash Taxonomy (0xC0000005, 0xC0000409, 0xC0000374, 0xC0000142)",
    "Polyglot AST Interface Slicing (<800 token contracts)",
    "Kahn's Topological Validation + Reactive Bounded Worker-Pool Scheduling (1-1000 subagents)",
    "Zero-Wait In-Degree Anti-Deadlock Dispatch (Mutex+Condvar ready queue, peak-concurrency telemetry)",
    "Native Model Context Protocol server (stdio, JSON-RPC 2.0)"
  ]
}}"#
            );
        }

        cmd => {
            eprintln!("Unknown command: {}", cmd);
            print_help();
            std::process::exit(1);
        }
    }
}
