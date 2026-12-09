use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use fake_llm::scenario::Scenario;
use fake_llm::server::{ServerConfig, spawn_server};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    let mut scenario_path: Option<PathBuf> = None;
    let mut port_file: Option<PathBuf> = None;
    let mut ca_out: Option<PathBuf> = None;
    let mut record_out: Option<PathBuf> = None;
    let mut plain_http = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--scenario" => {
                if i + 1 >= args.len() {
                    eprintln!("--scenario requires <path>");
                    return ExitCode::from(2);
                }
                scenario_path = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--port-file" => {
                if i + 1 >= args.len() {
                    eprintln!("--port-file requires <path>");
                    return ExitCode::from(2);
                }
                port_file = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--ca-out" => {
                if i + 1 >= args.len() {
                    eprintln!("--ca-out requires <path>");
                    return ExitCode::from(2);
                }
                ca_out = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--record-out" => {
                if i + 1 >= args.len() {
                    eprintln!("--record-out requires <path>");
                    return ExitCode::from(2);
                }
                record_out = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--plain-http" => plain_http = true,
            other => {
                eprintln!("fake-llm: unknown flag: {other}");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let Some(scenario_path) = scenario_path else {
        eprintln!("fake-llm requires --scenario <path>");
        return ExitCode::from(2);
    };
    let scenario_text = match fs::read_to_string(&scenario_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("fake-llm read scenario {}: {e}", scenario_path.display());
            return ExitCode::from(2);
        }
    };
    let scenario: Scenario = match serde_json::from_str(&scenario_text) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("fake-llm parse scenario {}: {e}", scenario_path.display());
            return ExitCode::from(2);
        }
    };

    let handle = match spawn_server(ServerConfig {
        scenario_path: Some(scenario_path),
        scenario,
        port_file,
        ca_out,
        record_out,
        plain_http,
    }) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("fake-llm start: {e}");
            return ExitCode::from(1);
        }
    };

    while !handle.is_shutdown() {
        std::thread::sleep(Duration::from_millis(25));
    }

    let transcript = handle.shutdown();
    if transcript.violations.is_empty() {
        ExitCode::SUCCESS
    } else {
        eprintln!("fake-llm violations: {:?}", transcript.violations);
        ExitCode::from(1)
    }
}
