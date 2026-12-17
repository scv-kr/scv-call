# scv-call

AI 비서(Dot, Duet, Gemini Agent, Grokbot, Muse)를 불러 내 로컬 저장소에서 일하게 하세요.

**한국어** · [English](README.en.md)

안내서와 relay: [https://scv.email](https://scv.email)

scv-call은 코딩 작업(리뷰나 수정)을 원격 개인 비서(예: Dot, Duet,
Gemini Agent, Grokbot, Muse)에게 맡겨, 내 컴퓨터의 Git 작업 공간에서 직접 일하게
해 줍니다. 내 컴퓨터를 인터넷에 직접 노출할 필요는 없습니다. 터미널이나 로컬
코딩 에이전트에서 작업을 만들면, 비서가 작업을 가져가 MCP 도구로 파일을 읽고
수정하고, 등록한 검사를 실행한 뒤, 확인할 수 있는 결과를 제출합니다.

## 동작 방식

```text
나 / 로컬 코딩 에이전트
        │  CLI 또는 stdio MCP (`scv-call mcp`)
        ▼
내 컴퓨터의 scv-call 서비스 ── 바깥으로 여는 터널 ──▶ scv.email relay
        │                                                      │
        │  작업 공간 파일, Git, 검사                           │ HTTPS /mcp
        ▼                                                      ▼
   로컬 Git 작업 공간                               원격 비서 앱
```

- 상주 서비스 `scv-call.service`(systemd 사용자 유닛)는 `127.0.0.1:8787`에서
  로컬 OAuth/MCP 서버를 실행하고, scv.email relay로 바깥 방향 터널을 유지해
  공개 HTTPS 주소를 받습니다. 내 컴퓨터에 들어오는 포트는 열지 않습니다.
- 비서는 각각 따로 등록하고, 저마다의 승인 키로 인증합니다(OAuth). 작업 하나는
  비서 하나와 작업 공간 디렉터리 하나를 지정합니다.
- 비서가 새 작업을 알게 되는 방식은 비서의 wake 모드가 정합니다. MCP 이벤트,
  presence hook, routine webhook, GitHub PR 댓글, polling 가운데 하나입니다.
  비서는 `get_assignment`로 작업을 가져가고 `submit_result`로 끝냅니다. wake가
  전달됐다고 해서 답이 온 것은 아닙니다.
- 두 MCP 서버, 즉 원격 비서용 서버와 로컬 개발자용 서버는 모두 계약
  `scv-call-contract/2`를 알립니다. 정확한 계약은
  [docs/spec](docs/spec/000-index.md)에 있습니다(영어).

## 요구 사항

- systemd 사용자 세션이 있는 Linux. 상주 서비스가 systemd 사용자 유닛이므로
  `systemctl --user`가 동작해야 합니다.
- 소스에서 빌드하려면 Rust **1.97.1**(`rust-toolchain.toml`에 고정). 또는
  Linux x86-64, AArch64용 릴리즈 바이너리.
- `serve`, `mcp`를 포함한 모든 명령에 Git이 `PATH`에 있어야 합니다. CLI는
  상태를 열기 전에 `git --version`을 5초 제한으로 실행합니다. 도움말과 버전
  출력에는 Git이 필요 없습니다. 서비스와 MCP 클라이언트의 PATH도 확인하세요.
- `sandboxed` 모드: x86-64 또는 AArch64 Linux에서 Landlock ABI **4** 이상(TCP
  제한 포함)과 seccomp 필터가 필요합니다. sandboxed 실행은 제한 없는 실행으로
  대신하지 않습니다.
- [scv.email](https://scv.email) relay 계정(`scv-call relay login` 중에
  만들어집니다).
- OAuth로 HTTPS 사용자 지정 MCP 서버에 연결할 수 있는 원격 비서. Dot
  (`dot`), Muse(`muse`), Grokbot(`grokbot`), Duet(`duet`), Gemini Agent(`gemini-agent`)용
  사전 설정이 있습니다.
- 선택: CLI 대신 stdio MCP로 작업을 만들고 따라가고 싶다면, stdio MCP를 쓰는
  로컬 코딩 에이전트. Chrome은 선택 기능인 approver에만 필요합니다(아래 참고).

## 설치

```sh
rustup toolchain install 1.97.1
cargo +1.97.1 install --git https://github.com/scv-kr/scv-call --locked scv-call-cli
```

Cargo의 기본 설치 디렉터리를 쓰면 바이너리는 `$HOME/.cargo/bin/scv-call`에
설치됩니다. 이 디렉터리가 `PATH`에 없다면 예제를 실행하기 전에 추가하세요
(예: `export PATH="$HOME/.cargo/bin:$PATH"`). 로컬 체크아웃에서는
`cargo install --path crates/scv-call-cli --locked`가 고정된 툴체인을 씁니다.
또는 [GitHub Releases](https://github.com/scv-kr/scv-call/releases)에서 내
아키텍처용 Linux 압축 파일을 받아 `.sha256` 파일로 확인하고, 압축을 풀어
`scv-call`을 `PATH`에 두세요.

## 업데이트

```sh
scv-call update --check   # 새 릴리즈가 있는지 알려 줍니다
scv-call update           # 설치하고 서비스를 재시작합니다
```

`scv-call update`는 GitHub Releases에서 Linux x86-64 또는 AArch64용 최신
릴리즈를 받아 SHA-256을 검증하고, 새 바이너리가 릴리즈 버전을 보고하는지 확인한
뒤 실행 중인 실행 파일을 교체합니다. 중간 단계가 실패하면 설치된 바이너리는 그대로
남습니다. 상주 서비스가 그 실행 파일로 돌고 있으면 재시작합니다. 그다음 각 비서
앱에서 커넥터의 도구 목록을 새로고침하세요. 다른 플랫폼에서는 위의
`cargo install` 명령을 `--force`와 함께 다시 실행한 뒤 `scv-call service install`
을 실행하세요(서비스를 재시작합니다).

## 빠른 시작

1. **relay에 로그인합니다.** 이 컴퓨터를 장치로 등록하고, 승인을 위해 브라우저를
   열고, 상주 서비스를 설치하고 시작합니다.

   ```sh
   scv-call relay login
   scv-call service status
   ```

   브라우저에 CLI가 출력한 확인 코드를 입력하세요. 브라우저가 자동으로 열리지
   않으면 출력된 URL을 직접 여세요. CLI는 기본 상태 디렉터리일 때만 서비스를
   자동으로 설치합니다. 다른 상태 디렉터리를 쓴다면
   `scv-call --state-dir <path> service install`을 직접 실행하고, 이후 명령에도
   같은 상태 디렉터리를 쓰세요. 서비스는 사용자당 하나이므로 기존 유닛을
   대체합니다.

   `service status`는 유닛이 활성 상태이고, 공개 relay URL이 있고, relay 연결이
   살아 있다고 보고해야 합니다. 로그인이 서비스 오류를 출력하고 1로 끝나면 등록은
   저장된 것입니다. 출력된 다음 단계를 따라 서비스를 시작하세요.
   로그: `journalctl --user -u scv-call`.

2. **비서를 연결합니다.** 플랫폼을 고르세요. `dot`(Dot), `muse`(Muse),
   `grokbot`(Grokbot), `duet`(Duet), `gemini-agent`(Gemini Agent).

   ```sh
   scv-call connect muse
   ```

   처음 등록하면 CLI가 `Server URL:`, `Approval key:`, `Prompt:`와 다음 단계를
   출력합니다(Muse는 `Guide:`도 출력). 비서 앱에서 `/mcp`까지 포함한 서버 URL을
   사용자 지정 MCP 서버로 추가하고, 승인 키로 OAuth를 승인하세요. Muse에는 guide
   URL을 주어 wake hook을 설치하게 한 뒤, 출력된 프롬프트를 채팅에 붙여 넣으세요.
   Dot에는 프롬프트를 붙여 넣어 `task.dispatched`를 구독하게 하세요. Grokbot은
   앱에서 routine webhook을 만들고 CLI가 물을 때 URL과 키를 입력하거나,
   `scv-call connect grokbot --routine-url <URL> --routine-key-file <path>`로 미리
   넘긴 뒤, 출력된 프롬프트를 Grokbot에 붙여 넣으세요. 평소 다시 실행할 때는 기존
   키를 출력하지 않습니다. 키를 잃어버렸다면 `--new-key`를 쓰고 OAuth를 다시
   승인하세요.

   Duet이나 Gemini Agent는 비공개 GitHub 저장소에 비서마다 merge하지 않을 draft pull
   request를 하나씩 둡니다. GitHub CLI를 설치하고 서비스 사용자로
   `gh auth login`을 실행하세요. `scv-call connect duet --wake-pr 'owner/repo#1'`
   (Gemini Agent는 `scv-call connect gemini-agent --wake-pr 'owner/repo#2'`)을 실행합니다.
   `owner/repo#N`은 실제 저장소와 PR 번호로 바꾸세요. Duet은 에이전트 프로젝트에
   그 저장소가 있고 PR을 구독해야 합니다. Gemini Agent는 GitHub organization 메일이
   Gemini Agent가 읽는 Gmail로 가도록 라우팅되어 있고, **Includes your own updates**가
   켜져 있고, 실제 PR 제목이 들어간 출력된 메일 알림이 필요합니다. 이 옵션 없이
   등록하면 wake 설정이 보류된 상태로 등록됩니다.

   새 비서는 shell 모드 `on`으로 시작합니다. 작업을 맡기기 전에 원하는 권한을
   정하세요([보안 모델](#보안-모델) 참고).

   ```sh
   scv-call assistant list
   scv-call assistant set-shell muse sandboxed  # 위의 Linux 기능이 필요합니다
   ```

3. 로컬 Git 프로젝트에 **작업을 만듭니다.**

   ```sh
   scv-call task create --assistant muse --kind review \
     --workspace /path/to/repo \
     --instructions "Review the latest committed changes in your checkout."
   scv-call task watch <task_id>
   ```

   기본적으로 `--workspace`는 비서의 작업 디렉터리가 아니라 프로젝트를
   가리킵니다. 첫 작업은 프로젝트의 `origin`을
   `<project>/.scv-call/assistants/<id>`로 clone합니다. 작업 트리나 push하지 않은
   커밋은 복사하지 않습니다. 브랜치 규칙이 없으면 Git의 기본 체크아웃을 씁니다.
   규칙이 있으면 clone은 일치하는 원격 브랜치가 있을 때 그것을 따라가고, 없으면
   `origin/HEAD`에서 브랜치를 만듭니다. 그 심볼릭 참조가 없을 때만
   `origin/main`을 씁니다.

   이후 작업은 fetch, 브랜치 전환, reset 없이 clone을 **그대로** 다시 씁니다.
   프로젝트에는 여전히 유효한 `origin`이 있어야 합니다. 준비 오류가 나면 wake 전에
   작업 생성이 멈추고, 작업 트리로 대신하지 않습니다.

   로컬 변경을 리뷰하거나 직접 관리하는 디렉터리를 쓰려면 `--workspace-exact`를
   붙이세요(개발자 MCP: `workspace_exact: true`). 지정한 경로를 그대로 씁니다.
   `session open`은 항상 지정한 디렉터리를 그대로 씁니다.

   `--kind review`는 파일 도구로 쓰기와 등록된 검사를 막습니다. shell 모드가
   `off`가 아니면 셸 명령은 여전히 파일을 바꿀 수 있습니다. `--kind edit`은 파일
   도구 쓰기와 검사를 허용합니다. `task watch`는 작업을 따라가며 제출된 요약을
   출력합니다. 나머지 단계는 `scv-call task list`, `task status <id>`,
   `task result <id>`, `task send <id> <text>`(비서에게 메시지),
   `task wake <id>`, `task cancel <id>`가 맡습니다.

4. **선택: 로컬 코딩 에이전트에서 사용합니다.** 개발자 MCP 서버를 한 번
   등록하세요(stdio 전용, HTTP로 제공하지 않습니다).

   ```sh
   claude mcp add --scope user scv-call -- "$HOME/.cargo/bin/scv-call" mcp
   ```

   또는 MCP 클라이언트 설정의 `mcpServers` 항목에 `command`를 바이너리 경로로,
   `args: ["mcp"]`로 넣어도 됩니다.

## 두 MCP 서버

| 서버 | 연결하는 쪽 | 전송 | 도구 |
| --- | --- | --- | --- |
| 원격 비서 서버 | 원격 비서 앱 | relay를 거친 HTTPS `/mcp` | shell off면 11개, 그 밖에는 13개(delegation on이면 14개) |
| 개발자 서버(`scv-call mcp`) | 로컬 코딩 에이전트 | stdio | 일상 도구 8개 |
| 개발자 서버, 관리자(`scv-call mcp --admin`) | 신뢰하는 로컬 설정 환경 | stdio | 16개(일상 8개 + 관리 8개) |

**원격 비서 도구:** `get_assignment`, `list_dir`, `read_files`,
`search_files`, `glob_files`, `git`(`status`/`diff`/`fetch`/`push`/`pr_create`),
`write_file`, `edit_file`, `run_check`, `run_command`,
`process`(`list`/`read`/`kill`), `post_message`, `submit_result`. delegation이
켜져 있으면 `delegate`도 있습니다. shell 모드 `off`는 `run_command`,
`process`, `delegate`를 뺍니다. `get_assignment`를 뺀 모든 도구는 그 비서가
가져간 작업의 `task_id`가 필요합니다.

**개발자 일상 도구:** `task_create`, `task_list`, `task_get`, `task_wait`,
`task_send`, `task_wake`, `task_cancel`, `session`(`open`/`close`).
`task_wait`는 클라이언트가 MCP 작업(tasks)을 지원해야 하며, 곧바로 작업 핸들을
돌려줍니다. 진행과 결과는 `tasks/get`으로 읽습니다. MCP 작업을 지원하지 않으면
`task_get`을 반복해서 호출하세요.

**관리 도구**(`--admin`일 때만, 신뢰하는 설정 환경용): `assistant`, `routine`,
`rules`, `check`, `agent`, `approver`, `relay`, `service`. 각각 `action`을
받습니다. 별도 MCP 항목으로 등록하세요(예: `scv-call-admin`에
`args: ["mcp", "--admin"]`). 일상 서버는 이 이름들을 알 수 없는 도구로
거부합니다. 이는 공개된 MCP 표면을 줄일 뿐 OS 권한 통제가 아닙니다. 로컬에서
바이너리를 실행할 수 있는 사람은 누구나 `--admin`을 넘길 수 있습니다.

## 검사

검사는 상위 프로젝트가 아니라 **실제 작업 공간**(`task.workspace`)에 등록하세요.
기본 설정에서는 clone이 생긴 뒤 그 clone을 씁니다. exact 작업 공간이나 자유
세션은 지정한 디렉터리를 씁니다.

```sh
ws=/path/to/repo/.scv-call/assistants/muse
scv-call check set --workspace "$ws" --name test -- cargo test
scv-call check list --workspace "$ws"
# 나중에 지우려면:
# scv-call check remove --workspace "$ws" --name test
```

비서는 `run_check`로 이름을 지정해 실행하며, 자기 argv로 바꿔 실행할 수
없습니다. `--timeout-secs` 기본값은 600(최대 3600)입니다. 제출할 때 서버는
등록된 검사에 대한 보고를 자기 증거로 바꿉니다. 통과는 작업 공간, 쓰기 세대,
정의가 모두 현재일 때만 인정됩니다. 수정과 셸 명령 뒤에 검사를 실행하세요.

## Delegation

delegation은 원격 비서가 가져간 edit 작업을 내 컴퓨터의 로컬 코딩
에이전트(`claude` 또는 `codex`)에게 넘기게 합니다. **기본값은 꺼짐**이고 CLI로만
제어합니다. 어떤 MCP 클라이언트도 켤 수 없습니다.

```sh
scv-call delegation status   # 스위치 상태
scv-call delegation on       # shell 모드가 허용하면 delegate를 제공
ws=/path/to/repo/.scv-call/assistants/muse
scv-call agent enable --workspace "$ws" --agent claude
scv-call agent list --workspace "$ws"
# 나중에 끄려면:
# scv-call agent disable --workspace "$ws" --agent claude
# scv-call delegation off
```

turn을 시작하려면 전역 스위치, shell 모드 `on` 또는 `sandboxed`, 그 작업의
작업 공간에 켜 둔 에이전트가 모두 필요합니다. 이어지는 turn도 현재 작업 공간
설정과 shell 모드를 씁니다.

## 보안 모델

- **비서가 할 수 있는 것:** 내가 만든 작업 안에서만, 그 작업의 작업 공간 안에서
  파일 도구로만, 위의 도구로만 일합니다. review 작업은 파일 도구 쓰기와 등록된
  검사를 거부합니다. 셸 명령이 켜져 있으면 review는 읽기 전용이 **아닙니다**.
  `workspace_unchanged`는 가져갈 때와 제출할 때의 작업 공간을 비교할 뿐, 그 사이의
  모든 변경을 보지는 않습니다. edit 작업은 파일 도구로 쓰기(`.git` 안은 불가)와
  등록된 검사 실행도 할 수 있습니다.
- **할 수 없는 것:** 파일 도구로 작업 공간 밖의 파일에 접근하기(상대 경로만
  허용, 심볼릭 링크인 상위 경로와 대상은 거부), 작업 만들기, 비서나 검사 등록,
  규칙 변경, delegation 켜기. 이것들은 내 컴퓨터의 CLI/관리 작업입니다.
- **저장소 내용:** 내장 Git status/diff/snapshot 경로는 작업 공간 저장소(또는
  submodule)에 설정된 filter driver를 실행하지 않습니다. attribute 파일이
  지정해도 마찬가지입니다. 무력화할 수 없는 이름의 driver가 있으면 그 경로는
  실패합니다. 이는 아래의 셸 명령을 제한하지 않습니다.
- **공개 OAuth 페이지:** 승인 CSRF 토큰은 메모리에만 두므로, 인증되지 않은
  authorize 요청이나 실패한 승인 제출이 디스크의 OAuth 상태 파일을 다시 쓰지
  않습니다. 서비스를 재시작하면 아직 열려 있는 승인 페이지만 무효가 됩니다.
- **비서별 shell 모드:** `scv-call assistant set-shell <id> <on|sandboxed|off>`.
  `assistant list`가 설정을 보여 줍니다. 변경은 이후 요청부터 적용되며 이미 실행
  중인 프로세스에는 적용되지 않습니다. 승인 키를 바꿔도 모드는 유지됩니다.
  - `on`(기본값): 명령, 등록된 검사, delegation된 에이전트가 scv-call 샌드박스
    없이 내 사용자 권한으로 실행됩니다.
  - `off`: `run_command`, `process`, `delegate`를 숨기고 거부합니다. edit 작업의
    등록된 검사는 여전히 `sandboxed`와 같은 샌드박스 안에서 실행됩니다.
  - `sandboxed`: `on`과 도구는 같습니다. 셸 명령, 검사, delegation turn에
    Landlock과 seccomp를 적용합니다. 작업 공간은 쓸 수 있고, 선택된 시스템과
    툴체인 경로는 읽을 수 있습니다. 임시 파일은 작업마다 따로 두고, home과 캐시는
    작업 공간 안에서 공유합니다. TCP 연결은 80, 443 포트로 제한되고 TCP bind는
    거부되며 UDP는 쓸 수 있습니다. 오프라인 모드가 아닙니다.
    [Workspace](docs/spec/004-workspace.md#commands-and-background-processes)
    참고(영어).
- **환경 변수:** 기본 허용 목록은 `PATH`, `HOME`, `USER`, `LANG`, `LC_ALL`,
  `TMPDIR`입니다. 검사와 에이전트는 설정한 `--env` 이름도 받습니다. 샌드박스는
  home, 임시, 캐시 위치를 바꿉니다.
- **상태가 저장되는 곳:** 기본값은 `~/.scv-call`입니다(`--state-dir`이나
  `$SCV_CALL_STATE_DIR`로 바꿀 수 있습니다). relay 자격 증명, OAuth 토큰, 비서
  등록, 작업, 검사 정의, 규칙이 Unix에서 `0700` 디렉터리와 `0600` 파일로
  저장됩니다. 비공개로 두고, 남과 공유하는 백업에 넣지 마세요.
- **공유되는 것:** 작업 지시, MCP로 읽은 내용, 명령 출력은 relay를 거쳐 비서
  제공자에게 갈 수 있습니다. 샌드박스 없는 명령은 상태 디렉터리를 포함해 내
  사용자가 읽을 수 있는 다른 파일도 읽을 수 있습니다. 승인 키는 발급할 때만
  출력되고 해시로만 저장됩니다. 키는 비서 채팅이 아니라 OAuth 승인 페이지에만
  입력하세요.
- **승인 키:** `scv-call connect <platform> --new-key`는 비서의 키를 바꾸고 기존
  OAuth 토큰을 폐기합니다. 제거하거나 컴퓨터를 초기화하기 전에
  `scv-call relay logout`을 실행해 relay에서 장치를 폐기하세요.

## 문제 해결

- **샌드박스를 쓸 수 없음:** 위의 호스트 요구 사항을 확인하세요. Landlock 기능이
  없으면 `run_command`의 `sandbox_unavailable`, 검사의 `not_run`, 또는 실패한
  delegation turn으로 나타날 수 있습니다. `task watch`는 끝난 포그라운드 명령과
  검사의 `boundary denied:` 알림을 가능한 범위에서 보여 줄 수 있지만, 완전한 감사
  로그는 아닙니다.
- **서비스가 돌지 않음 / 공개 URL 없음:** `scv-call service status`, 그다음
  `journalctl --user -u scv-call`. `scv-call service install`은 유닛을 (다시)
  설치하고 재시작하며, `scv-call service uninstall`은 제거합니다. 아직 relay에
  로그인하지 않았다면 먼저 `scv-call relay login`을 실행하세요. 등록된 장치
  없이는 서비스가 시작되지 않습니다.
- **비서가 작업을 가져가지 않음:** wake 모드가 플랫폼과 맞는지 확인하세요
  (`scv-call assistant list`). `scv-call connect <platform>`을 다시 실행하고,
  비서 앱에 서버가 아직 연결되어 있는지, `Prompt:`를 붙여 넣었는지 확인하세요.
  `scv-call task wake <id>`는 전달을 다시 시도하고, `scv-call task watch <id>`는
  wake 실패와 그 이유를 보여 줍니다.
- **Duet의 doorbell이 더 이상 깨우지 않음:** draft PR을 다시 구독하세요.
- **Gemini Agent가 doorbell 메일을 받지 못함:** GitHub organization의 사용자 지정
  라우팅, **Includes your own updates**, 알림의 보낸 사람과 제목을 확인하세요.
  게시가 실패했다면 서비스 사용자로 `gh auth status --hostname github.com`을
  확인하세요. 실행 파일 경로가 바뀌었다면 `assistant wake-pr set`을 다시
  실행하세요.
- **비서가 예전 도구나 없는 도구를 봄:** 비서 앱에서 커넥터의 도구 목록을
  새로고침하세요. 두 서버 모두 `scv-call-contract/2`를 씁니다. 예전 목록을
  캐시한 클라이언트는 서버에 더 이상 없는 도구 이름을 제시합니다.
- **`task_wait`가 바로 실패함:** 로컬 MCP 클라이언트가 MCP 작업(tasks)을 지원하지
  않습니다. `task_get`을 반복 호출하거나 `scv-call task watch <id>`를 쓰세요.
- **OAuth 승인이 실패함:** 키가 바뀌었을 수 있습니다.
  `scv-call connect <platform> --new-key`를 다시 실행하고 새 `Approval key:`로
  승인하세요.
- **relay 로그인이 다른 장치를 기다림:** 예전 장치가 아직 등록되어 있습니다. 그
  장치에서 승인하거나, 그 장치에서 `scv-call relay logout`으로 폐기하세요.
  `scv-call relay login --new-key`는 새 장치 키로 등록합니다.

## CLI 참고

전역 옵션: `--state-dir <path>`, `--json`. JSON 출력 모드가 있는 명령은 결과를
stdout으로 내고, 실행 오류는 stderr에
`{"error":{"code":"<code>","message":"<text>"}}`로 냅니다. 인자 파싱 오류는
텍스트로 출력되고, `mcp`는 자체 stdio 프로토콜을 씁니다.

```sh
# 비서와 연결
scv-call assistant wake-pr set <id> <owner/repo#N>
scv-call assistant wake-pr show <id>
scv-call assistant wake-pr clear <id>
scv-call connect <dot|muse|grokbot|duet|gemini-agent> [--id <id>] [--new-key] \
  [--routine-url <URL>] [--routine-key-file <path|->] [--wake-pr <owner/repo#N>]
# 이미 있는 id를 등록하면 키가 바뀝니다. wake 모드만 바꾸려면 set-wake를 쓰세요.
scv-call assistant register <id> --wake <mcp-events|poll|presence-hook|routine-webhook|github-comment>
scv-call assistant list
scv-call assistant set-wake <id> --wake <mode>
scv-call assistant set-shell <id> <on|sandboxed|off>
scv-call assistant connect-link <id> [--reissue|--revoke] [--public-base-url <https://...>]
scv-call assistant routine set <id> --url <URL> --key-file <path|->
scv-call assistant routine show <id>
scv-call assistant routine clear <id>

# 모든 assignment에 실리는 작업 규칙(기본 텍스트, 비서별 브랜치와 텍스트,
# 텍스트는 최대 8 KiB). 규칙은 모든 작업 공간에서 그 비서의 모든 작업에
# 적용됩니다. 브랜치 규칙이 있을 때 다른 브랜치로 체크아웃된 작업 공간에서
# submit_result는 "Branch mismatch"를 경고합니다.
scv-call assistant rules show
scv-call assistant rules set <id> [--branch <name>|--clear-branch] \
  [--text <text>|--text-file <path|->|--clear-text]
scv-call assistant rules set --default [--text <text>|--text-file <path|->|--clear-text]

# 작업과 세션
scv-call task create --assistant <id> --kind <review|edit> --workspace <path> [--workspace-exact] \
  (--instructions <text> | --instructions-file <path>)
scv-call task list [--assistant <id>] [--summary] [--state <active|terminal|state>] [--limit <N>]
scv-call task status <id>
scv-call task result <id>
scv-call task send <id> <text>
scv-call task messages <id> [--after-seq <S>]
scv-call task wake <id>
scv-call task cancel <id>
scv-call task watch <id> [--after <cursor>]
scv-call task watch --all [--assistant <id>]
scv-call session open --assistant <id> --workspace <dir> [--note <text>]
scv-call session close <task_id>

# 검사, delegation, 로컬 에이전트
scv-call check set --workspace <path> --name <name> [--timeout-secs <N>] [--env <NAME>]... -- <argv>...
scv-call check list --workspace <path>
scv-call check remove --workspace <path> --name <name>
scv-call delegation on|off|status
scv-call agent enable --workspace <path> --agent <claude|codex> [--model <model>] [--env <NAME>]...
scv-call agent disable --workspace <path> --agent <name>
scv-call agent list --workspace <path>

# relay와 상주 서비스
scv-call relay login [--origin <URL>] [--new-key [--force]]
scv-call relay status
scv-call relay logout [--force]
scv-call service install
scv-call service status
scv-call service uninstall
scv-call update [--check]

# Approver(선택. 로그인한 Chrome 프로필로 비서 앱 안의 승인 카드를
# 승인합니다. Muse 전용)
scv-call approver login <assistant> [--site muse] [--url <URL>] [--port <P>] [--profile <dir>]
scv-call approver status
scv-call approver allow --assistant <id> --action-contains <text> [--repo <owner/repo>]

# 수동 디버깅(일반 설치는 상주 서비스를 씁니다)
scv-call relay run [--port <N>] [--origin <URL>]
scv-call serve [--bind 127.0.0.1:8787] --public-base-url <https://...>
```

`task list --limit <N>`에는 1부터 500까지의 값을 쓰세요.

`task watch`는 보이는 활동을 일어나는 대로 출력하고, 완료되면 0, 실패·취소·지속적
wake 실패면 3, 5분 동안 활동이 없으면 4로 끝납니다(`--after <cursor>`로 이어서
볼 수 있습니다). 유휴 종료는 대기 중인 stall 알림을 기다립니다.
`task watch --all`은 활성 작업과 새로 만들어지는 작업을 유휴 제한 없이 따라갑니다.
`--json`이면 watch는 개별 작업에 대해 이어 볼 수 있는 cursor와 함께 활동 항목과
이벤트를 출력합니다.

종료 코드: `0` 성공, `1` 실행 오류, `2` wake 경고(작업은 유지) 또는 사용법 오류,
`3` 작업 미완료(`task result`) 또는 실패/취소(`task watch`), `4` relay
중지(`relay run`) 또는 watch 유휴 시간 초과(`task watch`). watch 중 출력 파이프가
끊기면 `141`을 돌려줍니다.

## 문서

- [Spec index](docs/spec/000-index.md)(영어): 원격·개발자 MCP 서버, relay
  클라이언트, 작업 공간, 검사, 서비스와 온보딩, wake 전달, delegation, approver의
  현재 계약.

## 연락처와 라이선스

질문과 보안 제보: **help@scv.kr**([SECURITY.md](SECURITY.md) 참고).
scv-call은 [MIT License](LICENSE)로 배포됩니다.
