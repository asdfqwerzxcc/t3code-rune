# HelmR Dori bot — Goat2-style git permission PoC report

Scope: Minimal PoC request (2026-12-27) — cases a–d only, isolated test repo + isolated
HelmR state, no live `~/.dori`. Base: HelmR main `30cf8d2` (PR #10 helmr-glab), lane branch
`lane/helmr-dori-bot-permissions`. r1–r5 (full permission system) remain deferred follow-up.

Review round: PR #11 gate at `1432a92` (BLOCK, 2 HIGH + 2 MEDIUM, receipt
`C:/Users/USER/.dori/receipts/asdfqwerzxcc__Helmr_11@1432a926cea5061c82048801ca44b4cc7ccffa7d.review.txt`)
found caller-asserted actor identity, non-atomic approval consumption, fail-open
persistence/audit errors, and missing binding/concurrency tests. This revision fixes all four
within the Minimal PoC scope.

## Diff plan

`git_permissions.rs` now derives the actor from a server-side `Principal` (Human / Bot(actor) /
Anonymous) authenticated per TCP connection by the host (`--human-token` plus repeatable
`--bot-token <actor>=<token>`); request JSON `actor` is ignored, anonymous/missing identity
denies writes and grants, and `helmr-main` generates the per-launch human token and passes it
to both host (`--human-token`) and shim (`--host-token`, sent as a post-hello `authenticate`
frame). The approval state cycle is serialized by a process-wide mutex plus an OS file lock
(`File::try_lock` on `<state>/git-approvals.lock`), uses unique temp files with `sync_all` +
rename, and propagates state/audit errors fail-closed (`state_unavailable` /
`audit_unavailable`). `git_permissions_tests.rs` adds spoof/anonymous, expiry, actor/repo
mismatch, invalid grantee/unsupported action, 8-thread concurrent replay, unwritable
state/audit, and in-process TCP authentication tests, keeping cases a–d.

## Connection identity and policy

Connections start as `Principal::Anonymous` (audit actor `anonymous`). A client may send one
`{"type":"authenticate","token":"…"}` frame; the host resolves the token server-side into:

- `Human` (`local-owner`) — only the connection presenting `--human-token` (env
  `HELMR_HOST_HUMAN_TOKEN`). A connection cannot re-authenticate or upgrade after its first
  successful authentication.
- `Bot(actor)` — only the connection presenting a matching `--bot-token <actor>=<token>` (env
  `HELMR_HOST_BOT_TOKENS=actor=token,actor=token`).
- Anything else stays `Anonymous`; `actor` fields inside request payloads are never read.

| Connection principal | Scope | Default | Rule |
| --- | --- | --- | --- |
| any (Human/Bot/Anonymous) | `repo.read` (status/diff/log/file contents/refs) | allow | allowed; bot/anonymous reads audited |
| `Human` (`local-owner`) | read | allow | unchanged local UI behavior; reads not audited |
| `Human` (`local-owner`) | write (`repo.commit`, `repo.push`, `repo.commit+push`, `repo.branch+commit`, `repo.stage`, `repo.unstage`, `repo.init`) | allow | explicit local human action; audited with `approval: "human-direct"` |
| `Bot(actor)` | write | deny | requires `approvalId` for a one-time human grant; honest `approval_required` refusal, no git mutation |
| `Bot(actor)` with `approvalId` | write | deny unless valid | grant must exist, be unconsumed, unexpired (10 min), and match actor + canonical repo + exact scope; consumed under the state lock before execution |
| `Anonymous` or missing identity | write | deny | no approval can match `anonymous`; `approval_required`, no mutation |
| `Human` only | `git_approval_grant` | allow | issues `git-appr-N` bound to grantee bot actor + repo + action scope; bot/anonymous always `approval_requires_human`, even with `"actor":"local-owner"` in the payload |

The local launcher `helmr-main` generates a per-launch host token and passes it to `helmr-host
--human-token` and `helmr-t3shim --host-token`; the shim sends the `authenticate` frame after
reading the host hello. Tokens are only compared in memory and never written to state, logs,
audit, or responses. If the host is started without `--human-token`, no human connection can
exist and every write/grant over the wire fails closed (direct in-process tests simulate an
authenticated connection through `dispatch_as`).

Audit entry fields (one JSON object per line in `<state>/git-audit.jsonl`): `at`, `actor`,
`action`, `repo`, `approval` (`null`, approval id, or `human-direct`), `result` (`allowed`,
`denied`, `granted`, `ok`, `error`), optional `reason` (`approval_required`,
`approval_consumed`, `approval_expired`, `approval_mismatch`, `approval_unknown`,
`approval_requires_human`, `invalid_grantee`, `unsupported_action`, `state_unavailable`,
`audit_unavailable`).

Persistence rules: the full load → check → consume → save → audit cycle runs under a
process-wide mutex and an exclusive OS file lock (`std::fs::File::try_lock` on
`<state>/git-approvals.lock`; 5 s wait then fail closed). State is written to a unique temp
file (`git-approvals.json.<pid>.<counter>.tmp`) with `sync_all` then renamed. `load_state`,
`save_state`, and `append_audit_locked` all return `Result`; any failure denies the action
(`state_unavailable` or `audit_unavailable`) and never executes git. A consumed approval is
saved before the audit write; if the audit write then fails, the action is denied and the
approval stays consumed (fail closed). If audit fails during `grant`, the just-created
approval is rolled back and the grant returns `audit_unavailable`. `finish` appends the
post-action `ok`/`error` audit entry and surfaces any failure as `auditError` on the response.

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

Review reproduction at `1432a92` (receipt above): TCP client sending `"actor":"local-owner"`
got `ok:true` commit/grant; 24 concurrent push requests with one `approvalId` produced
`OK_COUNT 17` — the defects this revision fixes.

### Review-fix verification (current tree)

`cargo +1.99.1-x86_64-pc-windows-gnu test -p helmr-host` → `test result: ok. 184 passed;
0 failed; 0 ignored` (12 git-permission tests + 172 existing).

```
test git_permissions_tests::poc_case_a_read_only_git_allowed_under_read_scope ... ok
test git_permissions_tests::poc_case_b_write_denied_without_human_approval_and_no_mutation ... ok
test git_permissions_tests::poc_case_c_one_time_approval_allows_exact_action_once_then_consumed ... ok
test git_permissions_tests::poc_case_d_audit_log_records_actor_action_approval_result ... ok
test git_permissions_tests::poc_default_policy_is_read_only_for_bot ... ok
test git_permissions_tests::poc_spoofed_actor_field_and_anonymous_connection_are_denied ... ok
test git_permissions_tests::poc_expired_approval_is_denied ... ok
test git_permissions_tests::poc_actor_and_repo_mismatch_are_denied_without_consuming_approval ... ok
test git_permissions_tests::poc_invalid_grantee_and_unsupported_action_are_denied ... ok
test git_permissions_tests::poc_concurrent_replay_allows_exactly_one_action ... ok
test git_permissions_tests::poc_unwritable_state_and_audit_fail_closed ... ok
test git_permissions_tests::poc_tcp_connection_authentication_controls_principal ... ok
```

Case status:

- (a) **PASS** — `git_status` / `git_diff_preview` / `git_branch_commits` (git log) allowed
  for a `dori-bot` connection under `repo.read`; HEAD unchanged; read audited.
- (b) **PASS** — unapproved `git_run_action` commit for `dori-bot` returned
  `{"ok":false,"denied":true,"reason":"approval_required","message":"Write action
  'repo.commit' requires explicit one-time human approval; no approval was provided."}`;
  HEAD and working tree untouched; denial audited.
- (c) **PASS** — bot/anonymous self-grant refused (`approval_requires_human`); human
  `local-owner` connection grant issued `git-appr-1`; wrong action refused without consuming;
  approved commit succeeded once (new HEAD); replay returned `approval_consumed` with no
  mutation; approval persisted with `consumed_at`; 8-thread concurrent replay produced exactly
  1 success and 7 `approval_consumed`, with one allowed audit entry and one new commit.
- (d) **PASS** — audit log recorded actor/action/approval/result plus repo and timestamp for
  read, denial, human grant, approved execution, and consumed replay; all entries carry the
  required fields.
- Default policy: **PASS (read-only)** — fresh isolated state dir has no approvals; bot read
  allowed, bot write denied with `approval_required`.
- Spoof/identity: **PASS** — request `"actor":"local-owner"` from bot or anonymous
  connections is ignored; write returns `approval_required`, grant returns
  `approval_requires_human`; TCP test verifies wrong token rejected, human token grants human
  role, bot token grants only bot role, and a bot connection cannot re-authenticate as human.
- Binding: **PASS** — expired fixture returns `approval_expired`; actor mismatch and repo
  mismatch return `approval_mismatch` and leave the approval unconsumed; invalid grantee
  (`local-owner`, `anonymous`, empty) returns `invalid_grantee`; unsupported action returns
  `unsupported_action`.
- Fail closed: **PASS** — state path blocked by a file or corrupt approvals JSON returns
  `state_unavailable`; audit path made unwritable returns `audit_unavailable`; no mutation
  occurs in any case; grant rolls back on audit failure.

### End-to-end real `helmr-host` binary flow (isolated repo/state, authenticated connections)

Spawned the built `helmr-host.exe` with `--fixture --no-seed-thread --cwd <scratch>/repo
--state-dir <scratch>/state --dori-home <scratch>/dori-home --addr 127.0.0.1:0
--human-token <per-launch> --bot-token dori-bot=<per-launch>`, opened separate anonymous,
bot, and human connections, and ran the flow over TCP. All 18 checks passed:

```
host> helmr-host listening on 127.0.0.1:59033 (tcp) engine=fixture state=.../e2e2-.../state
PASS anonymous wrong token rejected :: {"reply":{"type":"authenticated","ok":false,"error":"invalid token","id":1}}
PASS anonymous spoof actor commit denied, no mutation :: {"reply":{"ok":false,"type":"git_permission_denied","denied":true,"phase":"permission","reason":"approval_required","message":"Write action 'repo.commit' requires explicit one-time human approval; no approval was provided.","id":2}}
PASS anonymous spoof actor grant denied :: {"reply":{"ok":false,"type":"git_approval_grant","denied":true,"reason":"approval_requires_human","message":"Only the local human owner can grant a git action approval; a bot cannot self-approve.","id":3}}
PASS bot token authenticates as dori-bot :: {"reply":{"type":"authenticated","ok":true,"role":"bot","actor":"dori-bot","id":1}}
PASS bot connection cannot upgrade to human :: {"reply":{"type":"error","message":"connection is already authenticated","id":2}}
PASS a read git_status allowed under repo.read :: {"type":"vcs_status"}
PASS a read git_diff_preview allowed under repo.read :: {"type":null}
PASS a read git log allowed under repo.read :: {"commits":1}
PASS bot spoof actor commit denied, no mutation :: {"reply":{"ok":false,"type":"git_permission_denied","denied":true,"phase":"permission","reason":"approval_required",...}}
PASS bot self-grant denied :: {"reply":{"ok":false,"type":"git_approval_grant","denied":true,"reason":"approval_requires_human",...}}
PASS human token authenticates as local-owner :: {"reply":{"type":"authenticated","ok":true,"role":"human","actor":"local-owner","id":1}}
PASS c human one-time grant issued :: {"reply":{"ok":true,"type":"git_approval_grant","approvalId":"git-appr-1","actor":"dori-bot","action":"repo.commit",...}}
PASS c approved exact action succeeds once :: {"reply":{"ok":true,"commitSha":"c0db4ff25d6f514954973176d27151a03caaca5c",...},"headChanged":true}
PASS c approval consumed after one use :: {"reply":{"ok":false,"type":"git_permission_denied","denied":true,"phase":"permission","reason":"approval_consumed",...},"headUnchanged":true}
PASS concurrent replay allows exactly one success :: {"okCount":1,"deniedConsumed":7,"replies":["ok","approval_consumed","approval_consumed","approval_consumed","approval_consumed","approval_consumed","approval_consumed","approval_consumed"]}
PASS d audit records actor/action/approval/result for full flow :: {"entries":24,"fieldsOk":true,"hasRead":true,"hasAnonDenied":true,"hasBotDenied":true,"hasGrant":true,"hasApproved":true,"hasConsumed":true}
PASS connection tokens never appear in host output :: {"tokenLeaked":false}
PASS approvals persisted as consumed in isolated state :: {"approvals":2,"consumed":2}
```

Audit excerpt from the e2e state (actor/action/approval/result):

```
{"actor":"anonymous","action":"repo.commit","approval":null,"result":"denied","reason":"approval_required"}
{"actor":"anonymous","action":"approval.grant","approval":null,"result":"denied","reason":"approval_requires_human"}
{"actor":"dori-bot","action":"repo.read","approval":null,"result":"allowed"}
{"actor":"local-owner","action":"repo.commit","approval":"git-appr-1","result":"granted"}
{"actor":"dori-bot","action":"repo.commit","approval":"git-appr-1","result":"allowed"}
{"actor":"dori-bot","action":"repo.commit","approval":"git-appr-1","result":"ok"}
{"actor":"dori-bot","action":"repo.commit","approval":"git-appr-1","result":"denied","reason":"approval_consumed"}
```

Isolated paths used: `C:\Users\USER\.cache\dori-scratch\helmr-dori-bot-permissions\e2e2-*`
(repo, state, dori-home). No live `~/.dori` was read or written; scratch artifacts are deleted
before READY.

## Checks run

- `rustfmt --edition 2024 --check` on `git_permissions.rs`, `git_permissions_tests.rs`,
  `helmr-host/src/main.rs`, `helmr-t3shim/src/main.rs`, `helmr-main/src/lib.rs`: clean.
- `cargo +1.99.1-x86_64-pc-windows-gnu test -p helmr-host`: `184 passed; 0 failed`.
- `cargo +1.99.1-x86_64-pc-windows-gnu clippy -p helmr-host --tests`: no warnings in
  `git_permissions.rs` or `git_permissions_tests.rs`. `-- -D warnings` still fails on
  pre-existing clippy warnings elsewhere in the crate (for example `git_support.rs`,
  `terminal.rs`, `device_pair.rs`, old `main.rs` blocks) that this lane did not touch.
- `cargo +1.99.1-x86_64-pc-windows-gnu check -p helmr-t3shim -p t3-helmr` and
  `cargo +1.99.1-x86_64-pc-windows-gnu build -p helmr-host`: compiled (t3shim/helmr-main
  changes are additive flags plus the shim authenticate frame).

## Limits and notes

- Only the host RPC git surface is gated; terminals or direct `git` CLI invocations inside a
  workspace are not covered (full permission system deferred).
- Tokens are passed on process command lines/env by the local launcher; same-user local
  processes could inspect them. This is a PoC capability boundary for the host's TCP surface,
  not an OS-level isolation boundary. No token is persisted in state or written to logs,
  audit, or responses. If no `--human-token` is configured, the host has no human connection
  and writes/grants are denied over the wire.
- Bot token provisioning to the Dori bot is not wired yet; the record is silent on how a
  future Dori/broker obtains `--bot-token` entries. Approval scope is derived from the action
  (`commit`, `commit_push`, `push`, plus `featureBranch` variants) and is not bound to a file
  list or commit message; TTL is 10 minutes. The approval is consumed before the git action
  runs, so a failed approved action still consumes it (conservative default); audit failure
  after consumption also denies execution.
- There is no approval UI beyond the `git_approval_grant` RPC; the record is silent on any
  product approval surface for this scope.
- Audit is append-only JSONL in host state; it is not signed or tamper-evident.
- `git_branch_commits` is a read action grouped with the git write arm in dispatch (gated as
  `repo.read`); `git_stage`, `git_unstage`, `git_init` are gated as writes.
- `helmr-ui` does not send git write RPCs; `helmr-t3shim` now authenticates as the human
  connection using the launcher-provided `--host-token` so existing local UI commits keep
  working.
- Environment note: default `cargo` (msvc) fails to link here because Git's `link.exe`
  shadows the missing MSVC linker; verification used the installed
  `1.99.1-x86_64-pc-windows-gnu` toolchain.
- No base defects were observed in the touched paths.
