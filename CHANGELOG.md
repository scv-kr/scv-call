# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.2] - 2026-12-18

### Changed

- Assistants are named Dot, Muse, Grokbot, Duet and Gemini Agent in the README, CLI and MCP text, watch lines and specs. The connect presets are now `dot`, `muse`, `grokbot`, `duet` and `gemini-agent` (CLI and MCP `platform`), and a new assistant's default ID follows them. The earlier `dots`, `grok`, `claude` and `gemini` are still accepted; existing registrations keep their IDs.
- CI and release workflows use `actions/checkout` v7.0.1, `actions/upload-artifact` v7.0.2 and `actions/download-artifact` v8.0.2 (Node.js 24; downloads fail on a digest mismatch).

## [0.1.1] - 2026-12-18

### Added

- `scv-call update [--check]` installs the latest GitHub release for Linux x86-64 or AArch64 after verifying its SHA-256 and reported version, then restarts the resident service if it runs that executable.
- Korean README (`README.md`); the English README moved to `README.en.md`. Release archives include both.

## [0.1.0] - 2026-12-18

First public release. Only the `scv-call` binary ships; no crate is published to crates.io.

### Added

- **Remote MCP server** (`/mcp`, contract `scv-call-contract/2`) for remote assistants with 13 default tools, including `read_files`, `git`, `edit_file` and `process`; `delegate` is offered only when delegation is enabled. Assistants claim tasks with `get_assignment`, work in the task's workspace, run registered checks and finish with `submit_result`. OAuth approval uses a per-assistant secret that is printed once and stored only as a hash.
- **Developer MCP** (`scv-call mcp`, stdio, contract `scv-call-contract/2`) for local coding agents. Eight everyday tools cover tasks and sessions; `scv-call mcp --admin` adds eight tools for assistant connection and wake settings, routines, working rules, checks, agents, the approver, relay and service status. `task_wait` supports MCP tasks (protocol `2026-07-28` and the legacy 2025-11-25 task capability).
- **scv.email relay**: `scv-call relay login` enrolls the device, `relay run` keeps the tunnel open, `relay status` and `relay logout` (retires the device server-side). Every assistant connects through the relay.
- **Resident service**: one `scv-call.service` systemd user unit runs the relay tunnel and the local OAuth/MCP server, at low CPU and IO priority. The default state directory gets automatic service startup after relay login and on developer MCP initialization; a custom directory requires explicit installation. Automatic startup checks for same-path binary upgrades.
- **One-step connect**: `scv-call connect <dots|muse|grok|claude|gemini>` and the admin MCP `assistant` tool with `action: "connect"` set the platform wake preset, start relay login when needed and print the URL, approval key and assistant prompt.
- **Wake modes**: `mcp-events` (ChatGPT), `presence-hook` (Muse, managed hook polling `/connect/<binding>/signal`), `routine-webhook` (Grok), `github-comment` (Claude and Gemini: a comment on a doorbell pull request, posted through the `gh` CLI so no GitHub token is stored) and `poll`.
- **Tasks**: review and edit tasks with live conversation (`task send`, `task messages`), `task watch` and `task watch --all` for live activity lines, sessions, cancellation and capped activity logs.
- **Checks**: per-workspace registered checks run with a cleared environment and a timeout; results are recorded when an assistant submits.
- **Working rules**: owner-set default and per-assistant rules (including the assistant's working branch) ride along with every assignment; `submit_result` warns about a branch mismatch.
- **Delegation switch**: `scv-call delegation on|off|status`, off by default; when on, enabled `claude` or `codex` agents can take a claimed edit task.
- **Approver**: `scv-call approver` handles approval cards on assistant sites in a browser with allow rules; purchase and payment cards always wait.
- **Security hardening**: the git tool never runs filter drivers configured in the workspace's own Git config; file tools refuse hard-linked files; consent CSRF tokens live in memory only; security response headers survive the relay; refreshed access tokens never outlive their refresh family; remote MCP session IDs are random.
- MIT license (also shipped in release archives) and SECURITY.md with contact help@scv.kr.
- `scv-call --version` prints the crate version and, when known at build time, the git commit.
- Tagged releases: pushing a `v*` tag builds `scv-call` for `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu` and attaches `.tar.gz` archives with SHA-256 sums to a GitHub release.

[Unreleased]: https://github.com/scv-kr/scv-call/compare/v0.1.2...HEAD
[0.1.2]: https://github.com/scv-kr/scv-call/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/scv-kr/scv-call/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/scv-kr/scv-call/releases/tag/v0.1.0
