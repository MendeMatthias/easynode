#!/usr/bin/env bash
# Install the Esplora stack as systemd units, with the precondition checked
# FIRST. This is the server path: a machine that serves Esplora without the
# easyNode desktop app, which is the shape esplora-1.easybtx.com will run.
#
# The README used to say "fill in the templates and install them", which is
# four files, two placeholder substitutions, a binary path, a marker directory
# and an enable. Every one of them is a chance to install a unit that starts
# and then fails in a way nobody reads.
#
# WHAT IT REFUSES, AND WHY IT REFUSES IT FIRST. electrs indexes from btxd's
# block files and a pruned datadir deletes them, so the index can never be
# built and cannot be completed later without a full resync. btxd's own answer
# is authoritative and this asks it before touching anything: a datadir's
# btx_rw.conf outranks its conf file, so a conf that says prune=0 proves
# nothing (measured on the release box 2026-09-04, where the conf said 0 and
# the node had been pruning at 4096 for weeks). electrs would otherwise
# discover this hours into an index it was never going to finish.
#
# TWO TIERS, and most operators want the smaller one.
#
#   --mode witness   (default) btxd + btx-witness + the front. Serves the two
#                    routes a wallet needs to settle a fork. Works on ANY node,
#                    including a pruned one: pruning discards block DATA, not
#                    the block INDEX. This is the tier the network is short of.
#
#   --mode esplora   btxd + electrs + the front. Serves the whole Esplora API,
#                    including balances and history. Needs prune=0, the full
#                    ~124 GiB chain, and an index on top of it.
#
#   deploy/esplora/install-systemd.sh --host esplora-1.example.com [options]
#
# Options:
#   --mode <tier>        witness (default) or esplora
#   --host <name>        the public hostname Caddy serves and gets a certificate for
#   --user <name>        the service user (default: the invoking user)
#   --datadir <path>     btxd's datadir, holding blocks/ and .cookie (default /var/lib/btx)
#   --db-dir <path>      where electrs keeps its index (default /var/lib/electrs-db)
#   --rpc <addr:port>    btxd's JSON-RPC (default 127.0.0.1:19334)
#   --tunnel-socket <path>  behind a tunnel (Cloudflare): the front listens ONLY on
#                        this unix socket (mode 0600, the service user's) and
#                        takes no certificate; point the tunnel at it. Without
#                        it the front serves --host over HTTPS on every
#                        interface, as a certificate needs ports 80 and 443.
#   --yes                actually do it; without this the plan is printed and nothing changes
#
# It prints exactly what it would write and changes nothing until --yes.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
HOST=""
MODE=witness
SVC_USER="${SUDO_USER:-$(id -un)}"
DATADIR=/var/lib/btx
DB_DIR=/var/lib/electrs-db
RPC=127.0.0.1:19334
TUNNEL_SOCKET=""
APPLY=0

while [ $# -gt 0 ]; do
  case "$1" in
    --mode)    MODE="${2:?--mode needs a value}"; shift 2 ;;
    --host)    HOST="${2:?--host needs a value}"; shift 2 ;;
    --user)    SVC_USER="${2:?--user needs a value}"; shift 2 ;;
    --datadir) DATADIR="${2:?--datadir needs a value}"; shift 2 ;;
    --db-dir)  DB_DIR="${2:?--db-dir needs a value}"; shift 2 ;;
    --rpc)     RPC="${2:?--rpc needs a value}"; shift 2 ;;
    --tunnel-socket) TUNNEL_SOCKET="${2:?--tunnel-socket needs a path}"; shift 2 ;;
    --yes)     APPLY=1; shift ;;
    -h|--help) sed -n '2,30p' "$0"; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

case "$MODE" in
  witness|esplora) : ;;
  *) echo "--mode must be witness or esplora, not '$MODE'" >&2; exit 2 ;;
esac
[ -n "$HOST" ] || { echo "--host is required (the name Caddy serves and gets a certificate for)" >&2; exit 2; }
case "$HOST" in
  *[!a-zA-Z0-9.-]*) echo "--host must be a hostname, not a URL or an expression: $HOST" >&2; exit 2 ;;
  *.*) : ;;
  *) echo "--host needs a dot: a full hostname, not '$HOST'" >&2; exit 2 ;;
esac
if [ -n "$TUNNEL_SOCKET" ]; then
  case "$TUNNEL_SOCKET" in
    /*) : ;;
    *) echo "--tunnel-socket must be an absolute path: $TUNNEL_SOCKET" >&2; exit 2 ;;
  esac
  case "$TUNNEL_SOCKET" in
    *[!a-zA-Z0-9/._-]*) echo "--tunnel-socket must be a plain path (no spaces or |): $TUNNEL_SOCKET" >&2; exit 2 ;;
    */./*|*/../*|*/.|*/..|*//*) echo "--tunnel-socket must not contain ., .. or //: $TUNNEL_SOCKET" >&2; exit 2 ;;
  esac
  # THE SOCKET GETS A DIRECTORY OF ITS OWN, and this script never changes the
  # owner or mode of a directory that already exists. A socket placed directly
  # in /run, /tmp or a home directory would otherwise have that directory
  # chowned to the service user and made 0700, which breaks every other
  # program that uses it; and a directory under /run is gone after a reboot.
  SOCK_DIR="$(dirname "$TUNNEL_SOCKET")"
  SVC_HOME="$(getent passwd "$SVC_USER" | cut -d: -f6 || true)"
  [ -n "$SVC_HOME" ] || { echo "--tunnel-socket: no such user $SVC_USER" >&2; exit 2; }
  SVC_GROUP="$(id -gn "$SVC_USER" 2>/dev/null || true)"
  RUNTIME_DIR=""
  case "$SOCK_DIR" in
    /|/run|/var/run|/tmp|/var/tmp|/home|/root|/etc|/usr|/var|/opt|/srv|"$SVC_HOME")
      echo "--tunnel-socket must be in a directory of its own, not directly in $SOCK_DIR" >&2
      echo "       (for example /run/btx-front/front.sock): this script would otherwise" >&2
      echo "       have to change who owns $SOCK_DIR." >&2
      exit 2 ;;
    /run/*/*|/var/run/*)
      echo "--tunnel-socket under /run must be /run/<name>/<socket>, one level deep," >&2
      echo "       which systemd recreates at every start (RuntimeDirectory=): $TUNNEL_SOCKET" >&2
      exit 2 ;;
    /tmp/*|/var/tmp/*|/dev/shm/*)
      echo "--tunnel-socket must not be under $(echo "$SOCK_DIR" | cut -d/ -f1-2)/: any local user can" >&2
      echo "       create that directory first and put their own socket where the tunnel" >&2
      echo "       connects, and a tmpfs one is gone after a reboot. Use /run/<name>/." >&2
      exit 2 ;;
    /run/*)
      # systemd creates /run/<name> owned by the service user, mode 0700, at
      # every start: it survives reboots, and nothing here creates it. But
      # systemd also RE-OWNS an existing RuntimeDirectory= and removes it when
      # the unit stops, so a name that already exists and is not this
      # service's (/run/user, /run/systemd, /run/lock, ...) is refused.
      if [ -e "$SOCK_DIR" ] && [ "$(stat -c '%U' "$SOCK_DIR")" != "$SVC_USER" ]; then
        echo "--tunnel-socket: $SOCK_DIR already exists and is not $SVC_USER's. systemd would" >&2
        echo "       take it over and delete it when the front stops; pick a new name." >&2
        exit 2
      fi
      RUNTIME_DIR="${SOCK_DIR#/run/}" ;;
    *)
      if [ -e "$SOCK_DIR" ]; then
        # Used as it is, never changed. It must already be the service
        # user's own and closed to everyone else, or the socket's 0600 is
        # not the only thing deciding who can name a client.
        owner="$(stat -c '%U' "$SOCK_DIR")"; mode="$(stat -c '%a' "$SOCK_DIR")"
        if [ ! -d "$SOCK_DIR" ] || [ "$owner" != "$SVC_USER" ] || [ "${mode: -2}" != "00" ]; then
          echo "--tunnel-socket's directory $SOCK_DIR exists but is not $SVC_USER's own" >&2
          echo "       directory closed to others (owner $owner, mode $mode). This script will" >&2
          echo "       not change it: pick a new directory, or fix it yourself." >&2
          exit 2
        fi
      elif [ ! -d "$(dirname "$SOCK_DIR")" ]; then
        echo "--tunnel-socket: $(dirname "$SOCK_DIR") does not exist; this script creates" >&2
        echo "       only the socket's own directory, not a chain of parents." >&2
        exit 2
      fi ;;
  esac
  [ -n "$SVC_GROUP" ] || { echo "--tunnel-socket: $SVC_USER has no group" >&2; exit 2; }
fi

say() { printf '  %s\n' "$*"; }
run() { if [ "$APPLY" -eq 1 ]; then sudo "$@"; else printf '    would run: sudo %s\n' "$*"; fi; }

echo "── the precondition, asked of the node itself ──"
# btx-cli is not necessarily on PATH for a service user; try the usual places.
BCLI="${BTX_CLI:-}"
if [ -z "$BCLI" ]; then
  for c in btx-cli /usr/local/bin/btx-cli "$HOME/.local/bin/btx-cli"; do
    command -v "$c" >/dev/null 2>&1 && { BCLI="$c"; break; }
  done
fi
if [ -z "$BCLI" ]; then
  echo "ABORT: no btx-cli found. Set BTX_CLI=/path/to/btx-cli." >&2
  exit 3
fi
info="$("$BCLI" -datadir="$DATADIR" getblockchaininfo 2>/dev/null || true)"
if [ -z "$info" ]; then
  echo "ABORT: btxd at $DATADIR did not answer getblockchaininfo." >&2
  echo "       Start it and try again. This script refuses to guess a datadir's" >&2
  echo "       prune posture from its config file: the datadir's own btx_rw.conf" >&2
  echo "       outranks that file, and a node has run pruned against a conf that" >&2
  echo "       said prune=0 for weeks." >&2
  exit 3
fi
pruned="$(printf '%s' "$info" | python3 -c 'import json,sys; d=json.load(sys.stdin); print("yes" if d.get("pruned") else "no", d.get("pruneheight") or 0, d.get("blocks") or 0)')"
set -- $pruned
if [ "$MODE" = esplora ] && [ "$1" = "yes" ]; then
  echo "ABORT: this datadir is pruned (history below block $2 is gone)." >&2
  echo "       electrs indexes from the block files on disk and the ones it needs" >&2
  echo "       are not there. Setting prune=0 now is not enough, because nothing" >&2
  echo "       re-downloads history that was discarded: serving Esplora from this" >&2
  echo "       datadir requires a full resync with prune=0 from the start." >&2
  echo "" >&2
  echo "       This node CAN serve as a fork witness, which is the tier the network" >&2
  echo "       is actually short of. Re-run with --mode witness." >&2
  exit 3
fi
if [ "$MODE" = witness ]; then
  # Pruning discards block DATA, not the block INDEX, so a witness works on any
  # node. Verified against this project's own validator (pruneheight 184942) on
  # 2026-09-06: it answered heights 1, 50000 and 150000 correctly.
  if [ "$1" = "yes" ]; then
    say "btxd is pruned below block $2 and at block $3 — fine for a witness, which"
    say "reads block hashes from the index, not block data from disk."
  else
    say "btxd is unpruned and at block $3."
  fi
else
  say "btxd is unpruned and at block $3. electrs can index it."
fi

echo
echo "── the binaries ──"
missing=0
NEED_BINS="caddy"
[ "$MODE" = esplora ] && NEED_BINS="electrs caddy"
[ "$MODE" = witness ] && NEED_BINS="btx-witness caddy"
for b in $NEED_BINS; do
  path="$(command -v "$b" || true)"
  [ -z "$path" ] && [ -x "/usr/local/bin/$b" ] && path="/usr/local/bin/$b"
  [ -z "$path" ] && [ -x "$HOME/.local/bin/$b" ] && path="$HOME/.local/bin/$b"
  if [ -z "$path" ]; then
    case "$b" in
      btx-witness) say "$b: NOT FOUND — build it with: (cd crates/btx-core && cargo build --release --bin btx-witness)" ;;
      *)           say "$b: NOT FOUND — build it with deploy/esplora/build-$b.sh" ;;
    esac
    missing=1
  else
    say "$b: $path"
  fi
done
if [ "$missing" -eq 1 ]; then
  echo "ABORT: build the missing binaries first; this script installs units, it does not fetch code." >&2
  exit 3
fi
if ! caddy list-modules 2>/dev/null | grep -qx 'http.handlers.rate_limit'; then
  echo "ABORT: this caddy has no rate_limit module, and the Caddyfile needs it." >&2
  echo "       deploy/esplora/build-caddy.sh builds one that does." >&2
  exit 3
fi
say "caddy carries the rate-limit module"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

if [ "$MODE" = esplora ]; then
  UPSTREAM=127.0.0.1:3000
  BACKEND_UNIT=electrs.service
  sed -e "s|^User=USER$|User=$SVC_USER|" \
      -e "s|--daemon-dir /var/lib/btx|--daemon-dir $DATADIR|" \
      -e "s|--daemon-rpc-addr 127.0.0.1:19334|--daemon-rpc-addr $RPC|" \
      -e "s|--db-dir /var/lib/electrs-db|--db-dir $DB_DIR|" \
      "$HERE/electrs.service.template" > "$WORK/$BACKEND_UNIT"
else
  UPSTREAM=127.0.0.1:3081
  BACKEND_UNIT=btx-witness.service
  sed -e "s|^User=USER$|User=$SVC_USER|" \
      -e "s|--datadir /var/lib/btx|--datadir $DATADIR|" \
      -e "s|--rpc 127.0.0.1:19334|--rpc $RPC|" \
      "$HERE/btx-witness.service.template" > "$WORK/$BACKEND_UNIT"
fi

# The front runs as its own unit reading a COPY of this directory's Caddyfile
# at a fixed path, with every placeholder supplied as environment. Until 0.9.2
# it read the repository's file in place, so whatever a clone had checked out
# (a branch, a half-finished edit) became production at the next restart; an
# update is now a re-run of this installer, which shows what it will write.
CADDYFILE=/etc/btx-esplora/Caddyfile
# A witness accepts no POST, so it does not advertise one.
CORS_METHODS="GET, POST, OPTIONS"
[ "$MODE" = witness ] && CORS_METHODS="GET, OPTIONS"
if [ -n "$TUNNEL_SOCKET" ]; then
  # Only the socket: nothing listens on TCP, and the header that names the
  # client is read only there (Caddyfile.template, "WHO THE CLIENT IS"). Any
  # Host: cloudflared sends the public name to a unix origin.
  SITE=":3080"
  BIND_LINE="bind unix/$TUNNEL_SOCKET|0600"
  LISTEN_NOTE="# Only the unix socket $TUNNEL_SOCKET, which the tunnel alone uses."
  if [ -n "$RUNTIME_DIR" ]; then
    LISTEN_NOTE="$LISTEN_NOTE
RuntimeDirectory=$RUNTIME_DIR
RuntimeDirectoryMode=0700"
  fi
else
  SITE="$HOST"
  BIND_LINE=""
  LISTEN_NOTE="# Ports 80 and 443 must reach this machine or Caddy cannot get a certificate.
AmbientCapabilities=CAP_NET_BIND_SERVICE"
fi
cat > "$WORK/btx-esplora-front.service" <<UNIT
[Unit]
Description=easyNode Esplora front (Caddy: TLS, CORS, freshness headers)
After=network-online.target $BACKEND_UNIT
Wants=network-online.target

[Service]
User=$SVC_USER
Type=simple
Environment=BTX_ESPLORA_HOST=$SITE
Environment=BTX_ESPLORA_RUN=/run
Environment=BTX_ESPLORA_ELECTRS=$UPSTREAM
Environment=BTX_ESPLORA_BTXD_RPC=$RPC
Environment="BTX_ESPLORA_BIND=$BIND_LINE"
Environment="BTX_ESPLORA_CORS_METHODS=$CORS_METHODS"
$LISTEN_NOTE
ExecStart=$(command -v caddy) run --config $CADDYFILE --adapter caddyfile
Restart=on-failure
RestartSec=10

[Install]
WantedBy=multi-user.target
UNIT

echo
echo "── what will be installed ($MODE) ──"
if [ "$MODE" = esplora ]; then
  say "electrs.service              user $SVC_USER, datadir $DATADIR, index $DB_DIR"
else
  say "btx-witness.service          user $SVC_USER, datadir $DATADIR, two read-only routes"
fi
if [ -n "$TUNNEL_SOCKET" ]; then
  say "btx-esplora-front.service    only on $TUNNEL_SOCKET (behind a tunnel), config $CADDYFILE"
else
  say "btx-esplora-front.service    https://$HOST on every interface, config $CADDYFILE"
fi
say "$CADDYFILE                   a copy of $HERE/Caddyfile.template"
say "btx-staleness.service/.timer the freshness guardian, every 30s"
say "/usr/local/bin/btx-staleness-check.sh"
say "markers in /run (tmpfs; the guardian recreates them)"

echo
echo "── install ──"
run install -m 0755 "$HERE/btx-staleness-check.sh" /usr/local/bin/btx-staleness-check.sh
run install -D -m 0644 "$HERE/Caddyfile.template" "$CADDYFILE"
# Only a socket directory that does not exist yet, and never one under /run
# (systemd makes that one). An existing directory is used as it is.
if [ -n "$TUNNEL_SOCKET" ] && [ -z "$RUNTIME_DIR" ] && [ ! -e "$SOCK_DIR" ]; then
  run install -d -m 0700 -o "$SVC_USER" -g "$SVC_GROUP" "$SOCK_DIR"
fi
run install -m 0644 "$WORK/$BACKEND_UNIT" "/etc/systemd/system/$BACKEND_UNIT"
run install -m 0644 "$WORK/btx-esplora-front.service" /etc/systemd/system/btx-esplora-front.service
run install -m 0644 "$HERE/btx-staleness.service" /etc/systemd/system/btx-staleness.service
run install -m 0644 "$HERE/btx-staleness.timer" /etc/systemd/system/btx-staleness.timer
[ "$MODE" = esplora ] && run install -d -o "$SVC_USER" -g "$SVC_USER" "$DB_DIR"
run systemctl daemon-reload
# The guardian starts FIRST and on its own: until it has written a marker the
# front answers `unverified`, which is the honest state and the one this
# deployment wants on the way up rather than on the way to a wrong claim.
run systemctl enable --now btx-staleness.timer
run systemctl enable --now "$BACKEND_UNIT"
run systemctl enable --now btx-esplora-front.service

echo
if [ "$APPLY" -ne 1 ]; then
  echo "Nothing was changed. Re-run with --yes to apply."
  exit 0
fi
if [ -n "$TUNNEL_SOCKET" ]; then
cat <<NEXT
The front listens only on $TUNNEL_SOCKET. Point the tunnel at it (cloudflared
config.yml; no httpHostHeader, which cloudflared does not apply to a unix origin),
and run cloudflared as $SVC_USER, the only user the socket admits:

  ingress:
    - hostname: $HOST
      service: unix:$TUNNEL_SOCKET
    - service: http_status:404

Check it before the tunnel: curl --unix-socket $TUNNEL_SOCKET -H 'Host: $HOST' http://x/blocks/tip/height

NEXT
fi
if [ "$MODE" = esplora ]; then
cat <<NEXT
Installed. Then, in this order:

  1. journalctl -fu electrs        — the first index takes hours on a full chain
  2. curl -sI https://$HOST/blocks/tip/height | grep -i x-btx-freshness
     It says 'unverified' until the guardian has judged it against the census.
  3. scripts/verify-esplora.sh https://$HOST <mainnet-address-with-spend-history>
     Do not advertise this endpoint to anyone until that passes, against a
     reference that is NOT this host.
NEXT
else
cat <<NEXT
Installed. Then:

  1. journalctl -fu btx-witness    — it serves immediately; there is no index
  2. curl -s https://$HOST/blocks/tip/height
     curl -s https://$HOST/block-height/\$(( \$(curl -s https://$HOST/blocks/tip/height) - 6 ))
     and check that hash against your own node's getblockhash.
  3. curl -sI https://$HOST/blocks/tip/height | grep -i x-btx-freshness
     'unverified' until the guardian has judged it against the census.
  4. deploy/esplora/test-witness.sh proves the same things locally.

  This host serves NO address or transaction data, which is the point: a
  witness makes no claim about an index. It becomes useful to wallets when its
  origin is added to WITNESS_ONLY_ORIGINS in pq-wallet and released.
NEXT
fi
