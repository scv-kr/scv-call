# 010 Approver

> **Status:** Accepted
> **Last Reviewed:** 2026-12-16

## Purpose And Scope

This spec covers `scv-call-approver`. It approves an assistant's own in-app approval cards through a browser the owner logged in to.

Why it exists: an assistant stops working while a card is unanswered, and scv-call messages do not clear the card (owner, 2026-12-16). The cards come from the assistant app's own write connectors, for example a GitHub branch, rather than from scv-call tools.

Scope today is Muse (`muse.ai`). ChatGPT and Grok need their own page adapters and are not covered.

## Contract

### Registration and browser

`scv-call approver login <assistant> [--site muse] [--url URL] [--port P] [--profile DIR]` registers an assistant for watching and launches Chrome. The dev MCP tool `approver` with `action: "login"` does the same.

The assistant must already be registered with scv-call. Otherwise the command fails with `unknown assistant`.

| Option | Default | Rule |
| --- | --- | --- |
| `--url` | `https://muse.ai/` | Must be an `https://` page on `muse.ai` or one of its subdomains. |
| `--port` | first free port from 9333 | Not already used by another registered assistant. |
| `--profile` | `<state>/approver/profiles/<assistant>` | Chrome profile directory. |

Chrome is launched headed with these arguments:
- `--user-data-dir=<profile>`
- `--remote-debugging-port=<port>`
- `--remote-debugging-address=127.0.0.1`
- the URL

Login skips the launch when a debugger already answers on the port.

The owner logs in once in that window. Cookies are never copied or exported.

The Chrome binary is `$SCV_CALL_CHROME` if set. Otherwise it is the first of `google-chrome-stable`, `google-chrome`, `chromium` and `chromium-browser` found on `PATH`.

Configuration and rules are stored in `<state>/approver/config.json`. Status is stored in `<state>/approver/status.json`. Both files are mode 0600 inside a 0700 directory. Updates to `config.json` are serialized with an exclusive advisory lock on `<state>/approver/config.lock` (mode 0600).

### Watching

The resident service (`scv-call service run`) runs the watcher every 4 seconds. A watcher failure is logged and never stops the service.

For each registered assistant, the watcher acts only when the assistant has a *relevant* task:
- a non-terminal task, or
- a task updated in the last 30 minutes.

Recently finished tasks count because assistants do their own GitHub writes right after `submit_result`. Observed with Muse on 2026-12-16.

On each pass the watcher:
1. Lists page targets at `http://127.0.0.1:<port>/json/list`.
2. If the port does not answer and the profile directory exists, starts the same profile headless, at most once a minute. Otherwise it reports `browser: not_running`.
3. If no `muse.ai` page is open, opens the registered URL.
4. In each `muse.ai` page, opens a waiting side-chat request, then reads the cards.
   - A request from side-chat work first shows a background surface (`data-hatch-background-approval-surface="true"`, "A task needs review"). When no card is open, the watcher clicks its `chat_background_approval_review` button, which opens the panel card (`data-hatch-approval-surface="panel"`).
   - Cards are found with `[data-testid="hatch-inline-approval-card"]`, excluding background surfaces. The watcher reads each card's `innerText` (title and summary) and its detail pairs from the `<dl><dt>label</dt><dd>value</dd>` structure. A value can span lines, for example file content or a PR body, and still cannot forge a label.
   - "Show details" is clicked so hidden details appear on a later pass.
   - There is no page-text fallback.
5. If no `muse.ai` page is open, opens the registered URL, at most once a minute.

One failing tab is recorded in `last_error` and does not stop the other tabs.

A page that shows the login form sets `logged_in: false`. Its cards are ignored.

### Policy

The decision is made in this order:

1. **Purchase.** The card waits when the title, summary, any field label or any field value except free content (`Content`, `Title`, `Files · N · Content`) contains a purchase or payment word. A word matches when it is a whole word (buy, pay, order, orders, charge, charges, charged, transfer, checkout) or starts with a stem (purchas, checkout, payment, invoic, subscri, donat, billing). Korean words match as substrings (결제, 구매, 주문, 송금, 지불, 구독, 충전). No rule overrides this. A PR body or file content that mentions orders does not block the card. A branch named `feat/order-sync` does block it.
2. **Hidden details.** No Action field means the card waits. A card without details is retried for three passes before it is recorded.
3. **Layout.** The card waits ("card layout not recognized") when a `dt` has no following `dd` or when a label repeats, ignoring case.
4. **Protected branch.** The card waits when "Branch or ref" or "Head" names `main` or `master`. The comparison ignores case and strips `refs/heads/`, `heads/` and an `owner:` prefix. No rule overrides this (owner, 2026-12-16: any branch but main is fine). The default actions must show their target branch: "Branch or ref" for branch creation and pushes, "Head" for pull requests. A card without it waits ("target branch not shown"). A PR whose Base is `main` only proposes a change and is not blocked.
5. **GitHub default.** The card is allowed when all of these hold:
   - the Action is exactly one of "Create a GitHub branch", "Push files to GitHub" or "Create a GitHub pull request". Deleting, merging, visibility changes and any other action wait.
   - every label is a known GitHub label: Action, Account, Branch or ref, Repository owner, Repository, From branch, Title, Base, Head, Content, or `Files · N · File path` / `Files · N · Content`.
   - the repository (`owner/repo`) equals the GitHub `origin` of a relevant task's workspace.

   The task kind does not matter (owner, 2026-12-16). A review task that asks for PRs gets them.
6. **Owner rules.** `scv-call approver allow --assistant A --action-contains TEXT [--repo owner/repo]` (dev MCP `approver` action `allow`) adds a rule. A rule allows a card when the Action contains TEXT, ignoring case. When the rule names a repository, every label must also be a known GitHub label and the repository must match. Rules are deduplicated. A card that waited is judged again after the rules change.
7. **Otherwise** the card waits.

### Clicking

Before a click, the page script finds the same card index again and requires its text to equal the text that was judged. Otherwise it returns `changed` or `gone` and does not click.

The button is chosen in this order, each searched inside that card element only:
1. a button labelled exactly "Allow once"
2. `[data-hatch-approval-primary-action="true"]`
3. the only button labelled exactly "Allow"

The chosen label must be exactly "Allow", "Allow once", "허용", or "한 번 허용". Otherwise the result is `unexpected_button`, and the button is not clicked.

"Always allow" is never clicked: it would grant more than the card being judged.

Each card, identified by page and content rather than by position, is decided once while it stays on the page. Waiting cards are judged again when the rules change.

### Reporting

Each decided card adds one activity entry to the newest relevant task:

```
<Assistant> approval: <Action> <owner/repo> -> allowed|waiting for owner|not clicked (<why>) (<reason>)
```

The entry is capped at 400 characters and is visible in `scv-call task watch`.

`scv-call approver status` and dev MCP `approver` action `status` return:
- `assistants`
- `rules`
- `sites`: per site `{browser, logged_in?, last_error?, checked_at}`
- `recent`: the last 10 of at most 50 stored cards

Card text is untrusted data.

## Verification

- Unit and fake-browser tests: `cargo test -p scv-call-approver`. These cover the live card capture, spoofed and duplicate labels, purchase words in fields, remote URL forms, one click per card, waiting for other repos, the collapsed-card retry, headless relaunch only with a profile, and login validation. Tests use a fake CDP server and never launch Chrome.
- Contract snapshots: `crates/scv-call-cli/tests/contract/dev_outputs/approver_*.json`, with `SCV_CALL_CHROME=/bin/true`.
- Live checks on 2026-12-16:
  - A hand-run CDP script approved a Muse "Create a GitHub branch" card. The page showed "Request approved".
  - Panel cards for "Push files to GitHub" and "Create a GitHub pull request" were captured. Their structure is used in the unit tests.
  - Muse opened example-owner/scv-call PR #1.

## Limits

- Whether a headless relaunch keeps the muse.ai login is unverified.
- Every recurring card is approved again one at a time, because "Always allow" is not used.
- The service runs without `DISPLAY` and can only start Chrome headless. Start the headed login window with the CLI.
