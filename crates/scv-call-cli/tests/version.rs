use std::process::Command;

fn run(flag: &str) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .arg(flag)
        .output()
        .expect("run scv-call");
    assert!(out.status.success(), "{flag}: {out:?}");
    String::from_utf8(out.stdout).expect("utf-8 stdout")
}

#[test]
fn version_flags_print_the_crate_version_and_optional_commit() {
    let expected = format!("scv-call {}", env!("CARGO_PKG_VERSION"));
    for flag in ["--version", "-V"] {
        let line = run(flag);
        let line = line.trim_end();
        let rest = line
            .strip_prefix(&expected)
            .unwrap_or_else(|| panic!("{flag}: {line:?}"));
        assert!(
            rest.is_empty() || (rest.starts_with(" (") && rest.ends_with(')')),
            "{flag}: {line:?}"
        );
    }
}
