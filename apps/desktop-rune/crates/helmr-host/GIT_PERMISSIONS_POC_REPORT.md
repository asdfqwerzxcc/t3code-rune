# HelmR Dori bot — Goat2-style git permission PoC report

Scope: Minimal PoC request (2026-12-27) — cases a–d only, isolated test repo + isolated
HelmR state, no live `~/.dori`. Base: HelmR main `30cf8d2` (PR #10 helmr-glab), lane branch
`lane/helmr-dori-bot-permissions`. r1–r5 (full permission system) remain deferred follow-up.

Review rounds:

- PR #11 gate at `1432a92` (BLOCK, 2 HIGH + 2 MEDIUM): caller-asserted actor, non-atomic
  approval consumption, fail-open state/audit, missing binding/concurrency tests — fixed in
  `b5fcd42`.
- PR #11 second gate at `b5fcd42` (BLOCK, 3 HIGH + 3 MEDIUM + 1 LOW, receipt
  `C:/Users/USER/.dori/receipts/asdfqwerzxcc__Helmr_11@b5fcd4272da970f1eb19fa695cb79b9876f59dcc.review.txt`):
  unauthenticated shim `/ws` inherited Human, `create_thread` worktree bypassed the gate,
  approval bound to root while executing in a nested repo, stage/unstage/init not grantable,
  shim reported permission denials as RPC success, weak argv token, and a dead-code warning —
  fixed in this revision.

## Diff plan

`helmr-host` derives the actor from a server-side `Principal` authenticated per TCP connection
from environment-provided tokens (`HELMR_HOST_HUMAN_TOKEN`, `HELMR_HOST_BOT_TOKENS`; CLI token
flags removed); it generates no tokens and never logs/persists them. `helmr-main` generates
CSPRNG tokens (Windows `BCryptGenRandom`, Unix `/dev/urandom`), passes them to host and shim
via scrubbed environment variables instead of command-line arguments, and `helmr-t3shim`
authenticates its host socket from `HELMR_HOST_TOKEN`. The shim now enforces its own auth
boundary: `/oauth/token` validates the launcher credential constant-time, `/api/auth/websocket-ticket`
requires `Authorization: Bearer <token>` and issues a one-time CSPRNG ticket, and `/ws` requires
a valid unconsumed `wsTicket`. `git_permissions.rs` maps `branch`/`stage`/`unstage`/`init` to
grantable scopes; `git_gate` resolves the actual execution repository through
`workspace_cwd` + `repo_root` and uses that canonical path for approval matching and audit;
`create_thread` worktree creation is gated with `repo.branch`; the shim treats
`git_permission_denied`/`denied`/non-`ok` vcs replies as failures; host TCP auth is
constant-time and rate-limited; and the test-only `dispatch` wrapper is `#[cfg(test)]`.

## Connection identity and policy

Host connections start as `Principal::Anonymous` (audit actor `anonymous`). A client may send
one `{"type":"authenticate","token":"…"}` frame; the host resolves the token server-side
(constant-time) into:

- `Human` (`local-owner`) — only the connection presenting `HELMR_HOST_HUMAN_TOKEN`.
- `Bot(actor)` — only the connection presenting a matching entry in
  `HELMR_HOST_BOT_TOKENS` (`actor=token,actor=token`).
- Anything else stays `Anonymous`; request JSON `actor` fields are never read. A connection
  cannot re-authenticate or upgrade after its first successful authentication. Failed
  authentication attempts are rate-limited to 10 per 60-second window; after that even a
  correct token is rejected until the window resets.

Local launcher/shim path: `helmr-main` generates a fresh CSPRNG human token per launch and
passes it as env `HELMR_HOST_HUMAN_TOKEN` to `helmr-host` and env `HELMR_HOST_TOKEN` to
`helmr-t3shim` (and generates the shim adapter token similarly, passed as `HELMR_T3_TOKEN`).
The shim sends the host `authenticate` frame after hello. The shim's WebSocket/HTTP surface is
not blanket-Human: `/oauth/token` requires the adapter credential (`subject_token`),
`/api/auth/websocket-ticket` requires `Authorization: Bearer <adapter token>` and returns a
single-use 64-hex CSPRNG ticket valid 60 s, and `/ws` rejects missing/unknown/reused tickets
with HTTP 401 before upgrading.

| Connection principal | Scope | Default | Rule |
| --- | --- | --- | --- |
| any (Human/Bot/Anonymous) | `repo.read` | allow | status/diff/log/file contents/refs; bot/anonymous reads audited |
| `Human` | read | allow | unchanged local UI behavior; reads not audited |
| `Human` | write (`repo.commit`, `repo.push`, `repo.commit+push`, `repo.branch+commit`, `repo.stage`, `repo.unstage`, `repo.init`, `repo.branch`) | allow | explicit local human action; audited with `approval: "human-direct"` |
| `Bot(actor)` | write | deny | requires `approvalId` for a one-time human grant; honest `approval_required` refusal, no git mutation |
| `Bot(actor)` with `approvalId` | write | deny unless valid | grant must exist, be unconsumed, unexpired (10 min), and match actor + actual canonical execution repo + exact scope; consumed under the state lock before execution |
| `Anonymous` or missing identity | write | deny | no approval can match `anonymous`; `approval_required`, no mutation |
| `Human` only | `git_approval_grant` | allow | issues `git-appr-N` bound to grantee bot actor + canonical repo + action scope; bot/anonymous always `approval_requires_human`, even with `"actor":"local-owner"` in the payload |

Grantable actions map to scopes: `branch` → `repo.branch`, `commit` → `repo.commit`,
`commit` + `featureBranch` → `repo.branch+commit`, `commit_push` → `repo.commit+push`,
`commit_push` + `featureBranch` → `repo.branch+commit+push`, `push` → `repo.push`,
`stage` → `repo.stage`, `unstage` → `repo.unstage`, `init` → `repo.init`.

Repository binding: the gate resolves the actual working directory with
`git_support::workspace_cwd` and the actual repository with `git_support::repo_root` before
authorization. The canonical actual repo path is what approvals must match and what audit
records. A root-repo approval therefore cannot commit a nested repository selected through
`cwd` (including requests carrying a `threadId` whose workspace root is the outer repo); the
nested request is denied with `approval_mismatch` and no mutation. `create_thread` with
`workspaceStrategy.type = "worktree"` creates a Git branch, so it is gated under
`repo.branch`: anonymous/bot callers are denied `approval_required` without a matching
one-time approval; human connections and approved bots may create the worktree.

Shim error surfacing: `Host::call` converts `type: "error"`, `type: "git_permission_denied"`,
and any `denied: true` reply into an error (message prefixed with `reason` when present). The
shim's `vcs.stage`/`vcs.unstage`/`vcs.init` handler succeeds only on `ok: true`; refusals
return an RPC Failure carrying `failure`, `operation`, and `message`.

Audit entry fields (one JSON object per line in `<state>/git-audit.jsonl`): `at`, `actor`,
`action`, `repo`, `approval` (`null`, approval id, or `human-direct`), `result` (`allowed`,
`denied`, `granted`, `ok`, `error`), optional `reason`.

Persistence rules: the full load → check → consume → save → audit cycle runs under a
process-wide mutex and an exclusive OS file lock (`std::fs::File::try_lock` on
`<state>/git-approvals.lock`; 5 s wait then fail closed). State is written to a unique temp
file (`git-approvals.json.<pid>.<counter>.tmp`) with `sync_all` then renamed. `load_state`,
`save_state`, and `append_audit_locked` return `Result`; failures deny the action
(`state_unavailable` or `audit_unavailable`) and never execute git. A consumed approval is
saved before the audit write; if the audit write then fails, the action is denied and the
approval stays consumed (fail closed). If audit fails during `grant`, the just-created
approval is rolled back. `finish` appends the post-action `ok`/`error` audit entry and
surfaces failure as `auditError` on the response.

## Case results

Test command (GNU toolchain used because this workstation has no MSVC `link.exe`; the
`link.exe` on PATH is Git's, so the default msvc target cannot link — pre-existing
environment issue, not a repo defect):

```
cd apps/desktop-rune
CARGO_TARGET_DIR=.../helmr-dori-bot-permissions/target cargo +1.99.1-x86_64-pc-windows-gnu test -p helmr-host
```

### Pre-fix failure evidence (first PoC at `1432a92`)

`cargo +1.99.1-x86_64-pc-windows-gnu test -p helmr-host git_permissions_tests -- --nocapture`
on the first PoC before wiring the gate → `0 passed; 5 failed`:

```
poc_case_a ... FAILED: missing read audit entry: []
poc_case_b ... panicked: {"ok":true,"commitSha":"049782d65d53bf2391f298e4d0e5ff7001ced37c",...,"message":"should not happen","id":10}
poc_case_c ... panicked: {"type":"error","message":"unknown request type: git_approval_grant","id":20}
poc_case_d ... panicked: {"ok":true,"commitSha":"c19baf6674733e292b22898eacc0c4944302aa59",...,"message":"unapproved","id":31}
poc_default_policy_is_read_only_for_bot ... panicked: ... left Null right "approval_required"
```

First review reproduction at `1432a92`: actor spoof got `ok:true`; 24 concurrent requests with
one approval got `OK_COUNT 17`. Second review reproduction at `b5fcd42`: unauthenticated shim
`/ws` upgraded 101 and committed through the shim; anonymous worktree created a branch;
root approval committed a nested repo; stage/unstage/init had no grant path; shim reported
denials as success; token was `helmr-host-{pid}-{ms}` on argv; non-test build warned about
`dispatch`.

### Current verification (this tree)

`cargo +1.99.1-x86_64-pc-windows-gnu test -p helmr-host` → `test result: ok. 188 passed;
0 failed; 0 ignored` (16 git-permission tests + 172 existing).

16 git-permission tests:

```
poc_case_a_read_only_git_allowed_under_read_scope
poc_case_b_write_denied_without_human_approval_and_no_mutation
poc_case_c_one_time_approval_allows_exact_action_once_then_consumed
poc_case_d_audit_log_records_actor_action_approval_result
poc_default_policy_is_read_only_for_bot
poc_spoofed_actor_field_and_anonymous_connection_are_denied
poc_expired_approval_is_denied
poc_actor_and_repo_mismatch_are_denied_without_consuming_approval
poc_invalid_grantee_and_unsupported_action_are_denied
poc_concurrent_replay_allows_exactly_one_action
poc_unwritable_state_and_audit_fail_closed
poc_tcp_connection_authentication_controls_principal
poc_worktree_creation_requires_human_or_one_time_branch_approval
poc_nested_repo_cannot_use_root_repo_approval
poc_stage_unstage_init_denied_then_approved_once
poc_auth_failures_are_rate_limited
```

Other suites: `helmr-t3shim` → `50 passed; 0 failed` (includes
`permission_denied_replies_surface_as_failures_for_stage_unstage_init` and
`unauthenticated_websocket_cannot_reach_host_and_valid_ticket_upgrades`); `t3-helmr` →
`6 passed; 0 failed`. `rustfmt --check` clean on all changed files. Clippy reports no
warnings in `git_permissions.rs` / `git_permissions_tests.rs`; `cargo build -p helmr-host -p
helmr-t3shim` finishes without the dead-code `dispatch` warning.

Case status:

- (a) **PASS** — `git_status` / `git_diff_preview` / `git_branch_commits` allowed for a
  `dori-bot` connection under `repo.read`; HEAD unchanged; read audited.
- (b) **PASS** — unapproved `git_run_action` commit/branch/stage/etc. denied with honest
  `approval_required` and no mutation; unapproved worktree branch creation denied with no
  branch created; spoofed `actor` and anonymous callers denied; nested-repo attempt with a
  root approval denied `approval_mismatch`.
- (c) **PASS** — human-only grant issues one-time `git-appr-N`; approved commit/stage/branch
  succeed once; replay returns `approval_consumed` with no mutation; wrong action, actor,
  repo, expired grants denied without consuming; 8-thread concurrent replay yields exactly
  1 success + 7 `approval_consumed`; bot/anonymous self-grant refused.
- (d) **PASS** — audit records actor/action/repo/approval/result/reason for read, denial,
  human grant, approved execution, consumed replay, nested-repo denial, and worktree branch
  approval.
- Default policy: **PASS (read-only)** — fresh isolated state has no approvals; bot read
  allowed, bot write denied.
- Fail closed: **PASS** — blocked state path, corrupt approvals JSON, and unwritable audit
  path return `state_unavailable` / `audit_unavailable` with no mutation; grant rolls back on
  audit failure.
- Shim auth: **PASS** — bogus launcher credential rejected 401; missing bearer ticket 401;
  missing/bogus/reused `wsTicket` 401 without upgrading; valid one-time ticket upgrades 101;
  unauthenticated WS never reaches host.
- Host auth hardening: **PASS** — human/bot tokens CSPRNG-generated and passed by env only;
  constant-time comparison; 10 failed attempts in 60 s block even the correct token; tokens
  absent from logs, host output, and all persisted state files.

### End-to-end real `helmr-host` + `helmr-t3shim` flow (isolated repo/state, env tokens)

Spawned the built `helmr-host.exe` with `--fixture --no-seed-thread --cwd <scratch>/repo
--state-dir <scratch>/state --dori-home <scratch>/dori-home --addr 127.0.0.1:0` and env
`HELMR_HOST_HUMAN_TOKEN` / `HELMR_HOST_BOT_TOKENS`, plus `helmr-t3shim.exe --host-addr <host>
--addr 127.0.0.1:0` with env `HELMR_T3_TOKEN` / `HELMR_HOST_TOKEN`. Result: **32 PASS, 0 FAIL,
exit 0**, including:

```
PASS anonymous spoof actor commit denied, no mutation
PASS bot token authenticates as dori-bot
PASS bot connection cannot upgrade to human
PASS a read git_status / git_diff_preview / git log allowed under repo.read
PASS bot spoof actor commit denied, no mutation
PASS bot self-grant denied
PASS human token authenticates as local-owner
PASS c human one-time grant issued
PASS nested repo via threadId denied, no mutation
PASS nested repo retry still denied
PASS c approved exact action succeeds once
PASS c approval consumed after one use
PASS stage denied without approval
PASS stage approved once
PASS anonymous worktree branch creation denied
PASS approved bot worktree branch creation succeeds
PASS concurrent replay allows exactly one success :: {"okCount":1,"deniedConsumed":7,...}
PASS d audit records actor/action/approval/result for full flow :: {"entries":34,...,"hasNestedDenied":true}
PASS shim /ws without ticket rejected (401)
PASS shim /oauth/token rejects bad credential
PASS shim /oauth/token accepts launcher credential
PASS shim websocket-ticket requires bearer
PASS shim websocket-ticket issued for bearer
PASS shim /ws bogus ticket rejected
PASS shim /ws valid one-time ticket upgrades (101)
PASS shim websocket ticket is one-time
PASS shim auth probes caused no repository mutation
PASS connection tokens never persist or appear in logs
```

Isolated paths: `C:\Users\USER\.cache\dori-scratch\helmr-dori-bot-permissions\e2e3-*`
(repo, nested repo, state, dori-home). No live `~/.dori` was read or written; scratch
artifacts are deleted before READY.

## Limits and notes

- Only the host RPC git surface and thread worktree branch creation are gated; terminals or
  direct `git` CLI invocations inside a workspace are not covered (full permission system
  deferred).
- Tokens are passed through child process environment variables; same-user local processes
  with process-inspection rights could still inspect environment/command lines of their own
  processes (argv no longer carries tokens; CSPRNG entropy is 256 bits; host auth is
  constant-time and rate-limited). This is a PoC capability boundary for the localhost TCP
  surface, not OS-level isolation.
- Bot token provisioning to the Dori bot is not wired yet; the record is silent on how a
  future Dori/broker obtains `HELMR_HOST_BOT_TOKENS` entries. Approval scope is derived from
  the action (`commit`, `commit_push`, `push`, `stage`, `unstage`, `init`, `branch`, plus
  `featureBranch` variants); it is not bound to a file list or commit message. TTL is 10
  minutes; approvals are consumed before execution (failed approved actions still consume).
- There is no approval UI beyond the `git_approval_grant` RPC; the record is silent on any
  product approval surface for this scope.
- Audit is append-only JSONL in host state; it is not signed or tamper-evident.
- `helmr-t3shim`'s WebSocket ticket flow mirrors the real T3 backend (`/oauth/token` →
  `/api/auth/websocket-ticket` → `/ws?wsTicket=...`). Other shim HTTP/WS endpoints outside
  this flow were left as they were; only `/ws` and its credential/ticket endpoints are
  gated in this PoC.
- `git_branch_commits` is a read action grouped with the git write arm in dispatch (gated as
  `repo.read`); `git_stage`, `git_unstage`, `git_init` are gated as writes and are now
  grantable actions.
- Environment note: default `cargo` (msvc) fails to link here because Git's `link.exe`
  shadows the missing MSVC linker; verification used the installed
  `1.99.1-x86_64-pc-windows-gnu` toolchain.
- No base defects were observed in the touched paths.
