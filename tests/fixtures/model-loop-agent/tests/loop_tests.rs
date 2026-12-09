use std::fs;
use std::path::PathBuf;

use fake_llm::protocol::Protocol;
use fake_llm::scenario::{ExpectedAuth, Rule, RuleResponse, Scenario, ScriptedToolCall};
use fake_llm::server::{ServerConfig, spawn_server};
use model_loop_agent::scripted::{ScriptedCall, ScriptedTurn};
use model_loop_agent::{ProviderMode, RunConfig, run_loop};
use serde_json::json;

fn scratch(tag: &str) -> PathBuf {
    let dir = PathBuf::from(format!("/tmp/dc-mla-unit-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("src")).unwrap();
    dir
}

#[tokio::test]
async fn scripted_provider_runs_tools_and_edits_file_without_network() {
    let dir = scratch("scripted");
    fs::write(dir.join("src/value.txt"), "broken\n").unwrap();

    let turns = vec![
        ScriptedTurn::ToolCalls {
            calls: vec![ScriptedCall {
                id: "c1".into(),
                name: "read_file".into(),
                arguments: json!({"path": "src/value.txt"}),
            }],
        },
        ScriptedTurn::ToolCalls {
            calls: vec![ScriptedCall {
                id: "c2".into(),
                name: "edit_file".into(),
                arguments: json!({
                    "path": "src/value.txt",
                    "old_text": "broken",
                    "new_text": "fixed"
                }),
            }],
        },
        ScriptedTurn::ToolCalls {
            calls: vec![ScriptedCall {
                id: "c3".into(),
                name: "run_command".into(),
                arguments: json!({
                    "program": "sh",
                    "args": ["-c", "grep -q fixed src/value.txt"]
                }),
            }],
        },
        ScriptedTurn::ToolCalls {
            calls: vec![ScriptedCall {
                id: "c4".into(),
                name: "report_result".into(),
                arguments: json!({"summary": "edited and tested", "passed": true}),
            }],
        },
        ScriptedTurn::Text {
            content: "SCRIPTED_DONE".into(),
        },
    ];

    let out = run_loop(RunConfig {
        workspace: dir.clone(),
        prompt: "Fix value.txt".into(),
        mode: ProviderMode::Scripted(turns),
        max_turns: 10,
    })
    .await
    .unwrap();

    assert_eq!(out.final_text, "SCRIPTED_DONE");
    assert_eq!(out.turns, 5);
    assert!(out.report.as_ref().unwrap().passed);
    assert_eq!(
        fs::read_to_string(dir.join("src/value.txt")).unwrap(),
        "fixed\n"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn openai_provider_streams_against_fake_llm_over_tls() {
    let dir = scratch("openai");
    fs::write(dir.join("src/value.txt"), "broken\n").unwrap();
    let ca_out = dir.join("ca.pem");
    let expected_tools = vec![
        "read_file".into(),
        "edit_file".into(),
        "run_command".into(),
        "report_result".into(),
    ];

    let scenario = Scenario {
        protocol: Protocol::OpenAiChatCompletions,
        expected_auth: Some(ExpectedAuth {
            header: "Authorization".into(),
            expected_value: "Bearer sk-unit-fake-llm".into(),
            forbidden_values: vec!["sk-placeholder".into()],
        }),
        forbidden_in_prompt: vec![],
        rules: vec![
            Rule {
                id: "step4-report".into(),
                method: None,
                path_prefix: None,
                match_contains: vec![],
                match_last_role: Some("tool".into()),
                match_last_tool_name: Some("report_result".into()),
                match_last_tool_output_contains: Some("recorded".into()),
                expected_tools: expected_tools.clone(),
                response: RuleResponse::Text {
                    content: "OPENAI_DONE".into(),
                },
                sse_chunk_delay_ms: None,
                abort_after_chunks: None,
            },
            Rule {
                id: "step3-run".into(),
                method: None,
                path_prefix: None,
                match_contains: vec![],
                match_last_role: Some("tool".into()),
                match_last_tool_name: Some("run_command".into()),
                match_last_tool_output_contains: Some("exit_code=0".into()),
                expected_tools: expected_tools.clone(),
                response: RuleResponse::ToolCalls {
                    calls: vec![ScriptedToolCall {
                        id: "o4".into(),
                        name: "report_result".into(),
                        arguments: json!({"summary": "all green", "passed": true}),
                    }],
                },
                sse_chunk_delay_ms: None,
                abort_after_chunks: None,
            },
            Rule {
                id: "step2-edit".into(),
                method: None,
                path_prefix: None,
                match_contains: vec![],
                match_last_role: Some("tool".into()),
                match_last_tool_name: Some("edit_file".into()),
                match_last_tool_output_contains: Some("ok".into()),
                expected_tools: expected_tools.clone(),
                response: RuleResponse::ToolCalls {
                    calls: vec![ScriptedToolCall {
                        id: "o3".into(),
                        name: "run_command".into(),
                        arguments: json!({
                            "program": "sh",
                            "args": ["-c", "grep -q fixed src/value.txt"]
                        }),
                    }],
                },
                sse_chunk_delay_ms: None,
                abort_after_chunks: None,
            },
            Rule {
                id: "step1-read".into(),
                method: None,
                path_prefix: None,
                match_contains: vec![],
                match_last_role: Some("tool".into()),
                match_last_tool_name: Some("read_file".into()),
                match_last_tool_output_contains: Some("broken".into()),
                expected_tools: expected_tools.clone(),
                response: RuleResponse::ToolCalls {
                    calls: vec![ScriptedToolCall {
                        id: "o2".into(),
                        name: "edit_file".into(),
                        arguments: json!({
                            "path": "src/value.txt",
                            "old_text": "broken",
                            "new_text": "fixed"
                        }),
                    }],
                },
                sse_chunk_delay_ms: None,
                abort_after_chunks: None,
            },
            Rule {
                id: "step0-user".into(),
                method: None,
                path_prefix: None,
                match_contains: vec!["Fix value.txt".into()],
                match_last_role: Some("user".into()),
                match_last_tool_name: None,
                match_last_tool_output_contains: None,
                expected_tools,
                response: RuleResponse::ToolCalls {
                    calls: vec![ScriptedToolCall {
                        id: "o1".into(),
                        name: "read_file".into(),
                        arguments: json!({"path": "src/value.txt"}),
                    }],
                },
                sse_chunk_delay_ms: None,
                abort_after_chunks: None,
            },
        ],
    };

    let handle = spawn_server(ServerConfig {
        scenario_path: None,
        scenario,
        port_file: None,
        ca_out: Some(ca_out.clone()),
        record_out: None,
        plain_http: false,
    })
    .unwrap();

    let out = run_loop(RunConfig {
        workspace: dir.clone(),
        prompt: "Fix value.txt".into(),
        mode: ProviderMode::OpenAi {
            base_url: format!("https://localhost:{}", handle.port),
            api_key: "sk-unit-fake-llm".into(),
            model: "gpt-4o".into(),
            ca_cert: Some(ca_out),
        },
        max_turns: 10,
    })
    .await
    .unwrap();

    let transcript = handle.shutdown();
    assert!(
        transcript.violations.is_empty(),
        "{:?}",
        transcript.violations
    );
    assert_eq!(transcript.requests.len(), 5);
    assert_eq!(out.final_text, "OPENAI_DONE");
    assert!(out.report.as_ref().unwrap().passed);
    assert_eq!(
        fs::read_to_string(dir.join("src/value.txt")).unwrap(),
        "fixed\n"
    );

    let _ = fs::remove_dir_all(&dir);
}
