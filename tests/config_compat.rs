use std::io::Write;
use std::process::{Command, Stdio};

fn check(extra: &str) -> (bool, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_yamabiko-rs"))
        .args(["-config", "-", "-check"])
        .env_remove("TSUBASA_PASSWORD")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let config = format!(
        r#"{extra}
password = "test-only-secret"
exits = ["home=server.example:15300"]
socks-listen = "127.0.0.1:1080"
paths = 1
look = "quic"
look-name = "cdn.example.org"
[fec]
enabled = true
"#
    );
    child
        .stdin
        .take()
        .unwrap()
        .write_all(config.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains("test-only-secret"));
    assert!(!stderr.contains("yamabiko.sock"));
    (output.status.success(), stderr)
}

#[test]
fn check_accepts_control_and_hop_without_warnings() {
    for extra in [
        "",
        "control = 'unix:yamabiko.sock'\nhop = '10m'",
        "control = '127.0.0.1:9301'\nhop = '0'",
        "control = ''\nhop = '1h30m'",
    ] {
        let (ok, stderr) = check(extra);
        assert!(ok && stderr.is_empty(), "{stderr}");
    }
}

#[test]
fn reject_invalid_settings() {
    for extra in [
        "control = '0.0.0.0:9301'",
        "control = 'unix:'",
        "control = '127.0.0.1:1080'",
        "hop = '-10m'",
        "hop = 'invalid'",
        "hop = '10m'\ncontorl = 'unix:yamabiko.sock'",
    ] {
        assert!(!check(extra).0, "{extra}");
    }
}
