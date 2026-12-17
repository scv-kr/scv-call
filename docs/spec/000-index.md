# Spec Index

Current contracts of scv-call. Both MCP surfaces (the remote assistant
server in spec 001 and the developer stdio server in spec 002) advertise
`scv-call-contract/2`.

| Spec | Contract |
| --- | --- |
| [001 Remote MCP Server](001-remote-mcp-server.md) | Assistant-facing HTTP MCP endpoint: JSON-RPC envelope, versions, sessions, the 13 remote tools (14 with delegation on), activity and presence URLs. |
| [002 Developer MCP Tools](002-dev-mcp-tools.md) | Developer-facing stdio MCP server (`scv-call mcp`): 8 everyday tools, 8 additional admin tools with `--admin`, async MCP `task_wait`, `statusMessage` and `WakeFailed` rules, legacy task notifications, error codes and assistant display names. |
| [003 Relay Client](003-relay-client.md) | Device enrollment, relay sessions, permanent errors, tunnel lifecycle and the `scv-call relay` commands. |
| [004 Workspace](004-workspace.md) | Path and Git restrictions, file and search limits, replacement conflicts and review snapshots. |
| [005 Checks](005-checks.md) | Registered checks, remote `run_check`, process-group termination, freshness fingerprints and submission reports. |
| [006 Service And Onboarding](006-service-and-onboarding.md) | Resident service install and status, autostart, assistant connect and OAuth onboarding, relay login hand-off. |
| [007 Wake Delivery](007-wake-delivery.md) | Wake modes, wake outcomes and task state, MCP-event webhooks and verification, resignal and routine webhooks. |
| [008 Delegation](008-delegation.md) | The owner delegation switch, delegated agent sessions: start, send, read, cancel, output bounds and write-generation rules. |
| [010 Approver](010-approver.md) | Browser approval of an assistant's in-app approval cards: login window, watching, policy, click guard and reporting (Muse). |

There is no spec 009.
