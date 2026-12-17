# 006 Service and Onboarding

> **Status:** Accepted
> **Last Reviewed:** 2026-12-17

## Purpose And Scope

This contract covers the systemd user service, developer MCP startup, assistant connection and OAuth consent. Relay device enrollment and assistant approval are separate: the former provides the public address, the latter authorizes an assistant to use remote MCP.

## Contract

### Command and output surfaces

Before opening state or starting any subcommand, `scv-call` runs `git --version` on the process’s inherited `PATH` with null stdin, captured stdout and stderr, and a five-second timeout. This includes `serve`, the systemd service and the stdio `mcp` server. If Git cannot run, exits unsuccessfully or times out, the CLI exits 1 with `scv-call requires git: install git and make sure it is on PATH (<cause>)` on stderr. With `--json`, the same message appears in `error.message` with `error.code` set to `invalid_argument`. Clap handles `--help` and `--version` before the check.

The CLI exposes `scv-call service install`, `status` and `uninstall`, plus a hidden `service run` entry point. Restart is the developer MCP tool `service` with `action: "restart"`, **not** an `scv-call service restart` subcommand. Likewise, platform setup is `scv-call connect`, not `scv-call assistant connect`. The presence command is `scv-call assistant connect-link`.

Human-facing service and connection instructions are in English. Each visible CLI command and argument has English help, without internal rustdoc links. Use CLI `--json` or developer MCP tool results for machine clients; see the [contract stability rules](002-dev-mcp-tools.md#contract-stability). Muse approval-card labels are external UI text, not CLI output; see [010](010-approver.md).

### User unit and lifecycle

The unit is `$HOME/.config/systemd/user/scv-call.service`. It runs the absolute executable with `--state-dir <canonical-directory> service run`, carries the installation PATH, wants and follows network-online.target and is enabled under default.target. It uses `Restart=always` with a two-second delay except for exits 4 (relay stopped) and 78 (no enrolled relay account). It sets `Nice=10`, `IOSchedulingClass=best-effort` and `IOSchedulingPriority=7`: assistant commands and checks run as the service's children and inherit this, so their builds and tests yield the CPU and disk to the owner's own work.

Install, restart and uninstall take an exclusive lock on the sibling `scv-call.service.lock`. Status takes a shared lock when that file exists. For an existing unit, status, restart, uninstall and automatic startup parse ExecStart, require an absolute executable and an absolute installed state path, and compare canonical state directories. A mismatch or unverifiable directory rejects the operation. Explicit install writes a replacement rather than applying that existing-unit check.

| Operation | Behavior and JSON result |
| --- | --- |
| `service install` | Requires an enrolled account to derive the public URL. Writes a temporary unit and renames it, runs `systemctl --user` daemon-reload, enable and restart, then records the executable fingerprint. Before each step it writes the step name to `service-install-pending.json` and removes the file after the fingerprint is recorded; an automatic start that finds the file resumes from that step instead of repeating completed ones, and an explicit install starts over from daemon-reload. Returns installed, unit, public_url, linger and linger_command. |
| `service status` / `service` action `status` | Reports installed from unit existence, active from is-active, public_url or null, and relay_connected only when active, the saved runtime flag is true and the device is not marked revoked. is-active exits 3 and 4 mean inactive; other failures are errors. Recognized user-bus connection failures return `systemd_user_session_unavailable`; retry from a login session where `systemctl --user status` works. |
| `service` action `restart` | Calls restart under the lock and returns the status fields plus `restarted:true`. It does not install a missing unit. |
| `service uninstall` | For an existing unit, runs disable --now, removes the unit and reloads systemd. Removes `service.json`, `service-install.json` and `service-install-pending.json` even when the unit was absent. Returns `installed:false`. |

Each systemctl or loginctl invocation has a **10-second deadline** shared with output collection. A child still running at expiry is killed and waited for. A systemctl timeout fails the operation. After releasing the install lock, the installer queries Linger with loginctl for USER or LOGNAME. A negative result returns `linger:false` and a suggested enable-linger command; the installer does not enable it. An unavailable or unrecognized result leaves both fields null. A loginctl timeout warns without failing installation.

### Resident process

`service run` starts the OAuth/MCP server on `127.0.0.1:8787` with the account-derived public base URL and runs the relay tunnel to that port concurrently in the same process. If no enrolled origin exists it exits 78. The first server or relay completion ends the combined run. The runtime connection flag becomes true on Ready and returns to false on Disconnected, Stopped or exit. A recorded permanent relay error survives a restart; it is cleared by Ready or a successful login and ignored once the recorded device key is no longer the enrolled one. Autostart skips the service only while the recorded error is a revoked device. Runtime writes are separate from the installation fingerprint.

For permanent relay errors, `next_step` recommends re-enrollment with `scv-call relay login --new-key` for `device_revoked` or `invalid_grant`, updating scv-call and checking the relay URL for `not_found`, or checking the relay URL and origin settings for `forbidden`, `origin_forbidden` or `invalid_input`; both non-login paths end with `scv-call service install`, which rewrites the unit and restarts the service (there is no `service restart` subcommand).

### Self-update

`scv-call update [--check]` reads `https://api.github.com/repos/scv-kr/scv-call/releases/latest` and compares its `vMAJOR.MINOR.PATCH` tag with the crate version; other tag forms are errors. Only Linux x86-64 and AArch64 builds have a release target; elsewhere the command fails and points to rebuilding from source. Without a newer release, or with `--check`, nothing else is downloaded and nothing changes.

Otherwise it downloads `scv-call-<tag>-<target>.tar.gz` and its `.sha256` asset (metadata at most 1 MiB, archive at most 64 MiB, checksum at most 4 KiB, 120 seconds per request), and requires the checksum line to name that archive and the archive's SHA-256 to match. It unpacks only `<stem>/scv-call` with `tar --no-same-owner` into a scratch directory beside the running executable, requires a regular file whose `--version` reports `scv-call <version>`, and renames it over the executable. Any failure leaves the installed binary in place; the scratch directory is removed either way.

After a replacement, if the existing unit runs the same canonical executable for the requested state directory and is active, the command restarts it under the unit lock; an inactive or foreign unit is left alone. JSON output carries `current`, `latest`, `update_available`, `updated`, `path` and `service_restarted`.

### Automatic startup

The first parsed request with an ID to `scv-call mcp` schedules a single background startup attempt, even before the initialization check. Notifications do not trigger it. Errors go to stderr. `scv-call relay login` waits for the post-login attempt: on failure enrollment is retained, but the command reports `service_error` and `next_step` and exits 1. Background enrollment for assistant connection also invokes the post-login hook.

Automatic management requires the default state directory (`$HOME/.scv-call`, or relative `.scv-call` without HOME) and an enrolled origin. Directory comparison canonicalizes paths when possible. Automatic install checks unit existence under the installation lock. A missing unit follows installation; an existing unit is not rewritten.

For an existing unit with no pending install step, the service compares executable path, modification time in nanoseconds and size with the saved fingerprint. A same-path change in recorded time or size triggers restart. Otherwise an inactive unit is started; an active unit with no previous fingerprint is restarted. Changed fingerprints are saved.

Pending changes may revise this section.

### Assistant onboarding and presence links

`scv-call connect <dot|muse|grokbot|duet|gemini-agent>` defaults the assistant ID to the platform unless `--id` is supplied. The earlier names `dots`, `grok`, `claude` and `gemini` are still accepted by the CLI and the MCP `connect` action and mean `dot`, `grokbot`, `duet` and `gemini-agent`; they are not listed in help or the tool schema, and an assistant already registered under one of them keeps that ID (pass it with `--id`). The CLI reuses local enrollment or waits for relay approval, including in JSON mode. Enrollment holds a lock in the state directory; a second login while it is held fails at once with "login already in progress in another scv-call process" (MCP returns `login_required` with that reason). Developer MCP `assistant` action `connect` can instead return `login_required:true` with verification_url, user_code, login_state and next_step while polling continues. The caller repeats the tool after approval.

| Platform | Wake preset | Setup |
| --- | --- | --- |
| dot | mcp-events | Reports event subscription presence separately from OAuth connection. |
| muse | presence-hook | Ensures a presence binding and supplies its guide URL. |
| grokbot | routine-webhook | Validates paired routine URL and key inputs before login. Without the pair it reuses existing configuration, prompts interactively or leaves setup pending. |
| duet | github-comment | Add the repo to the agent project and subscribe to its doorbell PR. |
| gemini-agent | github-comment | Route GitHub mail to the watched Gmail and use the printed email alert. |

`--wake-pr <owner/repo#N>` (developer MCP: `wake_pr`) sets the doorbell
destination. `assistant wake-pr set/show/clear` matches the developer MCP
admin `assistant` actions `wake_pr_set`, `wake_pr_show` and `wake_pr_clear`.
Without the flag,
the preset keeps any existing destination or reports
wake setup pending with a retry command. The new presets expose `wake_pr`,
`wake_pending` and `wake_setup`; older preset outputs are unchanged.

First registration returns an approval key. `assistant list` shows the shell mode. New assistants and valid legacy records without a shell field default to `on`. Legacy booleans map to `on` (true) and `off` (false). Use `assistant set-shell <id> <on|sandboxed|off>` to change the [launch policy](001-remote-mcp-server.md#versions-and-sessions) without rotating the key.

A normal rerun updates a differing wake preset without reissuing the key. If no matching local token record is found, that rerun sets key_reissue_required. `--new-key` and `assistant register` on an existing ID rotate the approval key, preserving the shell mode and revoking presence bindings. For an unparseable assistant record, rotation keeps a recognized shell value and otherwise uses `off`. Previous-generation tokens no longer authorize the assistant. Reconnecting a previously connected assistant with `--new-key` prints a reapproval warning in human mode.

The connection result includes the public `/mcp` URL, nullable approval_secret, platform-specific guidance, next_step, service_active, service_state, service_error, relay_connected and relay_error. The connected flag checks for a matching local access or refresh token record for the current key generation **after** registration or rotation. A recorded relay device revocation forces connected to false. It is not a token validity check or a live tunnel probe.

`scv-call assistant connect-link <id>` requires a registered presence-hook assistant to issue a link. It uses an explicit HTTPS public base URL or derives one from relay enrollment. The default ensures a binding; `--reissue` requests a replacement. Output includes binding_id, guide_url (`/connect/{binding}`), hook_url (`/hook.sh` suffix), signal_url (`/signal` suffix), created_at and check/rewake intervals. Mutually exclusive `--revoke` revokes the assistant's bindings and returns the count before checking wake mode or resolving a URL.

Pending changes may revise this section.

### OAuth registration and consent

`POST /oauth/register` registers clients with 1–10 validated redirect URIs (each at most 2,048 bytes). The token endpoint authentication method is `none` (public, the default), `client_secret_post` or `client_secret_basic`; for the two secret methods the response also carries a generated `client_secret` with `client_secret_expires_at` 0, and only its SHA-256 hash is stored, in a separate `oauth_client_secrets.json` beside `oauth.json` (mode 0600, keyed by client_id). An older binary that does not read that file serves the client as public until this version is upgraded again, while the stored hash survives any rewrite of `oauth.json` so the client requires the secret once more after the upgrade. At the token endpoint a secret client must present that secret in the form or an HTTP Basic header (wrong or missing: HTTP 401 `invalid_client`), while a public client must present neither. An unknown client_id presented in a Basic header also gets HTTP 401 `invalid_client` with `WWW-Authenticate: Basic`. A missing or empty grant_type gives HTTP 400 `invalid_request`; a nonempty grant other than authorization_code or refresh_token gives `unsupported_grant_type`. PKCE is required for every client. The request body is limited to 64 KiB, the stored name and lists to 8 KiB in total, and grant and response type lists must not repeat. A client_name containing control characters, bidi controls or line/paragraph separators is rejected. Violations return HTTP 400 with an RFC 7591 error code (`invalid_client_metadata` or `invalid_redirect_uri`). Supported grants are authorization_code and refresh_token; the response type is code. Success returns HTTP 201 with the client ID and registration metadata.

The **10-minute threshold is not a scheduled deletion**. At the 256-client limit, a new registration reclaims only as many slots as needed, oldest first. Eligible records are at least 600 seconds old, have never received tokens and have no unexpired authorization code. Legacy records missing ever_issued_tokens are protected. If too few records qualify, registration returns HTTP 503 `temporarily_unavailable` without partially evicting candidates.

1. `GET /oauth/authorize` validates the registered client (including its registered authorization_code grant and code response type), exact redirect URI, code response type, S256 PKCE challenge and resource. Scope defaults to `mcp` and any other scope is rejected; `state` over 2,048 bytes is rejected. At most 1,024 pending authorization codes are kept, evicting the earliest-expiring. The consent form receives a single-use CSRF token valid for 600 seconds; at most 1,024 tokens are kept in memory only, and the one expiring first is dropped. Issuing or consuming a token never writes `oauth.json`, so unauthenticated authorize requests and failed consent POSTs force no disk sync; a restart only invalidates pending consent pages, and a legacy persisted `csrf` field is ignored on load and dropped on the next rewrite. The client IP shown on the consent page comes from forwarding headers (`cf-connecting-ip`, `x-real-ip`, `x-forwarded-for`) only when the peer is loopback (the relay tunnel or a local proxy); a direct client sees its own peer address, and with no peer information the page shows `unknown`.
2. POST revalidates the request and consumes the form token. An invalid token redisplays consent with HTTP 400 and a fresh token. A decision other than approve redirects with `access_denied`. A mismatched approval key redisplays the form with HTTP 403 and a fresh token, without delay. The consent page's CSP `form-action` allows `'self'` and the origin of the request's registered redirect URI (when it is an `http`/`https` origin), because browsers re-check `form-action` on the redirect that answers the consent POST.
3. Approval resolves the assistant and secret generation and redirects with a code valid for 180 seconds. Both approval and denial preserve supplied nonempty state. The code binds the client, redirect, PKCE challenge, scope, resource and assistant generation.
4. `POST /oauth/token` exchanges the one-use code. The server checks expiry, client, the client's registered grant types, redirect, resource, verifier and current assistant generation before issuing access and refresh tokens; a grant the client did not register gives `unauthorized_client`. Issuance marks the client as having received tokens. Refresh rotation keeps at most 16 access-token and 64 used refresh-token records per family, and replaying a used refresh token revokes the family even under a wrong client_id or after expiry. Bearer validation requires the `mcp` scope.

Pending changes may revise this section.

## Evidence

- Git startup requirement: `crates/scv-call-cli/src/main.rs#main`, `crates/scv-call-cli/src/main.rs#run_matches`, `crates/scv-call-cli/src/main.rs#run`, `crates/scv-call-cli/src/main.rs#ensure_git` and `crates/scv-call-cli/src/dev_mcp.rs#error_value`.

- Surfaces and output: `crates/scv-call-cli/src/cli.rs#Cli`, `crates/scv-call-cli/src/cli.rs#Command`, `crates/scv-call-cli/src/cli.rs#AssistantCommand`, `crates/scv-call-cli/src/cli.rs#ServiceCommand`, `crates/scv-call-cli/src/service.rs#command`, `crates/scv-call-cli/src/service.rs#print_status`, `crates/scv-call-cli/src/connect.rs#run_cli`, `crates/scv-call-cli/src/connect.rs#print_human_values`, `crates/scv-call-cli/src/dev_mcp.rs#CONTRACT`, `crates/scv-call-cli/src/dev_mcp.rs#tools`, `crates/scv-call-cli/src/dev_mcp.rs#execute_tool`.
- Unit and locking: `crates/scv-call-cli/src/service.rs#unit_path`, `crates/scv-call-cli/src/service.rs#unit_contents`, `crates/scv-call-cli/src/service.rs#lock_unit`, `crates/scv-call-cli/src/service.rs#unit_executable`, `crates/scv-call-cli/src/service.rs#install_and_start`, `crates/scv-call-cli/src/service.rs#write_unit`, `crates/scv-call-cli/src/service.rs#status_json`, `crates/scv-call-cli/src/service.rs#status_locked`, `crates/scv-call-cli/src/service.rs#is_active`, `crates/scv-call-cli/src/service.rs#restart_json`, `crates/scv-call-cli/src/service.rs#uninstall`, `crates/scv-call-cli/src/service.rs#runtime_path`, `crates/scv-call-cli/src/service.rs#install_fingerprint_path`.
- Command deadlines and linger: `crates/scv-call-cli/src/service.rs#command_output`, `crates/scv-call-cli/src/service.rs#systemctl_output`, `crates/scv-call-cli/src/service.rs#systemctl`, `crates/scv-call-cli/src/service.rs#linger_status`, `crates/scv-call-cli/src/service.rs#print_linger_hint`.
- Resident process: `crates/scv-call-cli/src/service.rs#run`, `crates/scv-call-cli/src/service.rs#public_base_url`, `crates/scv-call-cli/src/service.rs#write_runtime_status`, `crates/scv-call-cli/src/service.rs#EXIT_NO_RELAY_ACCOUNT`, `crates/scv-call-cli/src/cli.rs#DEFAULT_RELAY_PORT`, `crates/scv-call-cli/src/main.rs#relay_run`, `crates/scv-call-cli/src/main.rs#EXIT_RELAY_STOPPED`, `crates/scv-call-server/src/lib.rs#serve`, `crates/scv-call-server/src/lib.rs#router`.
- Automatic startup: `crates/scv-call-cli/src/dev_mcp.rs#run_stdio`, `crates/scv-call-cli/src/service.rs#spawn_autostart`, `crates/scv-call-cli/src/service.rs#manages_automatically`, `crates/scv-call-cli/src/service.rs#after_login_async`, `crates/scv-call-cli/src/service.rs#after_login`, `crates/scv-call-cli/src/service.rs#autostart`, `crates/scv-call-cli/src/service.rs#ensure_running`, `crates/scv-call-cli/src/service.rs#fingerprint`, `crates/scv-call-cli/src/main.rs#relay_login`, `crates/scv-call-cli/src/main.rs#relay_command`, `crates/scv-call-cli/src/connect.rs#start_or_pending_enrollment`.
- Self-update: `crates/scv-call-cli/src/update.rs#update`, `crates/scv-call-cli/src/update.rs#install_from`, `crates/scv-call-cli/src/update.rs#target_triple`, `crates/scv-call-cli/src/main.rs#update_command`, `crates/scv-call-cli/src/service.rs#restart_if_running`.
- Onboarding: `crates/scv-call-cli/src/main.rs#run`, `crates/scv-call-cli/src/main.rs#assistant_command`, `crates/scv-call-cli/src/main.rs#connect_link_json`, `crates/scv-call-cli/src/main.rs#resolve_presence_base_url`, `crates/scv-call-cli/src/cli.rs#parse_https_base_url`, `crates/scv-call-cli/src/connect.rs#run`, `crates/scv-call-cli/src/connect.rs#wake`, `crates/scv-call-cli/src/connect.rs#resolve_relay`, `crates/scv-call-cli/src/connect.rs#response`, `crates/scv-call-cli/src/connect.rs#validate_grok_args`, `crates/scv-call-cli/src/connect.rs#plan_grok`, `crates/scv-call-cli/src/connect.rs#oauth_token_present`, `crates/scv-call-cli/src/connect.rs#has_event_subscription`, `crates/scv-call-cli/src/service.rs#status_for_connect`, `crates/scv-call-oauth/src/lib.rs#validate_bearer`.
- Registration and capacity: `crates/scv-call-oauth/src/routes.rs#router`, `crates/scv-call-oauth/src/routes.rs#register_client`, `crates/scv-call-oauth/src/lib.rs#register_client`, `crates/scv-call-oauth/src/lib.rs#MAX_REDIRECT_URIS`, `crates/scv-call-oauth/src/lib.rs#issue_pair`, `crates/scv-call-oauth/src/store.rs#reserve_client_slot`, `crates/scv-call-oauth/src/store.rs#protect_legacy_client`, `crates/scv-call-oauth/src/store.rs#MAX_CLIENTS`, `crates/scv-call-oauth/src/store.rs#UNUSED_CLIENT_TTL_SECS`.
- Consent and exchange: `crates/scv-call-oauth/src/routes.rs#validate_authorize_request`, `crates/scv-call-oauth/src/routes.rs#authorize_get`, `crates/scv-call-oauth/src/routes.rs#authorize_post`, `crates/scv-call-oauth/src/routes.rs#token`, `crates/scv-call-oauth/src/lib.rs#DEFAULT_SCOPE`, `crates/scv-call-oauth/src/lib.rs#issue_csrf`, `crates/scv-call-oauth/src/lib.rs#consume_csrf`, `crates/scv-call-oauth/src/lib.rs#CSRF_TTL_SECS`, `crates/scv-call-oauth/src/lib.rs#resolve_approval`, `crates/scv-call-oauth/src/lib.rs#issue_code`, `crates/scv-call-oauth/src/lib.rs#AUTHORIZATION_CODE_TTL_SECS`, `crates/scv-call-oauth/src/lib.rs#exchange_authorization_code`.

## Verification

Static source and test review only; no build or test execution.

- Startup with and without Git: `crates/scv-call-cli/tests/git_required.rs`.

- Service: `relative_install_uses_absolute_state_and_rejects_foreign_status_and_restart`, `concurrent_autostart_rechecks_unit_under_lock` and `install_reports_linger_in_json_and_prints_it_only_for_humans`.
- Connection and output: `cli_json_connect_waits_for_relay_login_then_prints_values`, `dev_mcp_assistant_connect_returns_login_required_and_finishes_in_background` and `dev_mcp_contract_snapshots`.
- Self-update: `a_newer_verified_release_replaces_the_binary`, `a_checksum_mismatch_leaves_the_binary_untouched`, `a_binary_reporting_another_version_is_not_installed` and `check_only_and_up_to_date_download_nothing` in `crates/scv-call-cli/src/update_tests.rs`.
- OAuth: `registration_reclaims_only_old_unused_clients_then_refuses_without_rewriting` and `consent_form_round_trips_its_own_hidden_fields`.
