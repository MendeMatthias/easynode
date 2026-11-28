#!/usr/bin/env bash
# Prove what install-systemd.sh plans, without installing anything.
#
# Every run is a DRY RUN (no --yes): the installer prints what it would do and
# changes nothing. Stub binaries stand in for btx-cli, caddy and btx-witness,
# so no node is needed. The front unit the installer renders is kept and read.
#
#   deploy/esplora/test-install-systemd.sh
#
# What it holds the installer to, for --tunnel-socket: the socket gets a
# directory of its own; a directory that exists is never chowned or chmodded;
# /run/<name>/ is left to systemd (RuntimeDirectory=); and a socket placed
# directly in /, /run, /tmp, /var/tmp or the service user's home is refused,
# because creating it there would mean taking that directory over.
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
T="$(mktemp -d)"
# Socket directories for the create/keep/refuse cases. Not under /tmp, which
# the installer refuses for a socket (any user can claim a name there).
C="${XDG_CACHE_HOME:-$HOME/.cache}"
mkdir -p "$C"
D="$(mktemp -d "$C/btx-install-test.XXXXXX")"
trap 'rm -rf "$T" "$D"' EXIT

pass=0; fail=0
ok()  { printf '  \033[32mPASS\033[0m  %s\n' "$*"; pass=$((pass+1)); }
bad() { printf '  \033[31mFAIL\033[0m  %s\n' "$*"; fail=$((fail+1)); }

mkdir -p "$T/bin"
cat > "$T/bin/btx-cli" <<'SH'
#!/bin/sh
echo '{"pruned":true,"pruneheight":184942,"blocks":291400}'
SH
cat > "$T/bin/caddy" <<'SH'
#!/bin/sh
[ "$1" = list-modules ] && echo http.handlers.rate_limit
exit 0
SH
printf '#!/bin/sh\nexit 0\n' > "$T/bin/btx-witness"
chmod +x "$T/bin/"*

# A copy of the installer that prints the front unit it rendered instead of
# deleting it, so the unit can be checked.
cp -r "$HERE" "$T/esplora"
sed -i "s|^trap 'rm -rf \"\$WORK\"' EXIT$|trap 'echo \"=== UNIT\"; cat \"\$WORK/btx-esplora-front.service\" 2>/dev/null' EXIT|" \
  "$T/esplora/install-systemd.sh"
grep -q '=== UNIT' "$T/esplora/install-systemd.sh" || { echo "could not instrument the installer"; exit 1; }

plan() {
  PATH="$T/bin:$PATH" BTX_CLI="$T/bin/btx-cli" bash "$T/esplora/install-systemd.sh" \
    --host witness-9.example.com "$@" 2>&1
}

ME="$(id -un)"
MYHOME="$(getent passwd "$ME" | cut -d: -f6)"

echo "── a socket placed directly in a shared directory is refused ──"
for sock in /front.sock /run/front.sock /var/run/front.sock /tmp/front.sock /var/tmp/front.sock \
            "$MYHOME/front.sock" /home/front.sock /run/a/b/front.sock relative/front.sock \
            "/tmp/../run/front.sock" /run//x/front.sock /tmp/btx-front/front.sock \
            /var/tmp/btx-front/front.sock /dev/shm/btx-front/front.sock \
            /run/systemd/front.sock /run/lock/front.sock; do
  out="$(plan --tunnel-socket "$sock")"; code=$?
  # Refused by the --tunnel-socket checks themselves, not some other exit 2.
  if [ "$code" -eq 2 ] && printf '%s' "$out" | grep -q -- '--tunnel-socket' \
     && ! printf '%s' "$out" | grep -q 'would run'; then
    ok "refused: $sock"
  else
    bad "not refused (exit $code): $sock"
    printf '%s\n' "$out" | tail -5 | sed 's/^/        /'
  fi
done

echo
echo "── /run/<name>/ is left to systemd ──"
out="$(plan --tunnel-socket /run/btx-front/front.sock)"
if printf '%s' "$out" | grep -qx 'RuntimeDirectory=btx-front' \
   && printf '%s' "$out" | grep -qx 'RuntimeDirectoryMode=0700' \
   && ! printf '%s' "$out" | grep -q 'would run: sudo install -d'; then
  ok "RuntimeDirectory=btx-front, mode 0700, and the installer creates no directory"
else
  bad "/run/btx-front/front.sock: $(printf '%s' "$out" | grep -E 'Runtime|install -d' | tr '\n' ' ')"
fi
printf '%s' "$out" | grep -qF 'Environment="BTX_ESPLORA_BIND=bind unix//run/btx-front/front.sock|0600"' \
  && ok "the front binds only that socket" || bad "the bind line is missing or wrong"
printf '%s' "$out" | grep -qx 'Environment=BTX_ESPLORA_HOST=:3080' \
  && ok "site address :3080 (cloudflared sends the public name to a unix origin)" \
  || bad "the site address is not :3080"
printf '%s' "$out" | grep -q 'AmbientCapabilities' \
  && bad "a socket-only front asks for low ports" || ok "no CAP_NET_BIND_SERVICE behind a tunnel"

echo
echo "── a new directory is created, an existing one never touched ──"
fresh="$D/new-dir/front.sock"
out="$(plan --tunnel-socket "$fresh")"
if printf '%s' "$out" | grep -qF "would run: sudo install -d -m 0700 -o $ME -g $(id -gn) $D/new-dir"; then
  ok "a socket directory that does not exist is created, 0700, the service user's"
else
  bad "no install -d for $D/new-dir: $(printf '%s' "$out" | grep 'install -d')"
fi
mkdir -m 0700 "$D/mine"
out="$(plan --tunnel-socket "$D/mine/front.sock")"; code=$?
if [ "$code" -eq 0 ] && ! printf '%s' "$out" | grep -q 'install -d'; then
  ok "an existing 0700 directory of the user's is used as it is, not chowned or chmodded"
else
  bad "existing $D/mine: exit $code, $(printf '%s' "$out" | grep 'install -d')"
fi
mkdir -m 0755 "$D/open"
out="$(plan --tunnel-socket "$D/open/front.sock")"; code=$?
if [ "$code" -eq 2 ] && ! printf '%s' "$out" | grep -q 'would run'; then
  ok "an existing directory others can enter is refused, and left as it is"
else
  bad "existing 0755 $D/open was not refused (exit $code)"
fi
[ "$(stat -c '%a' "$D/open")" = "755" ] && ok "and its mode is still 755" || bad "its mode changed"
out="$(plan --tunnel-socket "$D/no/such/parent/front.sock")"; code=$?
[ "$code" -eq 2 ] && ok "a chain of missing parents is refused" || bad "missing parents not refused (exit $code)"

echo
echo "── without --tunnel-socket: HTTPS on every interface, as a certificate needs ──"
out="$(plan)"
printf '%s' "$out" | grep -qx 'Environment=BTX_ESPLORA_HOST=witness-9.example.com' \
  && printf '%s' "$out" | grep -qx 'Environment="BTX_ESPLORA_BIND="' \
  && printf '%s' "$out" | grep -qx 'AmbientCapabilities=CAP_NET_BIND_SERVICE' \
  && ok "host, empty bind, low ports" || bad "the HTTPS unit is not as expected"
printf '%s' "$out" | grep -qx 'Environment="BTX_ESPLORA_CORS_METHODS=GET, OPTIONS"' \
  && ok "a witness advertises GET, OPTIONS only" || bad "CORS methods wrong for a witness"
printf '%s' "$out" | grep -q 'run --config /etc/btx-esplora/Caddyfile ' \
  && printf '%s' "$out" | grep -qF "would run: sudo install -D -m 0644 $T/esplora/Caddyfile.template /etc/btx-esplora/Caddyfile" \
  && ok "the unit runs an installed copy at /etc/btx-esplora/Caddyfile, not the clone's file" \
  || bad "the unit does not run the installed copy"

echo
echo "──────────────────────────────────────────────"
printf '  passed %d, failed %d\n' "$pass" "$fail"
[ "$fail" -eq 0 ] || exit 1
echo "  The installer plans what its header says it plans."
