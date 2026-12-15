#!/usr/bin/env bash
# macOS: ./scripts/build-install.sh [--app-only]
#        ./scripts/build-install.sh --from-zip ARCHIVE TRUSTED_SHA256
# Keep the Apple Development identity stable across builds for Accessibility.
set +x  # Do not trace the local signing identity.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
CALLER_DIR="$PWD"
cd "$ROOT"
export PATH="$HOME/.cargo/bin:$PATH"

APP_NAME="OpenTypeless"
BUNDLE_ID="com.opentypeless.app"
BUNDLE_DIR="$ROOT/src-tauri/target/release/bundle"
BUILT_APP="$BUNDLE_DIR/macos/$APP_NAME.app"
INSTALLED_APP="/Applications/$APP_NAME.app"
BIN_REL="Contents/MacOS/opentypeless"

fail() { echo "ERROR: $*" >&2; exit 1; }

# Extract only regular files from the verified Actions artifact. Hash and read
# the same bytes so replacing the archive on disk cannot change what we sign.
prepare_archive() {
  local archive="$1" sig identity
  [[ "$archive" == /* ]] || archive="$CALLER_DIR/$archive"
  [[ "${archive##*/}" == OpenTypeless-macOS-arm64.zip && -f "$archive" && ! -L "$archive" ]] ||
    fail "Expected OpenTypeless-macOS-arm64.zip as a regular file"
  [[ "$2" =~ ^[A-Fa-f0-9]{64}$ ]] || fail "Expected a trusted SHA-256 digest"

  BUILT_APP="$(python3 -I - "$archive" "$2" <<'PY'
import hashlib, io, os, pathlib, shutil, stat, sys, tempfile, zipfile

limit = 128 * 1024 * 1024
with open(sys.argv[1], "rb") as f:
    payload = f.read(limit + 1)
if len(payload) > limit or hashlib.sha256(payload).hexdigest() != sys.argv[2].lower():
    sys.exit("Archive is too large or SHA-256 mismatch")

app = "OpenTypeless.app"
with zipfile.ZipFile(io.BytesIO(payload)) as bundle:
    entries = bundle.infolist()
    if len(entries) > 1024 or sum(e.file_size for e in entries) > 2 * limit:
        sys.exit("Unexpected archive size")
    for e in entries:
        parts = e.filename.rstrip("/").split("/")
        mode = e.external_attr >> 16
        if (parts[0] != app or any(p in ("", ".", "..") for p in parts)
                or e.orig_filename != e.filename or "\\" in e.filename or ":" in e.filename
                or not (stat.S_ISDIR(mode) if e.is_dir() else stat.S_ISREG(mode))):
            sys.exit("Unexpected path, symlink, or file type in app archive")

    target = pathlib.Path("src-tauri/target")
    target.mkdir(exist_ok=True)
    staging = pathlib.Path(tempfile.mkdtemp(prefix="install-zip.", dir=target)).absolute()
    for e in entries:
        path = staging / e.filename
        if e.is_dir():
            path.mkdir(parents=True, exist_ok=True)
            continue
        path.parent.mkdir(parents=True, exist_ok=True)
        with bundle.open(e) as src, path.open("xb") as dst:
            shutil.copyfileobj(src, dst)
        os.chmod(path, 0o755 if (e.external_attr >> 16) & 0o111 else 0o644)
    print(staging / app)
PY
  )" || fail "Archive verification or extraction failed"

  check_bundle "$BUILT_APP"
  [[ "$(lipo -archs "$BUILT_APP/$BIN_REL")" == arm64 ]] || fail "Expected arm64 binary"
  codesign --verify --deep --strict "$BUILT_APP"
  sig="$(codesign -dv --verbose=4 "$BUILT_APP" 2>&1)" || fail "Cannot read archive signature"
  grep -Fxq "Identifier=$BUNDLE_ID" <<< "$sig" || fail "Wrong archive signing identifier"
  grep -Fxq 'Signature=adhoc' <<< "$sig" || fail "Expected an ad-hoc signed OpenTypeless bundle"

  # Use the local identity only. The build runner needs no signing secrets.
  identity="$(plutil -extract bundle.macOS.signingIdentity raw src-tauri/tauri.conf.json 2>/dev/null)" ||
    fail "No local signing identity configured"
  [[ -n "$identity" && "$identity" != "-" ]] || fail "Set a local Apple Development signing identity"
  codesign --force --options runtime --entitlements src-tauri/Entitlements.plist \
    --sign "$identity" "$BUILT_APP" >/dev/null 2>&1 || fail "Local Apple Development signing failed"
}

check_bundle() {
  local app="$1"
  [[ -d "$app" && ! -L "$app" && -x "$app/$BIN_REL" && ! -L "$app/$BIN_REL" ]] ||
    fail "Invalid application bundle at $app"
  [[ "$(plutil -extract CFBundleIdentifier raw "$app/Contents/Info.plist")" == "$BUNDLE_ID" ]] ||
    fail "Unexpected bundle identifier at $app"
  [[ "$(plutil -extract CFBundleExecutable raw "$app/Contents/Info.plist")" == "${BIN_REL##*/}" ]] ||
    fail "Unexpected bundle executable at $app"
}

# Only the previous install may use ad-hoc signing. An unknown identity or
# failed signature check on a replacement must not disrupt the running app.
check_identity() {
  local app="$1" sig team
  check_bundle "$app"
  sig="$(codesign -dv --verbose=4 "$app" 2>&1)" || fail "Cannot read signature at $app"
  grep -Fxq "Identifier=$BUNDLE_ID" <<< "$sig" || fail "Wrong signing identifier at $app"
  if grep -Fqi 'Signature=adhoc' <<< "$sig"; then
    [[ "$app" == "$INSTALLED_APP" && "$2" == previous ]] || fail "Ad-hoc build rejected"
    return 0
  fi
  team="$(sed -n 's/^TeamIdentifier=//p' <<< "$sig")"
  [[ "$team" =~ ^[A-Z0-9]+$ ]] || fail "Missing signing team at $app"
  if [[ "$2" != previous ]]; then
    codesign --verify --deep --strict -R='anchor apple generic' "$app"
    grep -q '^Authority=Apple Development:' <<< "$sig" || fail "Expected Apple Development signature"
  fi
  if [[ "$2" == built ]]; then
    BUILD_TEAM="$team"
  else
    [[ "$team" == "$BUILD_TEAM" ]] || fail "Signing team mismatch at $app"
  fi
}

binary_hash() { shasum -a 256 "$1/$BIN_REL" | awk '{print $1}'; }
verify_copy() {
  check_identity "$1" copy
  [[ "$(binary_hash "$1")" == "$BUILD_HASH" ]] || fail "Copied binary hash mismatch at $1"
}

# Match the actual installed executable owned by this user, not a development
# build, an unrelated process with the same name, or an argument to a command.
installed_pids() {
  ps -axww -o uid=,pid=,comm= |
    awk -v uid="$UID" -v exe="$INSTALLED_APP/$BIN_REL" '$1 == uid && $3 == exe && NF == 3 {print $2}'
}

stop_installed() {
  local pid pids
  pids="$(installed_pids)" || return 1
  for pid in $pids; do
    kill -TERM "$pid" || return 1
  done
  for _ in {1..50}; do
    pids="$(installed_pids)" || return 1
    [[ -z "$pids" ]] && return 0
    sleep 0.1
  done
  return 1
}

if [[ $# -eq 0 ]]; then
  npm run tauri build
elif [[ $# -eq 1 && "$1" == "--app-only" ]]; then
  npm run tauri build -- --bundles app
elif [[ $# -eq 3 && "$1" == "--from-zip" ]]; then
  prepare_archive "$2" "$3"
else
  fail "Usage: $0 [--app-only | --from-zip ARCHIVE TRUSTED_SHA256]"
fi

check_identity "$BUILT_APP" built
BUILD_HASH="$(binary_hash "$BUILT_APP")"
[[ -n "$BUILD_HASH" ]] || fail "Cannot hash built app"
[[ ! -L "$INSTALLED_APP" ]] || fail "Refusing to replace a symbolic link"
if [[ -e "$INSTALLED_APP" ]]; then
  check_identity "$INSTALLED_APP" previous
fi

# Stage on the destination volume so each subsequent rename is atomic.
STAGE="$(mktemp -d "/Applications/.$APP_NAME.install.XXXXXX")"
STAGED_APP="$STAGE/$APP_NAME.app"
BACKUP="$STAGE/Previous.app"
ditto "$BUILT_APP" "$STAGED_APP"
verify_copy "$STAGED_APP"
RUNNING="$(installed_pids)"

rollback() {
  echo "Install failed. Recovery directory: $STAGE" >&2
  if [[ ! -e "$STAGED_APP" && -d "$INSTALLED_APP" ]]; then
    stop_installed || return 1
    mv "$INSTALLED_APP" "$STAGE/Failed.app" || return 1
  fi
  if [[ -d "$BACKUP" && ! -e "$INSTALLED_APP" ]]; then
    mv "$BACKUP" "$INSTALLED_APP" || return 1
    if [[ -n "$RUNNING" ]]; then open "$INSTALLED_APP"; fi
  fi
}

trap rollback EXIT
trap 'exit 130' INT TERM HUP
stop_installed || fail "Could not stop the installed app safely"
if [[ -d "$INSTALLED_APP" ]]; then
  mv "$INSTALLED_APP" "$BACKUP"
fi
mv "$STAGED_APP" "$INSTALLED_APP"
verify_copy "$INSTALLED_APP"
open "$INSTALLED_APP"
sleep 2
[[ -n "$(installed_pids)" ]] || fail "OpenTypeless did not stay running"
trap - EXIT INT TERM HUP
echo "Installed and started $INSTALLED_APP (sha256 ${BUILD_HASH:0:12}…)"
if [[ -d "$BACKUP" ]]; then
  echo "Previous version saved at $BACKUP"
else
  rmdir "$STAGE"
fi

# Keep the full build's DMG export without overwriting existing downloads.
if [[ $# -eq 0 ]]; then
  DMG=""
  for file in "$BUNDLE_DIR"/dmg/*.dmg; do
    if [[ -f "$file" && ( -z "$DMG" || "$file" -nt "$DMG" ) ]]; then DMG="$file"; fi
  done
  if [[ -n "$DMG" ]]; then
    dest="$HOME/Downloads/${DMG##*/}"
    if [[ -e "$dest" ]]; then
      echo "Existing download kept. New DMG: $DMG"
    else
      cp -n "$DMG" "$dest"
      echo "DMG copied to $dest"
    fi
  fi
fi
