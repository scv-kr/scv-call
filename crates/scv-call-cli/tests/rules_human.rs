mod common;
use common::{TempDir, assert_cli_stdout};
use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn rules_text_file_dash_reads_stdin_instead_of_a_file_named_dash() {
    let temp = TempDir::new("rules-stdin");
    let state = temp.path().join("state");
    std::fs::write(temp.path().join("-"), "Wrong file").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .current_dir(temp.path())
        .arg("--state-dir")
        .arg(&state)
        .args(["assistant", "rules", "set", "--default", "--text-file", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"First\nSecond")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_cli_stdout(
        &state,
        &["assistant", "rules", "show"],
        "Default rules:\n  First\n  Second\n",
    );
}

#[test]
fn human_rules_output_shows_default_and_per_assistant_rules() {
    let temp = TempDir::new("rules-human");
    let state = temp.path();
    assert_cli_stdout(
        state,
        &["assistant", "rules", "show"],
        "No assistant rules configured. Run `scv-call assistant rules set --help` to add one.\n",
    );
    let default = "Default rules:\n  Keep changes small.\n  Add tests.\n";
    assert_cli_stdout(
        state,
        &[
            "assistant",
            "rules",
            "set",
            "--default",
            "--text",
            "Keep changes small.\nAdd tests.",
        ],
        &format!("Assistant rules updated.\n{default}"),
    );
    let populated = format!("{default}Assistant worker:\n  Branch: work\n  Review first.\n");
    assert_cli_stdout(
        state,
        &[
            "assistant",
            "rules",
            "set",
            "worker",
            "--branch",
            "work",
            "--text",
            "Review first.",
        ],
        &format!("Assistant rules updated.\n{populated}"),
    );
    assert_cli_stdout(state, &["assistant", "rules", "show"], &populated);
}
