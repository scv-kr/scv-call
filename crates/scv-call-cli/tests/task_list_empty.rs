mod common;
use common::{TempDir, assert_cli_stdout};

#[test]
fn empty_task_list_explains_how_to_create_a_task() {
    let temp = TempDir::new("task-list-empty");
    assert_cli_stdout(
        temp.path(),
        &["task", "list"],
        "No tasks yet. Run `scv-call task create --help` to create one.\n",
    );
}

#[test]
fn empty_filtered_task_list_suggests_removing_filters() {
    let temp = TempDir::new("task-list-filter-empty");
    assert_cli_stdout(
        temp.path(),
        &["task", "list", "--state", "active"],
        "No tasks match these filters. Run `scv-call task list` without filters.\n",
    );
}
