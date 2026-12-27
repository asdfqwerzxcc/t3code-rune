# Design-review card — evidence (lane `helmr-design-review`)

Re-scoped review card on the existing T3 Question/QuestionOption card and the shared image viewer
(`timeline-user`), base `abaa948`, local fork only. No Threadbear, GitLab, Dori or OpenCode server
is required. Nothing here touches Git approval or Git state.

## What changed

- `store/src/model/item.rs`: `Question.version` (card version id); `QuestionOption.shots`
  (`Vec<QuestionShot>` with `id`, `group`, `label`, `caption`, `attachmentId`/`url`, `alt`),
  `recommended`, `reference`; `Question::is_review()`, `QuestionOption::pickable()`.
- `requests/src/answer.rs`: review answers `{ version, picked, none, comment, notes }`; reference
  options cannot be picked; picks and the shared comment no longer clear each other on a review
  card; per-choice notes; explicit "None of these"; `unsent_notes` keeps notes for cancellation.
- `requests/src/state.rs`: `Answered::sync` follows the request item to a new version, keeps the
  draft and marks it stale; `Outbox::begin_bound` binds the once-only submission to the card
  version; unsent notes return to the composer when a card goes away without an answer.
- `requests/src/send.rs`: submits with the card version bound; surfaces the server's own error
  (e.g. `stale review card: ...`) instead of a generic failure.
- `requests/src/question.rs`: version chip, shot groups opening the shared `timeline-user` viewer
  (zoom, pan, arrows, Escape), Recommended/Reference chips, disabled reference choice, per-choice
  comment field on a picked choice, None of these, shared comment, stale-version banner.
- `helmr-t3shim/src/main.rs`: maps review version/shots/flags from the dialog into T3 questions;
  validates the submitted version against the dialog; once-only guard per dialog; records the
  accepted answer as `questionAnswer` + `reviewVersion` on the item (immutable history) and pushes
  the updated item to clients; plain questions behave as before.
- `helmr-host/src/main.rs`: keeps `PendingDialog.version`; `decide` rejects a stale `cardVersion`
  without consuming the dialog, rejects a duplicate submission, and keeps the accepted review in
  `review_history` (insert-only) without touching projects/threads or approvals.
- `timeline-cards/src/answered.rs`: answered review cards render read-only (version, Read-only,
  picks with check, Recommended/Reference, shot thumbnails that still open the viewer, per-choice
  and shared comments).
- Fixtures/scenes: `store::fixtures::review` (`fixtures.review`, `fixtures::review_version`),
  `requests-scene` `SCENE=review` (synthetic PNG shots over loopback HTTP, `STALE=1`, `T3_MODE`),
  `timeline-cards-scene` `SCENE=requests` item `request-review`.

## Tests (command and result)

```
cd apps/desktop-rune
CARGO_TARGET_DIR=C:/Users/USER/.dori/repos/t3code-rune/apps/desktop-rune/target \
  cargo +stable-x86_64-pc-windows-gnu test --offline \
  -p t3-store -p t3-requests -p t3-timeline-cards -p helmr-host -p helmr-t3shim
```

Result (`test-run.log`, `TEST_EXIT=0`):

| crate / target | result |
| --- | --- |
| `helmr-host` (bin) | 71 passed, 0 failed |
| `helmr-t3shim` (bin) | 31 passed, 0 failed |
| `t3-requests` (lib) | 26 passed, 0 failed |
| `t3-requests` `tests/review.rs` (Rune `Runtime`) | 4 passed, 0 failed |
| `t3-store` (lib) | 20 passed, 0 failed |
| `t3-timeline-cards` (lib) | 23 passed, 0 failed |

New tests by invariant:

- Versioned card, shots, flags: `review_card_dialog_maps_version_shots_and_flags` (shim),
  `the_review_card_shows_version_shots_and_none` (Rune runtime).
- Viewer reuse (zoom / keyboard): `a_shot_opens_the_shared_viewer_that_steps_and_zooms`
  (opens from `media-design-A-a-desktop`, Right steps to `A mobile (2/2)`, click zooms to
  `Zoom out`, Escape closes).
- Multi-select, none, per-choice and shared comments: `a_review_card_keeps_picks_and_its_shared_comment`,
  `a_review_answer_carries_version_none_and_per_choice_notes`, `a_reference_choice_is_read_only_on_a_review_card`,
  `picking_a_choice_shows_its_comment_and_none_takes_it_back`, `per_choice_comments_survive_a_card_that_goes_away`,
  `unsent_review_comments_go_back_to_the_composer_when_the_card_goes_away`.
- Stale version: `a_new_card_version_keeps_the_draft_and_marks_it_stale` (requests state),
  `a_new_version_keeps_the_draft_and_warns_it_changed` (Rune runtime),
  `a_review_answer_is_checked_against_the_cards_version` (shim),
  `a_review_card_is_version_bound_once_only_and_read_only_on_the_host` (host, stale decide refused,
  dialog stays pending, no history written).
- Once-only bound to thread/session/version: `a_review_answer_is_bound_to_its_card_version`
  (`Outbox::begin_bound`, second submit refused for the same request and for a new version),
  `a_submitted_review_is_recorded_once_and_survives_the_dialog_closing` (shim record once,
  `has_submitted_review`), host duplicate decide refused with `already submitted`.
- Immutable history / reopen: `a_review_answer_keeps_its_picks_notes_and_version` (timeline read
  model), shim keeps `questionAnswer` after `on_dialog_closed`, `review-history-light/dark.png`.
- Cancellation: `a_cancelled_review_closes_read_only_without_an_answer` (shim closes without
  `questionAnswer`, no submitted record).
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
CARGO_TARGET_DIR=C:/Users/USER/.dori/repos/t3code-rune/apps/desktop-rune/target \
  cargo +stable-x86_64-pc-windows-gnu build --offline \
  -p t3-requests --example requests-scene -p t3-timeline-cards --example timeline-cards-scene
cd crates/requests/evidence
EXE=C:/Users/USER/.dori/repos/t3code-rune/apps/desktop-rune/target/debug/examples/requests-scene.exe
TEXE=C:/Users/USER/.dori/repos/t3code-rune/apps/desktop-rune/target/debug/examples/timeline-cards-scene.exe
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
```

| capture | what it shows |
| --- | --- |
| `review-light.png`, `review-dark.png` | card at v2: Recommended A, shot groups (Desktop/Mobile, Light/Dark), missing C shot fallback, Reference D, None of these, shared comment, Submit |
| `review-draft-light.png`, `review-draft-dark.png` | B picked, per-choice comment "Keep one shared button", shared comment "B, with A's spacing" |
| `review-viewer-light.png`, `review-viewer-dark.png` | shared viewer on `A desktop (1/2)` after `+` `+` (zoomed), Close, prev/next chrome |
| `review-stale-light.png` | STALE=1: server moved to v3, first submit refused with `stale review card: this card is at version v3, but the answer was written for v2`, stale banner shown, B pick and note kept, error line visible |
| `review-missing-light.png` | viewer opened on the 404 shot: `C updated (2/2)`, `This image could not be loaded.`, Retry |
| `review-history-light.png`, `review-history-dark.png` | answered review in the timeline, read-only: v2 + Read-only chips, picked B with check, comments, shot thumbnails |

Capture logs: `capture-*.log` (Rune frame stats + `SENT`/`REVIEW submit` lines).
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
   --workspace` finished `CHECK_EXIT=0` (2m52s); only pre-existing manifest warnings in
   `helmr-ui`, `t3-backend` and `t3-usage` (unused dependencies), none in the changed crates.
   Clippy was not run: `cargo-clippy.exe` is not installed for the GNU host toolchain used to
   build/tests here, and the MSVC toolchain has no linker/CRT on this host.
7. `--locked` was not used for the test command because adding the workspace dependency
   `t3-timeline-user` to `t3-requests` (and dev-dependency `t3-settings-appearance`) changed
   `Cargo.lock`; the lock file was updated offline and contains no new external packages.

## Unverified / limits

- The real OmO `question` dialog path for review cards was not exercised end to end (stand-in
  server and unit tests only). `omo_question_answers` translates the review answer to
  `{selected, text, notes, none}` and the host forwards it as before, but OmO accepting the extra
  `notes`/`none` fields is unverified.
- Host `review_history` and shim `submitted_reviews` are in-process; they survive dialog close,
  reconnect and reopening the thread within the session, but not a full host/shim restart.
- Clippy and the packaged `t3code` desktop binary were not run; see item 6 above. The whole
  workspace passes `cargo check`.
