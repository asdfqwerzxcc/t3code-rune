# Shared by the three build scripts. Nothing here installs, signs or publishes.
#
# Environment:
#   BINARY    release build of `t3code`, made with T3CODE_VERSION=$VERSION set
#   HOST      release build of `helmr-host` (default: sibling of BINARY)
#   SHIM      release build of `helmr-t3shim` (default: sibling of BINARY)
#   VERSION   1.2.3, or 1.2.3-nightly.20261225.1
#   ARCH      x64 or arm64
#   OUT       output folder
#   T3CODE_DESKTOP_UPDATE_REPOSITORY   owner/repo to update from. Without it updates stay off.
#
# No Node runtime or T3 Node server is staged. HelmR's Rust host and shim go beside `t3code`.

set -euo pipefail

: "${BINARY:?}" "${VERSION:?}" "${ARCH:?}" "${OUT:?}"
case "$BINARY" in *.exe) exe=.exe ;; *) exe= ;; esac
HOST=${HOST:-$(dirname "$BINARY")/helmr-host$exe}
SHIM=${SHIM:-$(dirname "$BINARY")/helmr-t3shim$exe}
export HOST SHIM
[[ $VERSION =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$ ]] || { echo "bad VERSION" >&2; exit 1; }
[[ $ARCH == x64 || $ARCH == arm64 ]] || { echo "ARCH is x64 or arm64" >&2; exit 1; }
[[ -f $BINARY ]] || { echo "no program at $BINARY" >&2; exit 1; }
[[ -f $HOST ]] || { echo "no HelmR host at $HOST" >&2; exit 1; }
[[ -f $SHIM ]] || { echo "no HelmR shim at $SHIM" >&2; exit 1; }

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)
mkdir -p "$OUT"
OUT=$(cd "$OUT" && pwd)

ICONS=$ROOT/assets/icon.png
WINDOWS_ICON=$ROOT/assets/icon.ico

# stage_resources <folder> [package type]: what the app looks for beside its program.
stage_resources() {
  mkdir -p "$1"
  cp "$ROOT/LICENSE" "$1/LICENSE"
  # The app reads this to know which package can replace it.
  if [[ -n ${2:-} ]]; then printf '%s\n' "$2" > "$1/package-type"; fi
  local repository=${T3CODE_DESKTOP_UPDATE_REPOSITORY:-}
  if [[ -n $repository ]]; then
    [[ $repository =~ ^[^/]+/[^/]+$ ]] || { echo "bad update repository" >&2; exit 1; }
    # `channel` keeps this app away from the Electron app's latest*.yml.
    printf 'provider: github\nowner: %s\nrepo: %s\nchannel: rune\n' \
      "${repository%/*}" "${repository#*/}" > "$1/app-update.yml"
  fi
}

# write_manifest <suffix> <file>...: the update manifest to upload next to the files.
# macOS and Windows have one name for both processors: join the two `files` lists first.
write_manifest() {
  local manifest=$OUT/rune$1.yml file
  shift
  {
    printf 'version: %s\nfiles:\n' "$VERSION"
    for file in "$@"; do
      printf '  - url: %s\n    sha512: %s\n    size: %s\n' "$(basename "$file")" \
        "$(openssl dgst -sha512 -binary "$file" | openssl base64 -A)" "$(wc -c < "$file" | tr -d ' ')"
    done
    printf "releaseDate: '%s'\n" "$(date -u +%Y-%m-%dT%H:%M:%S.000Z)"
  } > "$manifest"
  echo "$manifest"
}
