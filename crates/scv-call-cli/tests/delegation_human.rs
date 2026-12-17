mod common;
use common::{TempDir, assert_cli_stdout};

#[test]
fn human_delegation_status_tracks_on_and_off() {
    let temp = TempDir::new("delegation-human");
    for (command, expected) in [
        ("status", "disabled"),
        ("on", "enabled"),
        ("status", "enabled"),
        ("off", "disabled"),
        ("status", "disabled"),
    ] {
        assert_cli_stdout(
            temp.path(),
            &["delegation", command],
            &format!("Delegation is {expected}.\n"),
        );
    }
}
