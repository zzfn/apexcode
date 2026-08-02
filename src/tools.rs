use crate::model::{ApiFunction, ApiTool};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;
use tokio::time::timeout;

const MAX_FILE_BYTES: u64 = 1_048_576;
const MAX_TOOL_OUTPUT_BYTES: usize = 32_768;
const MAX_LIST_ENTRIES: usize = 500;
const DEFAULT_COMMAND_TIMEOUT_SECS: u64 = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolRisk {
    ReadOnly,
    Mutating,
}

#[derive(Debug, Clone)]
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub risk: ToolRisk,
    pub parameters: Value,
}

#[derive(Debug, Clone)]
pub struct ToolRegistry {
    workspace: PathBuf,
    specs: Vec<ToolSpec>,
}

impl ToolRegistry {
    pub fn new(workspace: impl AsRef<Path>, enable_shell: bool) -> Result<Self> {
        let workspace = std::fs::canonicalize(workspace.as_ref()).with_context(|| {
            format!("workspace does not exist: {}", workspace.as_ref().display())
        })?;
        if !workspace.is_dir() {
            bail!("workspace is not a directory: {}", workspace.display());
        }
        let mut specs = vec![
            ToolSpec {
                name: "list_dir",
                description: "List files and directories under a workspace-relative path.",
                risk: ToolRisk::ReadOnly,
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Relative directory path; use . for the workspace root." }
                    },
                    "required": ["path"],
                    "additionalProperties": false
                }),
            },
            ToolSpec {
                name: "read_file",
                description: "Read a UTF-8 text file under the workspace.",
                risk: ToolRisk::ReadOnly,
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Workspace-relative file path." }
                    },
                    "required": ["path"],
                    "additionalProperties": false
                }),
            },
            ToolSpec {
                name: "write_file",
                description: "Create or replace a UTF-8 text file under the workspace.",
                risk: ToolRisk::Mutating,
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Workspace-relative file path." },
                        "content": { "type": "string", "description": "Complete file contents." }
                    },
                    "required": ["path", "content"],
                    "additionalProperties": false
                }),
            },
            ToolSpec {
                name: "apply_patch",
                description: "Apply one exact old_text to new_text replacement in a workspace file. The old text must match exactly once unless replace_all is true.",
                risk: ToolRisk::Mutating,
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Workspace-relative file path." },
                        "old_text": { "type": "string", "description": "Exact existing text to replace." },
                        "new_text": { "type": "string", "description": "Replacement text." },
                        "replace_all": { "type": "boolean", "description": "Replace every exact match instead of requiring one match." }
                    },
                    "required": ["path", "old_text", "new_text"],
                    "additionalProperties": false
                }),
            },
            ToolSpec {
                name: "search",
                description: "Search workspace text with ripgrep and return matching file, line, column, and text.",
                risk: ToolRisk::ReadOnly,
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "pattern": { "type": "string", "description": "Text or regular expression to search for." },
                        "path": { "type": "string", "description": "Optional workspace-relative file or directory; defaults to ." },
                        "max_results": { "type": "integer", "minimum": 1, "maximum": 500, "description": "Maximum matches per file; defaults to 100." }
                    },
                    "required": ["pattern"],
                    "additionalProperties": false
                }),
            },
            ToolSpec {
                name: "git_status",
                description: "Show the workspace Git branch and short working-tree status.",
                risk: ToolRisk::ReadOnly,
                parameters: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
            },
            ToolSpec {
                name: "git_diff",
                description: "Show the unstaged Git diff for the workspace or one workspace-relative file.",
                risk: ToolRisk::ReadOnly,
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Optional workspace-relative file path." }
                    },
                    "additionalProperties": false
                }),
            },
        ];
        if enable_shell {
            specs.push(ToolSpec {
                name: "execute",
                description: "Run a shell command with the workspace as its current directory.",
                risk: ToolRisk::Mutating,
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "Shell command to run." },
                        "timeout_seconds": { "type": "integer", "minimum": 1, "maximum": 120 }
                    },
                    "required": ["command"],
                    "additionalProperties": false
                }),
            });
        }
        Ok(Self { workspace, specs })
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn specs(&self) -> &[ToolSpec] {
        &self.specs
    }

    pub fn api_tools(&self) -> Vec<ApiTool> {
        self.specs
            .iter()
            .map(|spec| ApiTool {
                tool_type: "function",
                function: ApiFunction {
                    name: spec.name.to_string(),
                    description: spec.description.to_string(),
                    parameters: spec.parameters.clone(),
                },
            })
            .collect()
    }

    pub fn risk(&self, name: &str) -> Option<ToolRisk> {
        self.specs
            .iter()
            .find(|spec| spec.name == name)
            .map(|spec| spec.risk)
    }

    pub async fn execute(&self, name: &str, arguments: &str) -> Result<String> {
        if matches!(name, "execute" | "search" | "git_status" | "git_diff") {
            let args: Value = serde_json::from_str(arguments)
                .with_context(|| format!("tool `{name}` arguments are not valid JSON"))?;
            return match name {
                "execute" => self.execute_command(&args).await,
                "search" => self.search(&args).await,
                "git_status" => self.git_status().await,
                "git_diff" => self.git_diff(&args).await,
                _ => unreachable!(),
            };
        }

        let registry = self.clone();
        let name = name.to_string();
        let arguments = arguments.to_string();
        tokio::task::spawn_blocking(move || registry.execute_sync(&name, &arguments))
            .await
            .context("blocking tool task failed")?
    }

    fn execute_sync(&self, name: &str, arguments: &str) -> Result<String> {
        let args: Value = serde_json::from_str(arguments)
            .with_context(|| format!("tool `{name}` arguments are not valid JSON"))?;
        match name {
            "list_dir" => self.list_dir(&args),
            "read_file" => self.read_file(&args),
            "write_file" => self.write_file(&args),
            "apply_patch" => self.apply_patch(&args),
            _ => bail!("unknown tool: {name}"),
        }
    }

    fn required_string<'a>(&self, args: &'a Value, key: &str) -> Result<&'a str> {
        args.get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .with_context(|| format!("missing string argument `{key}`"))
    }

    fn resolve_existing(&self, raw_path: &str) -> Result<PathBuf> {
        let path = Path::new(raw_path);
        if path.is_absolute() {
            bail!("absolute paths are not allowed: {raw_path}");
        }
        let resolved = std::fs::canonicalize(self.workspace.join(path))
            .with_context(|| format!("path does not exist: {raw_path}"))?;
        self.ensure_inside(&resolved)?;
        Ok(resolved)
    }

    fn resolve_for_write(&self, raw_path: &str) -> Result<PathBuf> {
        let path = Path::new(raw_path);
        if path.is_absolute() {
            bail!("absolute paths are not allowed: {raw_path}");
        }
        let candidate = self.workspace.join(path);
        let parent = candidate
            .parent()
            .context("write path has no parent directory")?;
        let canonical_parent = std::fs::canonicalize(parent)
            .with_context(|| format!("parent directory does not exist: {}", parent.display()))?;
        self.ensure_inside(&canonical_parent)?;
        let target = canonical_parent.join(
            candidate
                .file_name()
                .context("write path has no file name")?,
        );
        if let Ok(metadata) = std::fs::symlink_metadata(&target) {
            if metadata.file_type().is_symlink() {
                bail!("writing through symlinks is not allowed: {raw_path}");
            }
            self.ensure_inside(&std::fs::canonicalize(&target)?)?;
        }
        Ok(target)
    }

    fn ensure_inside(&self, path: &Path) -> Result<()> {
        if !path.starts_with(&self.workspace) {
            bail!("path escapes workspace: {}", path.display());
        }
        Ok(())
    }

    fn list_dir(&self, args: &Value) -> Result<String> {
        let raw_path = self.required_string(args, "path")?;
        let path = self.resolve_existing(raw_path)?;
        if !path.is_dir() {
            bail!("not a directory: {raw_path}");
        }
        let mut entries = std::fs::read_dir(&path)
            .with_context(|| format!("failed to list directory: {raw_path}"))?
            .collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        let truncated = entries.len() > MAX_LIST_ENTRIES;
        entries.truncate(MAX_LIST_ENTRIES);
        let mut output = entries
            .into_iter()
            .map(|entry| {
                let suffix = entry
                    .file_type()
                    .map(|kind| if kind.is_dir() { "/" } else { "" })
                    .unwrap_or("");
                format!("{}{suffix}", entry.file_name().to_string_lossy())
            })
            .collect::<Vec<_>>()
            .join("\n");
        if truncated {
            output.push_str("\n[output truncated]");
        }
        Ok(output)
    }

    fn read_file(&self, args: &Value) -> Result<String> {
        let raw_path = self.required_string(args, "path")?;
        let path = self.resolve_existing(raw_path)?;
        if !path.is_file() {
            bail!("not a file: {raw_path}");
        }
        let metadata = std::fs::metadata(&path)?;
        if metadata.len() > MAX_FILE_BYTES {
            bail!("file is larger than {} bytes: {raw_path}", MAX_FILE_BYTES);
        }
        let bytes = std::fs::read(&path)?;
        let content = String::from_utf8(bytes).context("file is not valid UTF-8")?;
        Ok(truncate_output(content))
    }

    fn write_file(&self, args: &Value) -> Result<String> {
        let raw_path = self.required_string(args, "path")?;
        let content = self.required_string(args, "content")?;
        if content.len() as u64 > MAX_FILE_BYTES {
            bail!("content is larger than {} bytes", MAX_FILE_BYTES);
        }
        let path = self.resolve_for_write(raw_path)?;
        std::fs::write(&path, content).with_context(|| format!("failed to write: {raw_path}"))?;
        Ok(format!("wrote {} bytes to {raw_path}", content.len()))
    }

    fn apply_patch(&self, args: &Value) -> Result<String> {
        let raw_path = self.required_string(args, "path")?;
        let old_text = args
            .get("old_text")
            .and_then(Value::as_str)
            .context("missing string argument `old_text`")?;
        let new_text = args
            .get("new_text")
            .and_then(Value::as_str)
            .context("missing string argument `new_text`")?;
        if old_text.is_empty() {
            bail!("old_text cannot be empty");
        }
        let replace_all = args
            .get("replace_all")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let path = self.resolve_existing(raw_path)?;
        if !path.is_file() {
            bail!("not a file: {raw_path}");
        }
        let metadata = std::fs::metadata(&path)?;
        if metadata.len() > MAX_FILE_BYTES {
            bail!("file is larger than {} bytes: {raw_path}", MAX_FILE_BYTES);
        }
        let original = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read UTF-8 file: {raw_path}"))?;
        let matches = original.matches(old_text).count();
        if matches == 0 {
            bail!("old_text was not found in {raw_path}");
        }
        if matches > 1 && !replace_all {
            bail!(
                "old_text matched {matches} locations in {raw_path}; provide more context or set replace_all"
            );
        }
        let updated = if replace_all {
            original.replace(old_text, new_text)
        } else {
            original.replacen(old_text, new_text, 1)
        };
        if updated.len() as u64 > MAX_FILE_BYTES {
            bail!("updated content is larger than {} bytes", MAX_FILE_BYTES);
        }
        std::fs::write(&path, updated).with_context(|| format!("failed to write: {raw_path}"))?;
        Ok(format!("applied {matches} replacement to {raw_path}"))
    }

    async fn search(&self, args: &Value) -> Result<String> {
        let pattern = self.required_string(args, "pattern")?;
        let raw_path = args.get("path").and_then(Value::as_str).unwrap_or(".");
        let search_path = self.resolve_existing(raw_path)?;
        let relative_path = search_path
            .strip_prefix(&self.workspace)
            .ok()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let max_results = args
            .get("max_results")
            .and_then(Value::as_u64)
            .unwrap_or(100)
            .clamp(1, 500);

        let mut command = Command::new("rg");
        command
            .args([
                "--line-number",
                "--column",
                "--color",
                "never",
                "--no-heading",
                "--max-count",
            ])
            .arg(max_results.to_string())
            .arg("--")
            .arg(pattern)
            .arg(relative_path);
        let output = self.run_command(&mut command, "search").await?;
        if output.status.code() == Some(1) {
            return Ok("no matches".to_string());
        }
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("search failed: {}", stderr.trim());
        }
        Ok(truncate_output(
            String::from_utf8_lossy(&output.stdout).into_owned(),
        ))
    }

    async fn git_status(&self) -> Result<String> {
        let mut command = Command::new("git");
        command.args(["status", "--short", "--branch"]);
        let output = self.run_command(&mut command, "git status").await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("git status failed: {}", stderr.trim());
        }
        let status = String::from_utf8_lossy(&output.stdout).into_owned();
        if status.trim().is_empty() {
            Ok("working tree is clean".to_string())
        } else {
            Ok(truncate_output(status))
        }
    }

    async fn git_diff(&self, args: &Value) -> Result<String> {
        let mut command = Command::new("git");
        command.args(["diff", "--no-ext-diff", "--"]);
        if let Some(raw_path) = args
            .get("path")
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty())
        {
            let path = self.resolve_existing(raw_path)?;
            let relative_path = path
                .strip_prefix(&self.workspace)
                .ok()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            command.arg(relative_path);
        }
        let output = self.run_command(&mut command, "git diff").await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("git diff failed: {}", stderr.trim());
        }
        let diff = String::from_utf8_lossy(&output.stdout).into_owned();
        if diff.trim().is_empty() {
            Ok("working tree diff is empty".to_string())
        } else {
            Ok(truncate_output(diff))
        }
    }

    async fn run_command(
        &self,
        command: &mut Command,
        label: &str,
    ) -> Result<std::process::Output> {
        timeout(
            Duration::from_secs(DEFAULT_COMMAND_TIMEOUT_SECS),
            command
                .current_dir(&self.workspace)
                .kill_on_drop(true)
                .output(),
        )
        .await
        .with_context(|| format!("{label} timed out"))?
        .with_context(|| format!("failed to start {label}"))
    }

    async fn execute_command(&self, args: &Value) -> Result<String> {
        let command = self.required_string(args, "command")?;
        let timeout_secs = args
            .get("timeout_seconds")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_COMMAND_TIMEOUT_SECS)
            .clamp(1, DEFAULT_COMMAND_TIMEOUT_SECS);
        let result = timeout(
            Duration::from_secs(timeout_secs),
            Command::new("sh")
                .arg("-c")
                .arg(command)
                .current_dir(&self.workspace)
                .kill_on_drop(true)
                .output(),
        )
        .await;
        let output = match result {
            Ok(output) => output.context("failed to start shell command")?,
            Err(_) => bail!("command timed out after {timeout_secs} seconds"),
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let status = output
            .status
            .code()
            .map_or_else(|| "signal".to_string(), |code| code.to_string());
        Ok(truncate_output(format!(
            "exit_code: {status}\nstdout:\n{stdout}\nstderr:\n{stderr}"
        )))
    }
}

fn truncate_output(mut output: String) -> String {
    if output.len() <= MAX_TOOL_OUTPUT_BYTES {
        return output;
    }
    let mut end = MAX_TOOL_OUTPUT_BYTES;
    while !output.is_char_boundary(end) {
        end -= 1;
    }
    output.truncate(end);
    output.push_str("\n[output truncated]");
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn rejects_paths_outside_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let registry = ToolRegistry::new(dir.path(), false).unwrap();
        let result = registry.resolve_existing("../outside");
        assert!(result.is_err());
    }

    #[test]
    fn reads_and_writes_workspace_files() {
        let dir = tempfile::tempdir().unwrap();
        let registry = ToolRegistry::new(dir.path(), false).unwrap();
        let output = futures_free_write(&registry, r#"{"path":"hello.txt","content":"hello"}"#);
        assert!(output.is_ok());
        assert_eq!(
            fs::read_to_string(dir.path().join("hello.txt")).unwrap(),
            "hello"
        );
    }

    #[test]
    fn apply_patch_replaces_one_exact_match() {
        let dir = tempfile::tempdir().unwrap();
        let registry = ToolRegistry::new(dir.path(), false).unwrap();
        fs::write(dir.path().join("hello.txt"), "before\nafter\n").unwrap();

        let result = registry
            .apply_patch(&json!({
                "path": "hello.txt",
                "old_text": "before",
                "new_text": "updated"
            }))
            .unwrap();

        assert_eq!(result, "applied 1 replacement to hello.txt");
        assert_eq!(
            fs::read_to_string(dir.path().join("hello.txt")).unwrap(),
            "updated\nafter\n"
        );
    }

    #[test]
    fn apply_patch_rejects_ambiguous_match_without_replace_all() {
        let dir = tempfile::tempdir().unwrap();
        let registry = ToolRegistry::new(dir.path(), false).unwrap();
        fs::write(dir.path().join("hello.txt"), "same\nsame\n").unwrap();

        let result = registry.apply_patch(&json!({
            "path": "hello.txt",
            "old_text": "same",
            "new_text": "changed"
        }));

        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("matched 2 locations")
        );
    }

    #[tokio::test]
    async fn search_tool_returns_workspace_matches() {
        let has_rg = std::process::Command::new("rg")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !has_rg {
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("sample.txt"), "needle here\n").unwrap();
        let registry = ToolRegistry::new(dir.path(), false).unwrap();
        let result = registry
            .execute("search", r#"{"pattern":"needle","path":"."}"#)
            .await
            .unwrap();

        assert!(result.contains("sample.txt:1:1:needle here"));
    }

    fn futures_free_write(registry: &ToolRegistry, args: &str) -> Result<String> {
        let value: Value = serde_json::from_str(args)?;
        let raw_path = registry.required_string(&value, "path")?;
        let content = registry.required_string(&value, "content")?;
        let path = registry.resolve_for_write(raw_path)?;
        fs::write(path, content)?;
        Ok("ok".to_string())
    }

    #[test]
    fn truncation_preserves_utf8() {
        let output = truncate_output("界".repeat(MAX_TOOL_OUTPUT_BYTES));
        assert!(output.is_char_boundary(output.len()));
        assert!(output.ends_with("[output truncated]"));
    }
}
