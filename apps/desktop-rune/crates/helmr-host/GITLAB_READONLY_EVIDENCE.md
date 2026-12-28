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
  Failed auth probes (timeout/missing glab) retain the last known hosts and return a
  classified failure instead of clearing the cache; unresolved candidate remotes surface
  that classified error instead of falling through to GitHub
  (`gitlab::tests::failed_probe_preserves_cached_host_identity_and_classifies_failure`,
  `forge::tests::unlabelled_probe_failure_surfaces_classified_error_not_github`). A
  non-zero `glab auth status` with no logged-in host block is classified and keeps
  cached hosts unless glab genuinely reports not-logged-in
  (`auth_status_exit_status_distinguishes_no_login_from_failure`). The auth probe runs
  plain `auth status` first, retries `--all` on glab 1.79+, keeps per-attempt errors
  and continues past a rejected/timed-out attempt, merges every attempt's hosts, and
  retries the default host by name with its environment token kept when the host-agnostic
  probes miss
  (`auth_probe_uses_plain_status_first_and_continues_past_an_all_failure`,
  `env_token_only_self_managed_host_is_retried_by_name_with_token_kept`). All probe
  attempts are merged, so a current-host-only plain answer does not hide another
  self-managed host that `--all` lists
  (`probe_merges_hosts_when_plain_lists_only_the_current_host`). A not-logged-in
  answer from one attempt does not mask a timeout/offline failure from another: when no
  hosts are found the classified error wins (except an old glab rejecting `--all`),
  so cached hosts survive that partial failure
  (`not_logged_in_plus_failed_probe_keeps_cache_and_returns_classified_failure`). One forge deadline
  starts before provider resolution so auth-probe time is subtracted from the GitLab
  operation budget
  (`gitlab::tests::auth_probe_time_is_subtracted_from_the_forge_deadline`). An
  unrelated unlabelled origin still falls back to a recognised GitHub upstream when
  there is no GitLab evidence, while a lone unresolved origin keeps its classified
  error (`forge::tests::non_gitlab_origin_keeps_github_upstream_fallback`).
  GitHub remote parsing accepts case-insensitive host names and ssh:// hosts with
  an explicit port (`github::tests::parses_github_remote_forms_and_rejects_other_hosts`,
  `git_support::tests::provider_for_remote_accepts_case_and_ssh_port_variants`).
- r2 served — read-only `github_pr_list`, `github_pr_view`, `github_pr_diff`,
  `github_pr_file_contents`, `github_issue_list`, `github_issue_detail` dispatch
  between GitHub and GitLab in the host, with shim multi-tracker/multi-provider
  adapter and read-only capability flags. GitLab issue search is advertised as
  `search: true` because the host sends the server-side `search` parameter; the UI no
  longer drops description-only matches. Regression:
  `gitlab::tests::issue_search_sends_the_query_and_keeps_description_only_matches`;
  GitLab `/approvals` boolean is authoritative so a partial approval
  (`approved: false` with approvers) reports `REVIEW_REQUIRED`, not `APPROVED`
  (`gitlab::tests::partial_approval_reports_review_required`). GitLab withheld files are
  served when the diff route receives a path-bearing request: the host extracts that file's
  real unified-diff section from `merge_requests/:iid/raw_diffs`, preserving modified,
  renamed, and deleted semantics
  (`withheld_path_diff_serves_real_raw_diff_section_for_modified_file`,
  `withheld_path_diff_preserves_rename_and_delete_semantics`), including a renamed
  `too_large` file
  (`withheld_renamed_too_large_page_marks_path_and_serves_renamed_section`); commit-level
  and binary withheld reads return explicit `unsupported-change` errors. The raw-diff
  header parser follows real git `diff --git` formatting (unquoted spaced paths, middle
  split for equal paths, a unique ` b/` boundary for different paths, C-quoted escapes),
  rejects header-only spaced binary and mode-only sections explicitly, ignores binary
  marker words inside hunk text, and avoids whitespace-token collisions
  (`withheld_raw_diff_serves_spaced_header_only_sections_and_ignores_hunk_binary_words`,
  `withheld_path_diff_rejects_unrepresentable_commit_and_binary_cases`,
  `withheld_raw_diff_matches_quoted_octal_unicode_paths`,
  `withheld_raw_diff_ignores_hunk_lines_that_look_like_file_headers`). The diff page
  advertises `withheldFilesReadable` only for merge-request pages, not commit pages
  (`diff_page_advertises_withheld_readability_only_for_merge_request_pages`), and the shim
  carries `withheldPaths` into the page while honoring that host field; `pr-code::Page::read`
  marks listed paths withheld, including renamed `too_large`/`collapsed` files that would
  otherwise read as pure renames
  (`patch::tests::withheld_paths_mark_renamed_too_large_files_withheld_not_rename_pure`),
  while an expanded raw section reads as changed
  (`patch::tests::expanded_renamed_withheld_section_reads_as_changed_not_withheld`). A
  host-to-shim-to-`Page::read` test drives the host's own page and expansion replies
  through the shim page builder for a renamed `too_large` entry and spaced paths
  (`withheld_e2e::host_page_through_shim_to_page_read_marks_renamed_too_large_and_spaced_paths`,
  `withheld_e2e::host_expanded_raw_sections_through_shim_load_renamed_and_spaced_files`).
  Unavailable `raw_diffs` hosts return explicit `unsupported-change`
  (`withheld_path_diff_documents_unavailable_raw_diffs`). Forge workers only hold a shared
  optional sender, so shutdown closes the writer channel without waiting on them
  (`connection_output_closes_without_waiting_for_forge_worker`). Inner list/detail
  resolution receives the outer operation deadline instead of a fresh budget
  (`inner_resolution_uses_the_outer_deadline_not_a_fresh_budget`).
  A self-hosted GitLab URL with an explicit port resolves to the same project identity in the Code/diff tab
  (`reference::tests::resolves_a_self_hosted_gitlab_url_with_an_explicit_port`);
  a port-bearing URL still falls back to a portless identity for older/non-GitLab
  hosts (`reference::tests::port_bearing_url_falls_back_to_a_portless_identity`).
  Unresolved GitLab issue-list errors carry the candidate `repository` so the shim
  keeps the tracker/scope (`tests::issue_list_error_needs_repository_to_advertise_tracker_and_scope`).
  Explicit link `scope`/`repository` targets sibling projects on the same host while
  keeping the selected project checkout/auth, and request hosts are validated
  (`explicit_scope_and_repository_target_sibling_projects_on_the_same_host`).
  GitLab `involvement=mentioned` returns an explicit `unsupported-filter` error rather
  than an unfiltered list (`mentioned_issue_filter_is_explicitly_unsupported_not_unfiltered`).
  MR detail derives `REVIEW_REQUIRED` from `approvals_required`/`approvals_left` with
  zero approvers and `CHANGES_REQUESTED` from reviewer interaction state, matching list
  verdicts (`approval_requirements_and_reviewer_changes_match_list_verdicts`). Exact IID
  queries (`5`, `#5`, `!5`, `#12`) are narrowed locally instead of sent to GitLab search
  (`hash_and_bang_iid_queries_match_locally_without_server_search`).
  MR list pipeline state comes from the batched GraphQL `headPipeline { status }` read
  (not the single-MR REST `head_pipeline` field) and is applied to list items; a failed
  list-state read is strict when `filters.checks` is requested
  (`list_pipeline_checks_come_from_graphql_and_drive_checks_filter`,
  `state_read_failure_is_an_error_for_review_filters_and_reviewing`). GitLab
  `locked` MRs map to OPEN in list and detail
  (`locked_merge_request_detail_stays_open`). Linked composer PRs on unlabelled hosts
  resolve `provider` from the project's repository identity
  (`composer-menus pulls::tests::linked_rows_resolve_provider_from_project_identity`).
  Checks are provider-aware: GitLab manual/skipped pipelines stay neutral/skipped and do
  not pass, while GitHub neutral/skipped rollups keep their pre-existing passing
  semantics (`gh_checks`, shim `github_neutral_and_skipped_checks_still_count_as_passing`,
  `gitlab_neutral_and_skipped_checks_do_not_count_as_passing`). A mixed-provider list
  converts a top-level GitLab failure (for example an exhausted shared deadline) into
  per-project list errors carrying repository/provider/host so the GitHub half is kept
  and the failure is visible (`forge::tests::mixed_list_surfaces_gitlab_deadline_error_instead_of_dropping_half`).
  Concurrent forge reads are bounded by a small gate (`FORGE_READ_CONCURRENCY = 4`) whose
  wait shares the absolute 18s operation deadline; a queued request times out with a
  classified response instead of waiting past the shim timeout
  (`forge_read_gate_caps_concurrency_and_releases_permits`,
  `forge_gate_waits_no_longer_than_the_operation_deadline`). Renamed-with-hunks
  patches omit GitLab's unknown similarity percentage instead of emitting 0%
  (`patch_headers_cover_deleted_renamed_quoted_and_withheld_entries`).
  For `involvement=authored` the server author constraint stays the viewer while a
  conflicting `filters.author` narrows client-side, so the intersection cannot leak the
  other author (`authored_involvement_intersects_with_conflicting_author_filter`).
  Exact #N/!N/number queries request `iids[]=<iid>` server-side for both merge requests
  and issues, match only the exact IID, and never fall through to title/description
  substring matching
  (`hash_and_bang_iid_queries_match_locally_without_server_search`). GitLab remote
  parsing accepts case-insensitive schemes (`HTTPS://`) and any `user@` scp-like
  prefix, and `glab auth status` parsing keeps both the configured host and its
  `REST API Endpoint` API host for unlabelled refinement
  (`parses_https_ssh_and_self_managed_gitlab_remotes`,
  `unlabelled_hosts_need_glab_auth_confirmation`). Paged GitLab diffs
  stop at page boundaries under the 2 MiB budget; a first page that alone exceeds the
  budget returns a classified `output-too-large` error with no skipping cursor instead
  of a truncated prefix
  (`oversized_first_diff_page_fails_explicitly_without_a_skipping_cursor`).
  MR detail gets line stats from an optional GraphQL `diffStatsSummary` read, never the
  raw `/changes?access_raw_diffs=true` payload; stats failure leaves zero counts and
  detail still succeeds (`mr_detail_does_not_fetch_changes_and_tolerates_stats_failure`).
  CE `enterprise:false` with `approved:false` and zero approvers is null, while
  Enterprise or existing approvers keep REVIEW_REQUIRED; detail matches the list's
  known verdict (`ce_unapproved_with_zero_approvers_stays_null_while_enterprise_needs_review`,
  `ce_detail_verdict_is_null_when_enterprise_false_and_no_approvers`). Manual/skipped GitLab
  pipelines stay neutral/skipped and do not surface as passing
  (`manual_pipeline_is_neutral_while_github_action_required_stays_failing` and shim
  `gitlab_pagination_cursors_and_manual_pipeline_wire_through`); the composer carries
  `provider` into pull-request wording for unlabelled hosts
  (`composer-menus items::tests::provider_gitlab_wins_over_a_hostname_without_gitlab`).
  MR detail maps GitLab `reviewers` into actor objects and the shim maps them through
  detail and activity, so requested-but-not-yet-approved reviewers stay visible
  (`gitlab::tests::requested_reviewers_are_kept_before_any_approval`, shim
  `tests::gitlab_detail_and_activity_keep_requested_reviewers`). GitLab `search`
  is sent only for trimmed queries of at least three characters; shorter MR/issue
  queries fetch the unsearched page and the host narrows title/description/iid
  (`short_merge_request_queries_are_narrowed_locally`,
  `short_issue_queries_are_narrowed_locally`). For GitLab diffs the shim advertises
  `withheldFilesReadable` only when the host confirms the route can serve the file, carries
  `withheldPaths` into the page, and leaves GitHub false
  (`tests::diff_pages_carry_withheld_paths_and_advertise_only_when_host_serves`,
  `tests::withheld_path_requests_keep_the_path_and_page_returns_the_raw_section`).
  `head_pipeline` remains the only GitLab check ported; stage/job/downstream
  pipeline checks are a documented scope limitation (carried in the PR body, lead-owned).
  Sixteenth gate-review fixes: explicit host/provider resolution keeps single-item requests
  on their requested provider instead of falling through to GitHub
  (`forge::tests::repository_only_gitlab_host_never_falls_through_to_a_github_project`,
  `forge::tests::host_only_gitlab_request_never_falls_through_to_a_github_project`).
  The GitHub backend receives the remaining absolute forge deadline on every path
  (`github::tests::shared_deadline_expires_before_spawning_gh_for_a_ready_project`,
  `forge::tests::mixed_list_passes_the_shared_deadline_into_the_github_half`). Port-bearing
  env-token auth probes omit `--hostname` and pin `GITLAB_HOST`
  (`gitlab::tests::env_token_port_host_probe_pins_gitlab_host_without_hostname_flag`);
  partial probe hosts union with the cached set while keeping the failure
  (`gitlab::tests::partial_probe_success_and_timeout_union_with_cached_hosts`);
  an explicit probe's lock wait is bounded by its deadline and returns timeout while
  keeping cached hosts
  (`gitlab::tests::explicit_probe_lock_wait_respects_deadline_and_keeps_cache`).
  Degraded list review state is marked null/unavailable and warned in the shim instead of
  appearing as a definitive false
  (`gitlab::tests::normal_list_fills_verdicts_and_state_failure_leaves_them_unknown`,
  `tests::gitlab_states_unavailable_marks_entries_and_warns` in helmr-t3shim). Forge
  requests run on a fixed worker pool with a bounded queue
  (`tests::forge_pool_bounds_workers_and_rejects_when_the_queue_is_full`).
  Seventeenth gate-review fixes: exact number queries use `iids[]` server-side rather
  than scanning at most 1,000 rows; withheld expansion (later trimmed to follow-up backlog
  helmr-glab-withheld-diff); remote parsing accepts uppercase schemes and
  arbitrary `user@` scp-like URLs; auth status parsing matches both host and API host.
  Eighteenth gate-review fixes: Rune `pr-list` decodes `viewerReviewRequested` as
  `Option<bool>` plus `reviewStateUnavailable`, renders an unavailable review state
  instead of dropping entries, and has a degraded-payload decode test
  (`t3-pr-list model::tests::degraded_review_state_null_keeps_the_pr_entry`);
  `pr-detail` preserves full GitLab authority including explicit ports in parsed links
  and project matching (`t3-pr-detail forge::tests::port_bearing_gitlab_link_resolves_the_port_project`);
  the raw-diff withheld parser (later trimmed to follow-up backlog helmr-glab-withheld-diff)
  decoded Git C-style octal byte escapes and scanned only the file-header block.
  Nineteenth gate-review fixes: unlabelled candidate remotes get a final token-withheld
  `glab auth status --hostname <host>` probe (GITLAB_HOST for port hosts) even when old
  glab rejects `--all` (`gitlab::tests::candidate_host_probe_discovers_login_when_old_glab_rejects_all`);
  the shim handles `pullRequests.listStats` through the host's batched GraphQL
  `diffStatsSummary` read (`gitlab::tests::list_stats_batches_diff_summary_graphql_for_rows`,
  helmr-t3shim `tests::list_stats_route_forwards_refs_and_returns_host_stats`);
  userless scp-like remotes such as `gitlab.example.com:group/app.git` parse while
  Windows drive paths still do not.
  Twentieth gate-review fixes: the host dispatch arm includes `github_pr_list_stats`
  so shim `pullRequests.listStats` reaches the batched GitLab stats handler
  (`tests::forge_list_stats_dispatch_reaches_host_handler`); auth status parsing keeps
  per-host failures alongside discovered hosts (offline/denied etc.) and does not let
  "not logged in" mask failure markers, so failed probes union cached hosts with the
  classification (`gitlab::tests::auth_status_partial_host_failure_keeps_hosts_and_offline_failure`);
  fork MR detail resolves distinct `source_project_id` through `projects/:id` when
  `source_project` is absent
  (`gitlab::tests::fork_mr_detail_resolves_source_project_id_when_object_is_absent`).
  Twenty-first gate-review fixes (scope trim): removed the optional withheld-file expansion
  advertisement/route from host and shim (normal paginated/commit diffs and withheld markers
  remain); `list_state_from_node` treats `approved: true` as APPROVED even with empty
  `approvedBy`
  (`gitlab::tests::approved_true_with_empty_approvers_keeps_approved_verdict`).
  Follow-up helmr-glab-withheld-diff restored withheld-file expansion end to end (host
  `raw_diffs` section route, shim `withheldPaths` carry-through and host-confirmed
  advertisement, `pr-code` `withheldPaths` marking for renamed/`too_large`/`collapsed` files).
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

## Known limitations

- `withheldFilesReadable` is route-level for GitLab merge-request pages (true) and commit
  pages (false); the host does not probe `raw_diffs` availability or classify individual
  files as binary before advertising. If a host lacks `raw_diffs` (404) or the requested
  file is binary, Load diff is offered and the expansion request fails explicitly with
  `unsupported-change` (`gitlab::tests::withheld_path_diff_documents_unavailable_raw_diffs`,
  `withheld_path_diff_rejects_unrepresentable_commit_and_binary_cases`).
- Expanding one withheld file fetches the whole merge request's `raw_diffs` through the
  `glab` stdout cap (`MAX_GLAB_STDOUT`, 8 MiB); a very large merge request can therefore
  fail the expansion with `output-too-large` instead of returning one file. This route does
  not stream or paginate `raw_diffs`.

## Verification commands (host and shim)

Run from `apps/desktop-rune` with `cargo +1.99.1-x86_64-pc-windows-gnu`:

- `cargo test --locked -p helmr-host -p helmr-t3shim`
- `cargo test --locked --offline -p t3-pr-code`
- `cargo test --locked --offline -p t3-composer-menus`
- `cargo fmt --all -- --check`
- `cargo clippy --locked -p helmr-host -p helmr-t3shim -p t3-pr-code -p t3-composer-menus --all-targets --no-deps`

Test counts after the helmr-glab-withheld-diff follow-up: helmr-host 181 passed,
helmr-t3shim 49 passed, t3-pr-code 19 passed; t3-pr-list 31 passed, t3-pr-detail 9 passed,
t3-composer-menus 24 passed in prior runs and were unchanged this round.

## Unverified / not tested

- No live GitLab instance or real `glab` credentials were used (synthetic fixtures
  only), so network/auth behavior against a real self-managed GitLab is unverified.
- No ADE regression was run here because no ADE consumer exists in this repository
  (handed off above).
- No UI screenshot was produced in this lane; behavior is covered through host/shim
  JSON contracts and unit tests.
