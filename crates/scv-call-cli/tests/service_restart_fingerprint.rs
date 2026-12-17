//! Regression: a service restarted by hand (systemctl --user restart) after a
//! binary update must not be restarted again by the next ordinary call.

mod common;

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::TempDir;
use serde_json::{Value, json};

fn fake_systemctl(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt as _;

    let program = dir.join("fake-systemctl");
    let loginctl = dir.join("fake-loginctl");
    let log = dir.join("systemctl.log");
    std::fs::write(
        &program,
        "#!/bin/sh\n\
printf '%s\\n' \"$*\" >> \"$SCV_CALL_SYSTEMCTL_LOG\"\n\
if [ \"$2\" = is-active ]; then\n\
  if [ \"$SCV_CALL_FAKE_ACTIVE\" = 1 ]; then exit 0; fi\n\
  exit 3\n\
fi\n\
exit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(&loginctl, "#!/bin/sh\nprintf 'yes\\n'\n").unwrap();
    std::fs::set_permissions(&loginctl, std::fs::Permissions::from_mode(0o700)).unwrap();
    (program, loginctl, log)
}

fn calls(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn manual_restart_records_running_fingerprint_so_next_call_does_not_restart_again() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = TempDir::new("service-manual-restart-fingerprint");
    let home = temp.path().join("home");
    let state = home.join(".scv-call");
    let unit = home.join(".config/systemd/user/scv-call.service");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
    let installed = std::fs::canonicalize(env!("CARGO_BIN_EXE_scv-call")).unwrap();
    std::fs::write(
        &unit,
        format!("ExecStart={installed:?} --state-dir {state:?} service run\n"),
    )
    .unwrap();
    // The fingerprint of the binary installed before the update.
    std::fs::write(
        state.join("service-install.json"),
        json!({ "exe_path": installed, "exe_mtime_ns": "1", "exe_size": 1 }).to_string(),
    )
    .unwrap();
    let relay = state.join("relay");
    std::fs::create_dir_all(&relay).unwrap();
    let account = relay.join("account.json");
    std::fs::write(
        &account,
        json!({ "origin": "http://127.0.0.1:9", "user_id": "u1", "channel_id": "c1" }).to_string(),
    )
    .unwrap();
    std::fs::set_permissions(&account, std::fs::Permissions::from_mode(0o600)).unwrap();
    let (systemctl, loginctl, log) = fake_systemctl(temp.path());
    let command = |active: &str| {
        let mut command = Command::new(&installed);
        command
            .arg("--state-dir")
            .arg(&state)
            .arg("--json")
            .env("HOME", &home)
            .env("SCV_CALL_SYSTEMCTL", &systemctl)
            .env("SCV_CALL_LOGINCTL", &loginctl)
            .env("SCV_CALL_SYSTEMCTL_LOG", &log)
            .env("SCV_CALL_FAKE_ACTIVE", active)
            .env("USER", "scv-call-test");
        command
    };

    // systemd starts the new binary after a manual restart. Keep the server
    // port busy so the service run ends right after startup.
    let _occupied = match std::net::TcpListener::bind("127.0.0.1:8787") {
        Ok(listener) => Some(listener),
        Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => None,
        Err(err) => panic!("bind service regression port: {err}"),
    };
    let output = command("0").args(["service", "run"]).output().unwrap();
    assert!(!output.status.success());
    let recorded: Value =
        serde_json::from_slice(&std::fs::read(state.join("service-install.json")).unwrap())
            .unwrap();
    assert_eq!(recorded["exe_path"], installed.to_str().unwrap());
    assert_ne!(recorded["exe_mtime_ns"], "1", "{recorded}");
    assert_eq!(
        recorded["exe_size"],
        std::fs::metadata(&installed).unwrap().len()
    );

    // The next ordinary call sees an active service running the installed binary.
    let mut child = command("1")
        .args(["mcp", "--admin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {"protocolVersion": "2025-03-26"},
    });
    writeln!(stdin, "{request}").unwrap();
    stdin.flush().unwrap();
    let response: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    assert!(response["result"]["serverInfo"].is_object());
    let deadline = Instant::now() + Duration::from_secs(20);
    while !calls(&log)
        .iter()
        .any(|call| call.contains("is-active") || call.contains("restart"))
    {
        assert!(
            Instant::now() < deadline,
            "no service check: {:?}",
            calls(&log)
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(200));
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        !calls(&log).iter().any(|call| call.contains("restart")),
        "{:?}",
        calls(&log)
    );
}
