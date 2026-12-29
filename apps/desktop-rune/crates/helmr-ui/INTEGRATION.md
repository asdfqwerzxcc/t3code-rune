# Wiring HelmR into the t3code-rune main UI

## Current state (first main-app integration)

`apps/desktop-rune` (`t3code` binary) now has a HelmR runtime mode. When HelmR env vars are unset,
`main()` takes the original T3 path unchanged (all existing T3 crates, backend and Node server).
When HelmR mode is on, `main()` calls `helmr_main()` and never registers the T3 backend/server.

New crate: `crates/helmr-main` (package `t3-helmr`, lib).

- `t3_helmr::enabled()`: true when `HELMR_HOST_ADDR` is set, or `HELMR_SPAWN_HOST` / `HELMR_MODE`
  is truthy (`1`, `true`, `yes`, `on`, `helmr`).
- **Attach mode**: `HELMR_HOST_ADDR=127.0.0.1:<port>` connects to an already running `helmr-host`.
  Closing the app closes only the socket; the external host is left running.
- **Managed child mode**: with `HELMR_SPAWN_HOST=1` (or `HELMR_MODE=1`) and no `HELMR_HOST_ADDR`,
  the app spawns `helmr-host` (sibling binary, or `HELMR_HOST_BIN`), reads the actual `addr` from
  `<state-dir>/host.json`, and connects. The child is started with `--exit-on-stdin-eof`; the app
  also sends `shutdown` in its quit cleanup. When the app exits, the host exits and its OmO child
  is killed. Host stdout/stderr go to `<state-dir>/helmr-host.log`.
- Env passthrough to a spawned host: `HELMR_MAIN_STATE_DIR` (default temp `helmr-main-<pid>`),
  `HELMR_SPAWN_ADDR` (default `127.0.0.1:0`), `HELMR_CWD`, `HELMR_FIXTURE`,
  `HELMR_PERMISSION_PRESET`, `HELMR_OMO_BIN`, `HELMR_OMO_AGENT_DIR`.

`t3_helmr::register(app)` fills the existing main-window slots:

- `Slot::Sidebar` — Helmr H mark + project + threads + host status; OmO icon on every OmO thread row.
- `Slot::Header` — active thread title + OmO engine badge with the official icon.
- `Slot::Timeline` — scrollable (`ScrollSpec::stick_bottom()`) streamed conversation, assistant
  avatar with OmO icon, tool/activity indicator.
- `Slot::Composer` — Rune text input + `t3-ui` `Button`s for Send/Stop + OmO model row.
- Permission dialogs — `t3_ui::Dialog` modal (scrim, focus trap, footer `Button`s) with the real
  OmO `permissionRequest` options; answers go back as `decide` -> `extension_ui_response`.

`main.rs` registers only the shared presentational stack in HelmR mode (`t3-store` empty,
`t3-prefs`, `t3-ui`, `t3-settings-appearance`, `t3-helmr`) and renders the main window slots under
`t3_settings_appearance::library::themed`. Unsupported T3 pages/settings/desktop menus are not
exposed in this mode; no T3 state is fabricated. T3 paths stay untouched when HelmR mode is off.

## Run / verify

```sh
cd apps/desktop-rune
# GNU toolchain used on this workstation (no MSVC linker)
export PATH="/c/Users/USER/AppData/Local/Microsoft/WinGet/Packages/BrechtSanders.WinLibs.POSIX.UCRT_Microsoft.Winget.Source_8wekyb3d8bbwe/mingw64/bin:$PATH"
cargo +1.99.1-x86_64-pc-windows-gnu build -p helmr-host -p t3code-desktop

# attach to an existing host (real OmO)
./target/debug/helmr-host.exe --addr 127.0.0.1:3765 --cwd <project>
HELMR_HOST_ADDR=127.0.0.1:3765 ./target/debug/t3code.exe

# or let the app spawn and manage the host itself
HELMR_SPAWN_HOST=1 HELMR_CWD=<project> ./target/debug/t3code.exe

# real permission dialogs need OmO's read-only/ask preset on the host
./target/debug/helmr-host.exe --addr 127.0.0.1:3765 --permission-preset read-only --cwd <project>

# headless Rune evidence
HELMR_HOST_ADDR=127.0.0.1:3765 ./target/debug/t3code.exe --realtime --script s.json --at 15 --snap out.png
```

## Remaining wiring (next increments)

1. **Use the existing T3 store/timeline/sidebar/composer internals** instead of the HelmR-mode
   slot views. Preferred seam: a `t3-store` adapter that turns `helmr-host` threads/events into
   `model::Thread` / `Detail` items so `t3-timeline`, `t3-sidebar`, `t3-composer` can consume them
   directly. Until then this mode uses the real main window/theme/slots with HelmR views built from
   `t3-ui` components.
2. **Desktop shell**: in HelmR mode `t3_desktop` menus/links/updates/snapshots are not registered
   (it assumes `t3-backend` state). Registering it needs optional-state guards or a HelmR-specific
   desktop config (app icon, menus, quit shortcuts, snapshot shortcut).
3. **Unsupported T3 surfaces**: currently simply unregistered/unreachable. If HelmR mode keeps T3
   chrome later, add explicit disabled/empty entries for settings, usage, PRs, files, terminal,
   bots, etc., rather than leaving them half-populated.
4. **Permission dialogs**: `select`/`permissionRequest` is verified end-to-end. `confirm`, `input`,
   `editor` and `question` share the host forwarding path but need real-prompt coverage; rich
   approval cards can show `permissionRequest.patterns/always/target` more fully.
5. **Thread/session persistence**: host owns `threads.json`; the OmO child is `--no-session`
   (engine context resets with the host process). Decide whether each HelmR thread maps to a real
   OmO session file under the isolated state dir.
6. **T3 Node removal** comes last, in a separate change, after the adapter covers threads, turns,
   decisions, settings and the rest of the daily surfaces.
7. **Branding**: Helmr H mark stays the app mark; the official OmO icon (upstream Sustainable Use
   License v1.0, notices in `crates/helmr-ui/assets/`) belongs only on OmO rows/badges/avatar/model
   surfaces.
