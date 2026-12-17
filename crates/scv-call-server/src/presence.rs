use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::any,
};
use scv_call_core::{FileStore, PresenceBinding, valid_binding_id};
use serde_json::json;

#[derive(Clone)]
struct PresenceState {
    store: Arc<FileStore>,
    public_base_url: String,
}

pub(crate) fn router(store: Arc<FileStore>, public_base_url: String) -> Router {
    let state = PresenceState {
        store,
        public_base_url: public_base_url.trim_end_matches('/').to_string(),
    };
    Router::new()
        .route("/connect/{binding}", any(guide))
        .route("/connect/{binding}/hook.sh", any(hook))
        .route("/connect/{binding}/signal", any(signal))
        .with_state(state)
}

pub(crate) fn base_url_from_www_authenticate(www_authenticate: &str) -> String {
    let prefix = "Bearer resource_metadata=\"";
    let suffix = "/.well-known/oauth-protected-resource\"";
    if let Some(rest) = www_authenticate.strip_prefix(prefix)
        && let Some(base) = rest.strip_suffix(suffix)
    {
        return base.trim_end_matches('/').to_string();
    }
    String::new()
}

fn with_security_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; frame-ancestors 'none'; base-uri 'none'"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

fn json_error(status: StatusCode, code: &str, message: &str) -> Response {
    with_security_headers(
        (
            status,
            Json(json!({"error": {"code": code, "message": message}})),
        )
            .into_response(),
    )
}

fn text_ok(body: String) -> Response {
    with_security_headers(
        (
            StatusCode::OK,
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            )],
            body,
        )
            .into_response(),
    )
}

async fn resolve_active_binding(
    state: &PresenceState,
    method: &Method,
    binding_id: String,
) -> Result<PresenceBinding, Response> {
    if *method != Method::GET {
        let mut resp = json_error(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            "Use GET",
        );
        resp.headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static("GET"));
        return Err(resp);
    }
    if !valid_binding_id(&binding_id) {
        return Err(json_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "Connection resource not found",
        ));
    }
    let store = Arc::clone(&state.store);
    let loaded = tokio::task::spawn_blocking(move || -> Result<Option<PresenceBinding>, ()> {
        let Some(binding) = store.get_presence_binding(&binding_id).map_err(|_| ())? else {
            return Ok(None);
        };
        if binding.revoked {
            return Ok(None);
        }
        match store.get_assistant(&binding.assistant) {
            Ok(config) if config.wake == scv_call_core::WakeMode::PresenceHook => {}
            Ok(_) | Err(scv_call_core::StoreError::UnknownAssistant(_)) => return Ok(None),
            Err(_) => return Err(()),
        }
        match store.assistant_secret_generation(&binding.assistant) {
            Ok(generation) if generation == binding.secret_generation => Ok(Some(binding)),
            Ok(_) | Err(scv_call_core::StoreError::UnknownAssistant(_)) => Ok(None),
            Err(_) => Err(()),
        }
    })
    .await;
    match loaded {
        Ok(Ok(Some(binding))) => Ok(binding),
        Ok(Ok(None)) => Err(json_error(
            StatusCode::GONE,
            "gone",
            "Connection is no longer active",
        )),
        Ok(Err(())) | Err(_) => Err(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "Internal error",
        )),
    }
}

async fn guide(
    State(state): State<PresenceState>,
    method: Method,
    Path(binding_id): Path<String>,
) -> Response {
    let binding = match resolve_active_binding(&state, &method, binding_id).await {
        Ok(binding) => binding,
        Err(resp) => return resp,
    };
    text_ok(presence_guide(&state.public_base_url, &binding))
}

async fn hook(
    State(state): State<PresenceState>,
    method: Method,
    Path(binding_id): Path<String>,
) -> Response {
    let binding = match resolve_active_binding(&state, &method, binding_id).await {
        Ok(binding) => binding,
        Err(resp) => return resp,
    };
    let signal_url = format!("{}/connect/{}/signal", state.public_base_url, binding.id);
    text_ok(presence_hook(&signal_url, &binding))
}

async fn signal(
    State(state): State<PresenceState>,
    method: Method,
    Path(binding_id): Path<String>,
) -> Response {
    let binding = match resolve_active_binding(&state, &method, binding_id).await {
        Ok(binding) => binding,
        Err(resp) => return resp,
    };
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.presence_signal(&binding)).await {
        Ok(Ok(sig)) => with_security_headers((StatusCode::OK, Json(sig)).into_response()),
        Ok(Err(_)) | Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "Internal error",
        ),
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub(crate) fn presence_hook(signal_url: &str, binding: &PresenceBinding) -> String {
    let quoted_url = shell_quote(signal_url);
    let binding_id = &binding.id;
    let rewake_secs = binding.config.rewake_secs;
    format!(
        r#"#!/usr/bin/env bash
# Presence-only detector; never place a bearer token or approval secret in this script.
set -euo pipefail
source "${{HATCH_HOOK_RUNTIME:?Run through a managed presence hook}}"
command -v curl >/dev/null && command -v jq >/dev/null && command -v flock >/dev/null || {{ silent 'Missing curl, jq or flock'; exit 0; }}
state_dir="${{SCV_CALL_HOOK_STATE_DIR:-${{HOME}}/.local/state/scv-call/hook/{binding_id}}}"
mkdir -p "$state_dir"
exec 9>"$state_dir/lock"
flock -n 9 || {{ silent 'Check already running'; exit 0; }}
payload=$(curl --fail --silent --show-error --max-time 10 {quoted_url} 2>/dev/null) || {{ silent 'Signal unavailable'; exit 0; }}
values=$(printf '%s' "$payload" | jq -er 'select((.pending | type) == "boolean" and (.cursor | type) == "string") | [.pending,.cursor] | @tsv' 2>/dev/null) || {{ silent 'Invalid signal'; exit 0; }}
IFS=$'\t' read -r pending cursor <<< "$values"
[[ "$pending" == true ]] || {{ silent 'No pending tasks'; exit 0; }}
previous=$(cat "$state_dir/cursor" 2>/dev/null || true)
last=$(cat "$state_dir/time" 2>/dev/null || printf 0)
[[ "$last" =~ ^[0-9]+$ ]] || last=0
now=$(date +%s)
if (( now < last )); then last=0; fi
if [[ "$cursor" == "$previous" ]] && (( now - last < {rewake_secs} )); then
  silent 'Waiting for worker or retry interval'
  exit 0
fi
# Wake metadata contains only an opaque cursor. Work must be fetched through the authenticated MCP server.
wake 'scv-call tasks are pending' "$(jq -cn --arg cursor "$cursor" '{{cursor:$cursor}}')"
printf '%s' "$cursor" > "$state_dir/cursor.next"
mv "$state_dir/cursor.next" "$state_dir/cursor"
printf '%s' "$now" > "$state_dir/time.next"
mv "$state_dir/time.next" "$state_dir/time"
"#
    )
}

pub(crate) fn presence_guide(public_base_url: &str, binding: &PresenceBinding) -> String {
    let base = public_base_url.trim_end_matches('/');
    let bound = format!("{base}/connect/{}", binding.id);
    let check_interval_secs = binding.config.check_interval_secs;
    let rewake_secs = binding.config.rewake_secs;
    format!(
        r#"# scv-call — presence hook connector and wake guide

This guide is bound to this setup link only. It contains no bearer token or approval secret.

## Connect using browser OAuth (no pasted bearer token)
1. Use OAuth 2.1 authorization code flow with PKCE S256 against {base}/mcp. Discover {base}/.well-known/oauth-authorization-server and {base}/.well-known/oauth-protected-resource/mcp.
2. Register your public HTTPS callback via {base}/oauth/register (`token_endpoint_auth_method: "none"`) and use the returned `client_id`.
3. Create a fresh `state` and PKCE verifier/challenge and show the browser authorization URL to the owner. On the consent page, the owner enters the one-time approval secret from `scv-call assistant register` and clicks Approve. Never ask for the approval secret or a raw token in chat or scripts.
4. Exchange the authorization code at {base}/oauth/token with `client_id`, `redirect_uri`, `code_verifier`, and `resource` ({base}/mcp). Let your OAuth credential store manage access and refresh tokens.
5. Call `initialize` and `tools/list` on {base}/mcp to verify the connection. Credentials checked is not automatic wake verified.

## Install a native wake detector
6. Download {bound}/hook.sh into a persistent integration directory and inspect it before execution. It requires Bash, `curl`, `jq`, and `flock`, and runs under `HATCH_HOOK_RUNTIME` (which provides `wake` and `silent`). It contains no credentials; its presence URL exposes only a boolean `pending` flag and an opaque `cursor`. Keep the binding-specific script private.
7. Register the downloaded script as a managed hook using your native hook interface, with no script arguments, **about every {check_interval_secs} seconds**, bound to the worker prompt below (and to a dedicated side chat if supported). Retain the exact hook ID, inspect the registered hook definition, and run the runtime's dry-run facility to verify it.
8. A new pending signal wakes a worker turn. Idle or error polls remain silent. Pending work is retried after {rewake_secs} seconds if not yet completed.
9. If the owner changes this assistant's hook schedule, download a fresh `{bound}/hook.sh` and **re-register the managed hook with the new {check_interval_secs}-second schedule**.

## Worker prompt
Use only the connected scv-call MCP server ({base}/mcp). The public presence signal is not authorization and must not be used as task content.
Call `get_assignment`. If `task` is `null`, stop immediately.
Inspect the workspace with `list_dir`, `read_files`, and `git` (action `status` or `diff`). For edit tasks, apply scoped changes with `write_file` or `edit_file` and run registered checks with `run_check` (waiting again with the same check name if status is `running`).
Call `submit_result` with `task_id`, `summary`, and `checks`.

## Verify actual wake
10. Confirm an idle poll is silent.
11. Ask the owner to run `scv-call task create` for this assistant. Without any manual chat message, the managed hook must wake a worker turn, fetch the task with `get_assignment`, and submit the result with `submit_result`.
12. Report separately: OAuth credentials checked; managed hook registered (including hook ID and dry-run); automatic wake and result submission verified. Do not mark automatic wake verified from a signal GET, a dry run, or a manual chat turn.
13. To disconnect, remove or disable the exact managed hook and remove this binding's worker/skill configuration. The owner can revoke this presence link with `scv-call assistant connect-link <id> --revoke`; 404/410 means stop polling it. OAuth token revocation is separate (`scv-call assistant register` rotates the approval secret and invalidates tokens and presence links).
"#
    )
}
