# HelmR read-only GitLab lane — evidence and status

Scope: r1 worktree GitLab host/project identity and read-only glab provider; r2 shim
multi-provider/tracker wiring for PR list/detail/diff/activity/checks and issue
list/detail/comments; r3 local Git/ADE regression tests; r4 fixture evidence.
No GitLab write mutations are implemented or advertised (tracker and PR capabilities
are read-only), per the brief's dropped write-mutation scope.

## Brief rN status

- r1 served — explicit per-worktree GitLab host resolution (labelled remotes, and
  unlabelled self-managed hosts confirmed by cached/background `glab auth status`),
  project identity (`canonicalKey` keeps host:port, `webUrl`, owner/name), direct
  argv `glab` calls with timeout/output caps and secret redaction. Cold auth-cache
  refreshes now re-emit project summaries to the shim (`projects_updated` push), so a
  self-managed host discovered by the background probe reaches PR detail/code/issue
  URL resolution without restarting. Regression:
  `gitlab::tests::cold_start_unlabelled_identity_recovers_when_auth_refresh_fires_the_hook`
  and shim `tests::projects_updated_push_refreshes_identity_and_gitlab_issue_search_is_advertised`.
- r2 served — read-only `github_pr_list`, `github_pr_view`, `github_pr_diff`,
  `github_pr_file_contents`, `github_issue_list`, `github_issue_detail` dispatch
  between GitHub and GitLab in the host, with shim multi-tracker/multi-provider
  adapter and read-only capability flags. GitLab issue search is advertised as
  `search: true` because the host sends the server-side `search` parameter; the UI no
  longer drops description-only matches. Regression:
  `gitlab::tests::issue_search_sends_the_query_and_keeps_description_only_matches`;
  GitLab `/approvals` boolean is authoritative so a partial approval
  (`approved: false` with approvers) reports `REVIEW_REQUIRED`, not `APPROVED`
  (`gitlab::tests::partial_approval_reports_review_required`); a self-hosted GitLab URL
  with an explicit port resolves to the same project identity in the Code/diff tab
  (`reference::tests::resolves_a_self_hosted_gitlab_url_with_an_explicit_port`).
  MR detail maps GitLab `reviewers` into actor objects and the shim maps them through
  detail and activity, so requested-but-not-yet-approved reviewers stay visible
  (`gitlab::tests::requested_reviewers_are_kept_before_any_approval`, shim
  `tests::gitlab_detail_and_activity_keep_requested_reviewers`). GitLab `search`
  is sent only for trimmed queries of at least three characters; shorter MR/issue
  queries fetch the unsearched page and the host narrows title/description/iid
  (`short_merge_request_queries_are_narrowed_locally`,
  `short_issue_queries_are_narrowed_locally`). For GitLab diffs the shim advertises
  `withheldFilesReadable: true` because the host serves withheld files through
  `pullRequests.diffFileContents`; GitHub keeps its pre-existing false behaviour
  (`tests::gitlab_diff_advertises_withheld_file_reads_without_changing_github`).
  `head_pipeline` remains the only GitLab check ported; stage/job/downstream
  pipeline checks are a documented scope limitation (carried in the PR body, lead-owned).
- r3 local Git served — `git_support::tests::local_git_status_diff_and_commit_work_on_a_gitlab_remote_without_any_cli`
  covers local Git status/diff/stage/commit with a GitLab remote and no GitLab CLI.
- r3 ADE part handed-off: lead (dori) / Helmr ADE owner — **unmet here**: no ADE
  app, runtime, or ADE-specific test harness exists in this checkout
  (`apps/desktop-rune` is the Rune desktop client; `apps/server` and `apps/web`
  contain no ADE). ADE regression must run in the ADE consumer against the
  `forge_shim` read-only RPCs; lead to mirror this hand-off in the PR body.
- r4 served — fixture-only tests (no real GitLab host or credentials contacted):
  synthetic `glab` runner fixtures in `helmr-host/src/gitlab.rs` and shim unit tests;
  no real GitLab read-only write or live-network call was run and no GitLab mutation
  occurred.

## Verification commands (host and shim)

Run from `apps/desktop-rune` with `cargo +1.99.1-x86_64-pc-windows-gnu`:

- `cargo test --locked -p helmr-host -p helmr-t3shim`
- `cargo test --locked --offline -p t3-pr-code`
- `cargo fmt --all -- --check`
- `cargo clippy --locked -p helmr-host -p helmr-t3shim --all-targets --no-deps`

Test counts after the seventh gate-review fixes: helmr-host 133 passed, helmr-t3shim
43 passed, t3-pr-code 14 passed (port-URL resolution test included).

## Unverified / not tested

- No live GitLab instance or real `glab` credentials were used (synthetic fixtures
  only), so network/auth behavior against a real self-managed GitLab is unverified.
- No ADE regression was run here because no ADE consumer exists in this repository
  (handed off above).
- No UI screenshot was produced in this lane; behavior is covered through host/shim
  JSON contracts and unit tests.
