//! 用真实 CLI 进程验证 MCP 契约与离线回归场景。
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};

pub struct McpProcess {
    child: Child,
    stdin: std::process::ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
}

impl McpProcess {
    pub fn start(data_dir: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_sag2agent"))
            .args(["--data-dir", &data_dir.to_string_lossy(), "serve"])
            .env("SAG2AGENT_AUTO_ACQUIRE_ENABLED", "false")
            .env("SAG2AGENT_JEV_REMOTE_ENABLED", "false")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn sag2agent serve");
        let stdin = child.stdin.take().expect("stdin pipe");
        let stdout = BufReader::new(child.stdout.take().expect("stdout pipe"));
        Self {
            child,
            stdin,
            stdout,
        }
    }

    fn send(&mut self, message: &Value) {
        let line = format!("{message}\n");
        self.stdin
            .write_all(line.as_bytes())
            .expect("write MCP message");
        self.stdin.flush().expect("flush MCP message");
    }

    fn recv(&mut self) -> Value {
        let mut line = String::new();
        let count = self.stdout.read_line(&mut line).expect("read MCP message");
        assert!(count > 0, "MCP server closed stdout unexpectedly");
        serde_json::from_str(line.trim())
            .unwrap_or_else(|error| panic!("invalid JSON-RPC line {line:?}: {error}"))
    }

    pub fn rpc(&mut self, id: u64, method: &str, params: &Value) -> Value {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let response = self.recv();
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], id);
        response
    }

    pub fn call_tool(&mut self, id: u64, name: &str, arguments: &Value) -> Value {
        self.rpc(
            id,
            "tools/call",
            &json!({"name": name, "arguments": arguments}),
        )
    }

    pub fn initialize(&mut self) -> Value {
        let init = self.rpc(
            1,
            "initialize",
            &json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "sag2agent-contract-test", "version": "0.1.0"}
            }),
        );
        self.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        init
    }
}

impl Drop for McpProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
