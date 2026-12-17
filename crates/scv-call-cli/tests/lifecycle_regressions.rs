//! Regression tests for the issue #20 bug hunt (service, connect and relay
//! commands).

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::TempDir;
use serde_json::json;

struct FakeSystemctl {
    program: PathBuf,
    loginctl: PathBuf,
    log: PathBuf,
}

impl FakeSystemctl {
    fn new(dir: &Path) -> Self {
        use std::os::unix::fs::PermissionsExt as _;

        let program = dir.join("fake-systemctl");
        let loginctl = dir.join("fake-loginctl");
        let log = dir.join("systemctl.log");
        std::fs::write(
            &program,
            "#!/bin/sh\n\
printf '%s\\n' \"$*\" >> \"$SCV_CALL_SYSTEMCTL_LOG\"\n\
if [ \"$2\" = is-active ]; then exit 3; fi\n\
exit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(&loginctl, "#!/bin/sh\nprintf 'yes\\n'\n").unwrap();
        std::fs::set_permissions(&loginctl, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            program,
            loginctl,
            log,
        }
    }

    fn command(&self, home: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_scv-call"));
        command
            .arg("--json")
            .env("HOME", home)
            .env_remove("SCV_CALL_STATE_DIR")
            .env("SCV_CALL_SYSTEMCTL", &self.program)
            .env("SCV_CALL_LOGINCTL", &self.loginctl)
            .env("SCV_CALL_SYSTEMCTL_LOG", &self.log)
            .env("USER", "scv-call-test");
        command
    }
}

fn fake_relay_account(state_dir: &Path) {
    use std::os::unix::fs::PermissionsExt as _;

    let relay = state_dir.join("relay");
    std::fs::create_dir_all(&relay).unwrap();
    let path = relay.join("account.json");
    std::fs::write(
        &path,
        json!({ "origin": "https://scv.email", "user_id": "u1", "channel_id": "c1" }).to_string(),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

/// A failed state write used to leave `<name>.tmp-<pid>-<n>` files behind in
/// the state directory on every install.
#[test]
fn failed_state_write_leaves_no_temporary_file() {
    let temp = TempDir::new("tmp-leak");
    let home = temp.path().join("home");
    let state = temp.path().join("state");
    std::fs::create_dir_all(&home).unwrap();
    fake_relay_account(&state);
    // A directory where service-state.json belongs makes the rename fail.
    std::fs::create_dir_all(state.join("service-state.json")).unwrap();
    let fake = FakeSystemctl::new(temp.path());

    let output = fake
        .command(&home)
        .arg("--state-dir")
        .arg(&state)
        .args(["service", "install"])
        .output()
        .unwrap();

    // The install outcome is not the point: every state write must clean up.
    // With --json the status-record warning is not printed (stderr is
    // reserved for one JSON error), so only the outcome is checked here.
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("Failed to record service status"),
        "{stderr}"
    );
    let leftovers: Vec<String> = std::fs::read_dir(&state)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}
