// language: Rust, file: src/slicer.rs, target: Windows 11
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

#[derive(Debug, Serialize, Deserialize)]
pub struct SlicedContract {
    pub worker_id: String,
    pub role: String,
    pub task: String,
    pub target_file: String,
    pub verification_command: String,
    pub estimated_tokens: usize,
    pub interfaces: String,
}

pub struct Slicer;

impl Slicer {
    pub fn estimate_tokens(text: &str) -> usize {
        std::cmp::max(1, text.len() / 4)
    }

    /// Longest prefix of `text` that fits in `max_bytes` without splitting a
    /// UTF-8 character; byte-slicing mid-character panics, and with
    /// `panic = "abort"` that would take the whole MCP server down.
    pub fn truncate_to_boundary(text: &str, max_bytes: usize) -> &str {
        if text.len() <= max_bytes {
            return text;
        }
        let mut end = max_bytes;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        &text[..end]
    }

    pub fn slice_python_text(content: &str) -> String {
        let mut out = Vec::new();
        let lines: Vec<&str> = content.lines().collect();
        let mut i = 0;

        while i < lines.len() {
            let line = lines[i];
            let trimmed = line.trim();

            if trimmed.starts_with('#') || trimmed.is_empty() {
                out.push(line.to_string());
                i += 1;
                continue;
            }

            if trimmed.starts_with("import ") || trimmed.starts_with("from ") {
                out.push(line.to_string());
                i += 1;
                continue;
            }

            if trimmed.starts_with("class ") {
                out.push(line.to_string());
                i += 1;
                continue;
            }

            if trimmed.starts_with('@') {
                out.push(line.to_string());
                i += 1;
                continue;
            }

            if trimmed.starts_with("def ") || trimmed.starts_with("async def ") {
                // Collect full signature across multi-line if needed
                let mut sig = line.to_string();
                while !sig.trim_end().ends_with(':') && i + 1 < lines.len() {
                    i += 1;
                    sig.push('\n');
                    sig.push_str(lines[i]);
                }
                out.push(sig);
                // Indent ellipsis based on def indentation
                let indent_len = line.len() - line.trim_start().len() + 4;
                let indent = " ".repeat(indent_len);
                out.push(format!("{}...", indent));
                i += 1;

                // Skip body lines until same or lower indentation
                let base_indent = line.len() - line.trim_start().len();
                while i < lines.len() {
                    let next_line = lines[i];
                    let next_trimmed = next_line.trim();
                    if next_trimmed.is_empty() {
                        i += 1;
                        continue;
                    }
                    let next_indent = next_line.len() - next_line.trim_start().len();
                    if next_indent > base_indent {
                        i += 1;
                    } else {
                        break;
                    }
                }
                continue;
            }

            i += 1;
        }

        out.join("\n")
    }

    pub fn slice_cpp_text(content: &str) -> String {
        let mut out = Vec::new();
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with("//") {
                continue;
            }
            if trimmed.starts_with("#include")
                || trimmed.starts_with("typedef")
                || trimmed.starts_with("using")
                || trimmed.starts_with("struct")
                || trimmed.starts_with("class")
                || (trimmed.contains('(') && trimmed.ends_with(';'))
            {
                out.push(trimmed.to_string());
            }
        }
        out.join("\n")
    }

    pub fn slice_file(path: &Path) -> Result<String, String> {
        let content = fs::read_to_string(path).map_err(|e| e.to_string())?;
        let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
        match ext {
            "py" => Ok(Self::slice_python_text(&content)),
            "c" | "cpp" | "h" | "hpp" => Ok(Self::slice_cpp_text(&content)),
            _ => {
                let lines: Vec<&str> = content.lines().take(40).collect();
                Ok(lines.join("\n"))
            }
        }
    }

    pub fn format_contract(
        worker_id: &str,
        role: &str,
        task: &str,
        target_file: &Path,
        verification_command: &str,
        budget_tokens: usize,
    ) -> SlicedContract {
        let sliced = Self::slice_file(target_file).unwrap_or_else(|e| format!("# [Error: {}]", e));

        let max_chars = budget_tokens.saturating_sub(150) * 4;
        let final_interfaces = if sliced.len() > max_chars {
            let mut truncated = Self::truncate_to_boundary(&sliced, max_chars).to_string();
            truncated.push_str("\n... [truncated to maintain token budget]");
            truncated
        } else {
            sliced
        };

        let est_tokens = Self::estimate_tokens(&final_interfaces) + 100;

        SlicedContract {
            worker_id: worker_id.to_string(),
            role: role.to_string(),
            task: task.to_string(),
            target_file: target_file.display().to_string(),
            verification_command: verification_command.to_string(),
            estimated_tokens: est_tokens,
            interfaces: final_interfaces,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_never_splits_a_character() {
        // "é" is two bytes; a three-byte cut would land inside the second one.
        assert_eq!(Slicer::truncate_to_boundary("aéé", 2), "a");
        assert_eq!(Slicer::truncate_to_boundary("aéé", 3), "aé");
        assert_eq!(Slicer::truncate_to_boundary("aéé", 99), "aéé");
        assert_eq!(Slicer::truncate_to_boundary("🦀", 3), "");
    }

    #[test]
    fn contract_budget_cut_is_safe_on_multibyte_source() {
        let dir = std::env::temp_dir().join(format!("swarm-slicer-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("notes.rs");
        // Multibyte text from the first byte guarantees the old byte-index
        // slice would have split a character at this budget.
        fs::write(&file, "// ".to_string() + &"é".repeat(400)).unwrap();
        let contract = Slicer::format_contract("w", "scout", "t", &file, "cmd", 160);
        assert!(contract
            .interfaces
            .ends_with("[truncated to maintain token budget]"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn python_slice_keeps_signatures_and_drops_bodies() {
        let source = "import os\n\nclass Pool:\n    @staticmethod\n    def make(size,\n             name):\n        x = size\n        return x\n\nasync def run():\n    await thing()\n";
        let sliced = Slicer::slice_python_text(source);
        assert!(sliced.contains("import os"));
        assert!(sliced.contains("class Pool:"));
        assert!(sliced.contains("@staticmethod"));
        assert!(sliced.contains("def make(size,\n             name):\n        ..."));
        assert!(sliced.contains("async def run():\n    ..."));
        assert!(!sliced.contains("return x"));
        assert!(!sliced.contains("await thing()"));
    }

    #[test]
    fn cpp_slice_keeps_declarations_only() {
        let source = "#include <vector>\n// comment\nstruct Job;\nint run(Job* j);\nint run(Job* j) {\n  return 0;\n}\n";
        let sliced = Slicer::slice_cpp_text(source);
        assert_eq!(sliced, "#include <vector>\nstruct Job;\nint run(Job* j);");
    }
}
