#![cfg(feature = "inference")]

use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::Duration,
};

use serde_json::{Value, json};

struct McpChild(Child);

impl Drop for McpChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn send(child: &mut McpChild, message: Value) {
    let input = child.0.stdin.as_mut().unwrap();
    writeln!(input, "{message}").unwrap();
    input.flush().unwrap();
}

fn result(output: &Receiver<String>, id: u32) -> Value {
    let line = output.recv_timeout(Duration::from_secs(10)).unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["id"], id);
    assert!(reply["error"].is_null(), "{reply}");
    reply["result"].clone()
}

#[test]
fn validates_search_inputs_and_keeps_the_mcp_scope_fixed() {
    let scratch = tempfile::tempdir().unwrap();
    let repository = scratch.path().join("repo");
    std::fs::create_dir(&repository).unwrap();
    let missing_model = scratch.path().join("model-not-installed");
    let binary = env!("CARGO_BIN_EXE_cidx");
    let cli = Command::new(binary)
        .args(["search", " ", "--model-dir"])
        .arg(&missing_model)
        .output()
        .unwrap();
    assert!(!cli.status.success());
    let diagnostic = String::from_utf8(cli.stderr).unwrap();

    let mut child = McpChild(
        Command::new(binary)
            .args(["mcp", "--path"])
            .arg(&repository)
            .arg("--model-dir")
            .arg(&missing_model)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = child.0.stdout.take().unwrap();
    let (send_line, output) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if send_line.send(line).is_err() {
                break;
            }
        }
    });
    send(
        &mut child,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "1"}
            }
        }),
    );
    assert!(result(&output, 1)["capabilities"]["tools"].is_object());
    send(
        &mut child,
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    );
    send(
        &mut child,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    );
    let tools = result(&output, 2);
    assert_eq!(tools["tools"][0]["name"], "search");
    assert_eq!(tools["tools"][0]["annotations"]["readOnlyHint"], true);

    send(
        &mut child,
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "search", "arguments": {"query": " "}}
        }),
    );
    let rejected = result(&output, 3);
    assert_eq!(rejected["isError"], true);
    let message = rejected["content"][0]["text"].as_str().unwrap();
    assert!(
        message.contains("search query must contain text"),
        "{message}"
    );
    assert!(diagnostic.contains(message), "{diagnostic}");

    std::fs::rename(&repository, scratch.path().join("moved")).unwrap();
    std::fs::create_dir(&repository).unwrap();
    send(
        &mut child,
        json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {"name": "search", "arguments": {"query": "parse source"}}
        }),
    );
    let rejected = result(&output, 4);
    assert_eq!(rejected["isError"], true);
    assert!(
        rejected["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("repository directory changed"),
        "{rejected}"
    );

    drop(child.0.stdin.take());
    assert_eq!(
        output.recv_timeout(Duration::from_secs(10)),
        Err(mpsc::RecvTimeoutError::Disconnected),
    );
    assert!(child.0.wait().unwrap().success());
    reader.join().unwrap();
}
