# 003 Relay Client

> **Status:** Accepted
> **Last Reviewed:** 2026-12-16

## Purpose And Scope

This contract covers scv-call-relay and the CLI's `relay` commands, not the relay service implementation. See the [README](../../README.md) for context, [001](001-remote-mcp-server.md) for the local MCP endpoint reached through the tunnel, and [006](006-service-and-onboarding.md#resident-process) for how the resident service starts it.

## Contract

### Enrollment and status

`relay login` loads or creates an Ed25519 device key and posts the public JWK as device_key to `/auth/app/login`. The CLI shows the verification URI and user code and attempts to open a browser in human mode. JSON mode writes `verification_required` (user_code, verification_uri) and changes of `login_status` (login_state, next_step, plus an eight-character device_kid prefix when awaiting device approval) to stderr.

The client sleeps before polling `/auth/app/login/poll` with login_id. The interval defaults to 2 seconds and is clamped to 2–300 seconds. The initial expiry defaults to and cannot exceed 300 seconds. Sleep and request share the deadline.

- `authorization_pending` restores the interval and waits for browser approval.
- `slow_down` doubles the delay up to the greater of 30 seconds and the original interval.
- `device_approval_required` restores the interval, waits for another device and starts a fresh 300-second deadline only on first entry.
- Other replies end polling and require identity_token and user_id. Request errors and timeout abort enrollment.

The client saves origin, user_id and the previous channel_id or a new random 32-hex channel_id in `relay/account.json`, caches identity in memory for 3,600 seconds and invalidates the session. For the default state directory, `relay login` waits for automatic service startup. A startup failure keeps enrollment but makes the CLI exit 1. JSON stdout reports origin, user_id, channel_id, tunnel_id, url, service_error and next_step.

`relay status` reports local enrollment, not live tunnel readiness. JSON always includes logged_in, relay_error and next_step. With an account it also includes origin, user_id, channel_id, tunnel_id and url. A recorded device revocation makes logged_in false even if the account is still present.

### Session acquisition

Signed JSON POSTs accept HTTP 200. For 429/503 the client retries at most twice, respecting integer Retry-After with floors of 5 then 10 seconds; a delay above 300 seconds fails instead of sleeping. Response bodies are capped at 64 KiB by Content-Length or streamed size; anything larger fails as `invalid relay response (HTTP <status>)`.

Session acquisition takes a lock and requires enrollment. A saved `relay/session.json` must match origin, user and key ID. A saved session that no longer parses (truncated or corrupt write, schema drift) is treated as absent and replaced by a freshly issued session instead of blocking acquisition forever; security failures (permissions, owner) still propagate. Without a match, issue a session via `/auth/app/session/issue` using the consumed cached identity if more than 60 seconds remain, otherwise obtain identity via `/auth/app/refresh`.

Reuse a matching session with more than 60 seconds left unless invalidated. Otherwise rotate via `/auth/app/session/rotate` with the refresh token. A rotation yielding a lifetime of at most 60 seconds is special: reuse until expiry unless invalidated, then issue rather than rotate at expiry. Rotation HTTP 401 `SCV_UNAUTHORIZED` clears the saved session to JSON null and falls back to issue. Other rotation errors propagate. Issue and rotation require session_token, refresh_token and integer expires_in of 1–900 seconds. Acquisition failure marks the session invalid. Session expiry is measured from when the session response is received, after any retry delay.

### Permanent failures

The following **status and error pairs** latch a `PermanentRelayError` on the auth instance. Subsequent POSTs and enrolled session acquisition return the latched error. The tunnel stops without retrying permanent acquisition or replacement errors and reports the error's display text. A bare HTTP status is not enough.

| HTTP | error | Variant | Stop reason |
| --- | --- | --- | --- |
| 401 | `SCV_DEVICE_REVOKED` | DeviceRevoked | device revoked; run `scv-call relay login --new-key` |
| 403 | `SCV_FORBIDDEN` | Forbidden | relay access forbidden |
| 403 | `SCV_ORIGIN_FORBIDDEN` | OriginForbidden | relay origin forbidden; check relay origin configuration |
| 404 | `SCV_NOT_FOUND` | NotFound | relay endpoint not found; check relay URL or update scv-call |
| 400 | `SCV_INVALID_INPUT` | InvalidInput | relay rejected request as invalid input |
| 400 | `SCV_INVALID_GRANT` | InvalidGrant | relay grant invalid; run `scv-call relay login` |

### Tunnel lifecycle and retry limits

`relay run` requires a local account. The client uses a bare HTTPS origin (HTTP only on loopback), opens a WebSocket at `/auth/app/tunnel` with X-SCV-Tunnel-Id and sends a signed version-1 auth frame. The tunnel ID is the first 16 SHA-256 bytes of `scv-review-tunnel-v1:<user_id>:<channel_id>` in lowercase hex. Ready validation checks the tunnel ID and public URL.

Connection limits:
- TCP connect, TLS and the WebSocket upgrade together must finish in 20 seconds. If they do not, the attempt ends as `connect: timed out after 20s` and the normal backoff applies.
- A keepalive ping is skipped when the outbound queue (64 frames) is full, because frames are already flowing and the writer's 30-second write timeout catches a stalled socket. A closed queue ends the connection. If no frame of any kind arrives on the active connection for 90 seconds (three ping intervals), the client disconnects and reconnects with normal backoff.
- The tunnel forwards only allowlisted response headers. For OAuth and presence responses, that includes `cache-control`, `pragma`, `content-security-policy`, `x-frame-options`, `referrer-policy` and `x-content-type-options`, subject to the existing header value validation and size limit. Cookies and hop-by-hop headers are not forwarded.
- An error frame that refuses a request (duplicate ID or too many flights) waits for room for up to the write timeout. At most 16 refusals wait at once per connection, so waiters stuck on a dead connection cannot starve rejections on its replacement; beyond that the refusal is dropped and the gateway deadline ends the flight. At most 32 flights run at once. The client allows 90 seconds for the local HTTP response headers and a fresh 90 seconds for each wait for the next body chunk. An idle body times out with an error and releases the flight; an active response body has no overall duration cap. Response bodies stream in chunks of at most 32 KiB under the gateway's credit flow control: after each chunk the client waits up to 75 seconds for one credit, and each wait consumes exactly one credit, so credits that arrive before a flight starts or in a burst are not lost or coalesced away. A full queue never drops the tunnel. The gateway must keep request IDs unique among in-flight requests on the tunnel. A duplicate is not forwarded and leaves the original client flight registered. The refusal is the existing error frame with the same ID and no reason field, so the gateway cannot distinguish this refusal from an upstream failure for the original using the frame alone. The local HTTP target is `127.0.0.1:<port>` with proxies and redirects disabled and a 10-second connect timeout. Forwarded requests must use a supported method, a path of at most 2,048 bytes under `/mcp`, `/api/me`, `/api/bot/`, `/oauth/`, `/.well-known/` or `/connect/`, a valid query and a bounded body; anything else gets an error reply without reaching the local server.

Replacement starts when the larger of 60 seconds and a quarter of the remaining lifetime is left (225 seconds for a 900-second session), or at expiry if no more than that remains. A fixed 60-second margin was too tight: on 2026-12-16 replacements took 41-47 seconds and one that ran past expiry dropped the tunnel with 4401, aborting an in-flight `run_check`. A non-permanent replacement failure emits an informational `ReplacementFailed` tunnel event (logged by `relay run` and the service) without blocking the serving loop. The client invalidates the session and connects a replacement while the old connection serves requests. Success drains the old connection for at most five seconds total, including sending Close and waiting for the writer, which is aborted if still running at the deadline. A transient failure while the old connection remains available retries after one second before expiry; expiry at failure becomes 4401. A replacement connection that closes with 4401, 4409, 4410 or 1008 is not retried every second: it goes to the outer loop for that code's decision below. If the old connection already received 4410 during replacement, or during the one-second retry gap between replacement attempts, it counts as replaced and replacement failure instead disconnects for reconnect.

Transient outer-loop failures back off exponentially from a 500 ms base capped at 30 seconds, multiplied by jitter from 0.5 to below 1 and rounded to milliseconds. At least 30 seconds ready resets backoff and the Unauthorized renewal counter; ready duration spans successful replacements. Ordinary disconnects emit `Disconnected` before the following decisions.

| Close | Decision |
| --- | --- |
| 4409 / 4410 | Stop with supplied reason, default `tunnel_active` / `tunnel_replaced`. Exception: old-connection 4410 while replacement is in flight, or in the retry gap between replacement attempts, waits for that replacement. |
| 4401 | Default `session_revoked_or_expired`. Invalidate and reconnect with backoff each time; no one-renewal cap. |
| 1008 with exact `Unauthorized` | Invalidate and retry once per stability window. A repeat before reset stops with `1008 Unauthorized after session renewal`. |
| Other 1008 | Stop on the third counted failure with `1008 <label> after 3 attempts` (empty label defaults to policy). Unauthorized does not increment or clear this counter; a non-1008 connection end clears it. |
| Other transient ends | Reconnect with backoff. |

### CLI events and exits

JSON stdout events are `ready` (tunnel_id, url, serve_command, serve_argv), `disconnected` (code, reason), `replacement_failed` (code, reason) and `stopped` (reason). Human stop output is `Relay stopped: <reason>` on stderr. Both modes replace control characters in disconnect, replacement failure and stop reasons with spaces. The CLI drains queued events after tunnel completion. A stopped event or Stopped outcome gives exit **4**, including permanent failures. Normal non-stopped completion gives **0**; propagated command/runtime errors, including missing enrollment, give **1**.
Both modes also replace Unicode Bidi_Control characters in those reasons with spaces, preserving emoji joiners and variation selectors.

### Logout and key replacement

Removal uses the enrolled origin and requires `removed:true` from `/auth/app/device/remove`. No enrolled origin means no removal request. Local forgetting removes session.json, account.json and device.json under relay, tolerating absent files.

- `relay logout`, including `--force`, first takes the lock shared with login and automatic service installation. If busy, it exits with status 1 before contacting the server or changing local state. CLI JSON reports `invalid_argument` with a top-level `next_step` to wait for the other operation to finish and retry logout.
- Once locked, `relay logout` attempts retirement first. A typed `DeviceRevoked` error counts as already removed (`server_device_removed:true`) and warns. Other removal errors abort before service or local cleanup. `--force` skips the server entirely and warns. For automatically managed state the CLI attempts service uninstall; failure warns but does not block local forgetting. JSON returns logged_in=false, server_device_removed, service_uninstalled, forced and nullable warning.
- `relay login --new-key` attempts retirement even with `--force`. A typed DeviceRevoked error warns and continues without force. Other failures preserve the key and abort unless forced. After retirement or a permitted failure the CLI forgets local state **before** opening a new key and starting enrollment. A later enrollment failure does not restore the old key.

## Evidence

- `crates/scv-call-relay/src/auth.rs#start_enrollment`, `crates/scv-call-relay/src/auth.rs#wait_enrollment_with`, `crates/scv-call-relay/src/auth.rs#post`, `crates/scv-call-relay/src/auth.rs#PermanentRelayError`, `crates/scv-call-relay/src/auth.rs#issue`, `crates/scv-call-relay/src/auth.rs#choose_session_action` and `crates/scv-call-relay/src/auth.rs#get_session`.
- `crates/scv-call-relay/src/tunnel.rs#tunnel_id_for`, `crates/scv-call-relay/src/tunnel.rs#connect_ready`, `crates/scv-call-relay/src/tunnel.rs#serve_connection`, `crates/scv-call-relay/src/tunnel.rs#session_rotation_delay`, `crates/scv-call-relay/src/tunnel.rs#run_tunnel_with_outcome`, `crates/scv-call-relay/src/tunnel.rs#sleep_backoff`, `crates/scv-call-relay/src/tunnel.rs#wait_credit`, and `crates/scv-call-relay/src/tunnel.rs#reject_flight`.
- `crates/scv-call-cli/src/main.rs#relay_command`, `crates/scv-call-cli/src/main.rs#relay_status_json`, `crates/scv-call-cli/src/main.rs#relay_run`, `crates/scv-call-cli/src/main.rs#relay_logout_json`, `crates/scv-call-cli/src/main.rs#relay_login`, `crates/scv-call-cli/src/service.rs#after_login`, `crates/scv-call-relay/src/auth.rs#remove_device` and `crates/scv-call-relay/src/auth.rs#forget`.

## Verification

Static source and test review only; no build, test execution or live relay interaction.

- Auth and tunnel: `slow_down_backoff_doubles_with_a_cap`, `session_rotation_decision_respects_margin_and_short_rotation`, `short_ready_unauthorized_renewal_stops_after_one_renewal`, `permanent_session_error_stops_without_retrying` and `permanent_session_error_during_rotation_stops`.
- CLI: `relay_run_always_emits_stopped_event_and_exits_4_on_4409`, `logout_server_failure_preserves_local_state_and_service` and `login_new_key_proceeds_when_server_reports_already_revoked`.
