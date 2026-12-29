# HelmR Dori bot — Goat2-style git permission PoC report

Scope: Minimal PoC request (2026-12-27) — cases a–d only, isolated test repo + isolated
HelmR state, no live `~/.dori`. Base: HelmR main `30cf8d2` (PR #10 helmr-glab), lane branch
`lane/helmr-dori-bot-permissions`. r1–r5 (full permission system) remain deferred follow-up.

Review rounds:

- PR #11 gate at `1432a92` (BLOCK, 2 HIGH + 2 MEDIUM): caller-asserted actor, non-atomic
  approval consumption, fail-open state/audit, missing binding/concurrency tests — fixed in
  `b5fcd42`.
- PR #11 second gate at `b5fcd42` (BLOCK, 3 HIGH + 3 MEDIUM + 1 LOW): unauthenticated shim
  `/ws`, un-gated worktree creation, nested-repo approval binding, non-grantable
  stage/unstage/init, shim denial handling, weak argv token, dead-code warning — fixed in
  `b0c284a`.
- PR #11 third gate at `b0c284a` (BLOCK, 1 HIGH + 4 MEDIUM + 1 LOW, receipt
  `C:/Users/USER/.dori/receipts/asdfqwerzxcc__Helmr_11@b0c284ad87957a55a43565102b7deaf1155171a1.review.txt`):
  host human token inherited by spawned children, grant repo key mismatch for non-repo-root
  workspaces, un-gated worktree cleanup on `delete_thread`/`project_delete`, broken
  `HELMR_HOST_ADDR` attach and silent shim auth failure, fixed default shim adapter token,
  and ignored RNG failure — fixed in `e5464d1`.
- PR #11 fourth gate at `e5464d1` (BLOCK, 2 HIGH + 3 MEDIUM, receipt
  `C:/Users/USER/.dori/receipts/asdfqwerzxcc__Helmr_11@e5464d1bfaa224795db94776a89193c8141cebfb.review.txt`):
  host broadcasts could interleave with the shim auth reply, `HELMR_T3_TOKEN` leaked into
  the host/child environment, `workspace_error` operations were audited as `ok`, shim Git
  RPCs dropped `approvalId` and had no approval-grant route, and worktree cleanup was not
  audited — fixed in `5e60971`.
- PR #11 fifth gate at `5e60971` (BLOCK, 2 MEDIUM + 4 LOW, receipt
  `C:/Users/USER/.dori/receipts/asdfqwerzxcc__Helmr_11@5e6097168484e17afc896d16e818f683ca48b76d.review.txt`):
  `workspace_write_file` was an un-gated file mutator, host auth rate limiting was global
  and could lock out the owner, grant rollback failure was swallowed, `T3_TOKEN`/`T3_URL`
  were not scrubbed, token-validation/re-auth paths lacked tests, and the e2e claim was
  unreproducible — fixed in `95710d4`.
- PR #11 sixth gate at `95710d4` (BLOCK, 1 MEDIUM + 4 LOW, receipt
  `C:/Users/USER/.dori/receipts/asdfqwerzxcc__Helmr_11@95710d455fcb3993fac986bb694080dedd520474.review.txt`):
  Unix approval repo key was lossy/non-injective, read audits could disagree with the
  repository actually read, residual token env vars were inherited, shim could run without a
  host token, and `shutdown` was un-gated/omitted from limits — fixed in `f3a1fcf`.
- PR #11 seventh gate at `f3a1fcf` (BLOCK, 1 HIGH + 2 MEDIUM + 2 LOW, receipt
  `C:/Users/USER/.dori/receipts/asdfqwerzxcc__Helmr_11@f3a1fcf48c782430f80d4f5ebf85005802c44b9f.review.txt`):
  caller refs reached git read commands as options (`--output`), `git_init` bound the enclosing
  repo instead of the initialized directory, `HELMR_*` tokens stayed in app/SSH/WSL helper env,
  `--help` failed without tokens, and report/PR evidence was inconsistent — fixed in this
  revision.

## Diff plan

Seventh-round changes: every caller-supplied git ref (`commitSha`, `baseRef`, `headRef`) is
rejected when option-like/whitespace/control and resolved strictly with `rev-parse --verify
--quiet --end-of-options <ref>^{commit}` before use in log/diff/show/merge-base; `git_init`
(and its `init` grant) binds/audits `canonical_repo(cwd)` instead of the enclosing repo;
`helmr-main` scrubs HELMR token vars from the launcher env after passing them, and
`backend::paths::clean_env` strips `HELMR_` along with `T3*` for SSH/WSL helpers; host and
shim handle `-h`/`--help` before token env validation; report claims corrected.

Sixth-round changes retained:

Sixth-round changes: `canonical_repo` is lossless on Unix (`unix:` + hex `OsStr` bytes) and
normalizes separators only on Windows; read RPCs use the resolved `workspace_cwd` from
`GitGate` so authorization, audit, and read target the same repo; `HELMR_HOST_TOKEN`,
`T3_TOKEN`, and `T3_URL` join the host/child scrubs and launcher spawn helpers remove
unrelated tokens from host/shim children; `helmr-t3shim` requires `HELMR_HOST_TOKEN` at
startup and always authenticates; `shutdown` is human-only.

Fifth-round changes retained:

Fifth-round changes: `workspace_write_file` is gated under `file.write` (grant action
`file_write`) with denial/approval/human audit like the git gate; authentication failure
rate-limiting moved from host-wide state to each connection so a bad peer cannot lock out
the owner; grant audit-failure rollback now surfaces `rollback_failed` if the rollback save
fails and has success/failure tests; `T3_TOKEN` and `T3_URL` are scrubbed from the host and
child env; bot-token parsing and already-authenticated rejection have tests; and the e2e
driver is committed at `apps/desktop-rune/crates/helmr-host/scripts/poc_git_permissions_e2e.mjs`.

Fourth-round changes retained:

Fourth-round changes: the shim now authenticates by sending a normal `host.call`
`authenticate` request after its host reader thread is running, so interleaved host events
are dispatched instead of being mistaken for the auth reply; `HELMR_T3_TOKEN` is removed by
`helmr-main` from the host spawn env and scrubbed by the host (`scrub_host_token_env` plus
both OmO child scrub lists); `finish_result` treats `workspace_error`, `failure`, and
`error` responses as audited `error`; shim `vcs.stage`/`vcs.unstage`/`vcs.init` and
`git.runStackedAction` forward `approvalId` and a `git_approval_grant`/`git.approvalGrant`
route forwards grants; worktree cleanup denials and human cleanups append
`repo.worktree.remove` audit entries.

Third-round changes retained: `helmr-host` scrubs `HELMR_HOST_HUMAN_TOKEN` and `HELMR_HOST_BOT_TOKENS` from
its process environment in `main` immediately after parsing `Options` (and removes them on
OmO child commands) so no spawned child inherits host credentials; `git_approval_grant`
computes its repository key through `workspace_cwd` + `repo_root` exactly like `git_gate`
(clear `invalid_cwd` error otherwise); `delete_thread`/`project_delete` reject worktree
cleanup for non-human principals; `helmr-main` requires an explicit `HELMR_HOST_TOKEN` when
`HELMR_HOST_ADDR` attaches to an existing host, generates CSPRNG tokens with fallible RNG
handling; `helmr-t3shim` requires `--token` or `HELMR_T3_TOKEN` (no constant fallback),
verifies the host `authenticated` reply and exits on rejection, and makes ticket RNG failure
fail closed with HTTP 500. Earlier-round behavior (per-connection principals, atomic
one-time approvals, audit, shim ticket auth, worktree branch gating, nested-repo binding,
grantable stage/unstage/init, shim denial surfacing) is retained.

## Connection identity and policy

Host connections start as `Principal::Anonymous` (audit actor `anonymous`). A client may send
one `{"type":"authenticate","token":"…"}` frame; the host resolves the token server-side
(constant-time) into:

- `Human` (`local-owner`) — only the connection presenting `HELMR_HOST_HUMAN_TOKEN`.
- `Bot(actor)` — only the connection presenting a matching entry in
  `HELMR_HOST_BOT_TOKENS` (`actor=token,actor=token`).
- Anything else stays `Anonymous`; request JSON `actor` fields are never read. A connection
  cannot re-authenticate or upgrade after its first successful authentication. Failed
  authentication attempts are rate-limited per connection (10 per 60-second window) so a
  bad peer cannot lock out the owner or shim on other connections.

The host reads the token env vars into `Options` and removes `HELMR_HOST_HUMAN_TOKEN`,
`HELMR_HOST_BOT_TOKENS`, `HELMR_HOST_TOKEN`, `HELMR_T3_TOKEN`, `T3_TOKEN`, and `T3_URL` from its
own environment before spawning any
child (OmO, Dori CLI, git, gh/glab, remote status) so agent/CLI children cannot inherit the
human, bot, or shim adapter credentials. `helmr-main` also removes unrelated tokens from child spawns (`HELMR_HOST_TOKEN`,
`HELMR_T3_TOKEN`, `T3_TOKEN`, `T3_URL` from the host; `HELMR_HOST_HUMAN_TOKEN`,
`HELMR_HOST_BOT_TOKENS`, `T3_TOKEN`, `T3_URL` from the shim). Tokens are never persisted in state or written to logs,
audit, or responses.

Local launcher/shim path: `helmr-main` generates fresh CSPRNG human and adapter tokens per
launch (fallible RNG: `BCryptGenRandom` status checked on Windows, `/dev/urandom`
`read_exact` checked on Unix; all-zero output rejected), passes them only via env
(`HELMR_HOST_HUMAN_TOKEN` to host, `HELMR_HOST_TOKEN` and `HELMR_T3_TOKEN` to shim). Attaching
with `HELMR_HOST_ADDR` requires an explicit `HELMR_HOST_TOKEN` and fails fast otherwise. The
shim sends the host `authenticate` frame after hello, reads and verifies the
`authenticated` reply (`ok: true`), and exits with an honest error if the host rejects the
token. The shim refuses to start without `--token`/`HELMR_T3_TOKEN` (no default credential) and
without `HELMR_HOST_TOKEN`, failing clearly at startup rather than serving unauthenticated.
`/oauth/token` validates the adapter credential constant-time, `/api/auth/websocket-ticket`
requires `Authorization: Bearer <adapter token>` and issues a one-time 64-hex CSPRNG ticket
valid 60 s (HTTP 500 on RNG failure, no ticket), and `/ws` rejects missing/unknown/reused
tickets with HTTP 401 before upgrading. The shim represents the authenticated local human
app adapter: all requests it forwards to the host are `Principal::Human`. Bots (Dori) must
connect directly to the host TCP API with a bot token; the shim forwards optional
`approvalId` values on Git RPCs and exposes `git.approvalGrant`/`git_approval_grant`, but
does not implement per-client bot principals.

| Connection principal | Scope | Default | Rule |
| --- | --- | --- | --- |
| `Human` | read | allow | status/diff/log/file contents/refs; unchanged local UI behavior; reads not audited |
| `Bot(actor)` | `repo.read` (read-only allowlist) | partial | `git_status`, `git_list_refs`, `git_branch_commits` allowed and audited; `git_file_contents` and `git_diff_preview` denied `human_required` |
| `Anonymous` or missing identity | read | deny | only `ping` allowed; all other reads fail closed with `human_required` |
| `Bot(actor)` | thread/agent data | deny | `list_threads`, `open_thread`, `hello`, and agent-message RPCs fail `human_required`; host broadcasts go only to authenticated Human clients |
| `Human` | write (`repo.commit`, `repo.push`, `repo.commit+push`, `repo.branch+commit`, `repo.stage`, `repo.unstage`, `repo.init`, `repo.branch`) | allow | explicit local human action; audited with `approval: "human-direct"` |
| `Bot(actor)` | write | deny | requires `approvalId` for a one-time human grant; honest `approval_required` refusal, no git mutation |
| `Bot(actor)` with `approvalId` | write | deny unless valid | grant must exist, be unconsumed, unexpired (10 min), and match actor + actual canonical execution repo + exact scope; consumed under the state lock before execution |
| `Anonymous` or missing identity | write | deny | principal gate returns `human_required` before git policy; no mutation |
| `Human` only | `git_approval_grant` | allow | issues `git-appr-N` bound to grantee bot actor + canonical repo + action scope; bot refused `approval_requires_human`, anonymous refused `human_required` |
| `Human` or approved `Bot` (`file_write` scope `file.write`) | `workspace_write_file` | deny for Bot/Anonymous | file writes in the workspace require a human connection or a one-time `file_write` grant; denials and writes audited as `file.write` |
| `Human` only | `shutdown` | deny for Bot/Anonymous | returns an error (`shutdown requires the local human owner`); host stays alive |
| `Human` only | worktree removal (`delete_thread` / `project_delete` when any target thread has a worktree) | deny for Bot/Anonymous | returns `human_required` and appends a denied `repo.worktree.remove` audit entry; human deletion cleans the worktree as before |

Grantable actions map to scopes: `branch` → `repo.branch`, `commit` → `repo.commit`,
`commit` + `featureBranch` → `repo.branch+commit`, `commit_push` → `repo.commit+push`,
`commit_push` + `featureBranch` → `repo.branch+commit+push`, `push` → `repo.push`,
`stage` → `repo.stage`, `unstage` → `repo.unstage`, `init` → `repo.init`, `file_write` →
`file.write`.

Repository binding: both `git_gate` and `git_approval_grant` resolve the actual working
directory with `git_support::workspace_cwd` and the actual repository with
`git_support::repo_root`; the canonical actual repo path is what approvals match and what
audit records. A root-repo approval cannot commit a nested repository, and a grant can
target a nested repo via `threadId` + `cwd` or a subdirectory workspace root; a
subdirectory workspace's grant binds the outer repository that execution uses. Invalid grant
`cwd` returns a clear `invalid_cwd` error.

`create_thread` worktree creation is gated under `repo.branch` (anonymous/bot denied without a
matching one-time approval; human and approved bots succeed). For non-human callers,
`create_thread` with an existing `threadId` is denied `human_required` (no thread detail), and
`runtimeMode: "full-access"` is denied `human_required`. `delete_thread` and `project_delete`
are denied for non-human principals; when a target thread has a worktree the gate appends a
`repo.worktree.remove` audit entry with `result: "denied"` and `reason: "human_required"`, and
human cleanup appends the `ok`/`clean` audit entry as before.
`finish_result` records `error` for `workspace_error`, `failure`, or `error` responses so
failed stage/init/file-read operations are not audited as `ok`.

Shim error surfacing: `Host::call` converts `type: "error"`, `type: "git_permission_denied"`,
and any `denied: true` reply into an error string (prefixed `reason: message` when a reason
is present). The shim's `vcs.stage`/`vcs.unstage`/`vcs.init` handler succeeds only on `ok:
true`; converted denials return an RPC Failure whose error carries that message (structured
`failure`/`operation`/`message` fields are returned for non-converted `Ok(reply)` refusals).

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
approval is rolled back; if that rollback save also fails, the RPC returns
`rollback_failed` with the approval id and a warning not to use it instead of claiming the
approval was not granted. `finish` appends the post-action `ok`/`error` audit entry and
surfaces failure as `auditError` on the response.

## Case results

Test command (GNU toolchain used because this workstation has no MSVC `link.exe`; the
`link.exe` on PATH is Git's, so the default msvc target cannot link — pre-existing
environment issue, not a repo defect):

```
cd apps/desktop-rune
CARGO_TARGET_DIR=.../helmr-dori-bot-permissions/target cargo +1.99.1-x86_64-pc-windows-gnu test -p helmr-host
```

### Historical pre-fix evidence

- First PoC at `1432a92`: `git_permissions_tests` → `0 passed; 5 failed` (unapproved bot
  commit actually created a commit; read audit missing; grant RPC absent).
- First review probe at `1432a92`: actor spoof got `ok:true`; 24 concurrent requests with one
  approval produced `OK_COUNT 17`.
- Second review probe at `b5fcd42`: unauthenticated shim `/ws` upgraded 101 and committed;
  anonymous worktree created a branch; root approval committed a nested repo; shim reported
  denials as success; token was predictable on argv; non-test build warned `dispatch`.
- Third review probe at `b0c284a`: child process inherited `HELMR_HOST_HUMAN_TOKEN`;
  subdirectory-workspace grant/execute repo keys differed; Bot/Anonymous could delete a clean
  worktree via `delete_thread`; `HELMR_HOST_ADDR` attach used a fresh token and shim ignored
  auth failure; shim accepted default `helmr-token`; ignored RNG errors could yield an
  all-zero token.

### Current verification (this tree)

`cargo +1.99.1-x86_64-pc-windows-gnu test -p helmr-host` → `test result: ok. 203 passed;
0 failed; 0 ignored` (26 git-permission tests including one Unix-only canonical-path test not
run on Windows, rollback unit tests, host env-scrub and bot-token validation tests, and
existing suite).

New in this round:

```
poc_option_like_git_refs_are_rejected_and_cannot_write_files
poc_git_init_binds_directory_being_initialized
help_args_are_recognized_before_env_validation
launcher_env_scrubs_helmr_tokens
clean_env_removes_helmr_and_t3_variables
```

Retained sixth-round tests: `poc_read_audit_matches_repository_actually_read`,
`poc_shutdown_requires_human_principal`, `poc_canonical_repo_is_lossless_on_unix
(#[cfg(unix)]; not run on this Windows workstation)`, `spawn_env_scrubs_unrelated_tokens`.
Shim tests also assert `--help` arg recognition, missing-host-token rejection, and parse
success with valid env.

Retained fifth-round tests: `poc_workspace_write_file_requires_human_or_approval`,
`rollback_grant_success_removes_persisted_approval`, `rollback_grant_failure_is_surfaced`,
`bot_token_parsing_rejects_empty_human_and_anonymous_actors`. The env-scrub test now also
asserts `HELMR_HOST_TOKEN` and the shim host-token requirement is covered in
`shim_requires_adapter_token_and_verifies_host_auth_reply`.

Extended tests: `poc_auth_failures_are_rate_limited` now proves a bad peer on one
connection does not lock out a valid owner on a new connection;
`poc_tcp_connection_authentication_controls_principal` asserts a second `authenticate` on
an authenticated connection is rejected; the host env-scrub test now covers `T3_TOKEN` and
`T3_URL` as well as `HELMR_*`.

Retained from earlier rounds: `host_credentials_are_removed_from_process_env_before_children_spawn`
(now also asserts `HELMR_T3_TOKEN` absent), `poc_grant_binds_same_repo_for_subdirectory_workspace`,
`poc_grant_can_target_nested_repo_via_thread_and_cwd`, `poc_worktree_removal_requires_human_principal`,
`shim_requires_adapter_token_and_verifies_host_auth_reply`, `attach_requires_an_explicit_host_token`,
`rng_failure_is_an_error_not_a_zero_token`.

Suites: `helmr-t3shim` → `53 passed; 0 failed`; `t3-helmr` → `10 passed; 0 failed`;
`t3-backend paths::tests` → `2 passed; 0 failed`.

`rustfmt --check` clean on all changed files; clippy has no warnings in
`git_permissions.rs`/`git_permissions_tests.rs`; `cargo build -p helmr-host -p helmr-t3shim`
finishes without warnings (no dead-code `dispatch`).

Case status:

- (a) **PASS** — bot read-only allowlist (`git_status`/`git_list_refs`/`git_branch_commits`) allowed and audited; `git_file_contents`/`git_diff_preview`, thread history and broadcasts denied for bots/anonymous; HEAD unchanged.
- (b) **PASS** — bot unapproved commit/branch/stage/init denied `approval_required`; spoofed
  and anonymous writes denied `human_required` with no mutation; unapproved worktree branch
  creation denied;
  nested-repo commit under root approval denied `approval_mismatch`; worktree deletion by
  Bot/Anonymous denied `human_required` and audited.
- (c) **PASS** — human-only grant; approved commit/stage/branch/nested-grant/subdir-workspace
  actions succeed once; replay `approval_consumed`; wrong action/actor/repo/expired denied
  without consuming; 8-thread concurrent replay exactly 1 success + 7 consumed; bot/anon
  self-grant refused; grant and execution repo keys match for subdir and nested workspaces.
- (d) **PASS** — audit records actor/action/repo/approval/result/reason for all flows.
- Default policy: **PASS (read-only)** — fresh isolated state has no approvals.
- Fail closed: **PASS** — state/audit failures and RNG failures deny/abort rather than zeroing
  or proceeding; state/audit error tests retained; RNG fail-path tests in both launcher and
  shim.
- Shim/attach: **PASS** — attach requires explicit host token; shim exits on rejected host
  token; shim refuses to start without adapter token; `/ws`/ticket/oauth auth flow passes;
  unauthenticated WS never reaches host.

### End-to-end real host + shim flow (committed driver, isolated repo/state, env tokens)

Reproducible driver: `apps/desktop-rune/crates/helmr-host/scripts/poc_git_permissions_e2e.mjs`
(takes `HELMR_HOST_BIN` / `HELMR_SHIM_BIN`, defaulting to
`apps/desktop-rune/target/debug/helmr-{host,t3shim}.exe`). Run after building both crates:

```
bun apps/desktop-rune/crates/helmr-host/scripts/poc_git_permissions_e2e.mjs
```

Latest run against the built binaries with isolated repo/state/dori-home: **12 PASS,
0 FAIL, exit 0**:

```
PASS bot/human principals authenticate
PASS workspace_write_file denied for bot, allowed for human
PASS failed stage audits as error
PASS failed read audits as error
PASS worktree cleanup denial and human cleanup audited
PASS audit records workspace_error failures and file writes
PASS real shim grant route issues approval usable by bot over direct host
PASS real shim grant route rejects invalid grantee
PASS shim /ws without ticket rejected (401)
PASS connection tokens never persist or appear in logs
PASS host --help works with malformed token env
PASS shim --help works without token env
```

Isolated paths: `$HOME/.cache/dori-scratch/helmr-dori-bot-permissions/e2e-*`; no live
`~/.dori` read or written; scratch deleted before READY. This committed driver supersedes
earlier uncommitted scratch e2e notes; PR-body numbers must be aligned to this run (the lead
updates the PR body).

## Limits and notes

- Principal gate (non-human host-TCP callers): default-deny with an explicit allowlist.
  Anonymous may `ping` only. Bots may `ping`, read-only `git_status`/`git_list_refs`/
  `git_branch_commits`, approval-gated Git and `workspace_write_file` actions, and
  `create_thread` (new safe-mode threads only). `list_threads`/`open_thread`/`hello`,
  `git_file_contents`/`git_diff_preview`, terminal/agent/send/decide/queue/attachment/device/
  inbound/dori RPCs, thread/project metadata mutations and `shutdown` require Human; host
  broadcasts are delivered only to authenticated Human clients. Git/file actions retain the
  audit entries on denial, success, and workspace_error failures described above. Terminals
  and direct `git` CLI invocations inside a workspace are not gated (full permission system
  deferred).
- Tokens are delivered to host/shim children through environment variables and scrubbed from
  the host before it spawns any child. Tokens are not on argv, not persisted, and not logged;
  same-user processes with process-memory inspection could still read env before the scrub.
  Host auth is constant-time and rate-limited.
- Bot token provisioning to the Dori bot is not wired; the record is silent on how a future
  Dori/broker obtains `HELMR_HOST_BOT_TOKENS`. Approval scope is derived from the action and
  not bound to a file list or commit message; TTL 10 minutes; approved actions consume the
  approval before execution (failed approved actions still consume).
- No approval UI beyond `git_approval_grant`; the record is silent on a product approval
  surface. Audit is append-only JSONL and not signed/tamper-evident.
- Shim auth mirrors the real T3 backend (`/oauth/token` → `/api/auth/websocket-ticket` →
  `/ws?wsTicket=...`); only `/ws` and its credential/ticket endpoints are gated. Other shim
  HTTP endpoints are unchanged. Shim requires an adapter token via `--token` or
  `HELMR_T3_TOKEN` and requires `HELMR_HOST_TOKEN`; there is no default credential and no
  silent unauthenticated shim mode. The shim is the local human app adapter:
  every forwarded request is `Principal::Human`, so bot traffic must use direct host TCP with
  a bot token; shim approval forwarding/grant route is present, but per-client bot principals
  through the shim are intentionally out of Minimal PoC scope.
- Unix-only canonical-path collision test (`poc_canonical_repo_is_lossless_on_unix`) was
  compiled out on this Windows workstation; Unix runtime behavior is code-reviewed and
  covered by that `#[cfg(unix)]` test, not executed here.
- Environment note: default `cargo` (msvc) fails to link here because Git's `link.exe`
  shadows the missing MSVC linker; verification used the installed
  `1.99.1-x86_64-pc-windows-gnu` toolchain.
- Pre-existing gap fixed in this PoC: `git_support` previously forwarded caller refs to git
  read commands without option/ref validation; this is now validated and covered by the
  option-injection regression test. No other base defects were observed in the touched paths.
