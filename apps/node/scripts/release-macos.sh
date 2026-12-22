#!/usr/bin/env bash
# The macOS release of easyNode: Developer ID signed, notarized by Apple and
# stapled, so a downloaded copy opens with no `xattr` command and no "damaged"
# message. Apple Silicon only, like the engine. docs/mac-signing.md explains it.
#
#   EASYNODE_SIGNING_ENV=<file> apps/node/scripts/release-macos.sh
#       signed and notarized: the real thing
#   EASYNODE_SIGNING_ENV=<file> apps/node/scripts/release-macos.sh --sign-only
#       signed, NOT notarized, nothing sent to Apple: local checks only
#   apps/node/scripts/release-macos.sh --adhoc
#       no certificate: ad-hoc signatures with the hardened runtime on, to test
#       everything but the certificate. Never publish it.
#   ... --app <built app>
#       sign this app, built before by this script, instead of building: for a
#       second try when only the signing or the notary failed
#
# Stage the engine first (stage-node-pkg-mac-source.sh). What comes out, in
# src-tauri/target/release/bundle/release-macos/:
#   BTX-Node_<version>_aarch64.dmg           the download
#   BTX-Node_<version>_aarch64.app.tar.gz    the update, NOT yet signed with the
#                                            updater key: build-node-feed.sh does
#                                            that, exactly as before
#
# The settings file is the maintainer's and never in a repository. It sets
# APPLE_TEAM_ID and APPLE_SIGNING_IDENTITY, for the notary APPLE_API_ISSUER,
# APPLE_API_KEY and APPLE_API_KEY_PATH, and optionally SIGNING_KEYCHAIN with
# SIGNING_KEYCHAIN_PASSWORD. It is read after the build, so no build script or
# npm package ever has these in its environment.
#
# EASYNODE_TAURI_CONFIG=<file.json> merges a config into the build: the scratch
# updater test only (another version, another feed, a throwaway key).
#
# ⚠ Never `grep -q` on a pipe here: under pipefail the writer dies of SIGPIPE
# when grep stops reading, and a signed file is reported as unsigned.
set -euo pipefail

MODE=notarize
BUILT=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --sign-only) MODE=sign ;;
    --adhoc) MODE=adhoc ;;
    --app)
      [[ -d "${2:-}/Contents/MacOS" ]] || { echo "error: --app needs the path of a built app" >&2; exit 2; }
      BUILT="$(cd "$2" && pwd)"; shift ;;
    *) echo "usage: release-macos.sh [--sign-only | --adhoc] [--app <built app>]" >&2; exit 2 ;;
  esac
  shift
done

die() { echo "error: $*" >&2; exit 1; }

APP_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$APP_DIR"
# shellcheck source=lib/engine-pin.sh
source scripts/lib/engine-pin.sh

[[ "$(uname -s)/$(uname -m)" == "Darwin/arm64" ]] || die "this builds the Apple Silicon app; run it on one."
if [[ $MODE != adhoc ]]; then
  : "${EASYNODE_SIGNING_ENV:?set it to the maintainer\'s signing settings file, or use --adhoc for a local test}"
  [[ -f "$EASYNODE_SIGNING_ENV" ]] || die "the signing settings file does not exist: $EASYNODE_SIGNING_ENV"
fi
pgrep -x easybtx-node >/dev/null && die "easyBTX Node is running. Quit it first: the launch check would only reload its window."

PKG="src-tauri/resources/node-pkg"
[[ -f "$PKG/bin/btxd" ]] || die "no engine staged at $PKG (scripts/stage-node-pkg-mac-source.sh)"
WANT_ENGINE="$(engine_pin_version "$APP_DIR")"
[[ "$(cat "$PKG/.btxd-version")" == "$WANT_ENGINE" ]] \
  || die "the staged engine is $(cat "$PKG/.btxd-version"), the pin says $WANT_ENGINE"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# --- 1. Build unsigned ------------------------------------------------------
# Not `tauri build` with the identity set: Tauri signs the app and seals
# Resources as data. The engine lives in Resources, with a whole Python in it,
# and Apple's notary refuses an unsigned program file anywhere in the bundle.
# No updater artifact either: it is made below, from the stapled app.
if [[ -z "$BUILT" ]]; then
  CONFIGS=(--config '{"bundle":{"createUpdaterArtifacts":false}}')
  if [[ -n "${EASYNODE_TAURI_CONFIG:-}" ]]; then
    [[ -f "$EASYNODE_TAURI_CONFIG" ]] || die "$EASYNODE_TAURI_CONFIG not found"
    echo "==> TEST BUILD: config merged from $EASYNODE_TAURI_CONFIG (do NOT publish it)"
    CONFIGS+=(--config "$EASYNODE_TAURI_CONFIG")
  fi
  echo "==> Building (unsigned)"
  env -u APPLE_SIGNING_IDENTITY -u APPLE_CERTIFICATE -u APPLE_CERTIFICATE_PASSWORD \
      -u APPLE_API_ISSUER -u APPLE_API_KEY -u APPLE_API_KEY_PATH -u APPLE_ID -u APPLE_PASSWORD \
      -u APPLE_TEAM_ID -u TAURI_SIGNING_PRIVATE_KEY -u TAURI_SIGNING_PRIVATE_KEY_PASSWORD \
      -u SIGNING_KEYCHAIN -u SIGNING_KEYCHAIN_PASSWORD \
    npx tauri build --bundles app "${CONFIGS[@]}"
  BUILT="src-tauri/target/release/bundle/macos/easyBTX Node.app"
  [[ -d "$BUILT" ]] || die "no app at $BUILT"
fi

OUT="$APP_DIR/src-tauri/target/release/bundle/release-macos"
[[ "$BUILT" != "$OUT"/* ]] || die "--app names this script's own output; name the app it was built from"
rm -rf "$OUT"; mkdir -p "$OUT"
APP="$OUT/easyBTX Node.app"
ditto "$BUILT" "$APP"
ENGINE="$APP/Contents/Resources/resources/node-pkg"
VERSION="$(/usr/libexec/PlistBuddy -c 'Print CFBundleShortVersionString' "$APP/Contents/Info.plist")"
NAME="BTX-Node_${VERSION}_aarch64"

# Before signing changes the bytes: is it the engine that was staged?
sums() { (cd "$1" && find . -type f -exec shasum -a 256 {} + | sort -k 2); }
diff <(sums "$PKG") <(sums "$ENGINE") >"$WORK/engine.diff" \
  || { head -5 "$WORK/engine.diff" >&2; die "the engine in the app is not the staged one"; }

# --- 2. The identity --------------------------------------------------------
if [[ $MODE == adhoc ]]; then
  echo "==> AD-HOC TEST BUILD, no certificate (do NOT publish it)"
  # An ad-hoc signature names no team, so macOS would refuse btxd its own
  # Python ("different Team IDs"). This lets the test go on; a real build is
  # signed by one team and gets no entitlement at all.
  /usr/libexec/PlistBuddy -c 'Add :com.apple.security.cs.disable-library-validation bool true' \
    "$WORK/adhoc.plist" >/dev/null
  SIGN_LIB=(codesign --force --options runtime --timestamp=none --sign -)
  SIGN_EXE=("${SIGN_LIB[@]}" --entitlements "$WORK/adhoc.plist")
else
  # shellcheck disable=SC1090
  source "$EASYNODE_SIGNING_ENV"
  # Shell variables, not environment: nothing started below inherits them.
  export -n APPLE_TEAM_ID APPLE_SIGNING_IDENTITY SIGNING_KEYCHAIN SIGNING_KEYCHAIN_PASSWORD \
    APPLE_API_ISSUER APPLE_API_KEY APPLE_API_KEY_PATH
  : "${APPLE_TEAM_ID:?not set in the signing settings}"
  : "${APPLE_SIGNING_IDENTITY:?not set in the signing settings}"
  # A file that is not at the path the settings give is looked for beside them.
  beside() {
    if [[ -n "$1" && ! -e "$1" && -e "$(dirname "$EASYNODE_SIGNING_ENV")/${1##*/}" ]]; then
      echo "$(cd "$(dirname "$EASYNODE_SIGNING_ENV")" && pwd)/${1##*/}"
    else
      echo "$1"
    fi
  }
  if [[ -n "${SIGNING_KEYCHAIN:-}" ]]; then
    SIGNING_KEYCHAIN="$(beside "$SIGNING_KEYCHAIN")"
    security unlock-keychain -p "${SIGNING_KEYCHAIN_PASSWORD:?not set in the signing settings}" "$SIGNING_KEYCHAIN"
    # codesign looks only in the keychains on the search list. Added once, the
    # others kept in their order.
    SEARCH=()
    LISTED=0
    while IFS= read -r k; do
      [[ -n "$k" ]] || continue
      [[ "${k##*/}" == "${SIGNING_KEYCHAIN##*/}" ]] && LISTED=1
      SEARCH+=("$k")
    done < <(security list-keychains -d user | sed -E 's/^[[:space:]]*"//; s/"[[:space:]]*$//')
    [[ $LISTED == 1 ]] || security list-keychains -d user -s "$SIGNING_KEYCHAIN" ${SEARCH[@]+"${SEARCH[@]}"}
  fi
  security find-identity -v -p codesigning | grep "($APPLE_TEAM_ID)" >/dev/null \
    || die "no signing identity for the team in the keychains"
  if [[ $MODE == notarize ]]; then
    : "${APPLE_API_ISSUER:?not set in the signing settings}"
    : "${APPLE_API_KEY:?not set in the signing settings}"
    APPLE_API_KEY_PATH="$(beside "${APPLE_API_KEY_PATH:?not set in the signing settings}")"
    [[ -f "$APPLE_API_KEY_PATH" ]] || die "the notary key file named in the signing settings does not exist"
  else
    echo "==> --sign-only: not notarized (do NOT publish it)"
  fi
  SIGN_LIB=(codesign --force --options runtime --timestamp --sign "$APPLE_SIGNING_IDENTITY")
  # NO ENTITLEMENTS, on purpose. btxd loads its Python because both carry one
  # team; `disable-library-validation` would let it load anybody's.
  SIGN_EXE=("${SIGN_LIB[@]}")
fi

# Apple's timestamp server is now and then briefly away.
retry() {
  local n
  for n in 1 2 3; do
    "$@" 2>"$WORK/sign.err" && return 0
    sleep $((n * 5))
  done
  cat "$WORK/sign.err" >&2
  return 1
}

# Every program file under a folder, by its first four bytes.
machos() {
  /usr/bin/python3 -I - "$1" <<'PY'
import os, sys
magic = {bytes.fromhex(m) for m in (
    "feedface", "feedfacf", "cefaedfe", "cffaedfe", "cafebabe", "bebafeca", "cafebabf", "bfbafeca")}
for folder, _, names in os.walk(sys.argv[1]):
    for name in names:
        path = os.path.join(folder, name)
        if not os.path.islink(path):
            with open(path, "rb") as f:
                if f.read(4) in magic:
                    print(path)
PY
}

# --- 3. Sign, inside out ----------------------------------------------------
# A signature seals what is inside, so the innermost file comes first: the
# libraries, Python's own two programs, the framework around them, the engine's
# programs, and the app last.
echo "==> Signing the engine and the app ($VERSION)"
LIBS=()
while IFS= read -r f; do
  case "$f" in *.so | *.dylib) LIBS+=("$f") ;; esac
done < <(machos "$ENGINE")
[[ ${#LIBS[@]} -eq 0 ]] || retry "${SIGN_LIB[@]}" "${LIBS[@]}" || die "signing the libraries failed"
for fw in "$ENGINE"/lib/Python.framework/Versions/*; do
  [[ -d "$fw" ]] || continue
  retry "${SIGN_EXE[@]}" "$fw/Resources/Python.app" || die "signing Python.app failed"
  for exe in "$fw"/bin/*; do
    retry "${SIGN_EXE[@]}" "$exe" || die "signing $exe failed"
  done
  retry "${SIGN_LIB[@]}" "$fw" || die "signing the Python framework failed"
done
for exe in "$ENGINE/bin/btx-cli" "$ENGINE/bin/btxd"; do
  retry "${SIGN_EXE[@]}" "$exe" || die "signing $exe failed"
done
retry "${SIGN_LIB[@]}" "$APP" || die "signing the app failed"

# --- 4. Is every file signed as it must be? ---------------------------------
check_signature() {
  local f="$1" report
  codesign --verify --strict "$f" 2>/dev/null || { echo "signature does not verify"; return; }
  report="$(codesign --display --verbose=4 --entitlements - "$f" 2>&1)"
  [[ "$report" == *"runtime)"* || "$report" == *",runtime,"* ]] || echo "no hardened runtime"
  if [[ $MODE != adhoc ]]; then
    [[ "$report" == *$'\n'"TeamIdentifier=$APPLE_TEAM_ID"$'\n'* ]] || echo "not signed by the team"
    [[ "$report" == *$'\n'"Authority=Developer ID Application: "* ]] || echo "not a Developer ID signature"
    [[ "$report" == *$'\n'"Timestamp="* ]] || echo "no secure timestamp"
    [[ "$report" != *"com.apple.security."* ]] || echo "carries an entitlement"
  fi
}
COUNT=0
while IFS= read -r f; do
  COUNT=$((COUNT + 1))
  problem="$(check_signature "$f")"
  [[ -z "$problem" ]] || die "${f#"$APP/"}: ${problem//$'\n'/, }"
done < <(machos "$APP")
[[ $COUNT -ge 3 ]] || die "found only $COUNT program files in the app; the search is broken"
codesign --verify --deep --strict "$APP" || die "the app's signature does not verify"
echo "    $COUNT program files, all signed and checked"

# --- 5. Does the signed engine load its Python? -----------------------------
# The question a signature check cannot answer: macOS decides at load time
# whether btxd may use this Python. On a copy, because Python writes its cache
# beside its modules, and one new file in the app breaks the app's seal.
echo "==> Loading the signed engine and every Python module in it"
ditto "$ENGINE" "$WORK/engine"
BANNER="$("$WORK/engine/bin/btxd" --version 2>&1)" || die "the signed btxd does not run: $BANNER"
[[ "$BANNER" == *"$WANT_ENGINE"* ]] || die "the signed btxd is not $WANT_ENGINE: ${BANNER%%$'\n'*}"
"$WORK/engine/bin/btx-cli" --version >/dev/null || die "the signed btx-cli does not run"
for py in "$WORK/engine"/lib/Python.framework/Versions/*/bin/python3*; do
  [[ -x "$py" ]] || continue
  "$py" -I -B - "$(dirname "$(dirname "$py")")" <<'PY' || die "a Python module does not load under the hardened runtime"
import ctypes, importlib.machinery, importlib.util, pathlib, sys
root = pathlib.Path(sys.argv[1])
count = 0
for path in sorted(root.rglob("*.so")):
    ctypes.CDLL(str(path))  # what macOS allows or refuses is this mapping
    count += 1
import ssl, sqlite3, hashlib, _cffi_backend
from cryptography.hazmat.primitives.ciphers.aead import AESGCM
AESGCM(bytes(16)).encrypt(bytes(12), b"x", None)
if not count:
    sys.exit("no modules found")
print(f"    {count} modules load, {ssl.OPENSSL_VERSION}")
PY
done

# --- 6. Notarize and staple the app -----------------------------------------
notarize() {
  local file="$1" id status
  echo "==> Apple's notary: $(basename "$file") (a few minutes)"
  xcrun notarytool submit "$file" --key "$APPLE_API_KEY_PATH" --key-id "$APPLE_API_KEY" \
    --issuer "$APPLE_API_ISSUER" --wait --output-format json >"$WORK/notary.json" \
    || { cat "$WORK/notary.json" >&2; die "the submission failed"; }
  # Read the verdict: `submit --wait` can end well on a refused file.
  id="$(plutil -extract id raw "$WORK/notary.json")"
  status="$(plutil -extract status raw "$WORK/notary.json")"
  echo "    $status ($id)"
  if [[ "$status" != Accepted ]]; then
    xcrun notarytool log "$id" --key "$APPLE_API_KEY_PATH" --key-id "$APPLE_API_KEY" \
      --issuer "$APPLE_API_ISSUER" >&2 || true
    die "Apple refused $(basename "$file")"
  fi
}
if [[ $MODE == notarize ]]; then
  ditto -c -k --keepParent "$APP" "$WORK/$NAME.zip"
  notarize "$WORK/$NAME.zip"
  xcrun stapler staple -q "$APP"
  xcrun stapler validate -q "$APP"
  spctl --assess --type execute -vv "$APP" 2>&1 | tee "$WORK/spctl"
  grep "source=Notarized Developer ID" "$WORK/spctl" >/dev/null || die "Gatekeeper does not accept the app"
fi

# --- 7. The update, from the stapled app ------------------------------------
echo "==> The update file"
TARBALL="$OUT/$NAME.app.tar.gz"
COPYFILE_DISABLE=1 tar --no-xattrs --no-mac-metadata -czf "$TARBALL" -C "$OUT" "easyBTX Node.app"
mkdir "$WORK/unpacked"
tar -xzf "$TARBALL" -C "$WORK/unpacked"
codesign --verify --deep --strict "$WORK/unpacked/easyBTX Node.app" || die "the update does not unpack to the signed app"
[[ $MODE != notarize ]] || xcrun stapler validate -q "$WORK/unpacked/easyBTX Node.app"

# --- 8. The dmg -------------------------------------------------------------
echo "==> The dmg"
DMG="$OUT/$NAME.dmg"
mkdir "$WORK/dmg"
ditto "$APP" "$WORK/dmg/easyBTX Node.app"
ln -s /Applications "$WORK/dmg/Applications"
hdiutil create -quiet -volname "easyBTX Node" -srcfolder "$WORK/dmg" -ov -format UDZO "$DMG"
if [[ $MODE != adhoc ]]; then
  retry codesign --force --timestamp --sign "$APPLE_SIGNING_IDENTITY" "$DMG" || die "signing the dmg failed"
fi
if [[ $MODE == notarize ]]; then
  notarize "$DMG"
  xcrun stapler staple -q "$DMG"
  xcrun stapler validate -q "$DMG"
  spctl --assess --type open --context context:primary-signature -vv "$DMG" 2>&1 | tee "$WORK/spctl"
  grep "source=Notarized Developer ID" "$WORK/spctl" >/dev/null || die "Gatekeeper does not accept the dmg"
fi

# --- 9. Does the app start? -------------------------------------------------
# In an empty home folder, where it stops at the welcome page: no setup, no
# node, nothing of this Mac's user.
echo "==> Starting the signed app in an empty home folder"
mkdir "$WORK/home"
env -i HOME="$WORK/home" PATH=/usr/bin:/bin TMPDIR="$WORK/" USER="${USER:-}" \
  EASYBTX_CHECKIN_ENDPOINT=http://127.0.0.1:9/node-checkin \
  "$APP/Contents/MacOS/easybtx-node" >"$WORK/launch.log" 2>&1 &
LAUNCHED=$!
sleep 8
if kill -0 "$LAUNCHED" 2>/dev/null; then
  kill "$LAUNCHED"; wait "$LAUNCHED" 2>/dev/null || true
  echo "    started and stayed up"
else
  RC=0; wait "$LAUNCHED" || RC=$?
  tail -20 "$WORK/launch.log" >&2
  die "the signed app does not stay up (exit $RC; 137 means macOS killed it). Do NOT publish this build."
fi
codesign --verify --deep --strict "$APP" || die "starting the app changed it"

echo
case $MODE in
  notarize) echo "==> Signed, notarized and stapled:" ;;
  sign) echo "==> Signed but NOT notarized. Do not publish:" ;;
  adhoc) echo "==> AD-HOC TEST BUILD. Do not publish:" ;;
esac
(cd "$OUT" && shasum -a 256 "$NAME.dmg" "$NAME.app.tar.gz")
echo "    in $OUT"
[[ $MODE != notarize ]] || echo "==> Next: sign the update and build the feed (build-node-feed.sh --mac), docs/node-release-recipe.md step 6"
