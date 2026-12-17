use super::write_json;

#[test]
fn write_json_removes_temp_file_when_rename_fails() {
    let dir = std::env::temp_dir().join(format!(
        "scv-call-approver-write-json-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let target = dir.join("config.json");
    std::fs::create_dir_all(&target).unwrap();

    let err = write_json(&target, &serde_json::json!({"ok": true}));
    assert!(err.is_err(), "rename onto a directory must fail");

    let leftover: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        leftover.is_empty(),
        "expected no leftover temp files, found {leftover:?}"
    );
}
