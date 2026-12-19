#!/usr/bin/env bash
# Prove the Caddy front does what the comments in Caddyfile.template claim.
#
# WHY THIS EXISTS. Every incident recorded in that file is about a component
# that looked fine and answered confidently while being wrong, and until this
# script the front itself had never been run at all: not validated, not
# started, never asked what header it emits. The three freshness states, the
# "CORS exactly once" rule and the "btxd's RPC stays unreachable" rule were
# assertions in comments.
#
# It runs entirely on localhost against stubs. No BTX node, no chain, no
# network, nothing under any datadir. Two python stubs stand in for electrs
# (127.0.0.1:3000) and for btxd's REST+RPC port (127.0.0.1:19334); the real
# Caddyfile.template is started in front of them, unmodified.
#
#   deploy/esplora/test-front.sh
#
# Needs: python3, curl, and a caddy carrying the rate-limit plugin
# (deploy/esplora/build-caddy.sh). Skips with exit 0 and a message when caddy
# is missing, so it is safe to call from a wider test run.
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
TEMPLATE="$HERE/Caddyfile.template"
export PATH="$HOME/.local/bin:$HOME/go/bin:$PATH"

CADDY="${CADDY:-$(command -v caddy || true)}"
if [ -z "$CADDY" ]; then
  echo "SKIP: no caddy on PATH. Build one with deploy/esplora/build-caddy.sh."
  exit 0
fi
if ! "$CADDY" list-modules 2>/dev/null | grep -q '^http.handlers.rate_limit$'; then
  echo "SKIP: $CADDY has no rate_limit module; deploy/esplora/build-caddy.sh builds one that does."
  exit 0
fi

# Ports in a range nothing else uses, because everything this talks to is a
# stub. The defaults were the REAL deployment's (3080/3000/19334), which meant
# the script skipped itself on any machine actually running a node — including
# the one it was written on, where the live validator holds 19334. A test that
# silently opts out on exactly the machines that have the software is not a
# test. Override them if these ever collide.
FRONT_PORT="${FRONT_PORT:-13080}"
ELECTRS_PORT="${ELECTRS_PORT:-13000}"
BTXD_PORT="${BTXD_PORT:-13334}"
# Caddy's admin endpoint. It defaults to 127.0.0.1:2019 and Caddy REFUSES TO
# START when that address is taken. That is a real deployment failure, not a
# test artifact: on this machine a Windows process holds 2019 and WSL2 shares
# localhost, so the front would not start and the reason is one line deep in
# a log nobody reads. The test gives it its own port instead.
export CADDY_ADMIN="${CADDY_ADMIN:-127.0.0.1:12019}"
TIP=211448
HASH=aa11bb22cc33dd44ee55ff6600112233445566778899aabbccddeeff00112233

WORK="$(mktemp -d)"
RUN="$WORK/run"
mkdir -p "$RUN"
# The front listens on TCP AND on a unix socket, as a deployment behind a
# tunnel does: requests on the socket may name their client, TCP ones never.
SOCK="$WORK/front.sock"
BIND_LINE="bind 127.0.0.1 unix/$SOCK|0600"
# A small total, and a client limit of 20 a second (the default is 100 per
# 5 s), so the test can exceed both without being a load test.
MAX_RPS=50
pids=()
cleanup() {
  for p in "${pids[@]:-}"; do [ -n "$p" ] && kill "$p" 2>/dev/null; done
  wait 2>/dev/null
  rm -rf "$WORK"
}
trap cleanup EXIT

pass=0; fail=0
ok()  { printf '  \033[32mPASS\033[0m  %s\n' "$*"; pass=$((pass+1)); }
bad() { printf '  \033[31mFAIL\033[0m  %s\n' "$*"; fail=$((fail+1)); }
# Called on the rate-limit burst's inconclusive branch, which never ran here
# before and would have died with "info: command not found".
info() { printf '  ....  %s\n' "$*"; }

# ── the stubs ────────────────────────────────────────────────────────────────
# The electrs stub deliberately sets its OWN Access-Control-Allow-Origin, which
# is the condition the front's header_down directives exist to strip. If Caddy
# stopped stripping it, browsers would see two and reject the response, and
# that is what broke the web wallet once.
cat > "$WORK/electrs_stub.py" <<PY
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer
TIP, HASH = "$TIP", "$HASH"
class H(BaseHTTPRequestHandler):
    def _send(self, code, body, ctype="text/plain"):
        b = body.encode()
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(b)))
        # electrs --cors '*' emits this itself; Caddy must strip it.
        self.send_header("Access-Control-Allow-Origin", "*")
        self.send_header("Access-Control-Allow-Methods", "GET, POST, OPTIONS")
        self.end_headers()
        self.wfile.write(b)
    def do_GET(self):
        p = self.path
        if p == "/blocks/tip/height": self._send(200, TIP)
        elif p.startswith("/block-height/"): self._send(200, HASH)
        elif p == "/mempool": self._send(200, '{"count":0}', "application/json")
        elif p == "/blocks": self._send(200, '[{"height":%s}]' % TIP, "application/json")
        else: self._send(404, "not found")
    def do_POST(self):
        n = int(self.headers.get("Content-Length") or 0)
        self.rfile.read(n)
        # Marks anything that reached electrs rather than btxd.
        self._send(400, "electrs-stub: sendrawtransaction refused")
    def log_message(self, *a): pass
HTTPServer(("127.0.0.1", $ELECTRS_PORT), H).serve_forever()
PY

# The btxd stub serves REST and JSON-RPC on ONE port, as btxd really does. The
# front must forward GET /rest/block/* here and must never let anything reach
# the RPC endpoint, which is POST to "/".
cat > "$WORK/btxd_stub.py" <<PY
from http.server import BaseHTTPRequestHandler, HTTPServer
class H(BaseHTTPRequestHandler):
    def _send(self, code, body):
        b = body.encode()
        self.send_response(code); self.send_header("Content-Length", str(len(b))); self.end_headers()
        self.wfile.write(b)
    def do_GET(self):
        if self.path.startswith("/rest/block/"): self._send(200, "btxd-rest-block-bytes")
        else: self._send(404, "btxd: not a REST path")
    def do_POST(self):
        n = int(self.headers.get("Content-Length") or 0); self.rfile.read(n)
        # If this is ever reached through the front, the node's RPC is exposed.
        self._send(200, "BTXD-RPC-REACHED")
    def log_message(self, *a): pass
HTTPServer(("127.0.0.1", $BTXD_PORT), H).serve_forever()
PY

for port in "$ELECTRS_PORT" "$BTXD_PORT" "$FRONT_PORT"; do
  if (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
    exec 3<&- 2>/dev/null
    echo "SKIP: 127.0.0.1:$port is already in use; set FRONT_PORT/ELECTRS_PORT/BTXD_PORT to free ones."
    exit 0
  fi
done

python3 "$WORK/electrs_stub.py" & pids+=($!)
python3 "$WORK/btxd_stub.py" & pids+=($!)

echo "── the template is valid Caddy configuration ──"
# First as the app runs it: no bind line, Caddy's own choice of address.
if BTX_ESPLORA_HOST="http://127.0.0.1:$FRONT_PORT" BTX_ESPLORA_RUN="$RUN" \
     BTX_ESPLORA_ELECTRS="127.0.0.1:$ELECTRS_PORT" BTX_ESPLORA_BTXD_RPC="127.0.0.1:$BTXD_PORT" \
     "$CADDY" validate --config "$TEMPLATE" --adapter caddyfile >"$WORK/validate.log" 2>&1; then
  ok "caddy validate accepts Caddyfile.template"
else
  bad "caddy validate REJECTED Caddyfile.template"
  sed 's/^/        /' "$WORK/validate.log" | tail -12
  echo; echo "  passed $pass, failed $fail"; exit 1
fi
if BTX_ESPLORA_HOST="http://127.0.0.1:$FRONT_PORT" BTX_ESPLORA_RUN="$RUN" \
     BTX_ESPLORA_ELECTRS="127.0.0.1:$ELECTRS_PORT" BTX_ESPLORA_BTXD_RPC="127.0.0.1:$BTXD_PORT" \
     BTX_ESPLORA_BIND="$BIND_LINE" BTX_ESPLORA_MAX_RPS="$MAX_RPS" BTX_ESPLORA_CLIENT_EVENTS=20 BTX_ESPLORA_CLIENT_WINDOW=1s \
     "$CADDY" validate --config "$TEMPLATE" --adapter caddyfile >"$WORK/validate.log" 2>&1; then
  ok "and as a tunnel's front runs it, bound to a unix socket as well"
else
  bad "caddy validate REJECTED Caddyfile.template with BTX_ESPLORA_BIND set"
  sed 's/^/        /' "$WORK/validate.log" | tail -12
  echo; echo "  passed $pass, failed $fail"; exit 1
fi

BTX_ESPLORA_HOST="http://127.0.0.1:$FRONT_PORT" BTX_ESPLORA_RUN="$RUN" \
  BTX_ESPLORA_ELECTRS="127.0.0.1:$ELECTRS_PORT" BTX_ESPLORA_BTXD_RPC="127.0.0.1:$BTXD_PORT" \
  BTX_ESPLORA_BIND="$BIND_LINE" BTX_ESPLORA_MAX_RPS="$MAX_RPS" BTX_ESPLORA_CLIENT_EVENTS=20 BTX_ESPLORA_CLIENT_WINDOW=1s \
  "$CADDY" run --config "$TEMPLATE" --adapter caddyfile >"$WORK/caddy.log" 2>&1 & pids+=($!)

up=0
for _ in $(seq 1 60); do
  if curl -sS -o /dev/null -m 2 "http://127.0.0.1:$FRONT_PORT/blocks/tip/height" 2>/dev/null; then up=1; break; fi
  sleep 0.5
done
if [ "$up" -ne 1 ]; then
  # Running every later check against a dead server prints two hundred lines
  # of connection-refused and buries the one line that says why.
  bad "the front never came up on 127.0.0.1:$FRONT_PORT; caddy's own log follows"
  sed 's/^/        /' "$WORK/caddy.log" | tail -15
  echo; echo "  passed $pass, failed $fail"; exit 1
fi

F="http://127.0.0.1:$FRONT_PORT"
hdr() { curl -sSI -m 5 "$1" 2>/dev/null | tr -d '\r'; }
# Response headers of a GET, not a HEAD. The @rawblock matcher is GET-only,
# so a HEAD to /rest/block/* deliberately does not match it.
ghdr() { curl -sS -m 5 -D - -o /dev/null "$1" 2>/dev/null | tr -d '\r'; }
freshness_of() { hdr "$1" | grep -i '^x-btx-freshness:' | awk '{print $2}'; }
set_marker() { rm -f "$RUN"/btx-fresh "$RUN"/btx-stale "$RUN"/btx-unverified; [ -n "${1:-}" ] && touch "$RUN/$1"; }

echo
echo "── it serves, and the body comes from upstream ──"
body="$(curl -sS -m 5 "$F/blocks/tip/height")"
[ "$body" = "$TIP" ] && ok "/blocks/tip/height -> $body" || bad "/blocks/tip/height returned '${body:0:40}'"

echo
echo "── freshness is the marker's answer, never invented ──"
# The deliberate difference from the deployment this was ported from: with no
# marker at all the front says `unverified`, where the original said `fresh`.
set_marker ""
v="$(freshness_of "$F/blocks/tip/height")"
[ "$v" = "unverified" ] && ok "no marker -> unverified (the ported default said 'fresh'; this is the change)" \
  || bad "no marker -> '$v', expected unverified"
for state in fresh stale unverified; do
  set_marker "btx-$state"
  v="$(freshness_of "$F/blocks/tip/height")"
  [ "$v" = "$state" ] && ok "btx-$state present -> X-Btx-Freshness: $state" || bad "btx-$state present -> '$v'"
done
set_marker "btx-fresh"
u="$(hdr "$F/blocks/tip/height" | grep -ci '^x-btx-upstream: local$')"
[ "$u" = "1" ] && ok "X-Btx-Upstream: local, once" || bad "X-Btx-Upstream appeared $u times"

echo
echo "── CORS exactly once, whatever upstream sends ──"
# The stub sends its own on every response; duplicates are what browsers reject.
for h in access-control-allow-origin access-control-allow-methods access-control-expose-headers; do
  n="$(hdr "$F/blocks/tip/height" | grep -ci "^$h:")"
  [ "$n" = "1" ] && ok "$h present exactly once" || bad "$h appeared $n times (upstream's must be stripped)"
done
ex="$(hdr "$F/blocks/tip/height" | grep -i '^access-control-expose-headers:')"
case "$ex" in
  *X-Btx-Freshness*X-Btx-Blocks-Behind*X-Btx-Tip-Height*X-Btx-Tip-Hash*) ok "the freshness, lag and tip headers are exposed to browsers" ;;
  *) bad "Access-Control-Expose-Headers is '$ex'; a browser wallet cannot read X-Btx-*" ;;
esac
pre="$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -X OPTIONS \
  -H 'Origin: https://pq-wallet.com' -H 'Access-Control-Request-Method: POST' "$F/tx")"
[ "$pre" = "204" ] && ok "OPTIONS preflight -> 204" || bad "OPTIONS preflight -> $pre, expected 204"
n="$(curl -sSI -m 5 -X OPTIONS "$F/tx" 2>/dev/null | tr -d '\r' | grep -ci '^access-control-allow-origin:')"
[ "$n" = "1" ] && ok "the preflight carries CORS exactly once" || bad "preflight CORS appeared $n times"

echo
echo "── the node's RPC stays unreachable, and only /rest/block/* is forwarded ──"
raw="$(curl -sS -m 5 "$F/rest/block/000000.bin")"
[ "$raw" = "btxd-rest-block-bytes" ] && ok "GET /rest/block/* reaches btxd's REST interface" \
  || bad "GET /rest/block/* returned '${raw:0:40}'"
src="$(ghdr "$F/rest/block/000000.bin" | grep -i '^x-btx-source:' | awk '{print $2}')"
[ "$src" = "btxd-rest" ] && ok "and is labelled X-Btx-Source: btxd-rest" || bad "X-Btx-Source was '$src'"
# HEAD is not GET. The matcher says `method GET`, so a HEAD falls through to
# electrs rather than reaching btxd. Pinned because it looks like a bug when
# you first meet it, and because widening the matcher to HEAD would widen
# what is exposed of a node's RPC port.
hsrc="$(hdr "$F/rest/block/000000.bin" | grep -ci '^x-btx-source:')"
[ "$hsrc" = "0" ] && ok "a HEAD to /rest/block/* does not reach btxd (the matcher is GET-only)" \
  || bad "a HEAD to /rest/block/* was forwarded to btxd"
# The security claim in the Caddyfile: RPC is POST to "/" and can never match
# the @rawblock matcher, so it lands on electrs instead of on btxd.
rpc="$(curl -sS -m 5 -X POST -H 'Content-Type: application/json' \
  --data '{"jsonrpc":"1.0","method":"getblockchaininfo","params":[]}' "$F/")"
case "$rpc" in
  *BTXD-RPC-REACHED*) bad "POST / REACHED btxd's JSON-RPC through the front" ;;
  *) ok "POST / does not reach btxd's JSON-RPC (got '${rpc:0:40}')" ;;
esac
rpc2="$(curl -sS -m 5 -X POST --data '{}' "$F/rest/block/x")"
case "$rpc2" in
  *BTXD-RPC-REACHED*) bad "POST /rest/block/x reached btxd (the matcher must be GET-only)" ;;
  *) ok "POST to a /rest/block/ path does not reach btxd either (the matcher is GET-only)" ;;
esac

# Requests from one python process, on one kept-alive connection per step:
# bursts must outrun the 1 s window they test, which separate curl processes do
# not reliably do. Each step is [transport, count, header]: transport "tcp" or
# "unix", header "" (none), "fixed:<ip>" or "distinct" (a new client each time).
# Prints {"ms": total, "steps": [{"<status>": count, ...}, ...]}.
cat > "$WORK/burst.py" <<'PY'
import http.client, json, socket, sys, time
port, sock, steps = int(sys.argv[1]), sys.argv[2], json.loads(sys.argv[3])
class Unix(http.client.HTTPConnection):
    def connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(5)
        s.connect(sock)
        self.sock = s
t0, out = time.monotonic(), []
for i, (transport, n, header) in enumerate(steps):
    cls = Unix if transport == "unix" else http.client.HTTPConnection
    c, codes = cls("127.0.0.1", port, timeout=5), {}
    for k in range(n):
        h = {}
        if header.startswith("fixed:"):
            h["Cf-Connecting-IP"] = header[6:]
        elif header == "distinct":
            h["Cf-Connecting-IP"] = "10.%d.%d.%d" % (i, k // 250, k % 250 + 1)
        c.request("GET", "/blocks/tip/height?step=%d&n=%d" % (i, k), headers=h)
        r = c.getresponse()
        r.read()
        codes[str(r.status)] = codes.get(str(r.status), 0) + 1
    c.close()
    out.append(codes)
print(json.dumps({"ms": int((time.monotonic() - t0) * 1000), "steps": out}))
PY
burst() { python3 "$WORK/burst.py" "$FRONT_PORT" "$SOCK" "$1" 2>&1; }
# field <json> <step> <status>  |  field <json> ms
field() {
  python3 -c 'import json,sys
d = json.loads(sys.argv[1])
print(d["ms"] if sys.argv[2] == "ms" else d["steps"][int(sys.argv[2])].get(sys.argv[3], 0))' "$@" 2>/dev/null || echo "?"
}

echo
echo "── the socket a tunnel uses is its owner's alone ──"
mode="$(python3 -c 'import os,stat,sys; print(oct(stat.S_IMODE(os.stat(sys.argv[1]).st_mode))[2:])' "$SOCK" 2>/dev/null)"
[ "$mode" = "600" ] && ok "the front's unix socket is mode 600" || bad "the front's unix socket is mode '$mode', expected 600"

echo
echo "── one client is throttled, and over TCP a header changes nothing ──"
# 20 events per 1 s per client. Then, from the same TCP client, a request that
# names another client in Cf-Connecting-IP: over TCP the header must NOT pick a
# fresh bucket. 0.9.2's first build trusted it from all of loopback, which any
# local process, port forward or (under WSL's mirrored networking) Windows
# program could use to have no limit at all.
sleep 2
r="$(burst '[["tcp",60,""],["tcp",1,"fixed:198.51.100.7"]]')"
ms="$(field "$r" ms)"; a="$(field "$r" 0 429)"; b="$(field "$r" 1 429)"
if [ "$ms" = "?" ]; then
  bad "the burst client failed: $r"
elif [ "$ms" -ge 900 ]; then
  info "the burst took ${ms} ms, too close to the 1 s window ($r) — inconclusive"
elif [ "$a" -gt 0 ] && [ "$b" = "1" ]; then
  ok "60 requests from one client in ${ms} ms: $a refused with 429"
  ok "over TCP, naming another client in Cf-Connecting-IP still gets 429"
else
  bad "TCP burst: $a of 60 refused, then a header-named request got 429 x$b (want >0, then 1): $r"
fi

echo
echo "── on the tunnel's socket, the header names the client ──"
# With one client's bucket empty, a request naming another client is served:
# the header picks the bucket. And the first client really is limited.
sleep 2
r="$(burst '[["unix",60,"fixed:198.51.100.7"],["unix",1,"fixed:198.51.100.8"]]')"
ms="$(field "$r" ms)"; a="$(field "$r" 0 429)"; b="$(field "$r" 1 429)"
if [ "$ms" = "?" ]; then
  bad "the socket burst client failed: $r"
elif [ "$ms" -ge 900 ]; then
  info "the burst took ${ms} ms, too close to the 1 s window ($r) — inconclusive"
elif [ "$a" -gt 0 ] && [ "$b" = "0" ]; then
  ok "198.51.100.7 is throttled ($a of 60 refused) and 198.51.100.8 is still served"
else
  bad "socket burst: $a of 60 refused for .7, then .8 got 429 x$b (want >0, then 0): $r"
fi

echo
echo "── and the whole front has a total, however many clients ask ──"
# 120 requests, each from a different client, so no client is near its own
# limit: only the total ($MAX_RPS a second here) can refuse any of them.
sleep 2
r="$(burst '[["unix",120,"distinct"]]')"
ms="$(field "$r" ms)"; a="$(field "$r" 0 429)"
if [ "$ms" = "?" ]; then
  bad "the distinct-client burst failed: $r"
elif [ "$ms" -ge 1000 ]; then
  info "the burst took ${ms} ms, slower than the 1 s window ($r) — inconclusive"
elif [ "$a" -ge $((120 - MAX_RPS - 3)) ] && [ "$a" -le $((120 - MAX_RPS + 3)) ]; then
  # Exactly the total's worth admitted. If the socket stopped naming clients,
  # every request would share one client bucket and ~100 would be refused.
  ok "120 requests from 120 clients in ${ms} ms: $a refused, the total of $MAX_RPS/s admitted"
else
  bad "120 requests from 120 clients in ${ms} ms: $a refused, expected about $((120 - MAX_RPS)) ($r)"
fi

echo
echo "──────────────────────────────────────────────"
printf '  passed %d, failed %d\n' "$pass" "$fail"
[ "$fail" -eq 0 ] || exit 1
echo "  The front behaves as Caddyfile.template says it does."
