mod common;
use common::{TempDir, assert_cli_stdout};

#[test]
fn empty_check_list_explains_how_to_add_a_check() {
    let temp = TempDir::new("check-list-empty");
    let workspace = TempDir::new("check-list-workspace");
    assert_cli_stdout(
        temp.path(),
        &[
            "check",
            "list",
            "--workspace",
            workspace.path().to_str().unwrap(),
        ],
        "No checks configured for this workspace. Run `scv-call check set --help` to add one.\n",
    );
}
