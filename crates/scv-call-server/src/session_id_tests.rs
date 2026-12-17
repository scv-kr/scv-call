//! Regression tests for issue #65 finding 4: MCP session ids must be
//! unguessable random tokens, not pid + timestamp + counter.

use super::*;
use std::collections::HashSet;

#[test]
fn session_ids_are_random_tokens() {
    let dir =
        std::env::temp_dir().join(format!("scv-call-server-session-id-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = Arc::new(FileStore::open(&dir).unwrap());
    let backend = Backend::new(store.clone(), App::new(store));

    let mut seen = HashSet::new();
    for _ in 0..64 {
        let id = backend.remember_session("muse", "2025-06-18");
        let token = id.strip_prefix("mcp-").expect("mcp- prefix");
        // 32 random bytes, base64url without padding.
        assert_eq!(token.len(), 43, "session id {id}");
        assert!(
            token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "session id {id}"
        );
        assert!(seen.insert(id), "duplicate session id");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
