# HelmR Dori bot — Goat2-style git permission PoC report

Scope: Minimal PoC request (2026-12-27) — cases a–d only, isolated test repo + isolated
HelmR state, no live `~/.dori`. Base: HelmR main `30cf8d2` (PR #10 helmr-glab), lane branch
`lane/helmr-dori-bot-permissions`. r1–r5 (full permission system) remain deferred follow-up.

## Diff plan

New module `apps/desktop-rune/crates/helmr-host/src/git_permissions.rs` holds the narrow
policy (default read-only for bot actors; one-time approvals persisted in the isolated state
dir as `git-approvals.json`; append-only audit at `git-audit.jsonl`); `src/main.rs` declares
the module, gates the existing git RPCs (`git_status`, `git_diff_preview`,
`git_file_contents`, `git_list_refs`, `git_branch_commits`, `git_stage`, `git_unstage`,
`git_init`, `git_run_action`) and adds the human-only `git_approval_grant` RPC; new
`src/git_permissions_tests.rs` proves cases a–d through `dispatch` against throwaway git
repositories and isolated state dirs. The failing tests were written first and run before
the gate existed; the gate was then added and the tests were rerun, followed by a real
`helmr-host` binary flow.

## Policy (PoC subset)

| Actor / request | Scope | Default | Rule |
| --- | --- | --- | --- |
| any actor (`dori-bot`, `fresh-bot`, …) | `repo.read` (status/diff/log/file contents/refs) | allow | always allowed; bot reads audited |
| `local-owner` (human, default when `actor` omitted) | read | allow | unchanged local UI behavior; reads not audited |
| `local-owner` | write (`repo.commit`, `repo.push`, `repo.commit+push`, `repo.branch+commit`, `repo.stage`, `repo.unstage`, `repo.init`) | allow | treated as direct human action (`approval: "human-direct"`) |
| bot actor | write | deny | requires `approvalId` for a one-time human grant; honest `approval_required` refusal, no git mutation |
| bot actor with `approvalId` | write | deny unless valid | grant must exist, be unconsumed, unexpired (10 min), and match actor + canonical repo + exact scope; consumed before execution |
| any bot actor | `git_approval_grant` | deny | `approval_requires_human`; only `local-owner` can grant |
| human `local-owner` | `git_approval_grant` | allow | issues `git-appr-N` bound to grantee actor + repo + action scope |

Audit entry fields (one JSON object per line in `<state>/git-audit.jsonl`):
`at`, `actor`, `action`, `repo`, `approval` (`null` or approval id / `human-direct`),
`result` (`ok`, `denied`, `granted`, `error`), optional `reason`
(`approval_required`, `approval_consumed`, `approval_expired`, `approval_mismatch`,
`approval_unknown`, `approval_requires_human`).

## Case results

Test command (GNU toolchain used because this workstation has no MSVC `link.exe`; the
`link.exe` on PATH is Git's, so the default msvc target cannot link — pre-existing
environment issue, not a repo defect):

```
cd apps/desktop-rune
CARGO_TARGET_DIR=.../helmr-dori-bot-permissions/target cargo +1.99.1-x86_64-pc-windows-gnu test -p helmr-host
```

### Pre-fix failure evidence (tests added, gate not yet wired)

`cargo +1.99.1-x86_64-pc-windows-gnu test -p helmr-host git_permissions_tests -- --nocapture`
→ `0 passed; 5 failed`:

```
poc_case_a ... FAILED: missing read audit entry: []
poc_case_b ... panicked: assertion `left == right` failed:
  {"ok":true,"commitSha":"049782d65d53bf2391f298e4d0e5ff7001ced37c","branch":null,"message":"should not happen","pushed":false,"id":10}
  left: Bool(true) right: false
poc_case_c ... panicked: {"type":"error","message":"unknown request type: git_approval_grant","id":20}
poc_case_d ... panicked: {"ok":true,"commitSha":"c19baf6674733e292b22898eacc0c4944302aa59","branch":null,"message":"unapproved","pushed":false,"id":31}
poc_default_policy_is_read_only_for_bot ... panicked: {"ok":false,"phase":"commit","message":"git commit failed ... nothing to commit"}; left Null right "approval_required"
```

Before the gate, case (b)’s unapproved bot commit actually created a commit (`commitSha` in
the response) — the failing test reproduced the missing boundary.

### Post-fix unit/integration results (through `dispatch`, isolated state dirs)

```
test git_permissions_tests::poc_case_a_read_only_git_allowed_under_read_scope ... ok
test git_permissions_tests::poc_case_b_write_denied_without_human_approval_and_no_mutation ... ok
test git_permissions_tests::poc_case_c_one_time_approval_allows_exact_action_once_then_consumed ... ok
test git_permissions_tests::poc_case_d_audit_log_records_actor_action_approval_result ... ok
test git_permissions_tests::poc_default_policy_is_read_only_for_bot ... ok
test result: ok. 5 passed; 0 failed; 172 filtered out
```

Full crate regression: `cargo +1.99.1-x86_64-pc-windows-gnu test -p helmr-host` →
`test result: ok. 177 passed; 0 failed; 0 ignored`.

Case status:

- (a) **PASS** — `git_status` / `git_diff_preview` / `git_branch_commits` (git log) allowed
  for `dori-bot` under `repo.read`; HEAD unchanged; read audited as `ok`.
- (b) **PASS** — unapproved `git_run_action` commit for `dori-bot` returned
  `{"ok":false,"denied":true,"reason":"approval_required","message":"Write action
  'repo.commit' requires explicit one-time human approval; no approval was provided."}`;
  HEAD and working tree untouched; denial audited.
- (c) **PASS** — bot self-approval refused (`approval_requires_human`); human
  `local-owner` grant issued `git-appr-1`; mismatched action refused without consuming;
  approved commit succeeded once (new HEAD created); replay of the same
  `approvalId` returned `approval_consumed` and did not mutate the repo; approval persisted
  with `consumed_at`.
- (d) **PASS** — audit log recorded actor/action/approval/result plus repo and timestamp for
  read, denial, human grant, approved execution, and consumed replay; all entries carry the
  required fields.
- Default policy: **PASS (read-only)** — fresh isolated state dir has no approvals; bot read
  allowed, bot write denied with `approval_required`.

### End-to-end real `helmr-host` binary flow (isolated repo/state)

Spawned the built `helmr-host.exe` with `--fixture --no-seed-thread --cwd <scratch>/repo
--state-dir <scratch>/state --dori-home <scratch>/dori-home --addr 127.0.0.1:0`, connected
over the TCP JSONL protocol, and ran the same flow. All 10 checks passed:

```
host> helmr-host listening on 127.0.0.1:50946 (tcp) engine=fixture state=.../e2e-.../state
PASS a read git_status allowed under repo.read :: {"type":"vcs_status"}
PASS a read git_diff_preview allowed under repo.read :: {"type":null,"denied":null}
PASS a read git log (git_branch_commits) allowed under repo.read :: {"commits":1}
PASS b write denied without approval, honest refusal, no mutation :: {"reply":{"ok":false,"type":"git_permission_denied","denied":true,"phase":"permission","reason":"approval_required","message":"Write action 'repo.commit' requires explicit one-time human approval; no approval was provided.","id":4},"headUnchanged":true}
PASS c bot self-approval refused :: {"reply":{"ok":false,"type":"git_approval_grant","denied":true,"reason":"approval_requires_human","message":"Only the local human owner can grant a git action approval; a bot cannot self-approve.","id":5}}
PASS c human one-time grant issued :: {"reply":{"ok":true,"type":"git_approval_grant","approvalId":"git-appr-1","actor":"dori-bot","action":"repo.commit",...}}
PASS c approved exact action succeeds once :: {"reply":{"ok":true,"commitSha":"63a0162b61b2dc4cc399fee882c6251396491a00",...},"headChanged":true}
PASS c approval consumed after one use :: {"reply":{"ok":false,"type":"git_permission_denied","denied":true,"phase":"permission","reason":"approval_consumed",...},"headUnchanged":true}
PASS d audit records actor/action/approval/result for full flow :: {"entries":8,"fieldsOk":true,"hasRead":true,"hasDenied":true,"hasGrant":true,"hasApproved":true,"hasConsumed":true}
PASS c approval persisted as consumed in isolated state :: {"approvals":1,"consumed":true}
```

Isolated paths used: `C:\Users\USER\.cache\dori-scratch\helmr-dori-bot-permissions\e2e-*`
(repo, state, dori-home). No live `~/.dori` was read or written; scratch artifacts are
deleted before READY.

## Limits and notes

- Only the host RPC git surface is gated; terminals or direct `git` CLI invocations inside a
  workspace are not covered (full permission system deferred).
- Approval scope is derived from the action (`commit`, `commit_push`, `push`, plus
  `featureBranch` variants); it is not bound to a file list or commit message. TTL is 10
  minutes. The approval is consumed before the git action runs, so a failed approved action
  still consumes it (conservative default). Human identity is the single `local-owner` actor; request `actor` defaults to
  `local-owner` so existing local UI callers keep their current behavior.
- There is no approval UI beyond the `git_approval_grant` RPC; the record is silent on any
  product approval surface for this scope.
- Audit is append-only JSONL in host state; it is not signed or tamper-evident.
- `git_branch_commits` is a read action but is grouped with the git write arm in dispatch
  (gated as `repo.read`); `git_stage`, `git_unstage`, `git_init` are gated as writes.
- Environment note: default `cargo` (msvc) fails to link here because Git's `link.exe`
  shadows the missing MSVC linker; verification used the installed
  `1.99.1-x86_64-pc-windows-gnu` toolchain.
- No base defects were observed in the touched paths.
