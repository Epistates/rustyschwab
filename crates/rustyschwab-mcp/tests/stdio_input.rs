//! The stdio server survives hostile input from its client: one message
//! nesting `$serde_json::private::RawValue` strings far past the JSON depth
//! limit (RUSTSEC-2026-0650) must be refused, not overflow the stack and
//! abort the process.
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// The advisory's payload: each layer is a RawValue map whose string holds
/// the previous layer inside 120 brackets, escaped so it stays one string.
fn nested_raw_value(layers: usize) -> String {
    let mut nested = String::from("1");
    for _ in 0..layers {
        let text = format!("{}{nested}{}", "[".repeat(120), "]".repeat(120))
            .replace('\\', "\\u005c")
            .replace('"', "\\u0022");
        nested = format!("{{\"$serde_json::private::RawValue\":\"{text}\"}}");
    }
    nested
}

fn initialize(id: u32, extra: &str) -> String {
    format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"initialize\",\"params\":{{\
         \"protocolVersion\":\"2025-06-18\",\"capabilities\":{{}},\
         \"clientInfo\":{{\"name\":\"stdio-input-test\",\"version\":\"0\"}}{extra}}}}}\n"
    )
}

/// A private (0700) state directory, as the paper venue requires.
fn private_dir(path: &Path) {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path).unwrap();
}

/// A normal `initialize` is answered; the hostile one after it is refused
/// and the process ends on its own terms, never by a signal. The stdio
/// transport closes the session on any line it cannot decode, so no reply
/// to the hostile line is expected.
#[test]
fn nested_raw_value_strings_cannot_abort_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.json");
    std::fs::write(&config, include_str!("../../../ops/paper/config.json")).unwrap();
    let state = dir.path().join("state");
    private_dir(&state);

    let mut child = Command::new(env!("CARGO_BIN_EXE_rustyschwab-mcp"))
        .current_dir(dir.path())
        .env("SCHWAB_MCP_PAPER_CONFIG", &config)
        .env("SCHWAB_MCP_PAPER_STATE", state.join("paper.sqlite3"))
        .env("RUST_LOG", "warn")
        .env_remove("SCHWAB_APP_KEY")
        .env_remove("SCHWAB_MCP_TRANSPORT")
        .env_remove("SCHWAB_MCP_POLICY_FILE")
        .env_remove("SCHWAB_HEALTH_BIND")
        .env_remove("SCHWAB_METRICS_BIND")
        .env_remove("SCHWAB_MCP_ALLOW_TRADING")
        .env_remove("SCHWAB_MCP_ALLOW_CANCEL")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let stdout = BufReader::new(child.stdout.take().unwrap());
    let (lines, replies) = mpsc::channel();
    std::thread::spawn(move || {
        for line in stdout.lines().map_while(Result::ok) {
            if lines.send(line).is_err() {
                break;
            }
        }
    });
    let mut stderr = child.stderr.take().unwrap();
    let stderr = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut answer = None;
    let mut timed_out = false;
    // Reads replies until `done` holds or stdout closes.
    let mut read_until = |done: &dyn Fn(&Option<Value>) -> bool| {
        while !done(&answer) {
            let left = deadline.saturating_duration_since(Instant::now());
            match replies.recv_timeout(left) {
                Ok(line) => {
                    let reply: Value = serde_json::from_str(&line).unwrap();
                    if reply["id"] == 1 {
                        answer = Some(reply);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    timed_out = true;
                    break;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    };

    // A server that has already died closes the pipe; that is the failure
    // the assertions below report, not a reason to panic here.
    let mut stdin = child.stdin.take().unwrap();
    let _ = stdin
        .write_all(initialize(1, "").as_bytes())
        .and_then(|()| stdin.flush());
    read_until(&|answer| answer.is_some());
    let hostile = initialize(2, &format!(",\"x\":{}", nested_raw_value(400)));
    let _ = stdin
        .write_all(hostile.as_bytes())
        .and_then(|()| stdin.flush());
    // The server exits after the hostile line, or at the end of its input.
    drop(stdin);
    read_until(&|_| false);
    if timed_out {
        child.kill().unwrap();
    }
    let status = child.wait().unwrap();
    let stderr = stderr.join().unwrap();

    assert!(
        !timed_out,
        "the server did not exit within 60 s; stderr:\n{stderr}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            status.signal(),
            None,
            "the server was killed by a signal; stderr:\n{stderr}"
        );
    }
    #[cfg(windows)]
    assert_ne!(
        status.code(),
        Some(0xC000_00FD_u32 as i32),
        "the server overflowed its stack; stderr:\n{stderr}"
    );
    let answer = answer.unwrap_or_else(|| {
        panic!("the server never answered the first request ({status}); stderr:\n{stderr}")
    });
    assert!(
        answer.get("result").is_some(),
        "the first initialize failed: {answer}"
    );
}
