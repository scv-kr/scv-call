mod common;
use common::{TempDir, assert_cli_stdout};

#[test]
fn empty_assistant_list_explains_how_to_connect() {
    let temp = TempDir::new("assistant-list-empty");
    assert_cli_stdout(
        temp.path(),
        &["assistant", "list"],
        "No assistants registered. Run `scv-call connect <dot|muse|grokbot|duet|gemini-agent>` to add one.\n",
    );
}
