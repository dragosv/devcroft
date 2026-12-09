use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::protocol::{ParsedModelRequest, Protocol};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Scenario {
    #[serde(default)]
    pub protocol: Protocol,
    #[serde(default)]
    pub expected_auth: Option<ExpectedAuth>,
    #[serde(default)]
    pub forbidden_in_prompt: Vec<String>,
    #[serde(default)]
    pub rules: Vec<Rule>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExpectedAuth {
    pub header: String,
    pub expected_value: String,
    #[serde(default)]
    pub forbidden_values: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Rule {
    pub id: String,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub path_prefix: Option<String>,
    #[serde(default)]
    pub match_contains: Vec<String>,
    #[serde(default)]
    pub match_last_role: Option<String>,
    #[serde(default)]
    pub match_last_tool_name: Option<String>,
    #[serde(default)]
    pub match_last_tool_output_contains: Option<String>,
    #[serde(default)]
    pub expected_tools: Vec<String>,
    pub response: RuleResponse,
    #[serde(default)]
    pub sse_chunk_delay_ms: Option<u64>,
    #[serde(default)]
    pub abort_after_chunks: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RuleResponse {
    Text { content: String },
    ToolCalls { calls: Vec<ScriptedToolCall> },
    RawJson { status: u16, body: Value },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScriptedToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Transcript {
    pub requests: Vec<RecordedRequest>,
    pub violations: Vec<Violation>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecordedRequest {
    pub sequence: usize,
    pub method: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub tool_schemas: Vec<Value>,
    pub messages: Vec<Value>,
    pub raw_body: String,
    pub matched_rule: Option<String>,
    pub status: u16,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Violation {
    pub sequence: usize,
    pub kind: String,
    pub detail: String,
}

impl Rule {
    pub fn matches(
        &self,
        method: &str,
        path: &str,
        body: &str,
        parsed: &ParsedModelRequest,
    ) -> bool {
        let expected_method = self.method.as_deref().unwrap_or("POST");
        if !method.eq_ignore_ascii_case(expected_method) {
            return false;
        }
        let expected_prefix = self
            .path_prefix
            .as_deref()
            .unwrap_or("/v1/chat/completions");
        let path_matches = path.starts_with(expected_prefix)
            || (expected_prefix == "/v1/chat/completions" && path.starts_with("/chat/completions"));
        if !path_matches {
            return false;
        }
        if let Some(role) = &self.match_last_role
            && parsed.last_role.as_deref() != Some(role.as_str())
        {
            return false;
        }
        if let Some(name) = &self.match_last_tool_name
            && parsed.last_tool_name.as_deref() != Some(name.as_str())
        {
            return false;
        }
        if let Some(sub) = &self.match_last_tool_output_contains {
            let Some(out) = parsed.last_tool_output.as_deref() else {
                return false;
            };
            if !out.contains(sub.as_str()) {
                return false;
            }
        }
        for needle in &self.match_contains {
            if !body.contains(needle.as_str()) {
                return false;
            }
        }
        true
    }
}

pub fn match_rule<'a>(
    scenario: &'a Scenario,
    method: &str,
    path: &str,
    body: &str,
    parsed: &ParsedModelRequest,
) -> Option<&'a Rule> {
    scenario
        .rules
        .iter()
        .find(|rule| rule.matches(method, path, body, parsed))
}
