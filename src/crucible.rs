// language: Rust, file: src/crucible.rs, target: Windows 11
use crate::win32::{decode_ntstatus, JobSandbox};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Serialize, Deserialize)]
pub struct InvariantRule {
    pub rule_type: String, // "exit_code", "stdout_contains", "stderr_absent", "max_duration_ms"
    #[serde(default)]
    pub expected_code: Option<i32>,
    #[serde(default)]
    pub pattern: Option<String>,
    #[serde(default)]
    pub max_ms: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CrashDiagnosis {
    pub symbol: String,
    pub description: String,
    pub hex_code: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CrucibleResult {
    pub status: String,
    pub passed: bool,
    pub exit_code: i32,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub crashed: bool,
    pub crash_diagnosis: Option<CrashDiagnosis>,
    pub failed_invariants: Vec<String>,
    pub stdout: String,
    pub stderr: String,
}

pub struct Crucible;

impl Crucible {
    pub fn run_sandboxed(
        cmd: &[String],
        cwd: Option<&Path>,
        timeout: Duration,
        memory_limit_mb: usize,
        invariants: &[InvariantRule],
    ) -> CrucibleResult {
        if cmd.is_empty() {
            return CrucibleResult {
                status: "FAILED".to_string(),
                passed: false,
                exit_code: -1,
                timed_out: false,
                duration_ms: 0,
                crashed: false,
                crash_diagnosis: None,
                failed_invariants: vec!["Empty command provided".to_string()],
                stdout: String::new(),
                stderr: String::new(),
            };
        }

        let sandbox = match JobSandbox::new(memory_limit_mb) {
            Ok(s) => s,
            Err(e) => {
                return CrucibleResult {
                    status: "FAILED".to_string(),
                    passed: false,
                    exit_code: -1,
                    timed_out: false,
                    duration_ms: 0,
                    crashed: false,
                    crash_diagnosis: None,
                    failed_invariants: vec![format!(
                        "Failed to initialize Win32 Job Object: {}",
                        e
                    )],
                    stdout: String::new(),
                    stderr: String::new(),
                };
            }
        };

        let start_time = Instant::now();

        let mut process = Command::new(&cmd[0]);
        if cmd.len() > 1 {
            process.args(&cmd[1..]);
        }
        if let Some(dir) = cwd {
            process.current_dir(dir);
        }

        process.stdout(Stdio::piped());
        process.stderr(Stdio::piped());

        let mut child = match process.spawn() {
            Ok(c) => c,
            Err(e) => {
                return CrucibleResult {
                    status: "FAILED".to_string(),
                    passed: false,
                    exit_code: -1,
                    timed_out: false,
                    duration_ms: 0,
                    crashed: false,
                    crash_diagnosis: None,
                    failed_invariants: vec![format!("Failed to spawn process: {}", e)],
                    stdout: String::new(),
                    stderr: String::new(),
                };
            }
        };

        // Assign child handle to Win32 Job Object
        let _ = sandbox.assign_child(&child);

        let mut stdout_handle = child.stdout.take();
        let mut stderr_handle = child.stderr.take();

        let stdout_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(stream) = stdout_handle.as_mut() {
                let _ = stream.read_to_end(&mut buf);
            }
            buf
        });

        let stderr_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(stream) = stderr_handle.as_mut() {
                let _ = stream.read_to_end(&mut buf);
            }
            buf
        });

        let mut timed_out = false;
        let wait_start = Instant::now();

        loop {
            match child.try_wait() {
                Ok(Some(_status)) => break,
                Ok(None) => {
                    if wait_start.elapsed() > timeout {
                        timed_out = true;
                        sandbox.terminate(1);
                        let _ = child.kill();
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => {
                    break;
                }
            }
        }

        let duration_ms = start_time.elapsed().as_millis() as u64;

        let exit_code = match child.wait() {
            Ok(status) => status.code().unwrap_or(-1),
            Err(_) => -1,
        };

        let stdout_bytes = stdout_thread.join().unwrap_or_default();
        let stderr_bytes = stderr_thread.join().unwrap_or_default();

        let stdout = String::from_utf8_lossy(&stdout_bytes).to_string();
        let stderr = String::from_utf8_lossy(&stderr_bytes).to_string();

        let raw_u32 = exit_code as u32;
        let (crashed, crash_diagnosis) = match decode_ntstatus(raw_u32) {
            Some((sym, desc)) => (
                true,
                Some(CrashDiagnosis {
                    symbol: sym.to_string(),
                    description: desc.to_string(),
                    hex_code: format!("0x{:08X}", raw_u32),
                }),
            ),
            None => (false, None),
        };

        let mut failed_invariants = Vec::new();
        for inv in invariants {
            match inv.rule_type.as_str() {
                "exit_code" => {
                    let expected = inv.expected_code.unwrap_or(0);
                    if exit_code != expected {
                        failed_invariants
                            .push(format!("Exit code {} != expected {}", exit_code, expected));
                    }
                }
                "stdout_contains" => {
                    if let Some(ref p) = inv.pattern {
                        if !stdout.contains(p) {
                            failed_invariants
                                .push(format!("stdout missing expected substring '{}'", p));
                        }
                    }
                }
                "stderr_absent" => {
                    if let Some(ref p) = inv.pattern {
                        if stderr.contains(p) {
                            failed_invariants
                                .push(format!("stderr contains forbidden substring '{}'", p));
                        }
                    }
                }
                "max_duration_ms" => {
                    let max_d = inv.max_ms.unwrap_or(30000);
                    if duration_ms > max_d {
                        failed_invariants.push(format!(
                            "Duration {}ms exceeded max limit {}ms",
                            duration_ms, max_d
                        ));
                    }
                }
                _ => {}
            }
        }

        let passed = exit_code == 0 && !timed_out && !crashed && failed_invariants.is_empty();

        CrucibleResult {
            status: if passed { "PASSED" } else { "FAILED" }.to_string(),
            passed,
            exit_code,
            timed_out,
            duration_ms,
            crashed,
            crash_diagnosis,
            failed_invariants,
            stdout: stdout.trim().to_string(),
            stderr: stderr.trim().to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(cmd: &[&str], timeout: Duration, invariants: &[InvariantRule]) -> CrucibleResult {
        let cmd: Vec<String> = cmd.iter().map(|s| s.to_string()).collect();
        Crucible::run_sandboxed(&cmd, None, timeout, 512, invariants)
    }

    #[test]
    fn exit_codes_and_output_are_captured() {
        let ok = run(
            &["cmd.exe", "/c", "echo crucible-ok"],
            Duration::from_secs(30),
            &[],
        );
        assert!(ok.passed, "{:?}", ok.failed_invariants);
        assert_eq!(ok.stdout, "crucible-ok");

        let failed = run(&["cmd.exe", "/c", "exit 7"], Duration::from_secs(30), &[]);
        assert!(!failed.passed);
        assert_eq!(failed.exit_code, 7);
        assert!(!failed.crashed && !failed.timed_out);
    }

    #[test]
    fn a_timeout_terminates_the_whole_job() {
        let started = Instant::now();
        let slow = run(
            &["cmd.exe", "/c", "ping -n 30 127.0.0.1 >nul"],
            Duration::from_secs(1),
            &[],
        );
        assert!(slow.timed_out);
        assert!(!slow.passed);
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn invariant_failures_fail_the_run() {
        let rules = [InvariantRule {
            rule_type: "stdout_contains".to_string(),
            expected_code: None,
            pattern: Some("goodbye".to_string()),
            max_ms: None,
        }];
        let res = run(
            &["cmd.exe", "/c", "echo hello"],
            Duration::from_secs(30),
            &rules,
        );
        assert_eq!(res.exit_code, 0);
        assert!(!res.passed);
        assert_eq!(
            res.failed_invariants,
            ["stdout missing expected substring 'goodbye'"]
        );
    }

    #[test]
    fn empty_and_missing_commands_fail_cleanly() {
        assert!(!Crucible::run_sandboxed(&[], None, Duration::from_secs(1), 64, &[]).passed);
        let missing = run(
            &["swarm-test-no-such-binary.exe"],
            Duration::from_secs(5),
            &[],
        );
        assert!(!missing.passed);
        assert!(missing.failed_invariants[0].starts_with("Failed to spawn process"));
    }
}
