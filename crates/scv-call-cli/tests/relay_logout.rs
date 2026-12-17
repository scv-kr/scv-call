mod common;

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::TempDir;
use scv_call_relay::auth::RelayAuth;
use serde_json::Value;

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: String,
}

struct FakeRelay {
    origin: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    handle: std::thread::JoinHandle<()>,
}

impl FakeRelay {
    fn start(responses: Vec<(u16, &'static str)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake relay");
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let handle = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            for (status, response_body) in responses {
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "fake relay request timed out");
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(err) => panic!("fake relay accept: {err}"),
                    }
                };
                let request = read_request(&mut stream);
                recorded.lock().unwrap().push(request);
                let reason = if status == 200 { "OK" } else { "ERROR" };
                write!(
                    stream,
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                    response_body.len()
                )
                .unwrap();
                stream.flush().unwrap();
            }
        });
        Self {
            origin,
            requests,
            handle,
        }
    }

    fn finish(self) -> Vec<RecordedRequest> {
        self.handle.join().expect("fake relay thread");
        Arc::try_unwrap(self.requests)
            .expect("fake relay request ownership")
            .into_inner()
            .unwrap()
    }
}

fn read_request(stream: &mut TcpStream) -> RecordedRequest {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request_line = String::new();
    reader.read_line(&mut request_line).unwrap();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap().to_string();
    let path = parts.next().unwrap().to_string();
    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.split_once(':').expect("HTTP header");
        headers.insert(name.to_ascii_lowercase(), value.trim().to_string());
    }
    let length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    RecordedRequest {
        method,
        path,
        headers,
        body: String::from_utf8(body).unwrap(),
    }
}

fn fake_systemctl(dir: &Path) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt as _;

    let program = dir.join("fake-systemctl");
    let log = dir.join("systemctl.log");
    std::fs::write(
        &program,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$SCV_CALL_SYSTEMCTL_LOG\"\nexit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    (program, log)
}

fn scv_call_command(state: &Path, home: &Path, systemctl: &Path, log: &Path) -> Command {
    let mut command = human_command(state, home, systemctl, log);
    command.arg("--json");
    command
}

fn human_command(state: &Path, home: &Path, systemctl: &Path, log: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_scv-call"));
    command
        .arg("--state-dir")
        .arg(state)
        .env("HOME", home)
        .env("SCV_CALL_SYSTEMCTL", systemctl)
        .env("SCV_CALL_SYSTEMCTL_LOG", log)
        .env_remove("SCV_CALL_STATE_DIR");
    command
}

fn seed_relay_state(state: &Path, origin: &str) -> String {
    use std::os::unix::fs::PermissionsExt as _;

    let relay = state.join("relay");
    std::fs::create_dir_all(&relay).unwrap();
    std::fs::set_permissions(&relay, std::fs::Permissions::from_mode(0o700)).unwrap();
    let account = relay.join("account.json");
    std::fs::write(
        &account,
        serde_json::to_vec(&serde_json::json!({
            "origin": origin,
            "user_id": "u1",
            "channel_id": "c1",
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::set_permissions(&account, std::fs::Permissions::from_mode(0o600)).unwrap();
    let session = relay.join("session.json");
    std::fs::write(&session, "null").unwrap();
    std::fs::set_permissions(&session, std::fs::Permissions::from_mode(0o600)).unwrap();
    RelayAuth::open(state, origin).unwrap().key().kid()
}

fn seed_unit(home: &Path) {
    let unit = home.join(".config/systemd/user/scv-call.service");
    std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
    let state = home.join(".scv-call");
    std::fs::write(
        unit,
        format!(
            "ExecStart=/opt/scv-call --state-dir {:?} service run\n",
            state
        ),
    )
    .unwrap();
}

fn assert_local_state_exists(state: &Path, expected: bool) {
    for name in ["account.json", "device.json", "session.json"] {
        assert_eq!(state.join("relay").join(name).exists(), expected, "{name}");
    }
}

fn systemctl_calls(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn logout_preserves_local_state_during_enrollment() {
    let temp = TempDir::new("relay-logout-locked");
    let home = temp.path().join("home");
    let state = home.join(".scv-call");
    seed_relay_state(&state, "http://127.0.0.1:9");
    seed_unit(&home);
    let (systemctl, log) = fake_systemctl(temp.path());
    let lock = std::fs::File::create(state.join("service.lock")).unwrap();
    lock.lock().unwrap();

    let output = scv_call_command(&state, &home, &systemctl, &log)
        .args(["relay", "logout", "--force"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let value: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(value["error"]["code"], "invalid_argument");
    assert_eq!(
        value["error"]["message"],
        "Another scv-call login or service install is in progress."
    );
    assert_eq!(
        value["next_step"],
        "Wait for it to finish, then retry `scv-call relay logout`."
    );

    let output = human_command(&state, &home, &systemctl, &log)
        .args(["relay", "logout"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains(value["error"]["message"].as_str().unwrap()));
    assert!(stderr.contains(value["next_step"].as_str().unwrap()));
    assert_local_state_exists(&state, true);
    assert!(systemctl_calls(&log).is_empty());
}

#[test]
fn logout_removes_the_signed_server_device_then_service_and_local_state() {
    let temp = TempDir::new("relay-logout-success");
    let home = temp.path().join("home");
    let state = home.join(".scv-call");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let relay = FakeRelay::start(vec![(200, r#"{"removed":true}"#)]);
    let old_kid = seed_relay_state(&state, &relay.origin);
    seed_unit(&home);
    let (systemctl, log) = fake_systemctl(temp.path());

    let output = scv_call_command(&state, &home, &systemctl, &log)
        .args(["relay", "logout"])
        .output()
        .expect("run relay logout");
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["server_device_removed"], true);
    assert_eq!(value["service_uninstalled"], true);

    let requests = relay.finish();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/auth/app/device/remove");
    assert_eq!(request.body, "{}");
    assert_eq!(request.headers["content-type"], "application/json");
    assert_eq!(request.headers["x-scv-key-id"], old_kid);
    for header in ["x-scv-timestamp", "x-scv-nonce", "x-scv-signature"] {
        assert!(!request.headers[header].is_empty(), "missing {header}");
    }
    assert!(!request.headers.contains_key("x-scv-user-id"));
    assert_local_state_exists(&state, false);
    assert!(!home.join(".config/systemd/user/scv-call.service").exists());
    assert_eq!(
        systemctl_calls(&log),
        [
            "--user disable --now scv-call.service",
            "--user daemon-reload"
        ]
    );
}

#[test]
fn logout_leaves_service_alone_for_non_default_state_dir() {
    let temp = TempDir::new("relay-logout-non-default");
    let state = temp.path().join("other-state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let relay = FakeRelay::start(vec![(200, r#"{"removed":true}"#)]);
    seed_relay_state(&state, &relay.origin);
    seed_unit(&home);
    let (systemctl, log) = fake_systemctl(temp.path());

    let output = scv_call_command(&state, &home, &systemctl, &log)
        .args(["relay", "logout"])
        .output()
        .expect("run non-default relay logout");
    assert!(output.status.success());
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["server_device_removed"], true);
    assert_eq!(value["service_uninstalled"], false);
    assert_eq!(relay.finish().len(), 1);
    assert_local_state_exists(&state, false);
    assert!(home.join(".config/systemd/user/scv-call.service").exists());
    assert!(systemctl_calls(&log).is_empty());
}

#[test]
fn logout_completes_local_cleanup_with_warning_when_systemd_unavailable() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = TempDir::new("relay-logout-no-systemd");
    let home = temp.path().join("home");
    let state = home.join(".scv-call");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let relay = FakeRelay::start(vec![(200, r#"{"removed":true}"#)]);
    seed_relay_state(&state, &relay.origin);
    seed_unit(&home);

    let failing_systemctl = temp.path().join("failing-systemctl");
    std::fs::write(
        &failing_systemctl,
        "#!/bin/sh\necho 'System has not been booted with systemd' >&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&failing_systemctl, std::fs::Permissions::from_mode(0o700)).unwrap();
    let log = temp.path().join("systemctl.log");

    let output = scv_call_command(&state, &home, &failing_systemctl, &log)
        .args(["relay", "logout"])
        .output()
        .expect("run relay logout without systemd");
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["logged_in"], false);
    assert_eq!(value["server_device_removed"], true);
    assert_eq!(value["service_uninstalled"], false);
    assert!(
        value["warning"]
            .as_str()
            .is_some_and(|w| w.contains("scv-call.service")),
        "missing service warning: {value}"
    );
    assert!(output.stderr.is_empty());
    assert_eq!(relay.finish().len(), 1);
    assert_local_state_exists(&state, false);
}

#[test]
fn logout_server_failure_preserves_local_state_and_service() {
    let temp = TempDir::new("relay-logout-failure");
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let relay = FakeRelay::start(vec![(500, r#"{"error":"SCV_TEST"}"#)]);
    seed_relay_state(&state, &relay.origin);
    seed_unit(&home);
    let (systemctl, log) = fake_systemctl(temp.path());

    let output = scv_call_command(&state, &home, &systemctl, &log)
        .args(["relay", "logout"])
        .output()
        .expect("run failed relay logout");
    assert!(!output.status.success());
    assert_eq!(relay.finish().len(), 1);
    assert_local_state_exists(&state, true);
    assert!(home.join(".config/systemd/user/scv-call.service").exists());
    assert!(systemctl_calls(&log).is_empty());
}

#[test]
fn logout_preserves_unit_for_other_state_dir() {
    let temp = TempDir::new("relay-logout-other-unit");
    let home = temp.path().join("home");
    let state = home.join(".scv-call");
    std::fs::create_dir_all(&state).unwrap();
    seed_relay_state(&state, "http://127.0.0.1:9");
    let unit = home.join(".config/systemd/user/scv-call.service");
    std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
    let contents = format!("ExecStart=/opt/scv-call --state-dir {:?} service run", home);
    std::fs::write(&unit, &contents).unwrap();
    let (systemctl, log) = fake_systemctl(temp.path());
    let output = scv_call_command(&state, &home, &systemctl, &log)
        .args(["relay", "logout", "--force"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["service_uninstalled"], false);
    assert!(output.stderr.is_empty());
    assert!(
        value["warning"]
            .as_str()
            .unwrap()
            .contains("The service state directory does not match.")
    );
    assert!(systemctl_calls(&log).is_empty());
    assert_eq!(std::fs::read_to_string(unit).unwrap(), contents);
    assert_local_state_exists(&state, false);
}

#[test]
fn logout_force_skips_server_and_warns_while_deleting_local_state() {
    let temp = TempDir::new("relay-logout-force");
    let home = temp.path().join("home");
    let state = home.join(".scv-call");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    seed_relay_state(&state, "http://127.0.0.1:9");
    seed_unit(&home);
    let (systemctl, log) = fake_systemctl(temp.path());

    let output = scv_call_command(&state, &home, &systemctl, &log)
        .args(["relay", "logout", "--force"])
        .output()
        .expect("run forced relay logout");
    assert!(output.status.success());
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        value["warning"]
            .as_str()
            .unwrap()
            .contains("server device remains registered")
    );
    assert_eq!(value["forced"], true);
    assert_eq!(value["server_device_removed"], false);
    assert_eq!(value["service_uninstalled"], true);
    assert_local_state_exists(&state, false);
    assert!(!home.join(".config/systemd/user/scv-call.service").exists());
    assert_eq!(
        systemctl_calls(&log),
        [
            "--user disable --now scv-call.service",
            "--user daemon-reload"
        ]
    );
}

#[test]
fn login_new_key_removes_the_old_device_before_starting_enrollment() {
    let temp = TempDir::new("relay-new-key-remove");
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let relay = FakeRelay::start(vec![
        (200, r#"{"removed":true}"#),
        (500, r#"{"error":"SCV_TEST_STOP_AFTER_REMOVE"#),
    ]);
    let old_kid = seed_relay_state(&state, &relay.origin);
    let (systemctl, log) = fake_systemctl(temp.path());

    let output = scv_call_command(&state, &home, &systemctl, &log)
        .args(["relay", "login", "--new-key", "--origin", &relay.origin])
        .output()
        .expect("run new-key login through remove");
    assert!(!output.status.success(), "test stops at enrollment start");

    let origin = relay.origin.clone();
    let requests = relay.finish();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].path, "/auth/app/device/remove");
    assert_eq!(requests[0].headers["x-scv-key-id"], old_kid);
    assert_eq!(requests[1].path, "/auth/app/login");
    let new_kid = &requests[1].headers["x-scv-key-id"];
    assert_ne!(new_kid, &old_kid);
    assert_eq!(
        RelayAuth::open(&state, &origin).unwrap().key().kid(),
        new_kid.clone()
    );
    assert!(!state.join("relay/account.json").exists());
}

#[test]
fn login_new_key_aborts_and_preserves_local_key_when_server_remove_fails() {
    for response in [
        (500, r#"{"error":"SCV_TEST_REMOVE_FAIL"}"#),
        (401, r#"{"error":"SCV_UNAUTHORIZED"}"#),
        (403, r#"{"error":"SCV_FORBIDDEN"}"#),
        (404, "not found"),
        (404, r#"{"error":"SCV_DEVICE_REVOKED"}"#),
        (200, r#"{"removed":false}"#),
    ] {
        assert_failed_removal_preserves_key(response);
    }
}

fn assert_failed_removal_preserves_key(response: (u16, &'static str)) {
    let temp = TempDir::new("relay-new-key-remove-fail");
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let relay = FakeRelay::start(vec![response]);
    let old_kid = seed_relay_state(&state, &relay.origin);
    let (systemctl, log) = fake_systemctl(temp.path());

    let output = human_command(&state, &home, &systemctl, &log)
        .args(["relay", "login", "--new-key", "--origin", &relay.origin])
        .output()
        .expect("run new-key login with failing remove");
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--force"),
        "{response:?}"
    );
    let origin = relay.origin.clone();
    let requests = relay.finish();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/auth/app/device/remove");
    assert_local_state_exists(&state, true);
    assert_eq!(
        RelayAuth::open(&state, &origin).unwrap().key().kid(),
        old_kid
    );
}

#[test]
fn login_new_key_proceeds_when_server_reports_already_revoked() {
    let temp = TempDir::new("relay-new-key-revoked");
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let relay = FakeRelay::start(vec![
        (401, r#"{"error":"SCV_DEVICE_REVOKED"}"#),
        (500, r#"{"error":"SCV_TEST_STOP_AFTER_FORGET"}"#),
    ]);
    let old_kid = seed_relay_state(&state, &relay.origin);
    let (systemctl, log) = fake_systemctl(temp.path());

    let output = scv_call_command(&state, &home, &systemctl, &log)
        .args(["relay", "login", "--new-key", "--origin", &relay.origin])
        .output()
        .expect("run new-key login with revoked device");
    assert!(!output.status.success());
    let error: Value = serde_json::from_slice(&output.stderr).expect("single login error");
    assert!(error["error"]["code"].is_string());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("already absent from the server"),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let origin = relay.origin.clone();
    let requests = relay.finish();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].path, "/auth/app/device/remove");
    assert_eq!(requests[1].path, "/auth/app/login");
    assert_ne!(
        RelayAuth::open(&state, &origin).unwrap().key().kid(),
        old_kid
    );
    assert!(!state.join("relay/account.json").exists());
}

#[test]
fn login_new_key_force_deletes_local_key_when_server_remove_fails() {
    let temp = TempDir::new("relay-new-key-force");
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let relay = FakeRelay::start(vec![
        (500, r#"{"error":"SCV_TEST_REMOVE_FAIL"}"#),
        (500, r#"{"error":"SCV_TEST_STOP_AFTER_FORGET"}"#),
    ]);
    let old_kid = seed_relay_state(&state, &relay.origin);
    let (systemctl, log) = fake_systemctl(temp.path());

    let output = scv_call_command(&state, &home, &systemctl, &log)
        .args([
            "relay",
            "login",
            "--new-key",
            "--force",
            "--origin",
            &relay.origin,
        ])
        .output()
        .expect("run forced new-key login");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--force"));
    let origin = relay.origin.clone();
    let requests = relay.finish();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].path, "/auth/app/device/remove");
    assert_eq!(requests[1].path, "/auth/app/login");
    assert_ne!(
        RelayAuth::open(&state, &origin).unwrap().key().kid(),
        old_kid
    );
    assert!(!state.join("relay/account.json").exists());
}

#[test]
fn logout_treats_revoked_device_as_already_gone_and_cleans_local_state() {
    let temp = TempDir::new("relay-logout-revoked");
    let home = temp.path().join("home");
    let state = home.join(".scv-call");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let relay = FakeRelay::start(vec![(401, r#"{"error":"SCV_DEVICE_REVOKED"}"#)]);
    seed_relay_state(&state, &relay.origin);
    seed_unit(&home);
    let (systemctl, log) = fake_systemctl(temp.path());

    let output = scv_call_command(&state, &home, &systemctl, &log)
        .args(["relay", "logout"])
        .output()
        .expect("run relay logout for revoked device");
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["logged_in"], false);
    assert_eq!(value["server_device_removed"], true);
    assert_eq!(value["service_uninstalled"], true);
    assert!(
        value["warning"]
            .as_str()
            .is_some_and(|warning| warning.contains("already gone")),
        "{value}"
    );
    assert_eq!(relay.finish().len(), 1);
    assert_local_state_exists(&state, false);
    assert!(!home.join(".config/systemd/user/scv-call.service").exists());
    assert_eq!(
        systemctl_calls(&log),
        [
            "--user disable --now scv-call.service",
            "--user daemon-reload"
        ]
    );

    // A status read after logout must not create a new device key.
    let status = scv_call_command(&state, &home, &systemctl, &log)
        .args(["relay", "status"])
        .output()
        .expect("run relay status after logout");
    assert!(status.status.success());
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["logged_in"], false, "{status}");
    assert!(!state.join("relay").join("device.json").exists());
}

/// `relay status` and `relay run` with no account report "not logged in"
/// without writing a device key into the state directory.
#[test]
fn relay_status_and_run_without_account_do_not_create_device_key() {
    let temp = TempDir::new("relay-status-no-account");
    let home = temp.path().join("home");
    let state = home.join(".scv-call");
    std::fs::create_dir_all(&state).unwrap();
    let (systemctl, log) = fake_systemctl(temp.path());

    let status = scv_call_command(&state, &home, &systemctl, &log)
        .args(["relay", "status"])
        .output()
        .expect("run relay status");
    assert!(
        status.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&status.stderr)
    );
    let value: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(value["logged_in"], false, "{value}");

    let run = human_command(&state, &home, &systemctl, &log)
        .args(["relay", "run"])
        .output()
        .expect("run relay run");
    assert!(!run.status.success());
    assert!(
        String::from_utf8_lossy(&run.stderr).contains("No relay account is logged in"),
        "stderr={}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(!state.join("relay").join("device.json").exists());
}

fn failing_systemctl(dir: &Path) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt as _;

    let program = dir.join("failing-systemctl");
    let log = dir.join("systemctl.log");
    std::fs::write(
        &program,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$SCV_CALL_SYSTEMCTL_LOG\"\necho 'no dbus' >&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    (program, log)
}

const LOGIN_RESPONSE: &str = r#"{"login_id":"login_test","user_code":"LOGIN-CODE","verification_uri":"http://127.0.0.1/verify","interval":2,"expires_in":300}"#;
const POLL_APPROVED: &str =
    r#"{"status":"approved","identity_token":"identity_test","user_id":"u_login"}"#;

#[test]
fn relay_login_reports_service_failure_in_json_and_exits_nonzero() {
    let temp = TempDir::new("relay-login-service-json");
    let home = temp.path().join("home");
    let state = home.join(".scv-call");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let relay = FakeRelay::start(vec![(200, LOGIN_RESPONSE), (200, POLL_APPROVED)]);
    let (systemctl, log) = failing_systemctl(temp.path());
    std::fs::write(state.join("service.json"), r#"{"relay_connected":true,"relay_error":"revoked","relay_error_permanent":true,"relay_error_kind":"device_revoked"}"#).unwrap();

    let output = scv_call_command(&state, &home, &systemctl, &log)
        .args(["relay", "login", "--origin", &relay.origin])
        .output()
        .expect("run relay login with failing service");
    assert!(
        !output.status.success(),
        "service failure must exit nonzero"
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["user_id"], "u_login");
    assert!(
        value["service_error"]
            .as_str()
            .is_some_and(|err| err.contains("no dbus") || err.contains("daemon-reload")),
        "{value}"
    );
    assert!(
        value["next_step"]
            .as_str()
            .is_some_and(|step| step.contains("scv-call service install")),
        "{value}"
    );
    assert_eq!(relay.finish().len(), 2);
    assert!(state.join("relay/account.json").exists());
    let status = scv_call_command(&state, &home, &systemctl, &log)
        .args(["relay", "status"])
        .output()
        .unwrap();
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["logged_in"], true, "{status}");
    assert!(status["next_step"].is_null());
}

#[test]
fn relay_login_reports_service_failure_in_human_output_and_exits_nonzero() {
    let temp = TempDir::new("relay-login-service-human");
    let home = temp.path().join("home");
    let state = home.join(".scv-call");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let relay = FakeRelay::start(vec![(200, LOGIN_RESPONSE), (200, POLL_APPROVED)]);
    let (systemctl, log) = failing_systemctl(temp.path());

    let output = human_command(&state, &home, &systemctl, &log)
        .args(["relay", "login", "--origin", &relay.origin])
        .output()
        .expect("run human relay login with failing service");
    assert!(
        !output.status.success(),
        "service failure must exit nonzero"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stdout.contains("Logged in"), "stdout={stdout}");
    assert!(stdout.contains("Service error:"), "stdout={stdout}");
    assert!(
        stdout.contains("Next step:") && stdout.contains("scv-call service install"),
        "stdout={stdout}"
    );
    assert!(
        stderr.contains("Failed to install or start the service"),
        "stderr={stderr}"
    );
    assert_eq!(relay.finish().len(), 2);
}

/// The login code and URL come from the relay server; human output escapes
/// control characters so a server cannot drive the user's terminal.
#[test]
fn relay_login_escapes_server_text_in_human_output() {
    let temp = TempDir::new("relay-login-escape");
    let home = temp.path().join("home");
    let state = home.join(".scv-call");
    std::fs::create_dir_all(&state).unwrap();
    let login = r#"{"login_id":"login_test","user_code":"LOGIN\u001b]0;pwned\u0007CODE","verification_uri":"http://127.0.0.1/verify","interval":2,"expires_in":300}"#;
    let relay = FakeRelay::start(vec![(200, login), (200, POLL_APPROVED)]);
    let (systemctl, log) = failing_systemctl(temp.path());

    let output = human_command(&state, &home, &systemctl, &log)
        .args(["relay", "login", "--origin", &relay.origin])
        .output()
        .expect("run human relay login");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.stderr.contains(&0x1b),
        "raw ESC in stderr={stderr:?}"
    );
    assert!(!output.stdout.contains(&0x1b), "raw ESC in stdout");
    assert!(stderr.contains("\\u{1b}"), "stderr={stderr}");
    assert_eq!(relay.finish().len(), 2);
}
