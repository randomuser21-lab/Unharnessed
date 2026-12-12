//! The shared ACP child harness for the e2e binaries: spawn the real
//! `unharnessed` binary over stdio, drive the JSON-RPC surface, and read
//! frames until a request answers. Included by `acp_mode_e2e` and
//! `acp_config_option_e2e` (`mod common;`), so each binary links the whole
//! module and the constructors it does not call are dead there.
#![allow(dead_code)]

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// The child plus the tempdir it runs in: the tempdir must outlive the
/// child process (its cwd), so it is held on the struct.
pub struct AcpChild {
    child: Child,
    stdin: std::process::ChildStdin,
    lines: Receiver<String>,
    next_id: u64,
    /// Held (never read) so the child's cwd directory outlives the process:
    /// dropping the tempdir deletes it and the child's `current_dir` fails.
    home: tempfile::TempDir,
    spawn_stderr: Option<std::process::ChildStderr>,
}

impl AcpChild {
    /// Wire one spawned process into the reader thread and the handle:
    /// the tempdir is held on the struct so the child's cwd directory
    /// outlives the process.
    pub fn wrap(mut child: std::process::Child, home: tempfile::TempDir) -> AcpChild {
        let stdin = child.stdin.take().expect("stdin piped");
        let stdout = child.stdout.take().expect("stdout piped");
        let stderr = child.stderr.take().expect("stderr piped");
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                match line {
                    Ok(line) => {
                        if tx.send(line).is_err() {
                            return;
                        }
                    }
                    Err(_) => return,
                }
            }
        });
        AcpChild {
            child,
            stdin,
            lines,
            next_id: 0,
            home,
            spawn_stderr: Some(stderr),
        }
    }

    /// The tempdir the child runs in (its HOME and cwd).
    pub fn home(&self) -> &tempfile::TempDir {
        &self.home
    }

    /// Spawn against a fresh HOME (the agent dir is the HOME default: the
    /// runtime env name `UNHARNESSED_AGENT_DIR` is read by nothing).
    pub fn spawn(args: &[&str], script: &serde_json::Value) -> AcpChild {
        let home = tempfile::TempDir::new().unwrap();
        let bin = env!("CARGO_BIN_EXE_unharnessed");
        let child = Command::new(bin)
            .args(args)
            .env("HOME", home.path())
            .env("UNHARNESSED_FAUX_SCRIPT", script.to_string())
            .current_dir(home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("binary present");
        Self::wrap(child, home)
    }

    /// Spawn the ACP binary with a models.toml fixture in place before the
    /// process starts (discovery reads it through the registry). The JSON
    /// fixture is deserialized into uh-core's typed `ModelsConfig` (the
    /// `snake_case` schema) and serialized as TOML: TOML has no null, a
    /// JSON `null` level is simply absent, which the thinking helpers
    /// treat identically.
    pub fn spawn_with_models(
        args: &[&str],
        script: &serde_json::Value,
        models_json: Option<serde_json::Value>,
        extra_env: &[(String, String)],
    ) -> AcpChild {
        let home = tempfile::TempDir::new().unwrap();
        let agent_dir = home.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        if let Some(models) = models_json {
            let config: uh_core::models::ModelsConfig =
                serde_json::from_value(models).expect("fixture matches the typed schema");
            std::fs::write(
                agent_dir.join("models.toml"),
                toml::to_string(&config).expect("fixture serializes as TOML"),
            )
            .unwrap();
        }
        let bin = env!("CARGO_BIN_EXE_unharnessed");
        let mut command = Command::new(bin);
        command
            .args(args)
            .env("HOME", home.path())
            // The CLI's agent dir (`UNHARNESSED_CODING_AGENT_DIR`) is where
            // the registry reads models.json from.
            .env("UNHARNESSED_CODING_AGENT_DIR", &agent_dir)
            .env("UNHARNESSED_FAUX_SCRIPT", script.to_string());
        for (key, value) in extra_env {
            command.env(key, value);
        }
        let mut child = command
            .current_dir(home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("binary present");
        let stdin = child.stdin.take().expect("stdin piped");
        let stdout = child.stdout.take().expect("stdout piped");
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                match line {
                    Ok(line) => {
                        if tx.send(line).is_err() {
                            return;
                        }
                    }
                    Err(_) => return,
                }
            }
        });
        AcpChild {
            child,
            stdin,
            lines,
            next_id: 0,
            home,
            spawn_stderr: None,
        }
    }

    pub fn send(&mut self, frame: &Value) {
        let mut line = serde_json::to_string(&frame).unwrap();
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).unwrap();
        self.stdin.flush().unwrap();
    }

    pub fn request(&mut self, method: &str, params: &Value) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        id
    }

    pub fn notify(&mut self, method: &str, params: &Value) {
        self.send(&json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    /// Read frames until the request `id` answers; returns the answer with
    /// the notifications seen before it, in order.
    pub fn wait_response(&mut self, id: u64, timeout: Duration) -> (Value, Vec<Value>) {
        let deadline = Instant::now() + timeout;
        let mut notifications = Vec::new();
        loop {
            let timeout_left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !timeout_left.is_zero(),
                "timed out waiting for response {id}"
            );
            match self.lines.recv_timeout(timeout_left) {
                Ok(line) => {
                    let frame: Value = serde_json::from_str(&line).expect("valid JSON line");
                    if frame.get("id").and_then(Value::as_u64) == Some(id)
                        && (frame.get("result").is_some() || frame.get("error").is_some())
                    {
                        return (frame, notifications);
                    }
                    notifications.push(frame);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    panic!("timed out waiting for response {id}")
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("ACP server closed stdout")
                }
            }
        }
    }
}

impl Drop for AcpChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(mut stderr) = self.spawn_stderr.take() {
            use std::io::Read;
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            if !text.is_empty() {
                eprintln!("ACP child stderr: {text}");
            }
        }
    }
}
