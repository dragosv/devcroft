use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use model_loop_agent::scripted::ScriptedTurn;
use model_loop_agent::{ProviderMode, RunConfig, run_loop};

#[tokio::main]
async fn main() -> ExitCode {
    match run_cli().await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("model-loop-agent: {e:#}");
            ExitCode::from(1)
        }
    }
}

async fn run_cli() -> anyhow::Result<ExitCode> {
    let args: Vec<String> = env::args().collect();
    let mut mode: Option<String> = None;
    let mut script_path: Option<PathBuf> = None;
    let mut model = "gpt-4o".to_owned();
    let mut base_url: Option<String> = None;
    let mut api_key: Option<String> = None;
    let mut ca_cert: Option<PathBuf> = None;
    let mut prompt = "Fix the project file and run the test.".to_owned();
    let mut workspace = env::current_dir()?;
    let mut report_out: Option<PathBuf> = None;
    let mut max_turns: u32 = 12;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--mode" => {
                i += 1;
                mode = Some(
                    args.get(i)
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("--mode needs value"))?,
                );
            }
            "--script" => {
                i += 1;
                script_path = Some(PathBuf::from(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("--script needs path"))?,
                ));
            }
            "--model" => {
                i += 1;
                model = args
                    .get(i)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("--model needs value"))?;
            }
            "--base-url" => {
                i += 1;
                base_url = Some(
                    args.get(i)
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("--base-url needs value"))?,
                );
            }
            "--api-key" => {
                i += 1;
                api_key = Some(
                    args.get(i)
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("--api-key needs value"))?,
                );
            }
            "--ca-cert" => {
                i += 1;
                ca_cert = Some(PathBuf::from(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("--ca-cert needs path"))?,
                ));
            }
            "--prompt" => {
                i += 1;
                prompt = args
                    .get(i)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("--prompt needs value"))?;
            }
            "--workspace" => {
                i += 1;
                workspace = PathBuf::from(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("--workspace needs path"))?,
                );
            }
            "--report-out" => {
                i += 1;
                report_out = Some(PathBuf::from(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("--report-out needs path"))?,
                ));
            }
            "--max-turns" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("--max-turns needs value"))?;
                max_turns = raw.parse()?;
            }
            other => anyhow::bail!("unknown flag: {other}"),
        }
        i += 1;
    }

    let provider_mode = match mode.as_deref() {
        Some("scripted") => {
            let path =
                script_path.ok_or_else(|| anyhow::anyhow!("--mode scripted requires --script"))?;
            let turns: Vec<ScriptedTurn> = serde_json::from_str(&fs::read_to_string(&path)?)?;
            ProviderMode::Scripted(turns)
        }
        Some("openai") => {
            let url = base_url
                .or_else(|| env::var("OPENAI_BASE_URL").ok())
                .ok_or_else(|| {
                    anyhow::anyhow!("--mode openai requires --base-url or OPENAI_BASE_URL")
                })?;
            let key = api_key
                .or_else(|| env::var("OPENAI_API_KEY").ok())
                .ok_or_else(|| {
                    anyhow::anyhow!("--mode openai requires --api-key or OPENAI_API_KEY")
                })?;
            ProviderMode::OpenAi {
                base_url: url,
                api_key: key,
                model,
                ca_cert,
            }
        }
        other => anyhow::bail!("--mode must be scripted or openai, got {other:?}"),
    };

    let output = run_loop(RunConfig {
        workspace,
        prompt,
        mode: provider_mode,
        max_turns,
    })
    .await?;

    if let Some(path) = report_out {
        fs::write(&path, serde_json::to_vec_pretty(&output)?)?;
    }
    println!("{}", output.final_text);

    if let Some(rep) = &output.report
        && !rep.passed
    {
        return Ok(ExitCode::from(1));
    }
    Ok(ExitCode::SUCCESS)
}
