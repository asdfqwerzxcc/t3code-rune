# T3 Code Rune (HelmR)

A native desktop client for coding agents, built on the T3 Code Rune UI and the HelmR Rust host.
**This is an unofficial fork. T3 Tools, Inc. does not make, maintain or endorse it.**

Normal launch runs the native `t3code` desktop app with the built-in HelmR runtime:
`helmr-host` owns threads/sessions and runs the real `omo` engine, `helmr-t3shim` exposes the
localhost T3-RPC adapter, and the T3 Rune UI renders it. No T3 Node server is required, spawned or
packaged. `HELMR_MODE`/`HELMR_SPAWN_HOST` are no longer needed; developer overrides such as
`HELMR_HOST_ADDR`, `HELMR_MAIN_STATE_DIR`, `HELMR_CWD`, `HELMR_NO_SEED_THREAD`,
`HELMR_FIXTURE`, `HELMR_PERMISSION_PRESET`, and pre-set `T3_URL`/`T3_TOKEN` remain available.

## Install

Download a package from [Releases](https://github.com/vkpdeveloper/t3code-rune/releases).

- **Linux x64** (Ubuntu 24.04 or compatible) - Run `sudo apt install ./t3-code-rune-*.deb` or make the AppImage executable with `chmod +x *.AppImage` and open it.
- **Mac with Apple silicon** - Open the DMG and drag the app to Applications. Builds without a Developer ID may be blocked. If you trust the download, try opening it once, then choose **System Settings > Privacy & Security > Open Anyway**.
- **Windows x64** - Run the installer. Windows may warn that the publisher is unknown.

The app downloads new versions from Releases by itself and asks you to restart. To turn that off, open **Settings > About > Automatic updates**. Versions before 0.1.3 do not update, so install a newer one by hand once.

Data goes in `~/.t3-code-rune` unless you set `T3CODE_HOME`; HelmR host state lives under
`<data>/helmr`. The app can handle `t3code://` links. Check your default handler if you also use
the official T3 app.

## Build

Install Git, Rust with rustup, and `omo` on PATH. Packages place the native `t3code`,
`helmr-host` and `helmr-t3shim` binaries together; no Node runtime, Vite, or T3 server build is
needed.
On Mac install Xcode. On Windows use Git Bash with MSVC Build Tools and NSIS on PATH.
On Ubuntu install `build-essential pkg-config cmake libasound2-dev libfontconfig-dev libwayland-dev libxkbcommon-dev libxkbcommon-x11-dev libvulkan-dev imagemagick`.

```sh
(cd apps/desktop-rune && cargo build --release --locked --workspace)
scripts/package.sh
```

Packages go in `out/`. Linux also builds an AppImage when `appimagetool` is on PATH.
For development, run `cargo run --locked` in `apps/desktop-rune`; it launches HelmR by default.
`apps/desktop-rune/scripts/test-server.sh <command>` starts an isolated throwaway HelmR host +
shim (not a T3 Node server) and points the command at it through `T3_URL`/`T3_TOKEN`.

## Compatibility notes

The Rust backend keeps its client connection code for saved remote environments, SSH pairing and
SSH tunnels. No local T3 Node server is spawned, and packaging does not stage `SERVER`, `node`,
`node.exe` or `apps/server/dist/bin.mjs`. Historical `apps/server` files left in the repository
are harmless fixtures referenced by a few examples; `apps/web` translations/pet assets and
`packages/shared` source are kept only where the Rust crates embed or mirror them.

## Licence

Based on [T3 Code](https://github.com/pingdotgg/t3code), copyright 2026 T3 Tools Inc.
The [MIT licence](LICENSE) covers the source code only. T3 names, logos and branding belong to T3 Tools, Inc. Third-party assets and software retain their own licences.

## Privacy

T3 Code Rune does not send usage data. If you sign in to T3 Connect, you use a service run by T3 Tools, Inc., and [their privacy policy](https://t3.codes/privacy-policy) applies.
