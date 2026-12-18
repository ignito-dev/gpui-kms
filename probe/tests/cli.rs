use std::io::Write;
use std::process::{Command, Output, Stdio};

fn probe() -> Command {
    Command::new(env!("CARGO_BIN_EXE_gpui-kms-probe"))
}

fn render(input: &[u8]) -> Output {
    render_to(input, Stdio::piped())
}

fn render_to(input: &[u8], stdout: Stdio) -> Output {
    let mut child = probe()
        .arg("--text-from-json")
        .stdin(Stdio::piped())
        .stdout(stdout)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn render_saved_failure_locally_without_running_the_probe_again() {
    let args = [
        "--json",
        "--device",
        "/dev/null/missing",
        "--connector",
        "DSI-1",
        "--mode",
        "1280x720@59940",
        "--present",
        "0.01",
    ];
    let output = probe()
        .args(args)
        .env("VK_DRIVER_FILES", "/dev/null/missing")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(11));
    let mut json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["args"], serde_json::json!(args));
    assert_eq!(json["exit_code"], 11);
    assert_eq!(json["inventory"], "failed");
    assert_eq!(json["acquisition"], "skipped");
    assert_eq!(json["presentation"], "skipped");
    assert_eq!(json["release"], "skipped");
    json["kernel"] = "saved-board-kernel".into();
    let result = render(json.to_string().as_bytes());
    assert!(result.status.success());
    let text = String::from_utf8(result.stdout).unwrap();
    assert!(text.contains("saved-board-kernel"));
    assert!(text.contains("BLOCKER [11]"));
    assert!(text.contains("presentation skipped"));
    assert!(!text.contains("can run gpui-kms"));
    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let result = render_to(&output.stdout, full.into());
    assert_eq!(result.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&result.stderr).contains("writing stdout"));
}

#[test]
fn reject_incomplete_reports_and_invalid_invocations() {
    use std::os::unix::ffi::OsStrExt;
    let invalid = std::ffi::OsStr::from_bytes(b"\xff");
    assert_eq!(
        probe().arg(invalid).output().unwrap().status.code(),
        Some(2)
    );
    for invalid in [b"{".as_slice(), b"{}", b"null"] {
        let result = render(invalid);
        assert_eq!(result.status.code(), Some(2));
        assert!(result.stdout.is_empty());
        assert!(!result.stderr.is_empty());
    }
    for args in [
        ["--device", "--json"],
        ["--connector", "--acquire"],
        ["--device", ""],
        ["--help", "--text-from-json"],
        ["--present", "0"],
        ["--present", "NaN"],
        ["--present", "601"],
        ["--mode", "800x480@59.94"],
        ["--mode", "0x480@60000"],
        ["--text-from-json", "--json"],
    ] {
        let result = probe().args(args).output().unwrap();
        assert_eq!(result.status.code(), Some(2));
        assert!(result.stdout.is_empty());
    }
}
