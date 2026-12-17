mod common;
use common::{TempDir, assert_cli_stdout};

#[test]
fn json_contract_is_unchanged_byte_for_byte() {
    let temp = TempDir::new("human-output-json-contract");
    let state = temp.path();
    let dir = TempDir::new("human-output-json-workspace");
    for (args, bytes) in [
        (
            &["--json", "assistant", "list"][..],
            "{\"assistants\":[]}\n",
        ),
        (
            &["--json", "task", "list"][..],
            "{\"corrupt\":[],\"tasks\":[]}\n",
        ),
        (
            &[
                "--json",
                "check",
                "list",
                "--workspace",
                dir.path().to_str().unwrap(),
            ][..],
            "{\"checks\":[]}\n",
        ),
        (
            &["--json", "delegation", "status"][..],
            "{\n  \"delegation\": false\n}\n",
        ),
        (
            &["--json", "delegation", "on"][..],
            "{\n  \"delegation\": true\n}\n",
        ),
        (
            &["--json", "delegation", "off"][..],
            "{\n  \"delegation\": false\n}\n",
        ),
        (
            &["--json", "assistant", "rules", "show"][..],
            "{\n  \"assistants\": {}\n}\n",
        ),
        (
            &[
                "--json",
                "assistant",
                "rules",
                "set",
                "--default",
                "--text",
                "Run checks",
            ][..],
            "{\n  \"assistants\": {},\n  \"default\": \"Run checks\"\n}\n",
        ),
        (
            &["--json", "assistant", "rules", "show"][..],
            "{\n  \"assistants\": {},\n  \"default\": \"Run checks\"\n}\n",
        ),
        (
            &["--json", "approver", "status"][..],
            "{\"assistants\":{},\"recent\":[],\"rules\":[],\"sites\":{}}\n",
        ),
        (
            &[
                "--json",
                "approver",
                "allow",
                "--assistant",
                "fixture",
                "--action-contains",
                "Read fixture",
            ][..],
            "{\"rule\":{\"action_contains\":\"Read fixture\",\"assistant\":\"fixture\"},\"rules\":1}\n",
        ),
        (
            &["--json", "approver", "status"][..],
            "{\"assistants\":{},\"recent\":[],\"rules\":[{\"action_contains\":\"Read fixture\",\"assistant\":\"fixture\"}],\"sites\":{}}\n",
        ),
    ] {
        assert_cli_stdout(state, args, bytes);
    }
}
