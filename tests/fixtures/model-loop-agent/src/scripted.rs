use std::collections::VecDeque;
use std::sync::Mutex;

use async_trait::async_trait;
use oi_kit_provider_types::base::{MessageStream, Provider, stream_from_single_message};
use oi_kit_provider_types::conversation::message::Message;
use oi_kit_provider_types::conversation::token_usage::{ProviderUsage, Usage};
use oi_kit_provider_types::errors::ProviderError;
use oi_kit_provider_types::model::ModelConfig;
use rmcp::model::{CallToolRequestParams, JsonObject, Tool};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScriptedTurn {
    Text { content: String },
    ToolCalls { calls: Vec<ScriptedCall> },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScriptedCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

pub struct ScriptedProvider {
    turns: Mutex<VecDeque<ScriptedTurn>>,
}

impl ScriptedProvider {
    pub fn new(turns: Vec<ScriptedTurn>) -> Self {
        Self {
            turns: Mutex::new(turns.into()),
        }
    }
}

#[async_trait]
impl Provider for ScriptedProvider {
    fn get_name(&self) -> &str {
        "scripted"
    }

    async fn stream(
        &self,
        _model_config: &ModelConfig,
        _system: &str,
        _messages: &[Message],
        _tools: &[Tool],
    ) -> Result<MessageStream, ProviderError> {
        let next = self.turns.lock().unwrap().pop_front().ok_or_else(|| {
            ProviderError::ExecutionError("scripted provider ran out of turns".to_owned())
        })?;

        let msg = match next {
            ScriptedTurn::Text { content } => Message::assistant().with_text(content),
            ScriptedTurn::ToolCalls { calls } => {
                let mut m = Message::assistant();
                for call in calls {
                    let params = match call.arguments {
                        Value::Object(obj) => {
                            CallToolRequestParams::new(call.name).with_arguments(obj)
                        }
                        Value::Null => CallToolRequestParams::new(call.name),
                        other => {
                            let mut obj = JsonObject::new();
                            obj.insert("value".to_owned(), other);
                            CallToolRequestParams::new(call.name).with_arguments(obj)
                        }
                    };
                    m = m.with_tool_request(call.id, Ok(params));
                }
                m
            }
        };

        Ok(stream_from_single_message(
            msg,
            ProviderUsage::new("scripted".to_owned(), Usage::default()),
        ))
    }
}
