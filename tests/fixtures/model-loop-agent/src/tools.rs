use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use oi_kit_agent::operation::Emitter;
use oi_kit_agent::tool::ToolProvider;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ContentBlock, ErrorData, JsonObject, Tool,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinalReport {
    pub summary: String,
    pub passed: bool,
}

#[derive(Clone)]
pub struct WorkspaceTools {
    workspace: PathBuf,
    report: Arc<Mutex<Option<FinalReport>>>,
}

impl WorkspaceTools {
    pub fn new(workspace: PathBuf, report: Arc<Mutex<Option<FinalReport>>>) -> Self {
        Self { workspace, report }
    }

    fn resolve_relative(&self, raw: &str) -> Result<PathBuf, ErrorData> {
        let candidate = Path::new(raw);
        if candidate.is_absolute() {
            return Err(ErrorData::invalid_params(
                format!("path must be relative to workspace: {raw}"),
                None,
            ));
        }
        let mut rel = PathBuf::new();
        for comp in candidate.components() {
            match comp {
                Component::Normal(seg) => rel.push(seg),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(ErrorData::invalid_params(
                        format!("path must not escape workspace: {raw}"),
                        None,
                    ));
                }
            }
        }
        if rel.as_os_str().is_empty() {
            return Err(ErrorData::invalid_params("path must not be empty", None));
        }
        Ok(self.workspace.join(rel))
    }

    fn tool_read_file(&self, args: Option<JsonObject>) -> Result<CallToolResult, ErrorData> {
        let map = args.unwrap_or_default();
        let path = map
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| ErrorData::invalid_params("read_file requires string 'path'", None))?;
        let full = self.resolve_relative(path)?;
        let content = fs::read_to_string(&full).map_err(|e| {
            ErrorData::invalid_params(format!("reading {}: {e}", full.display()), None)
        })?;
        Ok(CallToolResult::success(vec![ContentBlock::text(content)]))
    }

    fn tool_edit_file(&self, args: Option<JsonObject>) -> Result<CallToolResult, ErrorData> {
        let map = args.unwrap_or_default();
        let path = map
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| ErrorData::invalid_params("edit_file requires string 'path'", None))?;
        let new_text = map.get("new_text").and_then(Value::as_str).ok_or_else(|| {
            ErrorData::invalid_params("edit_file requires string 'new_text'", None)
        })?;
        let old_text = map
            .get("old_text")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());

        let full = self.resolve_relative(path)?;
        let final_content = if let Some(needle) = old_text {
            let existing = fs::read_to_string(&full).map_err(|e| {
                ErrorData::invalid_params(format!("reading {}: {e}", full.display()), None)
            })?;
            let Some(pos) = existing.find(needle) else {
                return Err(ErrorData::invalid_params(
                    format!("old_text not found in {path}"),
                    None,
                ));
            };
            let mut updated = String::with_capacity(existing.len() + new_text.len());
            updated.push_str(&existing[..pos]);
            updated.push_str(new_text);
            updated.push_str(&existing[pos + needle.len()..]);
            updated
        } else {
            new_text.to_owned()
        };

        if let Some(parent) = full.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| {
                ErrorData::internal_error(format!("creating {}: {e}", parent.display()), None)
            })?;
        }
        fs::write(&full, final_content.as_bytes()).map_err(|e| {
            ErrorData::internal_error(format!("writing {}: {e}", full.display()), None)
        })?;
        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
            "ok ({} bytes)",
            final_content.len()
        ))]))
    }

    fn tool_run_command(&self, args: Option<JsonObject>) -> Result<CallToolResult, ErrorData> {
        let map = args.unwrap_or_default();
        let program = map.get("program").and_then(Value::as_str).ok_or_else(|| {
            ErrorData::invalid_params("run_command requires string 'program'", None)
        })?;
        let mut cmd_args = Vec::new();
        if let Some(arr) = map.get("args").and_then(Value::as_array) {
            for item in arr {
                let s = item.as_str().ok_or_else(|| {
                    ErrorData::invalid_params("run_command 'args' must be strings", None)
                })?;
                cmd_args.push(s.to_owned());
            }
        }
        let output = Command::new(program)
            .args(&cmd_args)
            .current_dir(&self.workspace)
            .output()
            .map_err(|e| ErrorData::internal_error(format!("spawning {program}: {e}"), None))?;
        let code = output.status.code().unwrap_or(-1);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let text = format!("exit_code={code}\nstdout:\n{stdout}\nstderr:\n{stderr}");
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
    }

    fn tool_report_result(&self, args: Option<JsonObject>) -> Result<CallToolResult, ErrorData> {
        let map = args.unwrap_or_default();
        let summary = map
            .get("summary")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ErrorData::invalid_params("report_result requires string 'summary'", None)
            })?
            .to_owned();
        let passed = map.get("passed").and_then(Value::as_bool).ok_or_else(|| {
            ErrorData::invalid_params("report_result requires boolean 'passed'", None)
        })?;
        *self.report.lock().unwrap() = Some(FinalReport { summary, passed });
        Ok(CallToolResult::success(vec![ContentBlock::text(
            "recorded",
        )]))
    }
}

fn schema(val: Value) -> Arc<JsonObject> {
    Arc::new(serde_json::from_value(val).expect("static tool schema is an object"))
}

pub fn tool_definitions() -> Vec<Tool> {
    vec![
        Tool::new(
            "read_file",
            "Read a UTF-8 file relative to the workspace root.",
            schema(json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" }
                },
                "required": ["path"],
                "additionalProperties": false
            })),
        ),
        Tool::new(
            "edit_file",
            "Replace old_text with new_text (or write new_text) in a workspace-relative file.",
            schema(json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "old_text": { "type": "string" },
                    "new_text": { "type": "string" }
                },
                "required": ["path", "new_text"],
                "additionalProperties": false
            })),
        ),
        Tool::new(
            "run_command",
            "Run a program inside the workspace directory and capture exit code, stdout, and stderr.",
            schema(json!({
                "type": "object",
                "properties": {
                    "program": { "type": "string" },
                    "args": { "type": "array", "items": { "type": "string" } }
                },
                "required": ["program"],
                "additionalProperties": false
            })),
        ),
        Tool::new(
            "report_result",
            "Record the final task outcome summary and pass/fail boolean.",
            schema(json!({
                "type": "object",
                "properties": {
                    "summary": { "type": "string" },
                    "passed": { "type": "boolean" }
                },
                "required": ["summary", "passed"],
                "additionalProperties": false
            })),
        ),
    ]
}

#[async_trait]
impl<S: Send + Sync + 'static> ToolProvider<S> for WorkspaceTools {
    async fn tools(&self, _session: &S) -> Result<Vec<Tool>> {
        Ok(tool_definitions())
    }

    async fn call(
        &self,
        _session: &S,
        _request_id: &str,
        call: CallToolRequestParams,
        _emit: &Emitter,
    ) -> Result<CallToolResult, ErrorData> {
        match call.name.as_ref() {
            "read_file" => self.tool_read_file(call.arguments),
            "edit_file" => self.tool_edit_file(call.arguments),
            "run_command" => self.tool_run_command(call.arguments),
            "report_result" => self.tool_report_result(call.arguments),
            other => Err(ErrorData::invalid_params(
                format!("unknown tool {other}"),
                None,
            )),
        }
    }
}
