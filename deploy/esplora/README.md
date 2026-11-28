# Serving the Esplora API from an easyNode

Ported from the deployment behind `api.btxscan.io`, verified against its
source, and extended with the parts that deployment kept on one machine.
`PROVENANCE.md` records the source commit and every hand-made difference.
Read [docs/esplora-mode.md](../../docs/esplora-mode.md) first: it carries the
route contract, the acceptance gate, and the finding that decides whether this
is worth doing at all.

## What is here

| file | what it is |
|---|---|
| `electrs/` | the electrs fork that serves Esplora for BTX (vendored, see PROVENANCE.md) |
| `rust-btx/` | the BTX consensus decode crate it links (vendored) |
| `test-vectors/` | real blocks rust-btx's tests decode byte-exactly (vendored) |
| `build-electrs.sh` | builds `electrs` from the tree above and installs it |
| `build-caddy.sh` | builds a Caddy WITH the rate-limit plugin this front needs |
| `install-systemd.sh` | installs the units, `--mode witness` (default) or `--mode esplora` |
| `btx-witness.service.template` | the witness server as a unit; runs on any node, pruned or not |
| `btx-confirmer.service.template` | the snapshot confirmer as a unit, for a listed operator without the app |
| `test-witness.sh` | proves the node here can serve as a fork witness and a swap index |
| `witness-swap-check.py` | the swap-route half of `test-witness.sh`: every route checked against the node's own RPC |
| `test-front.sh` | starts the real Caddyfile against stubs and checks every claim in it |
| `test-guardian.sh` | runs the freshness guardian against stubs and pins that it agrees with the Rust |
| `test-stack.sh` | the whole stack against a REAL btxd on a throwaway regtest chain |
| `Caddyfile.template` | the TLS + CORS + freshness front. Reads `BTX_ESPLORA_HOST` and `BTX_ESPLORA_RUN` |
| `electrs.service.template` | the indexer as a systemd unit. Replace `USER` and the two data paths |
| `btxd.service.template` | btxd as a unit, for a server that does not run the easyNode app |
| `btx-staleness-check.sh` | the freshness guardian: judges the served tip against the chain census and writes the marker the front matches on |
| `btx-staleness.service` / `.timer` | run it every 30 s |
| `healthcheck.sh` | a cron health line: btxd vs the census, electrs liveness and lag, disk |
| `scan-chain.sh` | proves rust-btx decodes every block byte-exactly before electrs indexes |
| `sync-from-btx-esplora.sh` | refreshes the three vendored trees from a checkout |

## Two ways to run it

**With the easyNode app.** Settings → "Serve wallets (Esplora API)". The app
runs the prune gate (`crates/btx-core/src/esplora.rs`) and refuses with the
reason on a pruned datadir; finds `electrs` and `caddy` on PATH, in
`/usr/local/bin` or `~/.local/bin`, and names the build script for a missing
one; starts both beside btxd with the node; writes this directory's Caddyfile
next to the datadir; runs the guardian every 30 s
(`crates/btx-core/src/esplora_freshness.rs`, the same rules as the shell
guardian here); and shows the verdict beside the switch. The front listens on
`http://127.0.0.1:3080` until you give it a hostname in the next Settings row.
Everything lives under `<datadir>/esplora/`: `run/` (the markers),
`electrs-db/`, `Caddyfile`, and the two logs.

**Without the app, on a server.** Two tiers, and most operators want the
smaller one.

A **witness** serves the two routes a wallet needs to settle a fork, and the
five an HTLC swap client checks across a quorum of operators
(`/tx/<txid>/status`, `/hex`, `/merkle-proof`, `/outspend/<vout>`,
`/block/<hash>/header`, in electrs' formats; see "The swap routes" in
`docs/esplora-mode.md`). It runs on any node, including a pruned one, because
pruning discards block data and not the block index, and the swap routes come
from an in-memory index of the blocks the node still holds. It is the tier the
network is short of:

```bash
(cd crates/btx-core && cargo build --release --bin btx-witness)
sudo install -m755 crates/btx-core/target/release/btx-witness /usr/local/bin/
deploy/esplora/build-caddy.sh          # stock Caddy refuses this Caddyfile
deploy/esplora/install-systemd.sh --host esplora-1.example.com          # prints the plan
deploy/esplora/install-systemd.sh --host esplora-1.example.com --yes    # does it
```

The witness re-reads the node's `.cookie` when a request comes back `401`
and replays it once, so it survives the btxd restart that every app update
and engine bump causes. Measured 2026-09-15 on `witness-1.easybtx.com`, whose
binary predated that reload: btxd restarted at 11:45:44Z for the 0.6.23
engine and rewrote the cookie, and from 11:46:06Z every request logged
`HTTP 401 Unauthorized` while the public endpoint answered `the node did not
answer` with `x-btx-freshness: unverified`, until `systemctl --user restart
btx-witness` at 11:47:37Z.

A **confirmer** co-signs the snapshot network's statements, or dissents, by
its own node's diary. It is for an operator on the snapshot network's list
whose node the app does not run. It needs a node that checks blocks itself
and has its signing key configured (`matmulattestationsignerkeyfile=`), as it
does to sign blocks:

```bash
(cd crates/btx-core && cargo build --release --bin btx-confirmer)
sudo install -m755 crates/btx-core/target/release/btx-confirmer /usr/local/bin/
sudo install -d -o USER /var/lib/btx-confirmer /var/lib/btx/snapshot-confirmer
sudo cp deploy/esplora/btx-confirmer.service.template /etc/systemd/system/btx-confirmer.service
# replace USER (the user btxd runs as), PUBKEY (the node's signing public key,
# the one on the operator list) and the paths, then
sudo systemctl enable --now btx-confirmer
journalctl -fu btx-confirmer
```

It keeps its diary and the log of what it signed in `--state`, and the copy
the node signs in `<datadir>/snapshot-confirmer/`. It takes the node's signing
public key from `--pubkey`, so it never opens the private key file; the node
signs with the private half. Without `--pubkey` it derives the public key from
the file `<datadir>/btx.conf` names, else `<datadir>/attestation-signer.key`,
or `--signer-key`, and wipes the private key from memory at once. It refuses to start, with exit status
3 and the reason, on another chain or replay context, on a node that follows
signatures, without a key, or with a key not on the list. Until the node's
background check of older history finishes it records and signs nothing.
`install-systemd.sh` does not install it.

**Esplora** serves the whole API, balances included, and needs `prune=0`, the
full ~124 GiB chain and an index on top:

```bash
deploy/esplora/build-electrs.sh
deploy/esplora/install-systemd.sh --mode esplora --host esplora-2.example.com --yes
```

`install-systemd.sh` changes nothing without `--yes`, and before it changes
anything it asks **btxd itself** whether the datadir is pruned. It does not
read the conf for that: a datadir's own `btx_rw.conf` outranks the conf file,
and a node on this project ran pruned for weeks against a conf that said
`prune=0`. It also refuses when either binary is missing, or when the caddy on
PATH has no `rate_limit` module.

Then, in order:

1. `journalctl -fu electrs` — the first index takes hours on a full chain.
2. `curl -sI https://your-host/blocks/tip/height | grep -i x-btx-freshness`.
   It says `unverified` until the guardian has judged it against the census,
   which is the honest state on the way up.
3. **Run the gate before telling anyone the endpoint exists**, against a
   reference that is *not* this host — the gate refuses a self-comparison,
   because comparing an endpoint with itself agrees every time:
   ```bash
   scripts/verify-esplora.sh https://your-host <mainnet-address-with-spend-history> …
   ```

Both moving parts have their own tests, which need no node and no network:

```bash
deploy/esplora/test-front.sh      # the Caddyfile, started, against stubs
deploy/esplora/test-guardian.sh   # the freshness rules, executed
```

And one that needs only the node you already have, no chain rebuild and no
network — it runs the witness server against it and checks every answer against
that node's own `getblockhash`, including at heights below its prune height:

```bash
deploy/esplora/test-witness.sh
```

And one that needs a btxd binary but no chain, no GPU and no network — it mines
its own regtest chain in a temporary directory and throws it away:

```bash
deploy/esplora/test-stack.sh      # btxd -> electrs -> the front, end to end
```

That is the one that proves electrs actually works for BTX: it checks that the
hash electrs serves at a height is the hash btxd reports there, which is
`rust-btx` decoding real 182-byte headers with their trailing MatMul payloads
and agreeing with the node that made them.

## Five things that will bite

**Freshness is declared, never faked.** Exactly one marker exists at a time
and the proxy matches on its presence; with none at all it answers
`unverified`. `unverified` is not a failure state, it is the honest one. The
predecessor of the guardian treated a missing witness as proof of health and
served a four-day-old chain labelled `local`; that is the single most
expensive line in this directory's history.

**The witness is the census, not an explorer.** `easybtx.com/api/nodes`
publishes which chain carries the most work, measured from every reachable
node's headers. On 2026-09-05 the last explorer sat on a minority branch for
a day; as a witness it would have inverted every verdict. A served tip that
is not on the heaviest measured chain is `unverified` whatever its age.

**Never fail over to another chain.** Serve your own node and label it. An
overstated balance reaching a signing wallet is worse than a stale one, and
both former fallbacks demonstrate it: minebtx answers 503, and byronbay
follows the unattested branch *and* under-reports spends in the range both
chains share.

**CORS exactly once.** electrs emits its own headers and Caddy strips them
downstream before emitting one set. Duplicate `Access-Control-Allow-Origin`
is rejected by browsers outright and broke the web wallet once already.

**The front matches on `Host`, so a tunnel must rewrite it.** `BTX_ESPLORA_HOST`
is a Caddy *site address*: Caddy serves only requests whose `Host` equals it.
Put a tunnel in front that forwards the public name unchanged and nothing
matches, and Caddy answers `200` with an empty body and none of its own
headers — which reads exactly like the request never arrived. Measured
2026-09-14 bringing up `witness-1.easybtx.com`: an hour went into Cloudflare
Workers and page rules before the cause turned out to be local. cloudflared
only logs individual requests at debug level, so an empty connector log is not
evidence either. One command settles it, and it is the first one to run:

```bash
curl -i -H "Host: <the public name>" http://127.0.0.1:3080/blocks/tip/height
```

Full headers plus a body means Caddy is fine and the tunnel is mis-addressed;
an empty `200` means the `Host` does not match the site address. For a
Cloudflare tunnel the fix belongs in its ingress, not in this Caddyfile:

```yaml
ingress:
  - hostname: <the public name>
    service: http://127.0.0.1:3080     # or unix:<socket>, see below
    originRequest:
      httpHostHeader: "127.0.0.1:3080"
```

**Behind a tunnel, point the tunnel at a unix socket.** cloudflared reaches the
front from the tunnel, so a limit keyed on `{remote_host}` is one bucket for
the whole internet: one client sending fast enough puts every wallet's fork
check into 429. Cloudflare names the real client in `Cf-Connecting-IP` (it sets
the header and overwrites any value the caller sent), and the limits key on
`{btx_client}`, a `map` on `{remote_host}`: that header **only for a request
that arrived on a unix socket** (whose `{remote_host}` is `@`), and the
connection's own address for everything else. Caddy's own `{client_ip}` is
always the connection's address here; a log or limit added on it gets the
tunnel's single bucket. Bind the front to a socket the tunnel's user alone can
open, in a directory of its own (`install-systemd.sh --tunnel-socket` refuses
/, /run, /tmp and home directories, and leaves /run/<name>/ to systemd), and
point the tunnel there:

```ini
# btx-esplora-front.service
Environment=BTX_ESPLORA_HOST=:3080
Environment="BTX_ESPLORA_BIND=bind unix//home/btx/.local/run/btx-front/front.sock|0600"
Environment="BTX_ESPLORA_CORS_METHODS=GET, OPTIONS"
```

```yaml
# cloudflared config.yml
ingress:
  - hostname: <the public name>
    service: unix:/home/btx/.local/run/btx-front/front.sock
  - service: http_status:404
```

**The site address must be `:3080` (any Host) on a socket.** cloudflared does
NOT apply `httpHostHeader` to a `unix:` origin: it sends the public name as
`Host`, so a front left at `http://127.0.0.1:3080` matches nothing and answers
every route `200` with an empty body, the symptom described above. Measured on
witness-1 on 2026-11-28, the minute it moved to the socket; `:3080` fixed it.
Any Host is safe here because only the tunnel can open the socket.

`BTX_ESPLORA_BIND` is spliced into the site block as a whole line: unset, the
front keeps Caddy's own choice of address, which is what the app's front uses.
The directory holding the socket should be the tunnel user's and mode 0700;
Caddy creates the socket itself with the mode after `|`. With only the socket
bound, nothing listens on TCP 3080, so the LAN and every other local program
reach the front only through the tunnel. Check it with the public name, as the
tunnel sends it:
`curl --unix-socket <socket> -H 'Host: <the public name>' http://x/blocks/tip/height`.

**Why not loopback.** 0.9.2's first build trusted the header from all of
loopback. Loopback is not one program: any local process, anything that relays
to it (an `ssh -R`, a `netsh portproxy`, a second tunnel, Tailscale) and, under
WSL's mirrored networking, every Windows process on the machine could name a
fresh client per request and have no limit at all. The app's own front never
listens on a socket, so for it a header changes nothing.

**Two limits, in this order.** Per client, `BTX_ESPLORA_CLIENT_EVENTS` in any
`BTX_ESPLORA_CLIENT_WINDOW` (default 100 in 5 s, a wallet's whole burst when it
scans addresses); then the whole front, `BTX_ESPLORA_MAX_RPS` (default 200) in
any 1 s, which is what bounds the work behind it (a witness answer costs its
node up to seven RPCs). Per client first, so one client cannot spend the total
for everyone else. The plugin keeps 24 bytes per allowed event per key until a
sweep (every 2 s here) finds the key idle, so a client that changes address on
every request (an IPv6 /64) costs about 2.4 KB for about 7 s, not the 5 KB for
over a minute the previous 200-per-10 s limit with default sweeps did. Such a
client also gets past the per-client limit and can spend the total for
everyone, a global 429; a Cloudflare rate-limiting rule at the edge (per /64)
is the answer to both, if that is ever abused. A witness behind the front
accepts no POST: set `BTX_ESPLORA_CORS_METHODS="GET, OPTIONS"` there.

**Updating a deployment.** `install-systemd.sh` installs a COPY of
`Caddyfile.template` at `/etc/btx-esplora/Caddyfile` and the unit reads that
copy, so a `git pull` changes nothing until the installer is run again and
shows what it will write. (Until 0.9.2 the unit read the clone's file in place,
so whatever the clone had checked out became production at the next restart.)
Behind a tunnel, install with `--tunnel-socket <path>`: the front then listens
only on that socket with site address `:3080`, takes no certificate, and the
installer prints the cloudflared ingress for it. Without it the front serves
`--host` over HTTPS on every interface, which a certificate requires (ports 80
and 443). A front left on TCP behind a tunnel keys every visitor on the
tunnel's address: one client limit for the whole internet. No option here needs
a recent Caddy; `test-front.sh` and a unit test in `esplora_sidecar.rs` keep it
that way, because the app runs whatever caddy it finds.

## Changes made during the port

`PROVENANCE.md` has the table. In one paragraph: the guardian's witness moved
from two dead explorers to the census; the Caddyfile lost a bcrypt credential,
an unrelated site, a home-IP rate-limit exemption, the hostnames and the
request log, gained two environment placeholders, and answers `unverified`
when no marker exists; paths and the service user became placeholders;
electrs and rust-btx were vendored verbatim, minus a 1 MB Bitcoin-mainnet data
file; and the fact that the front needs a Caddy plugin is written down, which
the source never did.
