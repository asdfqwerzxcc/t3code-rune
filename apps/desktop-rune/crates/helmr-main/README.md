# HelmR mode (real T3 Code Rune UI on our Rust host)

This crate is the small launcher seam for HelmR mode. It does **not** render its own UI.

HelmR is the built-in default runtime of the real `t3code` desktop binary. Normal launch (no
`HELMR_MODE` or `HELMR_SPAWN_HOST` needed):

1. starts `helmr-host` (real `omo` engine + thread/session state) in a durable per-user state folder;
2. starts `helmr-t3shim` — a localhost HTTP + Effect-RPC WebSocket adapter translating the
   orchestration methods the real T3 UI uses into `helmr-host`'s JSONL protocol;
3. sets `T3_URL` / `T3_TOKEN` so the normal T3 backend attaches to the shim, then registers the
   **real** T3 crates (`t3-store`, `t3-sidebar`, `t3-timeline`, `t3-composer`, `t3-requests`, ...).

There is no bundled T3 Node server anymore: `t3-backend` keeps only client connections and attaches
to the HelmR shim (or saved remote environments), and packaging stages `t3code`, `helmr-host` and
`helmr-t3shim` together without Node. Explicit developer overrides remain: `HELMR_HOST_ADDR`
(attach to an existing host), `HELMR_MAIN_STATE_DIR`, `HELMR_CWD`, `HELMR_NO_SEED_THREAD`,
`HELMR_FIXTURE`, `HELMR_PERMISSION_PRESET`, and pre-set `T3_URL`/`T3_TOKEN` to attach to an
existing `helmr-t3shim`.

## Current milestone (milestone 19)

T3-style cleanup of the HelmR surfaces and the M18 duplicate-send fix:

- **Dori bot surfaces**: the `bot-dori` status seed is a compact human status (Lead/Duty/Supervisor
  state words + open lanes, backlog/decide, approvals, inbound files; no transport refs, pids or
  unit lists). The chat draws it as a compact status card instead of a bullet markdown dump; user
  messages and Dori replies are the only bubbles. While a HelmR inbound row waits for Dori the chat
  shows a typing placeholder (`Waiting for Dori…`); a failed push shows `Not sent to Dori` with the
  real reason; an answered row shows the reply bubble and the placeholder disappears. The sidebar
  Dori row shows the real last reply + time and a small bridge label (`Waiting for Dori` /
  `Not sent`), with no aggregate summary and no unread badge. The details panel has a compact Dori
  status section plus Inbound; Inbound rows show sender, source chip, time and preview without
  duplicate channel/sender labels. `dori_status` includes the inbound snapshot, and the shim pushes
  refreshed bot records on sends and inbound changes.
- **Idempotent duplicate sends**: a deduped `dori_chat_send` (same message id or same text within
  3 s) returns the existing row state without appending another user/status bubble, without a
  second push, and the shim resolves the optimistic UI bubble through a message alias keyed by the
  duplicated message id. One inbound row, one push, one chat bubble.
- **Machines**: hc remote cards show a short `Offline · retry in 3m` status parsed from the
  `next try in N s` hint; the full raw cause (target still redacted) is shown in Details. `Unpair`
  leaves the card header and lives in the card overflow menu and Details, both behind a confirm.
  The compact `Low disk:` warning and real telemetry bars stay.
- **Settings**: General says `HelmR` (not `T3 Code Rune`) in HelmR mode; HelmR-hidden General
  rows are also removed from settings search. Providers render as rows (`Authenticated · 52
  models`) with a `Models` toggle that expands a chip list of the real catalog; no `driver:` term and
  no setup/auth actions.
- **Usage (real data)**: the Usage page stays in HelmR and opens from Ctrl+U, the sidebar link,
  the command palette and `/usage`. `helmr-host` answers `usage_summary` by aggregating the real
  OmO session transcripts in `<state-dir>/sessions/**/*.jsonl` (assistant `usage` records: input,
  output, cache read/write, reasoning, cost) into the T3 `server.getUsageSummary` contract (day /
  hour buckets, provider/model breakdown, real token and USD totals). Provider rate limits and
  quotas are not fabricated: no limit source is reported, so the Limits view stays honest.
- **Glass sidebar experiment**: in HelmR the window requests Win11 Mica over a transparent surface;
  the left sidebar surface becomes translucent (`canvas` at 0.74 alpha) while the main content stays
  opaque. Any inactive backdrop (Windows 10, software rendering, policies), unfocused window, or
  reduced-transparency setting falls back to the solid theme fill.

## Earlier milestone (milestone 18)

Minimal inbound-only Dori conversation:

- **HelmR -> Dori inbound source**: sending from the real T3 Dori chat writes a real Dori
  `state/inbound/<id>.json` record in the configured Dori home with the gateway catch-up shape
  (`id`, `channel: "helmr"`, `author: "helmr"`, `username: "HelmR"`, ISO `timestamp`,
  `content`, `attachments: []`, `replyTo: null`) and pushes to Dori with the real CLI:
  `dori send <target> --text "[INBOUND helmr] channel=helmr msg=<id> from=HelmR
  reply_to=<inbound-file>\n<text>\nReply with: bun \"<helper>\" <id> \"<reply text>\""`.
  The target defaults to `lead` when the local Dori home exists; `HELMR_DORI_BRIDGE_TARGET` /
  `--dori-bridge-target` overrides it (e.g. an isolated lane). Text is sanitized/capped at 4000
  chars; repeated sends with the same message id or the same text within 3 s do not create or
  push another inbound. The shim's Dori chat records an honest pending/failed status message
  (`Queued for Dori lead (inbound …). Waiting for reply.` / failure reason); no fake reply.
- **Dori -> HelmR reply helper/outbox**: the host writes `<state-dir>/helmr-reply.cjs` at
  runtime (no hardcoded machine paths). Dori runs `bun <helper> <inboundId> "<reply text>"`
  (or pipes text on stdin); the helper appends a JSONL entry to `<state-dir>/dori-replies.jsonl`.
  A host watcher thread polls that HelmR-owned outbox every 250 ms, appends the reply to the
  `bot-dori` chat as a real assistant message, marks the inbound item `answered` +
  `replyStatus: "delivered"`, broadcasts the live T3 UI update, and persists processed reply ids
  in `bot-inbound.json` so duplicate lines/restarts are safe. Replies written while the host is
  down are applied on the next start. No live Dori lead transcript is polled and no Discord
  dependency is added for replies; M17 paired-device inbound/outbound and Dori read-only status
  remain.
- **UI**: HelmR-sourced inbound rows show `You`/`HelmR`, waiting/failed push state, no self-reply
  actions, and the delivered Dori reply as `Dori: <reply>` with `Answered · Reply delivered`.
  Existing Dori status chat/Inbound actions for paired/Dori sources and the M17b HelmR bot cleanup
  remain unchanged.

## Earlier milestone (milestone 17)

HelmR Dori bot adapter and persistent Inbound inbox:

- **Dori bot in the real T3 bots UI**: the host creates a `bot-dori` thread whose first
  assistant message is a compact real status summary from local Dori state (roles/lead/duty,
  supervisor + heartbeat, open/all lanes, open backlog/decisions, pending SOP approvals, inbound
  file count). The shim maps `bots.subscribe` and the bot's chat to it; the bot appears under
  Bots in the real T3 UI with the real T3 bot chat/composer. `botsEnabled` is exposed in the
  HelmR server settings snapshot. Dori chat sends route to the real `dori send <target> --text`
  CLI only when `--dori-bridge-target` is configured, with `DORI_HOME` set to the host's
  configured Dori home; without it the bot answers honestly that the bridge is not configured.
- **Persistent per-bot Inbound store**: `helmr-host` keeps `bot-inbound.json` with id, bot,
  source (`dori`/`helmr`/`paired-device`), channel, sender, sanitized text, receivedAt,
  dedupe key, status (`new` -> `seen` -> `answered`/`ignored`), reply text/status/action and
  paired-device origin. Text is capped at 4000 chars, control characters are stripped/whitespace
  collapsed, and duplicate dedupe keys return the existing row without a new row. Host commands:
  `inbound_list`, `inbound_add`, `inbound_sync_dori`, `inbound_seen`, `inbound_reply`,
  `inbound_ignore`, `inbound_outbox`. `inbound_sync_dori` imports newest JSON files from the
  configured Dori home's `state/inbound` (read-only) with `dori:<id>` dedupe keys.
- **Paired LAN source**: paired E2EE sessions now carry encrypted `bot_message` /
  `bot_message_ack|nack` / `bot_reply` frames. `device_send_message` sends to a connected
  paired device (offline returns an honest error and stores nothing); the recipient queues it as
  source `paired-device` with sender/origin/address, dedupes replays by `paired:<device>:<messageId>`,
  and its UI Reply/Approve/Reject routes the answer back over the same E2EE session. The sender
  records outbound status (`sent`/`acked`/`duplicate`/`replied`/`failed`).
- **Real T3 UI Inbound list**: the bot details panel shows `Inbound` with an unread `N new`
  badge; rows show sender/source/age/preview, selecting marks `seen`, and the selected item shows
  text/source/channel/sender/time, a reply field and `Reply`/`Approve`/`Reject`/`Ignore`
  actions; answered rows show `Answered · Reply delivered|queued|failed`, the reply and errors.
  The shim maps `bots.subscribeInbound`, `bots.inboundSeen`, `bots.inboundReply` and
  `bots.inboundIgnore` and pushes `inbound_changed` live.
- **M17b HelmR bot cleanup**: unsupported real T3 bot controls are hidden in HelmR mode
  (`is_helmr`): the sidebar/Bots/new-bot buttons and empty-state New bot, header Mute/Pause/More
  (and its Feed/Pet/Teach a motion/Bot settings/Show work/Clear chat/Put on desktop items),
  details Sessions/Start a session, Routines/Morning brief/Add a routine, Activity/Files/Memory/
  Skills/Secrets tabs, pet drawings, composer attachment button/drop target (Dori chat is
  text-only), palette New bot/New bot with chat/Put a bot on the desktop, and the thread menu
  "Watch with a bot…" action. Kept real in HelmR: Dori bot row/status/chat/composer, details
  toggle/close, Inbound list and Reply/Approve/Reject/Ignore, and palette "Go to bot…". Non-HelmR
  T3 bot behavior is unchanged.

## Earlier milestone (milestone 16)

T3-native UI and copy cleanup:

- **Pairing dialog** now uses T3's real `tabs` + `Dialog` + footer buttons: `Add device` title,
  built-in close, `This PC` / `Connect to device` tabs, compact `Code` + countdown + `LAN` row,
  compact peer card (name, fingerprint, `SAS`), `Approve`/`Reject` or `Confirm` in the footer,
  compact `Devices` list with Refresh icon, `Address`/`Code` inputs, and no explanatory
  paragraphs or status-sentence filler. Default tab is `Connect to device` (auto discovery).
- **Device cards** show one connection indicator line (`Connected` / `Connecting…` /
  `Reconnecting…` / `Offline` + age + address), summary `Direct LAN · Windows · Up …`, real
  CPU/RAM/Disk bars, Unpair/Details. Removed repeated `Direct LAN` status text, duplicate
  offline/silence line, duplicate local OS line, and synthetic `Paired state:` hc card wording
  (hc notes are now `hc version · state · age`). Low-disk warning is compact:
  `Low disk: {free} free ({name})`.
- **HelmR copy sweep**: removed the General Privacy/telemetry explanatory note (section hidden in
  HelmR), Threads `HelmR mode` explanatory section (unsupported settings already hidden), trimmed
  Providers empty/read-only lines to `No providers` / `Read-only`, Usage unavailable to one line
  `Usage unavailable in HelmR`, and shortened Git action HelmR notes. Required errors, state
  labels and a11y labels remain.

## Earlier milestone (milestone 15)

HelmR LAN direct device pairing (Goat2-style one-time code + mutual approval + E2EE):

- **Pairing protocol and host service**: `helmr-host` now persists a local device identity
  (id, sanitized name, ECDSA P-256 identity keypair, displayable fingerprint) in
  `device-identity.json` and paired records in `paired-devices.json`. Starting a pairing window
  shows a random 6-digit one-time code on a short-lived LAN TCP listener (private/link-local/
  loopback IPv4 only, never 0.0.0.0) with bounded TTL and UDP discovery beacon on the same LAN IP.
  The handshake uses ephemeral ECDH P-256, HKDF-SHA256, an HMAC code proof bound to the handshake
  transcript, and AES-256-GCM with strict sequence/AAD frames. Each side displays the peer name,
  fingerprint and a matching SAS and must approve before the record is persisted; reject, cancel,
  expiry and peer loss clean up without registering. Wrong codes are limited to 5 attempts per IP
  (30s lockout, window locked on the 5th), frame size caps and connect/read/write timeouts apply,
  and pairing codes/proofs/keys/SAS are never logged. Host commands: `pair_status`, `pair_start`,
  `pair_cancel`, `pair_discover`, `pair_connect`, `pair_approve`, `pair_reject`,
  `devices_list`, `device_status` (encrypted ping/pong latency), `device_unpair`.
- **Authenticated paired sessions and telemetry**: after mutual approval both sides run an
  identity-key-signed session handshake (fresh ephemeral ECDH + HKDF + AES-256-GCM, sequence
  replay protection) over a separate authenticated session endpoint (the pairing listener itself
  closes on success/timeout/cancel). Paired records track connected / reconnecting / offline with
  `lastSeen`, reconnecting after a peer drop/restart, and exchange real OS CPU/memory/disk/uptime
  telemetry every 2s. Unpair sends an encrypted acknowledged removal so both stores clear and links
  close.
- **Real T3 UI**: Machines page shows a HelmR `Add device` button opening a real pairing dialog
  with **This PC** (code, LAN address, countdown, pending peer name/fingerprint/SAS,
  Approve/Reject) and **Connect to device** (real LAN discovery list + Refresh, manual IP:port and
  6-digit code inputs, SAS confirmation). Paired cards show `Direct LAN` with a colored connection
  indicator (Connected/Connecting/Reconnecting/Offline), lastSeen, address, real CPU/RAM/Disk bars
  and a real Unpair button; the Machines page polls status while visible so indicators stay live.
  Existing local and read-only `hc` cards remain unchanged.
- **Boundary notes**: this is direct HelmR LAN pairing only (not Goat/PairBridge, not hc
  mutations). ExpressVPN/third-party LAN isolation or Windows Firewall blocks produce honest
  connect errors; third-party multi-machine / PairBridge authority remains external.

## Earlier milestone (milestone 14)

Queue/restart controls, real terminal reconnect, GOAT-style local telemetry and honest gaps:

- **Real queue/restart controls**: composer adds a real `Restart & send` action
  (`SendMode::Restart`) while a run is active; approval cards add a live `Stop generation`
  button that calls `run.interrupt {holdQueue:true}`; held queue entries render `Resume queue`
  and call `queue.resume`. Real T3 UI + real OmO verification: Restart & send interrupted an active
  eval run and completed the new prompt; Stop generation held both queued prompts and Resume
  delivered them in order. Composer Stop still uses `thread.stop` (clears the queue).
- **Terminal reconnect**: verified with an isolated host + real T3 UI; `v14-terminal-reconnect.sh`
  typed `HELMR_M14_BEFORE`, killed the shim, restarted a new shim on the same localhost port, then
  typed `HELMR_M14_AFTER`. New shim log shows `resume=true after=42 incremental=true
  snapshotSequence=42 historyChars=0 historyHasBefore=false`; the local terminal continued and the
  real host log contains both outputs with no full replay. The app still has no disconnect UI
  control; this test exercises the transport reconnect path by replacing the shim process.
- **GOAT-style local machine telemetry**: `helmr-host` reads real local OS memory
  (GlobalMemoryStatusEx), CPU (GetSystemTimes), disk (GetDiskFreeSpaceExW) and uptime on Windows;
  the shim adds a local machine card ahead of read-only `hc` remote cards, and the T3 Machines UI
  renders CPU/RAM/Disk bars and percentages for the local card. Remote cards show honest `—`
  when hc provides no telemetry (and only real hc fields otherwise). Real UI matched local OS
  sampling (RAM 61% vs OS 59.8%, Disk 94% vs 94.1%, real CPU 3%) while both `hc` machines were
  unreachable and showed dashes. Non-Windows hosts currently omit local telemetry.
- **Release/packaging check**: GNU release builds of `t3code`, `helmr-host` and `helmr-t3shim`
  completed and a dry-run stage via `packaging/common.sh` contained the three exes plus
  `resources/LICENSE`/`resources/package-type`, with no Node/server payload. Staged release launch
  attached the HelmR host+shim. The NSIS installer was not built because `makensis` is not
  installed; release binaries compile Rune without headless `--script/--snap` tooling, so release UI
  evidence is launch-attach only (full screenshots are from the debug build).
- **Pairing/ACP honesty**: pairing/connection settings remain hidden in HelmR mode
  (`helmr_allowed` excludes connections/access), Machines Add menu is hidden under HelmR, and
  shim `machines.add/remove/action` return an honest read-only error. No PairBridge crate/service
  exists in this repo or old helmr worktree; real `hc machine ls` currently lists two unreachable
  machines; no local ACP agent executable (`goose`, `devin`, `codex-acp`, etc.) is installed and
  the shim implements no ACP registry methods. These remain the next external-integration gaps.

## Earlier milestone (milestone 13)

Default architecture and Node server removal:

- `t3code`/main and `t3-helmr::enabled()` always launch HelmR. Normal state defaults to
  `<T3CODE_HOME or ~/.t3-code-rune>/helmr` in release builds (debug keeps its guarded temp/home
  location), and `HELMR_CWD` defaults to the process working directory with the home folder as
  fallback. Pre-set `T3_URL`/`T3_TOKEN` still attaches a developer/test run to an existing
  `helmr-t3shim` without overwriting it.
- Removed the bundled T3 Node server path: backend `own_server`/server supervisor/manifest/WSL
  server launch code is gone; `t3-backend` only manages connections (local HelmR shim, saved
  remote/SSH/cloud). Compatibility status APIs remain as honest `None` where UI expects a managed
  server. No `apps/server/package.json` include, no `node`/`node.exe`, no `resource-monitor`,
  no `apps/server/dist/bin.mjs`.
- Packaging (`common.sh`, Windows/Linux/macOS `build.sh`, NSIS) and CI no longer require `SERVER`
  or stage Node; they stage `helmr-host`/`helmr-t3shim` beside `t3code`. Obsolete
  `scripts/build-server.sh`, `scripts/stage.mjs` and `scripts/server-rev` are removed;
  `scripts/package.sh` uses `uname` instead of Node; `scripts/test-server.sh` now starts an
  isolated throwaway HelmR host+shim for example/test attach.
- Remote SSH pairing/tunnel client code and its remote-server launcher compatibility constants are
  intentionally kept; no local Node is needed for them. Safe fixtures under `apps/server` remain
  only where examples reference them; `apps/server/package.json` is removed.

## Earlier milestone (milestone 12)

M11 verification gaps, PR/Issues read-only polish and worktree origin base:

- **PR/Issues read-only polish**: `helmr-host` now serves real `pullRequests.diffFileContents`
  reads from the GitHub contents API (bounded 2 MiB, base64 text only, honest errors for deleted,
  binary, oversized or missing commits), maps real PR review comments and comment/review
  `gh_reactions` through the shim, raises PR list limit up to 500 with an honest `truncated` flag,
  and paginates real GitHub issue search with `nextCursors`. Real T3 UI verified: PR #378 README gap
  expanded to real file content; PR All-state Load more loaded PRs beyond the first 99; Issues Load
  more fetched the next cursor page; closed PR #1 Conversation rendered real cubic review comments
  with no mutation controls.
- **Worktree origin base**: `startFromOrigin:true` now resolves the real remote base in
  `helmr-host` by fetching `origin` and selecting `origin/HEAD` (or `origin/main`/`origin/master`/
  requested origin branch), with honest errors for missing/failed origin. Verified through the real
  T3 New-thread worktree flow against an isolated bare origin: host log shows
  `startFromOrigin=true`, thread base `origin/main`, worktree contains an origin-only commit that
  local `main` does not, and real OmO ran in that worktree.
- **Provider error and M11 closure**: host now turns a real OmO assistant `stopReason:"error"` /
  `errorMessage` into `run_error` instead of an empty completed turn. Real `deepseek-v4-pro`/auto
  returned provider 403 "Model access is disabled for deepseek-v4-pro in this workspace"; host
  surfaced it as `run_error`. Per-project default `glm-5.4`/auto returned `PROJ_A_M12_OK_ONLY`
  through the real T3 UI; a real mixed-model queue run queued a `glm-5.4` message during a
  `deepseek-v4.1-flash` turn and host applied the OmO model switch on delivery
  (`QUEUED_MIX_OK`). Composer Stop still sends `thread.stop` (clears queue); only the approval
  card stop calls `run.interrupt {holdQueue:true}` and restart remains store-API only, so those
  paths stay unit-tested. Terminal reconnect is unit-tested only because the local backend has no
  real disconnect UI path.

## Earlier milestone (milestone 11)

Queue completeness, per-project model/permission defaults, terminal polish and real OmO dialogs:

- **Host-owned durable queue**: `helmr-host` now owns follow-up queue entries itself instead of
  relying on OmO's in-process queue. Each entry stores its own text, image attachments,
  provider/model/runtime and revision; edit, cancel, reorder, send-now, held state and automatic
  advance after a completed turn all operate on host state and persist to `threads.json`. A
  `run.interrupt` with `holdQueue:true` marks queued entries held across stop/restart and
  `queue.resume` restarts with the first entry (with prior held flags restored on failure);
  non-held live OmO queue entries are still dropped honestly on host restart. Per-item model and
  runtime are applied when the queued prompt is actually sent. `deliveryIntent: "restart"` is
  implemented by stopping the active run and then sending the new message on the same thread.
  Real T3 UI + real OmO verified queue enqueue/edit and automatic sequential delivery of two
  queued prompts; host/shim unit tests cover per-item settings, held persistence/reload/resume,
  reorder/cancel and queue-held wire mapping. This fork's T3 UI has no control that sends
  `holdQueue:true` or `restart` (Stop sends `thread.stop`, which clears the queue; `restart`
  exists only in the store API), so those two protocol paths are unit-tested rather than UI-click
  tested.
- **Per-project defaults**: `projects.json` now persists per-project default provider/model and
  runtime/permission preset alongside `defaultThreadEnvMode`. Host `updateSettings` accepts
  `projectSettingsOverrides` with `defaultModelSelection` / `defaultRuntimeMode`, exposes them to
  T3, falls back to them on thread creation, and the project settings UI now shows the real
  Model row in HelmR mode. Real T3 UI created/work threads in two projects: Project A got
  `deepseek-v4-pro` + `auto`; Project B got `glm-5.4` + `ask` (OmO preset for
  `approval-required`) and ran a real OmO reply `PROJ_B_DEFAULT_OK`. Host tests verify persistence,
  reload, thread creation defaults and clearing overrides.
- **Terminal polish**: terminal label now reflects the actual configured shell
  (`HELMR_TERMINAL_SHELL` or PowerShell default) instead of a fixed `PowerShell` string; attach
  honours `resume`/`sessionGeneration`/`afterSequence`/`maxHistoryBytes` and returns an
  `incremental:true` snapshot only for a matching live generation and sequence. Real T3 UI with
  `HELMR_TERMINAL_SHELL="cmd.exe /Q"` showed `Command Prompt`, split into two real ConPTY panes
  (`term-1`, `term-2`) with `mod+d`, ran `echo HELMR_V11_TERMINAL_OK & echo %COMSPEC%`, showed the
  real output, and removed both panes/processes on exit. Incremental reconnect has unit coverage.
- **Real OmO dialog round-trips**: verified in real T3 UI through an isolated temporary extension
  loaded only via a test-only env hook (`HELMR_OMO_TEST_EXTENSION`, never shipped/discovered):
  OmO's RPC multi-question request arrived as two select dialogs (Color -> Blue, Database ->
  Postgres), the editor dialog was answered with `EDITED_BY_M11`, and the confirm dialog was
  accepted (`confirmed: true`). The model's final tool result contained all answers; real host log
  records the dialog requests/closures and `assistant_final` JSON.

## Earlier milestone (milestone 10)

Real read-only GitHub PR/Issues surfaces and real git push:

- **Real GitHub Pull requests (read-only)**: `helmr-host` resolves each project's GitHub remote
  from real `git config` (`origin` or another GitHub remote; HTTPS/SSH forms) and runs only
  read-only `gh pr list`, `gh pr view` and `gh pr diff` with bounded time/output. The shim maps
  real gh data into T3's `pullRequests.list/detail/activity/checks` contracts, adds the raw
  `/api/pull-requests/diff` route for the Code tab, and exposes the real PR link in HelmR.
  Project shell records now carry the real `repositoryIdentity` so T3 can resolve a PR to its
  project. Verified in the real T3 UI against `sisyphuslabs/dori-superagent`: list matched
  `gh pr list` open count (45) and real rows; PR #378 detail/checks, Timeline commit, and Code
  tab six-file diff matched `gh pr view`/`gh pr diff`; expanded file showed real diff lines.
  PR mutations are disabled by zero capabilities/permissions and honest RPC errors; no gh
  mutation command exists in host code. Missing gh CLI and no-GitHub-remote produce honest
  errors and no fake rows.
- **Real GitHub Issues (read-only)**: shim publishes the `issues` capability; host runs read-only
  `gh api search/issues` filtered to `is:issue` with state/label/assignee/involvement/text
  qualifiers, and `gh issue view` for detail/comments. Shim maps real issues into T3's
  `issues.list/detail/comments` with all create/edit/comment/close/label capabilities false and
  honest errors for attempted mutations. Verified against `sisyphuslabs/dori-superagent`: UI list
  matched `gh issue list` open count (52) and title/number/state data; issue #375 rendered its real
  body, comment and `Read-only` label with no add-comment/close/edit controls; no remote and missing
  gh CLI showed honest states.
- **Real git push / Publish path**: host `git status` now returns real remote/upstream/ahead/behind
  state; `git.runStackedAction` supports real `push` and `commit_push` to the configured remote
  with non-force `git push` (set upstream only when absent), refuses detached HEAD/no remote with
  honest errors, never deletes branches, and rejects PR creation honestly. T3's real Git menu/button
  is wired for Push; PR creation is hidden with an honest note; Publish on a no-remote repo is
  disabled with an honest reason. Verified through real T3 UI with a real local bare remote:
  `Pushed main -> origin`, bare ref equals local HEAD and log shows the commit; a stale/diverged
  remote produced `Action failed` without overwriting the bare remote; no-remote showed a disabled
  Publish control.
- M9 remains: full real 103-rule default keybindings, honest Settings/dead-control cleanup,
  per-project New threads env override, safe project deletion; earlier M1-M8 features and tests
  remain in place.

## Earlier milestone (milestone 9)

T3 parity polish:

- **Full real T3 default keybindings**: `helmr-t3shim` publishes all 103 rules from the real
  T3 default table (`crates/prefs/src/keys/defaults.rs`) in wire format, with their `whenAst`
  conditions (`default_keybindings.json`, checked by a shim test). In the real T3 UI,
  `mod+k` palette, `mod+shift+f` content search, `mod+f` thread search, `mod+n` new thread,
  `mod+b` sidebar toggle, native `mod+,` Settings menu accelerator, `F6`/`Shift+F6` focus
  relocation (composer -> sidebar; deeper cycling unverified), and `mod+u` (honest HelmR
  unavailable page) were verified.
- **Honest Settings/dead-control cleanup in HelmR mode**: Settings nav and search hide
  unsupported sections (usage, snooze, automations/workflows, etc.). General hides T3 Connect join
  requests, usage-limit display and telemetry controls with an honest note. Providers is a
  read-only catalog/auth list from the isolated OmO engine. Threads hides fallback/snooze/usage/
  auto-settle/text-generation rows. Diffs hides pull-request settings. Projects hides icons,
  scripts, import/folder actions and project-model overrides. Palette hides usage, workflows,
  MCP sharing, project pinning, and Git URL/clone sources. Git actions in HelmR show only the real
  Commit action (no Publish/push/PR).
- **Real per-project New threads env mode**: host `projects.json` persists
  `default_thread_env_mode`; `projectSettingsOverrides` is exposed on hello/update replies and
  applied by the shim to T3 settings. Verified through the real T3 project settings dialog:
  v9-p1 set to New worktree created a real `git worktree`/branch and ran OmO with the worktree
  cwd; v9-p2 (no override) stayed on Current checkout with no worktree; both values survived
  app restart.
- **Real project deletion policy**: when no threads exist, removes the project entry; when
  threads exist, the real T3 confirmation names and confirms them, host deletes owned
  threads/sessions, removes only clean host-managed worktrees, keeps branches and project folders,
  and reports dirty worktrees as kept (`reason: dirty`). The last project is refused with an
  explicit error. Verified via real T3 UI for no-thread removal, clean-worktree-with-thread
  removal, dirty-worktree retention, and last-project refusal.
- Earlier milestones remain: multi-project registry/worktrees, real OmO sessions/context, fork,
  queue/steer, approval/question dialogs, streamed events, Stop, `hc` Machines, Files edit/search,
  Git commit, image attachments, ConPTY Terminal, host-backed Settings/catalog (M8 verified
  counts: host 29, shim 13, machines 14, branch 11, diff 13, helmr 5; M9 adds 1 host test and
  1 shim keybinding test → host 30, shim 14, plus unchanged machines 14, branch 11, diff 13,
  helmr 5; M9 test run also passed settings-general 16 and usage 23 = 126 passed across 8
  packages).

Branding in HelmR mode: top-left app mark is the Helmr H tile; the OmO mark (`driver: "omo"`)
is used by T3's agent/model icon path, not as the app icon.

Unsupported T3 surfaces (Tasks, Automations, Issues, PR list, Usage data, Snooze, T3 Connect,
provider setup) remain hidden or honest-unavailable in HelmR mode. Direct HelmR LAN pairing is now
implemented in the Machines page; PairBridge/Goat remote pairing, generic multi-machine relay,
generic file attachments, Diff push/PR actions and other unwired surfaces still return explicit
errors or honest states rather than inventing T3 state.

## Useful env

| variable | meaning |
| --- | --- |
| `HELMR_MODE`, `HELMR_SPAWN_HOST` | legacy env vars, no longer needed; HelmR is always on |
| `HELMR_HOST_ADDR` | attach to an already running `helmr-host` instead of spawning one |
| `HELMR_MAIN_STATE_DIR` | state/log directory (release default: `<T3CODE_HOME or ~/.t3-code-rune>/helmr`; debug uses guarded home/temp) |
| `HELMR_CWD` | project folder passed to `helmr-host` (default process cwd, home fallback) |
| `T3_URL`, `T3_TOKEN` | pre-set to attach directly to an already running `helmr-t3shim` (no child spawn) |
| `HELMR_FIXTURE=1` | deterministic fixture engine (transport test; **not** a real OmO turn) |
| `HELMR_NO_SEED_THREAD=1` | start with zero host threads so Home/new-thread creates them through `launchThread` |
| `HELMR_PERMISSION_PRESET=read-only` | example real permission prompt through OmO |
| `HELMR_HOST_BIN`, `HELMR_SHIM_BIN`, `HELMR_OMO_BIN` | explicit binary paths |
| `HELMR_TERMINAL_SHELL` | real shell command for host ConPTY terminals (default PowerShell) |
| `HELMR_OMO_TEST_EXTENSION` | test-only absolute path to one explicit OmO extension for isolated dialog verification; never set in normal runs |
| `HELMR_DEVICE_NAME` | override the local pairing device name at identity creation |
| `HELMR_PAIR_BIND_IP` | test override for the LAN pairing IPv4 (private/link-local/loopback only) |
| `HELMR_PAIR_DISCOVERY_PORT` | test/advanced UDP discovery port (default 47821) |
| `HELMR_DEVICE_SESSION_PORT` | fixed authenticated paired-session listener port for isolated test hosts |

Quick headless proof (debug build, Linux/GNU or Windows with the GNU toolchain workaround):

```sh
HELMR_MAIN_STATE_DIR=/tmp/helmr-proof \
  T3CODE_RUNE_HOME=/tmp/helmr-proof/t3home T3CODE_RUNE_STATE_DIR=/tmp/helmr-proof/prefs \
  ./target/debug/t3code --realtime --script ui-real-pong-script.json --at 20 --snap proof.png
```

M17 added the real T3 Dori bot adapter and the persistent per-bot Inbound inbox (Dori state/CLI
bridge, paired-LAN E2EE messages and replies, real T3 UI). M16 completed the T3-native pairing
dialog/card cleanup and HelmR explanatory-copy sweep while preserving M15 pairing behavior and
all prior milestones. M15 completed Goat2-style LAN direct
device pairing: persistent identity keys, one-time 6-digit
codes, bounded LAN pairing listener and UDP discovery, mutual approval + SAS, ephemeral P-256
ECDH/HKDF/AES-256-GCM E2EE, authenticated reconnect sessions with live real CPU/memory/disk
telemetry, and real T3 UI This PC / Connect to device flows with paired cards, live connection
indicators and Unpair. Remaining gaps: PairBridge/Goat remote pairing and hc device mutations remain
external; real `hc` machines are unreachable; no local ACP agent is installed and the shim has no
ACP registry methods; PR/Issue mutations remain read-only by design; Windows Firewall inbound
blocks cannot be disabled by HelmR and surface as honest connect errors; LAN discovery depends on
UDP broadcast reaching the subnet and manual IP:port remains the fallback; only 127.0.0.1/private
IPv4 same-host two-process verification was performed (no second physical PC was available).
