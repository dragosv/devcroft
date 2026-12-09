pub mod scripted;
pub mod tools;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use oi_kit_agent::inference::{InferenceEffect, InferenceRunner};
use oi_kit_agent::machine::{EffectHandler, MachineSession, SessionLoader, StateMachine, Step};
use oi_kit_agent::max_turns::MaxTurnsOperation;
use oi_kit_agent::operation::{Emitter, MachineEffect, assistant_turn_count};
use oi_kit_agent::tool::ToolOperation;
use oi_kit_provider_types::base::Provider;
use oi_kit_provider_types::conversation::Conversation;
use oi_kit_provider_types::conversation::message::Message;
use oi_kit_provider_types::conversation::token_usage::ProviderUsage;
use oi_kit_provider_types::model::ModelConfig;
use oi_kit_providers::api_client::{ApiClient, AuthMethod, TlsConfig};
use oi_kit_providers::openai::OpenAiProviderBuilder;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::scripted::{ScriptedProvider, ScriptedTurn};
use crate::tools::{FinalReport, WorkspaceTools};

#[derive(Clone, Debug)]
pub enum ProviderMode {
    Scripted(Vec<ScriptedTurn>),
    OpenAi {
        base_url: String,
        api_key: String,
        model: String,
        ca_cert: Option<PathBuf>,
    },
}

#[derive(Clone, Debug)]
pub struct RunConfig {
    pub workspace: PathBuf,
    pub prompt: String,
    pub mode: ProviderMode,
    pub max_turns: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunOutput {
    pub final_text: String,
    pub report: Option<FinalReport>,
    pub turns: u32,
}

#[derive(Clone)]
struct LoopSession {
    id: String,
    conversation: Conversation,
}

impl MachineSession for LoopSession {
    fn id(&self) -> &str {
        &self.id
    }

    fn conversation(&self) -> Option<&Conversation> {
        Some(&self.conversation)
    }
}

enum LoopEffect {
    Message(Box<Message>),
    Usage(Box<ProviderUsage>),
}

impl From<Message> for LoopEffect {
    fn from(message: Message) -> Self {
        Self::Message(Box::new(message))
    }
}

impl MachineEffect for LoopEffect {
    fn ensure_message_ids(&mut self) {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        if let Self::Message(message) = self {
            message.id.get_or_insert_with(|| {
                let n = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                format!("msg-loop-{n}")
            });
        }
    }
}

impl InferenceEffect for LoopEffect {
    fn record_usage(usage: ProviderUsage) -> Self {
        Self::Usage(Box::new(usage))
    }
}

struct LoopRuntime {
    session: Mutex<LoopSession>,
}

impl LoopRuntime {
    fn new(prompt: &str) -> Self {
        let initial = Message::user()
            .with_text(prompt)
            .with_generated_id_if_missing();
        Self {
            session: Mutex::new(LoopSession {
                id: "model-loop".to_owned(),
                conversation: Conversation::new_unvalidated([initial]),
            }),
        }
    }
}

#[async_trait]
impl SessionLoader<LoopSession> for LoopRuntime {
    async fn load(&self, _session_id: &str) -> Result<LoopSession> {
        Ok(self.session.lock().unwrap().clone())
    }
}

#[async_trait]
impl EffectHandler<LoopSession, LoopEffect> for LoopRuntime {
    async fn apply_effects(
        &self,
        _session: &LoopSession,
        effects: &mut [LoopEffect],
        _emit: &Emitter,
    ) -> Result<()> {
        let mut guard = self.session.lock().unwrap();
        for effect in effects {
            if let LoopEffect::Message(msg) = effect {
                guard.conversation.push((**msg).clone());
            } else if let LoopEffect::Usage(_usage) = effect {
                // Token usage recorded; nothing additional needed for test loop.
            }
        }
        Ok(())
    }
}

pub async fn run_loop(cfg: RunConfig) -> Result<RunOutput> {
    let report = Arc::new(Mutex::new(None));
    let workspace_tools = Arc::new(WorkspaceTools::new(cfg.workspace, Arc::clone(&report)));

    let (provider, model_name): (Arc<dyn Provider>, String) = match cfg.mode {
        ProviderMode::Scripted(turns) => {
            (Arc::new(ScriptedProvider::new(turns)), "scripted".into())
        }
        ProviderMode::OpenAi {
            base_url,
            api_key,
            model,
            ca_cert,
        } => {
            let tls_cfg = ca_cert.map(|p| TlsConfig::new().with_ca_cert(p));
            let api_client =
                ApiClient::new_with_tls(base_url, AuthMethod::BearerToken(api_key), tls_cfg)?;
            let provider = OpenAiProviderBuilder::new(api_client)
                .base_path("v1/chat/completions")
                .supports_streaming(true)
                .native_openai(false)
                .build();
            (Arc::new(provider), model)
        }
    };

    let model_config = ModelConfig::new(model_name);
    let max_turns_op = Arc::new(MaxTurnsOperation::new(cfg.max_turns));
    let tool_op = Arc::new(ToolOperation::new().with_provider(workspace_tools));
    let inference = Arc::new(InferenceRunner::new(provider, model_config));

    let steps: Vec<Step<'_, LoopSession, LoopEffect>> = vec![
        Step::Operation(max_turns_op),
        Step::Operation(tool_op),
        Step::Inference(inference),
    ];

    let cancel = CancellationToken::new();
    let machine = StateMachine::new(steps, cancel.clone());
    let (tx, _rx) = mpsc::unbounded_channel();
    let emit = Emitter::new(tx, cancel);
    let runtime = LoopRuntime::new(&cfg.prompt);

    let final_session = machine.run(&runtime, "model-loop", &emit).await?;
    let msgs = final_session.conversation.messages();
    let final_text = msgs.last().map(Message::as_concat_text).unwrap_or_default();
    let turns = assistant_turn_count(msgs);
    let report = report.lock().unwrap().clone();

    Ok(RunOutput {
        final_text,
        report,
        turns,
    })
}
