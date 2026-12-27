# Design-review card — evidence (lane `helmr-design-review`)

Re-scoped review card on the existing T3 Question/QuestionOption card and the shared image viewer
(`timeline-user`), base `abaa948`, local fork only. No Threadbear, GitLab, Dori or OpenCode server
is required. Nothing here touches Git approval or Git state.

## Scope and non-claims

This evidence covers **component and protocol-level behavior**, not a live-product run:

- Every PNG capture comes from the example scene binaries `requests-scene` or
  `timeline-cards-scene`, using in-process stand-in servers and synthetic PNG shots. They are
  component-rendering evidence, not captures of the built `t3code` desktop app.
- The host+shim integration harness starts the compiled `helmr-host` and `helmr-t3shim` binaries,
  but OmO is a JSONL stand-in (`fake-omo.ts`). It does **not** run the real OmO model/CLI.
- The real built `t3code` app path, real OmO emitting this review schema, and real OmO accepting
  the converted `{selected, text, notes, none}` answer are **unverified** (see Unverified / limits).
  No live-product behavior is claimed here.

## What changed

- `store/src/model/item.rs`: `Question.version` (card version id); `QuestionOption.shots`
  (`Vec<QuestionShot>` with `id`, `group`, `label`, `caption`, `attachmentId`/`url`, `alt`),
  `recommended`, `reference`; `Question::is_review()`, `QuestionOption::pickable()`.
- `requests/src/answer.rs`: review answers `{ version, picked, none, comment, notes }`; reference
  options cannot be picked; picks and the shared comment no longer clear each other on a review
  card; per-choice notes are sent only for picked choices; unpicking or choosing "None of these"
  clears that choice's notes; explicit "None of these"; `unsent_notes` keeps notes for cancellation;
  a review pick never auto-submits (`Picked.settles` is always false for review cards, including
  single-select) so the choice's note field and Submit button stay available; a card with
  `allow_custom_answer:false` drops the shared comment and notes; label-only option values use
  the trimmed label consistently (explicit provider values stay exact).
- `requests/src/state.rs`: `Answered::sync` follows the request item to a new version, keeps the
  draft and marks it stale; `Outbox::begin_bound` binds the once-only submission to the card
  version; unsent notes return to the composer when a card goes away without an answer.
- `requests/src/send.rs`: submits with the card version bound; surfaces the server's own error
  (e.g. `stale review card: ...`) instead of a generic failure.
- `requests/src/question.rs`: version chip, shot groups opening the shared `timeline-user` viewer
  (zoom, pan, arrows, Escape, descriptive `shot.alt` -> label/caption accessible name),
  Recommended/Reference chips, disabled reference choice, per-choice comment field on a picked
  choice, None of these on every review card (including single-select), shared comment, and a
  stale-version banner; header/footer/counts render from the card on show (`pending.item`) so a
  version that adds or removes questions updates immediately.
- `timeline-user/src/viewer.rs`: `Media::alt` supplies the thumbnail's accessible label, falling
  back to the shot label/caption when no alt text is given.
- `helmr-t3shim/src/main.rs`: maps review version/shots/flags from the dialog into T3 questions
  through one shared `normalize_t3_questions` helper (also used during hydration; label-only
  options get a trimmed `value`); strictly validates every versioned answer (explicit answer
  object, matching version, canonical offered non-reference picks only, valid none/comment/notes,
  no unknown ids, no notes for unpicked choices, and no comment/notes when `allowCustomAnswer` is
  false); a reissued dialog id updates its dialog, item and request in place instead of
  appending a duplicate; once-only guard per dialog; sends the raw review answer as
  `reviewAnswers` plus the converted answer; records the accepted answer as `questionAnswer` +
  `reviewVersion` on the item (immutable history) and pushes the updated item to clients; on
  reconnect/restart hydrates read-only items and once-only markers from the host's
  `reviewHistory`, normalizing raw OmO questions and converting an existing pending item to the
  completed read-only answer (clearing its dialog/request); ignores a replayed dialog for an
  already-submitted review; plain questions behave as before.
- `helmr-host/src/main.rs`: keeps `PendingDialog.version`, `thread_id` and `questions`; a dialog
  reissued under the same id replaces the pending entry, so `decide` validates against the newest
  version; `decide` disambiguates a pending dialog by `threadId` when given, scopes the once-only
  guard and stored history by `(threadId, dialogId)`, rejects a stale `cardVersion` without
  consuming the dialog, accepts a cancellation without `cardVersion` (checked before version
  validation), rejects a duplicate submission for the same thread/dialog (also after restart),
  and records the accepted review in `review_history` only when `!cancelled` (insert-only)
  without touching projects/threads or approvals. Persisted history stores normalized T3
  questions (including trimmed values for label-only options); deleting a thread or project
  removes matching `review_history` entries and persists the removal. `review_history` is
  persisted to `state_dir/review-history.json` (old dialog-keyed files migrate on load),
  reloaded on host start, and attached to thread details as `reviewHistory` so a restarted shim
  can rebuild read-only history and refuse a resubmit.
- `timeline-cards/src/answered.rs`: answered review cards render read-only (version, Read-only,
  picks with canonical option values and check, Recommended/Reference, shot thumbnails with
  `shot.alt` accessible names that still open the viewer, per-choice comments only on picked
  choices and never beside None, shared comments, and no comments/notes when the card has
  `allow_custom_answer:false`).
- Fixtures/scenes: `store::fixtures::review` (`fixtures.review`, `fixtures::review_version`,
  `review_single_select`, `review_two_questions`), `requests-scene` `SCENE=review` (synthetic PNG
  shots over loopback HTTP, `STALE=1`, `T3_MODE`), `timeline-cards-scene` `SCENE=requests` item
  `request-review` and the stateful `SCENE=review-flow` (production `answer_questions` call path ->
  stand-in server answer -> close/reopen fresh subscription -> read-only card, then a refused
  resubmit).

## Tests (command and result)

```
cd apps/desktop-rune
CARGO_TARGET_DIR=<target-dir> \
  cargo +stable-x86_64-pc-windows-gnu test --offline \
  -p t3-store -p t3-requests -p t3-timeline-cards -p helmr-host -p helmr-t3shim
```

Result (`test-run.log`, `TEST_EXIT=0`):

| crate / target | result |
| --- | --- |
| `helmr-host` (bin) | 77 passed, 0 failed |
| `helmr-t3shim` (bin) | 34 passed, 0 failed |
| `t3-requests` (lib) | 30 passed, 0 failed |
| `t3-requests` `tests/review.rs` (Rune `Runtime`) | 8 passed, 0 failed |
| `t3-store` (lib) | 20 passed, 0 failed |
| `t3-timeline-cards` (lib) | 25 passed, 0 failed |

New tests by invariant:

- Versioned card, shots, flags: `review_card_dialog_maps_version_shots_and_flags` (shim),
  `the_review_card_shows_version_shots_and_none` (Rune runtime).
- Strict server validation (finding 1): `a_review_answer_is_checked_against_the_cards_version`
  (shim) now refuses `{}`, other-only/unknown ids, an empty answer object, reference-only picks,
  unoffered picks, malformed `picked`, `none` with picks, and notes for unpicked/None choices.
- Viewer reuse (zoom / keyboard): `a_shot_opens_the_shared_viewer_that_steps_and_zooms`
  (opens from `media-design-A-a-desktop`, Right steps to `A mobile (2/2)`, click zooms to
  `Zoom out`, Escape closes).
- Shot alt accessibility (finding 4): `the_review_card_shows_version_shots_and_none` asserts the
  thumbnail accessible label is `shot.alt` (`Auto account desktop mock with one suggested
  account`) and falls back to the shot label (`A mobile`) without alt.
- Multi-select, none, per-choice and shared comments: `a_review_card_keeps_picks_and_its_shared_comment`,
  `a_review_answer_carries_version_none_and_per_choice_notes`, `a_reference_choice_is_read_only_on_a_review_card`,
  `picking_a_choice_shows_its_comment_and_none_takes_it_back`, `per_choice_comments_survive_a_card_that_goes_away`,
  `unsent_review_comments_go_back_to_the_composer_when_the_card_goes_away`.
- Notes only for picked choices (finding 3): `notes_for_unpicked_choices_or_after_none_are_not_sent`
  (requests answer, unpick/None/single-select switch) and
  `a_review_answer_shows_notes_only_on_picked_choices` (timeline read model).
- Single-select None control (finding 7): `a_single_select_review_card_still_offers_none_of_these`
  (Rune runtime: radio choices still show `none-of-these`, clicking it clears picks).
- Stale version / multi-question render (finding 5): `a_new_card_version_keeps_the_draft_and_marks_it_stale`
  (requests state), `a_new_version_keeps_the_draft_and_warns_it_changed` (Rune runtime),
  `a_new_multi_question_version_renders_counts_immediately` (Rune runtime: header immediately
  shows `1/2` and the footer says `Next question` after the card gains a question),
  `a_review_answer_is_checked_against_the_cards_version` (shim),
  `a_review_card_is_version_bound_once_only_and_read_only_on_the_host` (host, stale decide refused,
  dialog stays pending, no history written).
- Once-only bound to thread/session/version: `a_review_answer_is_bound_to_its_card_version`
  (`Outbox::begin_bound`, second submit refused for the same request and for a new version),
  `a_submitted_review_is_recorded_once_and_survives_the_dialog_closing` (shim record once,
  `has_submitted_review`), host duplicate decide refused with `already submitted`.
- Reconnect/reopen persistence (finding 2): `a_submitted_review_survives_a_host_restart_and_reopen`
  (host: `review-history.json` written, reloaded in a new `Core`, returned as `reviewHistory` in
  the thread detail, duplicate decide refused), `a_review_submit_through_the_shim_survives_reconnect_and_refuses_a_resubmit`
  (shim: submit through the shim's `orchestration.dispatchCommand` request path against a loopback
  host, second submit refused with `this review card was already submitted`, and a cold `ShimState`
  hydrates the read-only item + once-only marker from host detail and refuses both a replayed
  dialog and a resubmit), and the stateful UI capture `review-reopen-light/dark.png`.
- Immutable history / reopen: `a_review_answer_keeps_its_picks_notes_and_version` (timeline read
  model), shim keeps `questionAnswer` after `on_dialog_closed`.
- Cancellation (finding 6): `a_cancelled_review_closes_read_only_without_an_answer` (shim closes
  without `questionAnswer`, no submitted record) and `a_cancelled_review_decision_records_no_history`
  (host: `cancelled: true` without `cardVersion` removes the dialog but writes no `review_history`
  and no file).

Second gate findings (round 2):

- Reissued card version (1): `a_reissued_review_card_uses_the_new_version_and_persists_normalized_questions`
  (host: v2 then same id v3 replaces the pending dialog; v2 refused as stale, v3 accepted once,
  duplicate refused); the shim submit test now reissues the same id at v3 and asserts one item /
  one request, stale v2 never reaches the host, v3 accepted, duplicate refused.
- Normalized persistence (2): the reissue/restart host test sends snake_case
  `multi_select`/`allow_custom_answer`, a string option, and an `attachment_id` shot, then restarts
  `Core` and asserts camelCase `multiSelect`/`allowCustomAnswer`, object option, and `attachmentId`
  in `review-history.json`; the shim restart test hydrates raw questions and asserts the same.
- Host+shim protocol integration with fake OmO (3): `review-integration.ts` with `fake-omo.ts` +
  `fake-omo.cmd` starts the compiled `helmr-host.exe` (engine=omo, `--omo-bin fake-omo.cmd`) and
  `helmr-t3shim.exe`, drives the shim WebSocket RPC (`message.dispatch`, subscription,
  `runtime-request.respond`), and runs v2 -> same-id v3 reissue -> stale v2 refused -> v3 accepted
  once -> duplicate refused -> host+shim process restart -> read-only item restored with normalized
  questions; log in `integration-review.log` (`INTEGRATION_EXIT=0`, `INTEGRATION PASS`). OmO is a
  stand-in, not the real OmO; scene captures remain supplemental rendering evidence.
- Single-select no auto-submit (4): `a_single_select_review_choice_waits_for_submit` (answer unit,
  `settles` false — fails on pre-fix code) and `a_single_select_review_option_does_not_auto_submit`
  (Rune runtime: clicking `option-0` keeps the card open, reveals `note-design-0` and the
  `Submit answer` button, with no error alert).
- Existing pending item hydration (5): `hydrating_review_history_completes_an_existing_pending_item`
  (shim: pending item + dialog + request become one completed read-only item with the persisted
  answer/version; dialog and pending request cleared).
- Deletion cleanup (7): `deleting_threads_forgets_review_history_and_reuse_starts_empty` (host:
  `delete_thread` and `delete_project_now` remove matching review history, persist the empty file,
  and a recreated thread id starts with `reviewHistory: {}`).

Third gate findings (round 3):

- Per-thread history identity (1): `two_threads_can_share_a_dialog_id_without_crossing_history`
  (host: two threads each receive the same dialog id, `decide` with `threadId` consumes the right
  pending dialog, both reviews are accepted and attached only to their thread, duplicate on the
  same thread is refused, and a host restart keeps both scoped histories).
- Custom-answer policy (2): `a_review_card_with_custom_answers_disabled_sends_no_comment_or_notes`
  (requests answer), `a_review_card_without_custom_answers_hides_its_comment_fields` (Rune runtime:
  no `answer-design`, no `note-design-1`), `review_custom_answer_and_label_value_rules_are_consistent`
  (shim: comment and notes rejected when `allowCustomAnswer:false`), and timeline
  `label_only_values_are_trimmed_and_custom_answers_respect_the_card` (read model hides them).
- Padded label-only options (3): normalizers in host and shim assign the trimmed label as `value`;
  `a_padded_label_only_option_uses_its_trimmed_value_everywhere` (client), shim rule test
  (canonical pick accepted, raw padded pick rejected, explicit `" c "` kept exact), timeline
  `option_key` test, host reissue test with `" B. One picker "`, and the integration
  `fake-omo.ts` question uses the padded string option and asserts `label=" B. One picker "`,
  `value="B. One picker"`.

Fourth gate findings (round 4):

- Evidence scope (1): this README rescopes all evidence to component/protocol-level behavior and
  documents the built `t3code` app + real OmO path as unverified; no live-product claim remains.
- Malformed history load (2) and legacy migration (3):
  `load_review_history_skips_malformed_and_drops_entries_without_thread_id` (host: non-object
  entries are skipped/logged without panicking; a legacy dialog-keyed entry with `threadId`
  migrates to its `(thread, dialog)` key and gains `dialogId`; an entry without `threadId` is
  dropped/logged).
- Scoped no-dialog fallback (4): the two-thread host test also asserts a thread with no history
  and no pending dialog gets `no pending dialog` (not another thread's `already submitted`) for a
  shared dialog id.
- Sanitized evidence (5): all evidence logs in the final tree redact local device id, machine
  name, fingerprint, and user/worktree/temp paths; test and failure lines remain readable.
- Separate from Git approval: host test asserts projects/threads/`pending_feedback` unchanged;
  the only dispatched command in captures is `runtime-request.respond` (see capture logs).
- Missing asset: scene shot `c-missing` returns HTTP 404; card shows `Image unavailable`
  (`review-light.png`); viewer shows `This image could not be loaded.` + Retry
  (`review-missing-light.png`).

## Dark / light native captures

Built and run from the crate scenes with the Rune headless snapshot tool (`--realtime --snap`);
`T3_MODE=light` uses the app's own appearance mode, otherwise the app's dark theme.

```
cd apps/desktop-rune
CARGO_TARGET_DIR=<target-dir> \
  cargo +stable-x86_64-pc-windows-gnu build --offline \
  -p t3-requests --example requests-scene -p t3-timeline-cards --example timeline-cards-scene
cd crates/requests/evidence
EXE=<target-dir>/debug/examples/requests-scene.exe
TEXE=<target-dir>/debug/examples/timeline-cards-scene.exe
T3_MODE=light SCENE=review "$EXE" --realtime --at 2.5 --snap review-light.png 2> capture-light.log
T3_MODE=dark  SCENE=review "$EXE" --realtime --at 2.5 --snap review-dark.png 2> capture-dark.log
T3_MODE=light SCENE=review "$EXE" --realtime --script review-draft.json --at 4.0 --snap review-draft-light.png 2> capture-draft-light.log
T3_MODE=dark  SCENE=review "$EXE" --realtime --script review-draft.json --at 4.0 --snap review-draft-dark.png 2> capture-draft-dark.log
T3_MODE=light SCENE=review "$EXE" --realtime --script review-viewer.json --at 3.0 --snap review-viewer-light.png 2> capture-viewer-light.log
T3_MODE=dark  SCENE=review "$EXE" --realtime --script review-viewer.json --at 3.0 --snap review-viewer-dark.png 2> capture-viewer-dark.log
T3_MODE=light STALE=1 SCENE=review "$EXE" --realtime --script review-stale.json --at 4.5 --snap review-stale-light.png 2> capture-stale-light.log
T3_MODE=light SCENE=review "$EXE" --realtime --script review-missing.json --at 2.5 --snap review-missing-light.png 2> capture-missing-light.log
T3_MODE=light SCENE=review "$EXE" --realtime --script review-submit.json --at 5.0 --snap review-submitted-light.png 2> capture-submit-light.log
T3_MODE=light SCENE=requests "$TEXE" --realtime --script review-history.json --at 3.0 --snap review-history-light.png 2> capture-history-light.log
T3_MODE=dark  SCENE=requests "$TEXE" --realtime --script review-history.json --at 3.0 --snap review-history-dark.png 2> capture-history-dark.log
T3_MODE=light SCENE=review-flow "$TEXE" --realtime --script review-reopen.json --at 4.5 --snap review-reopen-light.png 2> capture-reopen-light.log
T3_MODE=dark  SCENE=review-flow "$TEXE" --realtime --script review-reopen.json --at 4.5 --snap review-reopen-dark.png 2> capture-reopen-dark.log
```

| capture | what it shows |
| --- | --- |
| `review-light.png`, `review-dark.png` | card at v2: Recommended A, shot groups (Desktop/Mobile, Light/Dark), missing C shot fallback, Reference D, None of these, shared comment, Submit |
| `review-draft-light.png`, `review-draft-dark.png` | B picked, per-choice comment "Keep one shared button", shared comment "B, with A's spacing" |
| `review-viewer-light.png`, `review-viewer-dark.png` | shared viewer on `A desktop (1/2)` after `+` `+` (zoomed), Close, prev/next chrome |
| `review-stale-light.png` | STALE=1: server moved to v3, first submit refused with `stale review card: this card is at version v3, but the answer was written for v2`, stale banner shown, B pick and note kept, error line visible |
| `review-missing-light.png` | viewer opened on the 404 shot: `C updated (2/2)`, `This image could not be loaded.`, Retry |
| `review-history-light.png`, `review-history-dark.png` | answered review in the timeline, read-only: v2 + Read-only chips, picked B with check, comments, shot thumbnails (static fixture) |
| `review-reopen-light.png`, `review-reopen-dark.png` | stateful `review-flow` scene (stand-in server): submit B + per-choice note through the production `answer_questions` call path, reopen the thread on a fresh subscription, expand the read-only timeline card (v2 + Read-only, B checked, note + shared comment, thumbnails), then attempt a resubmit which the stand-in server refuses |

Capture logs: `capture-*.log` (Rune frame stats + `SENT`/`REVIEW submit` lines).
`capture-reopen-light.log` / `capture-reopen-dark.log` show the logged sequence:
`REVIEW ui submit` -> `REVIEW submit {...picked:["B"]...notes:{"B":...}}` -> `REVIEW ui submit ok=true`
-> `REOPEN close/open thread=crew` -> a fresh subscription renders the read-only card ->
`REVIEW ui resubmit` -> `REVIEW refused duplicate` -> `REVIEW ui resubmit ok=false`.
`capture-stale-light.log` and `capture-submit-light.log` show the submitted payload:

```
{"type":"runtime-request.respond","requestId":"r1","answers":{"design":{"version":"v2","picked":["B"],"none":false,"comment":"B, with A's spacing","notes":{"B":"Keep one shared button"}}}}
```

`review-submitted-light.png` was captured (card disappears once the server resolves the request,
showing the empty composer) and removed as uninformative; `capture-submit-light.log` is kept.

## Failures and retests (record)

1. Failing-first for `answer.rs` (before implementation): 4 failed, 8 passed.
   - `a_reference_choice_is_read_only_on_a_review_card`: `assertion failed: asking.pick(...).is_none()`
   - `a_review_card_keeps_picks_and_its_shared_comment`: `the comment does not clear the pick`
   - `a_review_answer_carries_version_none_and_per_choice_notes`: `left: {"design":["B"]}` vs structured object
   - `an_unanswered_review_card_cannot_be_submitted`: `left: Some({"design": []})`, `right: None`
   Retest after implementation: all pass.
2. First run of `tests/review.rs`: 4 failed.
   - `the_review_card_shows_version_shots_and_none` and `a_new_version_keeps_the_draft_and_warns_it_changed`:
     version label rendered `vv2` (`format!("v{version}")` on a version already named `v2`); changed
     both card and history to show the version id as-is.
   - `picking_a_choice_shows_its_comment_and_none_takes_it_back`: `cannot click "option-3" ... clipped
     outside visible bounds [16, 56, 728, 580]`; enlarged the test window to 760×1500.
   - `a_shot_opens_the_shared_viewer_that_steps_and_zooms`: `Escape closes the viewer` failed because
     `media-viewer` is a persistent empty overlay layer; assert on the `stage` dialog instead.
   Retest: 4 passed.
3. Stale scene: the stand-in server first compared `written != version`, but the submitted version
   equalled its initial version, so the first submit was accepted instead of rejected. Fixed to
   reject the first submit when `STALE=1`, bump to `v3` and resend the card; recaptured
   `review-stale-light.png` (banner + server message + kept draft).
4. Test compilation: two new test assignments used `From<&str>` for `TextEdit`/`String`; fixed to
   `TextEdit::new(..)` and `.to_owned()`. Full suite rerun: green.
5. Scripted evidence run: `{"type":"key","name":"Right"}` did not step the viewer shot in the
   headless realtime capture (a `"next"` tap collided with the card's disabled submit key of the
   same name). Keyboard stepping is covered by the passing Rune `Runtime` test
   `a_shot_opens_the_shared_viewer_that_steps_and_zooms`; the viewer screenshots use the `+` zoom
   keys and the thumbnail open.
6. Formatting: `cargo +1.99.1-x86_64-pc-windows-msvc fmt --all -- --check` is clean after
   `cargo fmt --all`. Whole workspace: `cargo +stable-x86_64-pc-windows-gnu check --offline
   --workspace` finished `CHECK_EXIT=0`; only pre-existing manifest warnings in `helmr-ui`,
   `t3-backend` and `t3-usage` (unused dependencies), none in the changed crates. Clippy was not
   run: `cargo-clippy.exe` is not installed for the GNU host toolchain used to build/tests here,
   and the MSVC toolchain has no linker/CRT on this host.
7. Review rework (findings 1-7): first run after the fixes failed two new tests for test-only
   mistakes, not production behaviour: the shim submit test called `handle_request` with the bare
   `runtime-request.respond` tag instead of `orchestration.dispatchCommand` + payload `type`
   (`unhandled call runtime-request.respond`, then `unhandled command type ""`), and the
   timeline-cards note test passed the `{"notes": ...}` wrapper instead of the inner notes map
   (`left: None`). Both test harness bugs were fixed; all suites pass. The first `review-flow`
   capture also printed `REVIEW ui submit ok=false` because the stand-in matched the wrong RPC tag;
   fixed to match `orchestration.dispatchCommand`/`runtime-request.respond`, then the capture ran
   green. Shot thumbnails in `review-flow` first showed `Image unavailable` because the fixture
   used relative URLs; switched to attachment ids like the existing timeline fixture, recaptured.
8. Pre-fix failing evidence (`failing-first.log`): each new regression group was run against the
   `5b3ce1a` production code with the fix commit's tests/fixtures present. For requests/Rune the
   committed tests were run directly; for host/shim (whose production APIs gained helpers) an
   equivalent probe with the same assertions was appended to the pre-fix file. Observed failures:
   shim `{}` answer returned `Ok(Some("v2"))` (`an empty answer map must be refused`); answer notes
   were sent for unpicked choices (`B was never picked` included); single-select review cards had
   no `none-of-these`; stale two-question header/footer lacked `1/2` and `Next question`;
   thumbnail label was `Preview A desktop` instead of the alt text; cancelled host decide wrote a
   `review_history` entry with `answers: null`; host review history vanished after a restart.
9. Round 2 compile: the new shim hydration test compared `item.id` with `Option<String>` from
   `on_dialog`; fixed to `item_id.as_deref()`, test suites green. The integration harness first
   passed on its first run after the fixes (`STEP 1..7 ok`, `INTEGRATION PASS`, `INTEGRATION_EXIT=0`).
10. Round 2 failing-first (`failing-first-round2.log`, against `3eba728`): host reissue test saw
    two pending dialogs (`left: 2, right: 1`); deletion test failed `delete_thread forgets the
    review`; cancel-without-cardVersion probe returned `stale review card: ... older version`;
    shim hydration left the existing item `pending` instead of `completed`; requests unit test
    failed `clicking a review option never auto-submits`. In the headless Rune `Runtime` the
    pre-fix runtime probe did not observe the `after()` timer firing, so the load-bearing
    no-auto-submit assertion is the answer unit test; the runtime test still covers the card
    staying open with its note field and Submit button.
11. Round 3 rework: the new two-thread host test first exposed that `on_extension_ui` replaced
    pending dialogs by dialog id globally (`left: 1, right: 2` pending dialogs); replacement is
    now scoped to `(thread, dialog)`. The same test then called `persist()` before reopening the
    host so the two manually-created threads were on disk. The integration harness first failed
    STEP 5 because it looked up the old dialog-keyed history entry; it now selects the entry by
    `dialogId` + `threadId` from the `(thread, dialog)`-keyed file (`INTEGRATION PASS` on rerun).
12. Round 3 failing-first (`failing-first-round3.log`, against `ecf0688`): requests answer test
    still sent `comment`/`notes` when `allow_custom_answer:false` and `value()` returned `" A "`
    instead of `"A"` for a padded label-only option; shim rule test saw `Null` instead of
    `"A"` for the normalized label-only value; host probe for thread B sharing thread A's dialog
    id returned `Err("this review card was already submitted")`.
13. Round 4 rework: the first full test link failed with `No space left on device` on the shared
    cargo target; removing its `debug/incremental` cache freed ~9.8G, then the full suite and
    integration reran green. Evidence logs were re-sanitized after the final runs.

## Host+shim protocol integration with fake OmO (round 2/3)

`integration-review.log` is produced by the automated Bun harness `review-integration.ts` using
`fake-omo.ts` through `fake-omo.cmd` as an OmO-style JSONL dialog source (not the real OmO):

```
cd apps/desktop-rune
CARGO_TARGET_DIR=<target-dir> \
  cargo +stable-x86_64-pc-windows-gnu build --offline -p helmr-host -p helmr-t3shim
cd crates/requests/evidence
HELMR_BIN_DIR=<target-dir>/debug \
  bun review-integration.ts > integration-review.log 2>&1
```

The harness runs the compiled host and shim binaries; it verifies the v3 reissue, stale v2
refusal, once-only v3 submit, normalized `review-history.json` stored under its
`(thread, dialog)` key, full host+shim restart rehydration, and refusal after restart. Its fake
OmO question also carries a padded label-only string option (`" B. One picker "`) and the harness
checks the normalized `label`/`value`. The scene captures (`requests-scene`,
`timeline-cards-scene`) stay as supplemental component-rendering evidence.

## Unverified / limits

- The built `t3code` desktop app was not run against the real OmO engine. Every PNG capture is
  from the example scene binaries with stand-in servers; the integration harness uses a fake OmO
  speaking the same JSONL RPC protocol. Whether real OmO emits this review schema or accepts the
  converted `{selected, text, notes, none}` answer (especially `notes`/`none`) is **unverified**.
- Review history and once-only markers now persist across a host restart (`review-history.json`)
  and are rehydrated into a restarted shim from thread detail `reviewHistory`; covered by host and
  shim tests plus the stateful scene reopen capture. Other shim state (non-review items, pending
  dialogs) is still rebuilt from the host as before; a restart with a still-pending review dialog
  was not exercised in the built `t3code` app.
- Clippy and the packaged `t3code` desktop binary were not run; see item 6 above. The whole
  workspace passes `cargo check`. Failing-first logs are sanitized in the final tree; earlier git
  commits still contain the original unsanitized logs because commit history is kept as required.
