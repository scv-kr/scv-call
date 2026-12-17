mod common;

use std::process::Command;

use reqwest::StatusCode;
use scv_call_core::{NewTask, TaskKind, WakeMode};
use serde_json::{Value, json};

use common::{TestServer, fetch_token, tool};

#[tokio::test]
async fn signal_tracks_pending_accept_new_task_and_submit() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let secret = server
        .store
        .register_assistant("muse", WakeMode::PresenceHook)
        .unwrap();
    let binding = server.store.ensure_presence_binding("muse").unwrap();
    let signal_url = format!("{}/connect/{}/signal", server.base_url, binding.id);

    let idle_resp = client.get(&signal_url).send().await.unwrap();
    assert_eq!(idle_resp.status(), StatusCode::OK);
    assert_eq!(idle_resp.headers()["cache-control"], "no-store");
    assert_eq!(
        idle_resp.headers()["content-security-policy"],
        "default-src 'none'; frame-ancestors 'none'; base-uri 'none'"
    );
    assert_eq!(idle_resp.headers()["referrer-policy"], "no-referrer");
    assert_eq!(idle_resp.headers()["x-content-type-options"], "nosniff");
    let idle: Value = idle_resp.json().await.unwrap();
    assert_eq!(idle["pending"], false);
    let idle_cursor = idle["cursor"].as_str().unwrap().to_string();
    assert_eq!(idle_cursor.len(), 64);

    let ws = server.workspace("signal");
    let (task1, _) = server
        .app
        .create_task(NewTask {
            assistant: "muse".into(),
            kind: TaskKind::Review,
            workspace: ws.clone(),
            instructions: "TOP SECRET INSTRUCTION".into(),
        })
        .await
        .unwrap();

    let created_text = client
        .get(&signal_url)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!created_text.contains("TOP SECRET INSTRUCTION"));
    assert!(!created_text.contains(&task1.id));
    assert!(!created_text.contains(&secret));
    let created: Value = serde_json::from_str(&created_text).unwrap();
    assert_eq!(created["pending"], true);
    let created_cursor = created["cursor"].as_str().unwrap().to_string();
    assert_ne!(created_cursor, idle_cursor);

    let bearer = fetch_token(&client, &server.base_url, &secret).await;
    let (failed, _) = tool(
        &client,
        &server.base_url,
        &bearer,
        1,
        "get_assignment",
        json!({}),
    )
    .await;
    assert!(!failed);

    let accepted: Value = client
        .get(&signal_url)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(accepted["pending"], true);
    assert_eq!(
        accepted["cursor"].as_str(),
        Some(created_cursor.as_str()),
        "accepting a task must keep the signal cursor stable for rewake cooldown"
    );

    let (task2, _) = server
        .app
        .create_task(NewTask {
            assistant: "muse".into(),
            kind: TaskKind::Review,
            workspace: ws,
            instructions: "second review".into(),
        })
        .await
        .unwrap();
    let two_tasks: Value = client
        .get(&signal_url)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(two_tasks["pending"], true);
    assert_ne!(two_tasks["cursor"].as_str(), Some(created_cursor.as_str()));

    let (failed, _) = tool(
        &client,
        &server.base_url,
        &bearer,
        2,
        "submit_result",
        json!({"task_id": task1.id, "summary": "done 1", "checks": []}),
    )
    .await;
    assert!(!failed);
    let (failed, _) = tool(
        &client,
        &server.base_url,
        &bearer,
        3,
        "get_assignment",
        json!({}),
    )
    .await;
    assert!(!failed);
    let (failed, _) = tool(
        &client,
        &server.base_url,
        &bearer,
        4,
        "submit_result",
        json!({"task_id": task2.id, "summary": "done 2", "checks": []}),
    )
    .await;
    assert!(!failed);

    let cleared: Value = client
        .get(&signal_url)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cleared["pending"], false);
    assert_eq!(cleared["cursor"].as_str(), Some(idle_cursor.as_str()));

    server.cleanup();
}

#[tokio::test]
async fn revoked_invalid_and_non_get_presence_routes() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    server
        .store
        .register_assistant("muse", WakeMode::PresenceHook)
        .unwrap();
    let binding = server.store.ensure_presence_binding("muse").unwrap();

    for suffix in ["", "/hook.sh", "/signal"] {
        let bad = client
            .get(format!(
                "{}/connect/not-a-valid-hex{suffix}",
                server.base_url
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::NOT_FOUND);
        assert_eq!(bad.headers()["cache-control"], "no-store");

        let post = client
            .post(format!(
                "{}/connect/{}{suffix}",
                server.base_url, binding.id
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(post.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(post.headers()["allow"], "GET");
        assert_eq!(post.headers()["cache-control"], "no-store");
    }

    let missing_hex = "0".repeat(48);
    let missing = client
        .get(format!("{}/connect/{missing_hex}/signal", server.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::GONE);

    assert_eq!(server.store.revoke_presence_bindings("muse").unwrap(), 1);
    for suffix in ["", "/hook.sh", "/signal"] {
        let gone = client
            .get(format!(
                "{}/connect/{}{suffix}",
                server.base_url, binding.id
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(gone.status(), StatusCode::GONE);
        assert_eq!(gone.headers()["cache-control"], "no-store");
    }

    server.cleanup();
}

#[tokio::test]
async fn guide_and_hook_have_no_secrets_and_mcp_stays_authenticated() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let secret = server
        .store
        .register_assistant("muse", WakeMode::PresenceHook)
        .unwrap();
    let binding = server.store.ensure_presence_binding("muse").unwrap();

    let guide = client
        .get(format!("{}/connect/{}", server.base_url, binding.id))
        .send()
        .await
        .unwrap();
    assert_eq!(guide.status(), StatusCode::OK);
    let guide_text = guide.text().await.unwrap();
    assert!(guide_text.contains("PKCE"));
    assert!(guide_text.contains("HATCH_HOOK_RUNTIME"));
    assert!(guide_text.contains("get_assignment"));
    assert!(guide_text.contains("submit_result"));
    assert!(guide_text.contains("about every 30 seconds"));
    assert!(!guide_text.contains(&secret));

    let hook = client
        .get(format!(
            "{}/connect/{}/hook.sh",
            server.base_url, binding.id
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(hook.status(), StatusCode::OK);
    let hook_text = hook.text().await.unwrap();
    assert!(hook_text.contains("HATCH_HOOK_RUNTIME"));
    assert!(hook_text.contains("flock"));
    assert!(hook_text.contains(&format!(".local/state/scv-call/hook/{}", binding.id)));
    assert!(hook_text.contains("now - last < 120"));
    assert!(hook_text.contains("if (( now < last )); then last=0; fi"));
    assert!(!hook_text.contains(&secret));

    // Verify bash syntax and cooldown behavior using a simulated HATCH runtime.
    let hook_dir = server.state_dir.join("hook-test");
    let bin_dir = hook_dir.join("bin");
    let state_dir = hook_dir.join("state");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let mock_curl = bin_dir.join("curl");
    std::fs::write(
        &mock_curl,
        "#!/bin/sh\n[ \"${MOCK_CURL_FAIL:-0}\" = 1 ] && exit 22\nprintf '%s' \"${MOCK_SIGNAL:-}\"\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&mock_curl, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let runtime = hook_dir.join("runtime.sh");
    std::fs::write(
        &runtime,
        "silent() { printf 'silent:%s\\n' \"$1\"; }\nwake() { printf 'wake:%s:%s\\n' \"$1\" \"$2\"; }\n",
    )
    .unwrap();
    let script = hook_dir.join("hook.sh");
    std::fs::write(&script, &hook_text).unwrap();
    let syntax = Command::new("bash")
        .args(["-n"])
        .arg(&script)
        .status()
        .unwrap();
    assert!(syntax.success(), "hook.sh must pass bash -n");

    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let run_hook = |sig: &str, fail: bool| -> String {
        let out = Command::new("bash")
            .arg(&script)
            .env("PATH", &path_env)
            .env("HATCH_HOOK_RUNTIME", &runtime)
            .env("SCV_CALL_HOOK_STATE_DIR", &state_dir)
            .env("MOCK_SIGNAL", sig)
            .env("MOCK_CURL_FAIL", if fail { "1" } else { "0" })
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    assert!(run_hook(r#"{"pending":false,"cursor":"a"}"#, false).starts_with("silent:"));
    assert!(run_hook(r#"{"pending":true,"cursor":"a"}"#, false).starts_with("wake:"));
    assert!(run_hook(r#"{"pending":true,"cursor":"a"}"#, false).starts_with("silent:"));
    std::fs::write(state_dir.join("time"), "0").unwrap();
    assert!(run_hook(r#"{"pending":true,"cursor":"a"}"#, false).starts_with("wake:"));
    assert!(run_hook(r#"{"pending":true,"cursor":"b"}"#, false).starts_with("wake:"));
    assert!(run_hook("malformed", false).starts_with("silent:"));
    assert!(run_hook(r#"{"pending":true,"cursor":"c"}"#, true).starts_with("silent:"));
    // A clock rollback must not keep the hook silent for the cooldown window.
    std::fs::write(state_dir.join("time"), "4102444800").unwrap();
    assert!(run_hook(r#"{"pending":true,"cursor":"b"}"#, false).starts_with("wake:"));

    // /mcp still requires authentication, and unrelated /connect paths stay closed.
    let unauth = client
        .post(format!("{}/mcp", server.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    let extra = client
        .get(format!("{}/connect/{}/other", server.base_url, binding.id))
        .send()
        .await
        .unwrap();
    assert_eq!(extra.status(), StatusCode::NOT_FOUND);

    server.cleanup();
}

#[tokio::test]
async fn wake_fails_when_binding_revoked_and_reregister_or_mode_change_returns_410() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    server
        .store
        .register_assistant("muse", WakeMode::PresenceHook)
        .unwrap();
    let binding = server.store.ensure_presence_binding("muse").unwrap();
    let ws = server.workspace("wake-fail");

    // Active binding -> Pending with explicit non-verified wording.
    let (task1, outcome1) = server
        .app
        .create_task(NewTask {
            assistant: "muse".into(),
            kind: TaskKind::Review,
            workspace: ws.clone(),
            instructions: "check active".into(),
        })
        .await
        .unwrap();
    assert_eq!(
        outcome1,
        scv_call_wake::WakeOutcome::Pending {
            reason: "presence link active; the assistant's hook checks every 30s (hook installation is not verified by scv-call)".into(),
        }
    );
    assert_eq!(task1.state, scv_call_core::TaskState::WakeRequested);

    // Revoke binding -> wake returns Failed and task transitions to WakeFailed.
    assert_eq!(server.store.revoke_presence_bindings("muse").unwrap(), 1);
    let (task2, outcome2) = server
        .app
        .create_task(NewTask {
            assistant: "muse".into(),
            kind: TaskKind::Review,
            workspace: ws,
            instructions: "check revoked".into(),
        })
        .await
        .unwrap();
    assert_eq!(
        outcome2,
        scv_call_wake::WakeOutcome::Failed {
            reason: "no active presence link; run scv-call assistant connect-link muse".into(),
        }
    );
    assert_eq!(task2.state, scv_call_core::TaskState::WakeFailed);

    // Re-issue binding, then re-register assistant -> old signal returns 410.
    let active = server.store.ensure_presence_binding("muse").unwrap();
    let old_signal = format!("{}/connect/{}/signal", server.base_url, active.id);
    assert_eq!(
        client.get(&old_signal).send().await.unwrap().status(),
        StatusCode::OK
    );
    server
        .store
        .register_assistant("muse", WakeMode::PresenceHook)
        .unwrap();
    assert_eq!(
        client.get(&old_signal).send().await.unwrap().status(),
        StatusCode::GONE
    );

    // Re-issue binding, then switch wake mode to Poll -> signal returns 410.
    let active2 = server.store.ensure_presence_binding("muse").unwrap();
    let mode_signal = format!("{}/connect/{}/signal", server.base_url, active2.id);
    assert_eq!(
        client.get(&mode_signal).send().await.unwrap().status(),
        StatusCode::OK
    );
    server
        .store
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    assert_eq!(
        client.get(&mode_signal).send().await.unwrap().status(),
        StatusCode::GONE
    );
    let _ = binding;
    server.cleanup();
}

#[tokio::test]
async fn two_assistants_have_independent_pending_and_cursor() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    server
        .store
        .register_assistant("muse-a", WakeMode::PresenceHook)
        .unwrap();
    server
        .store
        .register_assistant("muse-b", WakeMode::PresenceHook)
        .unwrap();
    let bind_a = server.store.ensure_presence_binding("muse-a").unwrap();
    let bind_b = server.store.ensure_presence_binding("muse-b").unwrap();
    let sig_a = format!("{}/connect/{}/signal", server.base_url, bind_a.id);
    let sig_b = format!("{}/connect/{}/signal", server.base_url, bind_b.id);

    let a0: Value = client
        .get(&sig_a)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let b0: Value = client
        .get(&sig_b)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(a0["pending"], false);
    assert_eq!(b0["pending"], false);
    assert_ne!(a0["cursor"], b0["cursor"]);

    let ws = server.workspace("two-assistants");
    server
        .app
        .create_task(NewTask {
            assistant: "muse-a".into(),
            kind: TaskKind::Review,
            workspace: ws.clone(),
            instructions: "for a".into(),
        })
        .await
        .unwrap();

    let a1: Value = client
        .get(&sig_a)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let b1: Value = client
        .get(&sig_b)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(a1["pending"], true);
    assert_ne!(a1["cursor"], a0["cursor"]);
    assert_eq!(b1["pending"], false);
    assert_eq!(b1["cursor"], b0["cursor"]);

    server
        .app
        .create_task(NewTask {
            assistant: "muse-b".into(),
            kind: TaskKind::Review,
            workspace: ws,
            instructions: "for b".into(),
        })
        .await
        .unwrap();

    let a2: Value = client
        .get(&sig_a)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let b2: Value = client
        .get(&sig_b)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(a2["pending"], true);
    assert_eq!(a2["cursor"], a1["cursor"]);
    assert_eq!(b2["pending"], true);
    assert_ne!(b2["cursor"], b0["cursor"]);

    server.cleanup();
}
