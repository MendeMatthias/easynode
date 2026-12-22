#!/usr/bin/env bash
# Prove the publish script's SHA256SUMS gate against a CI-SHAPED sums file.
#
# The gate shipped once against a hand-written sums file that happened to match
# its author's assumptions, and could not pass for any real release: CI hashed
# the bundler's "easyBTX Node_<ver>_..." names (with a space) and the recipe
# renamed the assets afterwards. This fixture is what CI now produces, so the
# gate is tested against the input it will actually get. Runs in ci.yml.
#
# Only the OFFLINE half is exercised: the run stops at signature verification,
# which needs a real key. What is asserted is the sums gate's verdict per asset,
# read off the script's own output.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PUB="$HERE/publish-node-release.sh"
VER="$(python3 -c "import json;print(json.load(open('$HERE/../src-tauri/tauri.conf.json'))['version'])")"
T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
A="$T/assets"; mkdir -p "$A"

# The observer gate (scripts/observer-ok.sh, easynode#37) runs FIRST in the
# publish script, and a CI runner has no observer. Feed it a row written now
# with state `ok`, so the sums fixtures below run through the real gate rather
# than around it; the last case then hands it a FORK row and expects the
# publish script to refuse before it looks at a single asset.
export BTX_OBSERVER_TSV="$T/observer.tsv"
observer_row() {  # <state>
  printf 'utc\tblocks\theaders\tbehind\tpeers\tarchival_at_tip\tstored_attestations\tstate\n%s\t210816\t210816\t0\t20\t1\t3650\t%s\n' \
    "$(date -u +%FT%TZ)" "$1" > "$BTX_OBSERVER_TSV"
}
observer_row ok

printf 'appimage bytes' > "$A/BTX-Node_${VER}_amd64.AppImage"
printf 'sig'            > "$A/BTX-Node_${VER}_amd64.AppImage.sig"
printf 'setup bytes'    > "$A/BTX-Node_${VER}_x64-setup.exe"
printf 'sig'            > "$A/BTX-Node_${VER}_x64-setup.exe.sig"
# Exactly what the two workflows emit: a Linux sums file (sha256sum *) and a
# Windows one (single line, may have crossed a Windows box: binary-mode star,
# CRLF). Concatenated the way an operator collects them into one asset dir.
( cd "$A" && sha256sum "BTX-Node_${VER}_amd64.AppImage" ) > "$A/SHA256SUMS"
printf '%s *%s\r\n' "$(sha256sum "$A/BTX-Node_${VER}_x64-setup.exe" | cut -d' ' -f1)" "BTX-Node_${VER}_x64-setup.exe" >> "$A/SHA256SUMS"

run() { bash "$PUB" "$VER" "$A" >"$T/out" 2>&1 || true; }

echo "== every asset matches: the gate must pass both, then stop at signatures =="
run
grep -q "BTX-Node_${VER}_amd64.AppImage matches the gate run" "$T/out" || { echo "FAIL: AppImage not matched"; cat "$T/out"; exit 1; }
grep -q "BTX-Node_${VER}_x64-setup.exe matches the gate run" "$T/out"  || { echo "FAIL: setup.exe not matched (star/CRLF line)"; cat "$T/out"; exit 1; }
grep -q "is not listed in SHA256SUMS" "$T/out" && { echo "FAIL: a listed asset was reported missing"; cat "$T/out"; exit 1; }
grep -q "does not match the gate run" "$T/out" && { echo "FAIL: a matching asset was reported tampered"; cat "$T/out"; exit 1; }
grep -q "observer-ok: .* state=ok" "$T/out" || { echo "FAIL: the observer gate did not report the fresh ok row"; cat "$T/out"; exit 1; }
echo "   pass"

echo "== tampered bytes: refused =="
printf 'tampered' > "$A/BTX-Node_${VER}_amd64.AppImage"
run
grep -q "BTX-Node_${VER}_amd64.AppImage does not match the gate run" "$T/out" || { echo "FAIL: tampering not caught"; cat "$T/out"; exit 1; }
grep -q "Refusing to publish" "$T/out" || { echo "FAIL: no refusal"; exit 1; }
echo "   pass"

echo "== an asset the gates never saw: refused =="
printf 'orphan' > "$A/BTX-Node_${VER}_aarch64.app.tar.gz"; printf 'sig' > "$A/BTX-Node_${VER}_aarch64.app.tar.gz.sig"
run
grep -q "BTX-Node_${VER}_aarch64.app.tar.gz is not listed in SHA256SUMS" "$T/out" || { echo "FAIL: unlisted asset not caught"; cat "$T/out"; exit 1; }
echo "   pass"

echo "== a .deb with no .sig: refused, like every build the updater serves =="
# Since 0.7.0 a .deb install updates itself from node-deb.json, so the .deb
# is served by the updater like the AppImage and must carry its signature.
printf 'deb bytes' > "$A/BTX-Node_${VER}_amd64.deb"
run
grep -q "error: BTX-Node_${VER}_amd64.deb has no BTX-Node_${VER}_amd64.deb.sig" "$T/out" || { echo "FAIL: an unsigned .deb was not refused"; cat "$T/out"; exit 1; }
printf 'sig' > "$A/BTX-Node_${VER}_amd64.deb.sig"
run
grep -q "amd64.deb has no" "$T/out" && { echo "FAIL: a signed .deb was refused for a missing .sig"; cat "$T/out"; exit 1; }
echo "   pass"

echo "== a release that is only a .dmg: nothing for the updater, passes =="
# A Mac-only download (0.10.2). With no .sig in the folder the script took
# every file for a signed one and refused the .dmg.
ALL_ASSETS="$A"; A="$T/dmg-only"; mkdir "$A"
printf 'dmg bytes' > "$A/BTX-Node_${VER}_aarch64.dmg"
( cd "$A" && sha256sum "BTX-Node_${VER}_aarch64.dmg" ) > "$A/SHA256SUMS"
run
grep -q "DRY RUN complete" "$T/out" || { echo "FAIL: a .dmg alone did not pass the offline checks"; cat "$T/out"; exit 1; }
printf 'tampered' > "$A/BTX-Node_${VER}_aarch64.dmg"
run
grep -q "aarch64.dmg does not match the gate run" "$T/out" || { echo "FAIL: a changed .dmg was not caught"; cat "$T/out"; exit 1; }
A="$ALL_ASSETS"
echo "   pass"

echo "== the box's own node on a fork: refused before any asset is read =="
observer_row FORK
run
grep -q "observer-ok: the last state is 'FORK'" "$T/out" || { echo "FAIL: a FORK row was not refused"; cat "$T/out"; exit 1; }
grep -q "matches the gate run" "$T/out" && { echo "FAIL: assets were examined despite the fork"; cat "$T/out"; exit 1; }
echo "   pass"
echo "publish gate: all fixtures behave"
