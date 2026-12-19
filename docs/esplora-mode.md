# Esplora mode: letting the fleet serve wallets and witness forks

*Design and acceptance criteria. Everything measured here was measured on
2026-09-04 from a mainnet node and against the live endpoints. Where something
is not built yet, it says so.*

---

## Why

The BTX PQ wallet reads all chain data over the Esplora REST API. Measured today:

| endpoint | tip | `/blocks` | verdict |
|---|---:|---|---|
| `api.btxscan.io` | 210266 | 200, 10 entries | the only working source |
| `esplora.btxbyronbay.com` | 209778 | **404** | being retired, and frozen |
| `explorer.minebtx.com` | — | — | **503**, "paused while V4 chaos is resolved" |

Byron's tip did not move between two probes minutes apart. It is not lagging, it
is stopped.

The **witness** half matters as much as the data half. A wallet settles a fork by
comparing the block *hash* at a height two sources both hold — a height alone
proves nothing, because on 2026-08-24 two mirrors agreed on 199,296 and both were
wrong. Byron is currently the only independent source publishing hashes.
btxprice publishes a height with no hash; btx-pool publishes a template height
with no hash and tracked an unattested fork during the August stall.

**When Byron goes, nothing in the world can settle a BTX fork for the wallet.**

That is what this mode is for.

## Two tiers, and the smaller one is what the network is short of

**A fork witness does not need an archival node.** That was the assumption
holding this up, and it was wrong.

A wallet settles a fork by comparing the block HASH at a height two sources both
hold. That is two routes: `GET /blocks/tip/height` and `GET /block-height/<h>`.
Esplora mode answers them too, and needs electrs, a `prune=0` datadir, the full
124 GiB chain and a GPU to build it — every one of those costs exists for the
**address index**, which a witness is never asked about and must never be
trusted for.

Pruning discards block **data**, not the block **index**. Every node knows every
block hash. Measured on this project's validator on 2026-09-06, `pruneheight`
184942:

| height | served | |
|---:|---|---|
| 1 | `99911b8fb5433f68…` | 184,941 blocks below the prune height |
| 50000 | `c50527a161292906…` | below |
| 150000 | `85db9f65d6f58cd1…` | below |
| 211475 | `d3f2320640266f23…` | above |

So the tier the network actually lacks — an independent, current fork witness —
runs on any node anybody already has.

| | witness | esplora |
|---|---|---|
| serves | the two block routes, and the five swap routes (below) | the whole Esplora API |
| needs | any node, pruned or not | `prune=0`, ~124 GiB, an index, a GPU to build it |
| binary | `btx-witness` (in this repository) | electrs (vendored, built from source) |
| proves | which chain a wallet is on; that a swap's transaction is confirmed, and what spent it | that, plus balances and history |
| acceptance | its answers match a node's own RPC (`test-witness.sh`) and electrs byte for byte (`verify-swap-routes.py`) | `scripts/verify-esplora.sh`, a UTXO set comparison |

`crates/btx-core/src/witness.rs` is the server and
`crates/btx-core/src/bin/btx-witness.rs` the binary.
`deploy/esplora/install-systemd.sh --mode witness` is the default, and
`deploy/esplora/test-witness.sh` proves a given node can do it.

**A witness serves the two routes, the signer census and the five swap routes,
and 404s everything else**, including every `/address` route, `GET /tx/<txid>`,
the mempool and every broadcast. That is not a gap to be filled in later. A node
serving witness data has made no promise about an address index, and the defect
that retired the last independent witness was an address index answering every
route confidently while not recording spends. The wallet enforces the same
split from its side (`WITNESS_ONLY_ORIGINS`), so an origin added for witnessing
cannot be asked for money data even if it would answer.

Measured end to end on 2026-09-06, on the pruned validator: 21 checks, the
front carrying CORS exactly once, the money routes 404 through it, and the real
freshness guardian against the real census returning
`state=fresh why=settled-block-matches proven_at=211747`.

## The swap routes: any node as an independent swap index

*Added 2026-11-28. Measurements in this section are from that day.*

An HTLC atomic swap client (repchic's swap core, shipping first in bonuz and
the PQ wallet) checks one transaction across a **quorum of independent
operators**, with five GETs. Operators are counted, not hosts:
`api.btxscan.io` and `witness-1.easybtx.com` are one operator.
`esplora.btxbyronbay.com` (Jarek, its own index, not electrs) serves all five
since 2026-11-28 and is the second. Every easyNode node that publishes its
witness can now answer the same five routes, pruned or not, without the
124 GiB archive or a GPU. Answering is not the same as being asked: a swap
wallet asks the servers on its own built-in list, and a wallet in a browser
needs HTTPS and CORS, which the app's public witness address does not give.
To be one of the servers wallets use, a node needs the Esplora front
(`deploy/esplora`) and a public name in front of its witness, as
`witness-1.easybtx.com` has, and then a place on the wallets' lists.

| route | answer | content type | how the client checks it |
|---|---|---|---|
| `/tx/<txid>/status` | `{"confirmed":true,"block_height":H,"block_hash":"…","block_time":T}` | `application/json` | the block hash against `/block-height/H` from other operators |
| `/tx/<txid>/hex` | the transaction, lowercase hex | `text/plain` | it hashes to the txid |
| `/tx/<txid>/merkle-proof` | `{"block_height":H,"merkle":[…],"pos":P}` | `application/json` | the branch folds into the header's merkle root |
| `/tx/<txid>/outspend/<vout>` | `{"spent":true,"txid":"…","vin":N,"status":{…}}` or `{"spent":false}` | `application/json` | "spent": fetch the spender and verify it spends the output. "unspent": never proof |
| `/block/<hash>/header` | the serialized header (182 bytes, 364 hex) | `text/plain` | it hashes to the block hash other operators confirm |
| `/chain/pq-signing` | `{"mldsa_disable_height":null,"mldsa_relay_window_blocks":960,…,"tip_height":H,"tip_hash":"…"}` | `application/json` | compared across operators; `null` means no switch-off height is set, and is never left out |

**Every swap answer names its tip** (added 2026-12-20, for qID's swap guards,
which refuse values from two different tips in one call): `X-Btx-Tip-Height`
and `X-Btx-Tip-Hash`, from one `getblockchaininfo`. The witness reads the tip
before and after the answer; when a block arrived in between, an answer it
would have given (200 or 404) becomes `503 the chain moved while this was
answered; ask again`. `/chain/pq-signing` reads everything in one call. It is
not an electrs route: electrs has nothing like it. A node older than BTX
0.34.18 does not report `pq_signing` and answers 503 there. How a wallet uses
all of this, including the confirmations sum, the three fresh reads before the
secret goes out and the broadcast rule, is in
[swap-wallet-witness-guide.md](swap-wallet-witness-guide.md).

Every answer the witness gives as electrs would is **electrs' format byte for
byte**, and the cases where it deliberately answers differently are listed
under "Where it differs from electrs" below (the reference is
`btx-esplora/electrs/src/rest.rs` and the live `api.btxscan.io`): the key
order, `block_time` being the header's own timestamp, merkle branch entries in
display order, and the 404 bodies `Transaction not found`,
`Transaction not found or is unconfirmed` and `Block not found` word for word.
`crates/btx-core/tests/fixtures/witness_swap/mainnet-288858.json` holds four
real mainnet blocks (one with 3 transactions, one with 17) and 53 answers
btxscan gave about them; a unit test serves the same blocks and compares all 53
for status, content type and body.

### How a pruned node answers them

`/block/<hash>/header` is `getblockheader`, which works on any node. The other
four need to know which block holds a txid, and the fleet runs `prune=4096`
with no `-txindex`. So the witness keeps an **in-memory index of the blocks the
node still holds** (`crates/btx-core/src/swap_index.rs`): txid → (height,
position) and outpoint → (spending txid, input, height), plus each block's
txids for the merkle branch. No transaction bytes, amounts, scripts or
addresses. It is built at start from the bottom of the window to the tip
(`getblock <hash> 2`, one block at a time, inside the server's in-flight bound),
then follows the tip every two seconds.

- **The window** is the last 100,000 blocks (~104 days), or what a pruned node
  still holds if that is less; `--swap-window` changes it, `--no-swap` turns
  the five routes off. On the fleet's `prune=4096` a node held 105,640 blocks
  on 2026-11-28 (pruneheight 184,942), because post-fork blocks are ~8 kB. The
  cap is what keeps an archival node from walking the ~1 MB-a-block MatMul era.
- **Every block's txids are checked against its header's merkle root** as it
  is indexed. A block that does not match is still indexed (its spends are
  real) but no proof is served from it.
- **Reorgs**: a block connects only onto the index's tip; each sync step asks
  the node whether the index's tip is still active and disconnects it if not,
  removing exactly what it added. Every answer that names a block is re-checked
  at request time (`getblockhash` at that height), so a reorg the index has not
  reached yet gives a **503**, never a stale "confirmed" or "spent".
- **Until the first build reaches the tip**, the four index routes answer 503.
  The header route does not need the index.
- **The first build is paced**: after each block it waits twice as long as the
  read took, so it never holds more than a third of one of the node's RPC
  threads. A node that signs blocks must not be slowed by a witness beside it.
- **Who turns it on.** `btx-witness` (the server binary operators run behind a
  public front) serves the swap routes by default. The app's built-in witness,
  on by default on every install but bound to loopback, serves them only when
  its bind address is public (`WitnessOptions::for_bind`): on loopback no swap
  client can reach them, and the index would cost every app start a read of
  the last 100,000 blocks for nobody.

### When it says "unspent", and when it abstains

"Spent" is said when the spend is seen, confirmed in the index or waiting in the
mempool (`gettxspendingprevout`). "Unspent" is said only when it is complete up
to the node's tip:

1. the transaction that created the output is in the window or the mempool,
   the index is at the node's tip, and neither holds a spend. The window is
   contiguous to the tip, so every block that could hold a spend was read; or
2. the node's UTXO set still holds the output (`gettxout` with the mempool).

Anything else is **404 `Output not known to this witness`**: an output created
below the window and gone from the UTXO set was spent somewhere this node
cannot see. The mempool is read before the index is checked against the tip,
so a spend that moves from the mempool into a block in between is still seen.
Outside the window the second case is one `gettxout` with the mempool, which
also sees a spend that arrived in the mempool together with the transaction
it spends; asking `getmempoolentry` about the funding transaction instead, as
0.9.2's first build did, read that pair as "unspent".

**Only from a node that is keeping up.** "Unspent", and the misses that say
"not confirmed" (`/status` 404 or `{"confirmed":false}`, `/merkle-proof`
404), are answered only by a node that is not in IBD, not behind its own best
header or the network height, whose newest block is under 30 minutes old by
its timestamp (and its median time under an hour), and whose OUTBOUND peers
agree it is close to the tip (`getpeerinfo`): at least one has shown headers
up to its tip, and none more than `--max-blocks-behind` blocks past it
(default 3, at most 12). Otherwise they are 503.

**The slack is a trade.** With one block of slack (0.9.2), witness-1 answered
503 to nearly every "unspent": its node trails its peers by 2 to 9 blocks at
about 80 s a block of MatMul verification. With n blocks of slack an
"unspent" can miss a spend confirmed in the last n blocks, or one in a mempool
the node never saw. So every swap answer carries `X-Btx-Blocks-Behind: <k>`
(the highest outbound peer's headers minus this node's tip, at least 0; left
out when no outbound peer has shown any, or when the node could not be asked;
not looked up after an answer the node failed), exposed to browsers by the
Esplora
front, and a wallet can require less. A wallet must take "unspent" from its
quorum, never from one witness. The front in `deploy/esplora` exposes the
header; a witness behind another front (witness-2, on the btxscan box's own
Caddyfile) needs `Access-Control-Expose-Headers` added there before a browser
can read it. witness-1 is deployed with `--max-blocks-behind 6`, set in its
own systemd unit, not in this repository.

The peer test exists because of what witness-1 did on 2026-11-28: its node sat
8 to 12 blocks behind with `headers == blocks` and `is_stale` false, and it
answered `{"spent":false}` for an output api.btxscan.io already saw spent in
its mempool. A node cannot see its own lag in its own counters; its peers'
`synced_headers` showed it (291,392 against its 291,390, measured an hour
later). `synced_headers` is the node's idea of each peer's best block, and in
BTX that is seeded not only from headers the node accepted but also from the
signed frontier, from header towers a peer announces and from lost-twin
claims. Each of those can only push toward 503, the safe direction, but at a
price: an outbound peer on a heavier branch this node rejects holds every
"unspent" at 503 while it stays connected. Inbound peers are not read; nor is
`startingheight` directly.

### Where it differs from electrs, deliberately

| case | electrs (btxscan) | Byron Bay | witness |
|---|---|---|---|
| unknown txid, `/status` | `200 {"confirmed":false}` | `404 {"error":"not found"}` | `404 Transaction not found` |
| output it cannot place, `/outspend` | `200 {"spent":false}` | — | `404 Output not known to this witness` |
| uppercase txid or hash | accepted | — | 404: one id, one spelling |
| vout past the last output, tx outside the window (mempool included) | `200 {"spent":false}` | 404 | `404 Output not known to this witness` |
| `HEAD`, `POST`, `/blocks/tip/hash`, other electrs routes | served | — | 404 |
| index building, or a reorg in flight | — | `503` while it re-checks | `503` |

A pruned witness cannot tell "never existed" from "confirmed below my window",
so it never says `{"confirmed":false}` about a txid it does not hold: that would
be a claim about the second case. None of the "not found" answers proves
anything to a quorum client, and a 503 is an abstention, not a vote. Shapes are
strict: 64 lowercase hex for ids, a canonical decimal vout of one to four
digits (at most 9,999), no query string, fragment, trailing slash or extra
segment, GET only.

### When the node is slow, or prunes under the index

- **Eight node slots, split.** Requests share seven and the index has one of
  its own, so a flood of slow requests cannot stop the index following the
  chain. A request takes its slot only once its request line has arrived: a
  connection that sends nothing holds one of 256 connection places, never a
  node slot (0.9.2's first build took the slot at accept, so eight idle
  sockets stopped everything for ten seconds at a time). The slot is given
  back before the answer is written, and the write has its own ten-second
  deadline, so a client that never reads holds neither.
- **A slow node keeps its slots, on purpose.** A request holds its slot until
  the node answers it (the RPC client allows 60 s per call, and an outspend
  makes up to five). An answer deadline
  that replied 503 and freed the slot was tried and withdrawn: btxd keeps
  working on a call its caller dropped, so a slow node would be handed eight new
  calls every deadline on top of the ones it is still running. That fills the
  work queue `MAX_INFLIGHT` protects, and the app reaps a node whose status
  polls keep failing. A node that has stopped answering cannot answer any route
  anyway.
- **A block pruned before the index read it** (the node pruned during the
  first scan, or the index fell behind past the prune line) starts the index
  again from the node's lowest block. It answers 503 while it rebuilds, instead
  of asking for the pruned block forever and answering 503 until a restart.
- **Every restart of the witness costs its swap routes about fifteen
  minutes of 503** while the index is read again (witness-1 on 2026-11-29:
  restarted 00:22:51, ready 00:38:50; 10 to 25 minutes depending on the
  machine's load). The hash routes answer throughout.
- **A node started from a snapshot** that is still validating in the
  background holds no blocks at or below the snapshot's base (`Block not
  available (not fully downloaded)`). The index reads `getchainstates` and
  starts above the base (at the tip, if the base is the tip).
- **The index never holds more than 1.5 million entries** (transactions plus
  spent outpoints, about 240 MiB; mainnet's 100,000-block window was 344,482).
  The window counts blocks, not what is in them; past the cap the oldest
  blocks go first, and outputs in them are answered 404, an abstention.

### Measured on the 3060 signer, a pruned mainnet node

The 3060 runs the live signer: btxd 0.34.16, `prune=4096`, no `-txindex`,
pruneheight 184,942, tip ~290,600 on 2026-11-28. The witness ran beside it at
`nice -n 19 ionice -c3`, read-only, with the default window.

| | measured |
|---|---|
| window | 100,000 blocks (190,626..290,625) |
| indexed | 109,969 transactions, 232,579 spent outpoints |
| the index's own structures | ~52 MiB (from their capacities) |
| `btx-witness` RSS, serving, after the build | 65 MB |
| `btx-witness` RSS, peak during the build | 161 MB |
| first build, paced | 523 s to read, ready at 574 s (~190 blocks/s) |
| the same, later that day with the machine busier (load 4–8.8) | 1,110 s to read, ready at 1,247 s; RPC 4–18 ms throughout. The pace follows the node's answer times, so expect 10–20 minutes |
| the signer meanwhile | RPC `getblockcount` 3–19 ms throughout; lag behind api.btxscan.io 0–4, back to 0 at the end |
| first build, unpaced (not shipped) | ~400 blocks/s, but load 4 → 7 on the signer's machine |
| `test-witness.sh`, 2,000-block window | 55 PASS, 0 FAIL (index built in 15 s) |

The binary runs a single-threaded runtime and hands free memory back every
2,000 blocks and at the end of the build (`malloc_trim`). Both matter: the
first build parses a hundred thousand `getblock` answers, some of them hundreds
of kilobytes of JSON (post-quantum witnesses are large). Measured the same day
on the same node, the multi-threaded runtime (glibc keeps an arena per worker,
24 here) left the process at 189 MB after the build with a 284 MB peak, and
without any trimming it kept a ~300 MB peak for life. The app's witness on a
public bind runs inside the app's own multi-threaded runtime, so expect it
nearer the higher figures.

**Live, against the reference** (`scripts/verify-swap-routes.py`, from WSL,
2026-11-28, the witness above as candidate; recent multi-transaction blocks
plus heights 288858, 288860, 289982, 250000, 200000 and 190700):

- `api.btxscan.io` (electrs), byte for byte: **136 of 136 route answers
  identical** (status code, content type and body) across 11 blocks and 25
  transactions, merkle branches of up to 5 entries included, and all 25 proofs
  fold into the witness's own headers. 0 failures, 0 abstentions.
- `esplora.btxbyronbay.com`, as parsed JSON: **128 of 136 agree**, 0
  disagree. The other 8 are `/outspend/1` on transactions with one output:
  Byron Bay answers `404 {"error":"not found"}` for an output index past the
  end, where electrs, and so the witness, answers `{"spent":false}`. The
  script lists those as REFABSTAIN.

### How to check a node, and an endpoint

- `deploy/esplora/test-witness.sh` runs the witness against the node on the
  machine and checks every route against that node's own RPC: status against
  `getblock`, hex against `getrawtransaction`, each merkle proof folded into
  the header's root, a real confirmed spend, an unspent output, a tx below the
  window (404), a side-branch header (404), block 1's header below the prune
  height, and the refusals. It uses `deploy/esplora/witness-swap-check.py`.
- `scripts/verify-swap-routes.py <candidate> [reference]` compares a live
  endpoint's five routes with a reference (default `api.btxscan.io`) byte for
  byte, or as parsed JSON with `--json` for a reference that is not electrs,
  and checks every proof against the candidate's own header. Abstentions (503,
  or a 404 outside a window) are counted apart from failures.
  `scripts/verify-esplora.sh` runs it as part of the Esplora gate.

## The route contract

Read from the wallet's own egress validator,
`pq-wallet/src-tauri/src/main.rs::validate_esplora_route`. The wallet issues no
other request, and anything else is refused before it leaves the process.

```
GET  /address/<addr>
GET  /address/<addr>/txs
GET  /address/<addr>/utxo
GET  /address/<addr>/txs/chain/<txid>
GET  /tx/<txid>
GET  /mempool
GET  /blocks/tip/height       -> a bare decimal integer, nothing else
GET  /blocks                  -> the recent block listing (chain age)
GET  /block-height/<height>   -> the block hash there, bare 64 hex
POST /tx
```

**Ten routes. Serve them at the root of the origin, with no `/api` prefix.**
Verified against the live reference: `api.btxscan.io/blocks/tip/height` answers
200 and `api.btxscan.io/api/blocks/tip/height` answers 404. The wallet agrees —
`AZURE_ESPLORA` is commented "our own node — Esplora at ROOT, no /api". Only
minebtx ever served under `/api`, which is why the wallet keeps the path in its
UI list and pins only scheme+host in the Rust gate.

### ⚠ The witness half is BUILT, and this section used to say it was not

**Corrected 2026-09-06 against `MendeMatthias/pq-wallet@169b413`.** Every
paragraph that used to stand here was written from the wallet as it was on
2026-09-04 and is now wrong. It said the wallet denied `/blocks` and
`/block-height`, with tests pinning the denial; that the divergence check
compared heights across `OFFICIAL_EXPLORERS`; that a one-element list made it
inert; and that the witness half therefore had to be planned and built. Anyone
following that would plan work that already exists.

What the wallet actually does today, read from its source:

- `validate_esplora_route` **permits** `GET /blocks` and
  `GET /block-height/<h>`. The height gate, `is_height_segment`, is stricter
  than anything this document asked for: ASCII digits only, one to nine of
  them, no leading zero so a padded encoding cannot smuggle extra capacity,
  and exactly three path segments. Its comment sizes the residual at about 30
  bits.
- Divergence does **not** run over `OFFICIAL_EXPLORERS`. There is a separate
  `CHAIN_WITNESSES` list, and the separation is the design: a witness answers
  one question, whether an independent source holds the same block hash at a
  height both hold, and is never asked about balances, UTXOs, fees or history.
  That is why Byron Bay is still useful there while it is banned from the money
  path — wrong about money, sound about blocks.
- The comparison is two requests, `/blocks/tip/height` then
  `/block-height/<h>`, at the **highest shared height**. That is a correction
  to this document's own instinct: comparing low returns "agree" on a genuinely
  forked chain, because every block below a fork point is byte-identical on
  both sides.
- `judgeDivergence` returns `agree | differ | unknown`, and its comment says
  what matters most: "a check that did not run is not a check that passed".

So the sentence at the top of this document, that when Byron goes nothing can
settle a fork for the wallet, is right about the **network** and wrong about
the **code**. The machinery exists and has exactly one witness, which is
retiring.

### What this means for the work

The two halves are still two halves, but only one of them is unbuilt:

| half | where | state |
|---|---|---|
| data | easyNode | built here: `deploy/esplora/`, the app switch, the gate |
| witness machinery | the wallet | **already built** (`ui/tipwatch.js`, the three block routes) |
| witnesses to point it at | the wallet's lists | **the actual gap**: `CHAIN_WITNESSES` has one entry, Byron Bay, which is retiring |

The remaining wallet change is therefore not an arm in a validator and not an
architecture change. It is one or two entries in `CHAIN_WITNESSES` (and, for a
node fit to serve money routes too, in `OFFICIAL_EXPLORERS` plus
`PRODUCTION_EXPLORER_ORIGINS`, which the endpoints test keeps in lockstep). It
is blocked on the same two things as everything else here: a DNS name, and an
acceptance PASS behind it. Adding a name that does not resolve buys nothing and
risks a user selecting a dead endpoint, so it waits.

`scripts/verify-esplora.sh` treats all three block routes as **required**, and
did not before. It labelled them FUTURE, on the finding above, and counted them
separately so they could not refuse an endpoint. That was right while the
wallet denied them and is wrong now: an endpoint that 404s `/blocks` breaks the
chain-age reading, and one that cannot answer `/block-height/<h>` cannot
witness at all, which is the single capability this whole mode exists to
restore. Byron Bay would now fail the gate on that route, which is correct: it
is a witness the wallet already cannot rely on.

Be exact about coverage: the gate probes `/blocks/tip/height`, `/mempool`,
`/address/<a>/utxo`, `/tx/<t>/outspend/<v>` and `POST /tx` out of the eight, plus
CORS, freshness headers and a UTXO-set comparison. The remaining three are
served by the same electrs and stand or fall with it, but they are not
independently proven and this document should not imply they are.

## Hard requirements

**1. `prune=0`, and easyNode refuses otherwise.** electrs builds its index from
btxd's block files on disk. A pruned datadir deletes them as they age, so the
index can never be built and cannot be completed later without a full resync. A
node on `prune=5000` validates, signs and serves a tip — it can never serve
Esplora. `crates/btx-core/src/esplora.rs` is the gate, and it distinguishes three
cases that need three different conversations: a conf that *asks* for pruning
(change it and restart), a datadir that has *already* pruned (only a resync
fixes it), and the keeper profile (pruned on purpose — a choice, not an error).

**2. The reverse proxy is the sole CORS authority.** Strip electrs' own headers
downstream and emit `Access-Control-Allow-Origin: *` and `GET, POST, OPTIONS`
exactly once. Duplicates are rejected by browsers outright and broke the web
wallet once already.

**3. Never fail over to another chain. Declare freshness instead.**

```
X-Btx-Upstream: local
X-Btx-Freshness: fresh | stale | unverified
```

An overstated balance reaching a signing wallet is worse than a stale one, so
always serve your own node and tell the caller how fresh it is. `unverified`
means no witness was reachable and the node declines to claim it is current.
`api.btxscan.io` publishes exactly this today — and it currently reports
`unverified`, which is the header doing its job as Byron dies.

**4. Do not call the node stale for the attestation gap.** BTX has an attested
tip (the signed frontier, where balances are read) and a proof-of-work tip. The
attested tip *may* trail the mined tip by a few blocks, and that is healthy.

⚠ It does not always trail. Measured here: pow tip 210266, attested tip 210266,
`blocks_behind: 0`, quorum true — the gap was zero at that moment. So tolerate a
small gap; do not *assume* one, and do not treat its absence as suspicious.

**5. Opt-in, off by default, honest about cost.** This wants a full archive plus
the electrs index. The archive half is now measured: **123.8 GiB of blocks on
2026-09-04**, method in [archival-capacity.md](archival-capacity.md). The electrs
index on top of it is **not** measured, so we still decline to quote a total —
but the part we do know, we now say. Treat it as a server-class commitment.

## The acceptance gate

`scripts/verify-esplora.sh` decides whether an endpoint may be advertised. It is
a gate, not a health check — Byron was *up* and answering every route while its
address index did not record spends, reporting 664.40757255 BTX on an address
whose true balance was 157.34199443. That is 507 BTX of phantom unspent outputs
across 116 entries, invisible to a health check and fatal to a signing wallet:
coin selection spends outputs that no longer exist, the build succeeds locally,
and every broadcast fails.

So it compares **sets, not balances**, then independently proves each
claimed-unspent output really is unspent, and checks the witness route against a
reference.

```bash
scripts/verify-esplora.sh https://my-node.example <addr-with-spend-history> ...
```

`REF_API` defaults to `https://api.btxscan.io`. It is deliberately **not**
minebtx: that host answers 503, and a dead reference silently turns every
comparison into a pass.

**Proof the gate works.** Run against Byron Bay it refuses the endpoint, on the
routes the wallet actually calls: no CORS headers, no freshness headers, and a
UTXO set it will not bless without a comparison. Since 2026-09-06 its `/blocks`
404 and its diverging heights count too, because the wallet now calls those
routes. That is the second time this line has moved, in both directions, and
the rule behind it is the stable part: the gate requires exactly what the
wallet actually calls, and reads the wallet's own validator to find out.

Re-run it rather than quoting a count from here; the numbers moved once the two
sets were separated, and they will move again.

Byron's `/blocks` 404 is reported by the gate as a **current** failure since
2026-09-06, and used to be reported as a future one. The wallet calls that
route today (the correction above), so an endpoint that does not answer it
cannot serve this wallet, and saying otherwise would hand a wallet an endpoint
that half-works.

The reorg check is worth stating exactly, because the boundary was described
wrongly before. Measured across three sources:

| height | api.btxscan.io | byronbay | our node |
|---:|---|---|---|
| 187660 | `90913421…` | `90913421…` | `90913421…` |
| **187661** | `ad62b638…` | **`2d85ef53…`** | `ad62b638…` |
| **187662** | `5135bb90…` | **`a59a2433…`** | `5135bb90…` |
| 190000 | `f58e1f48…` | `f58e1f48…` | `f58e1f48…` |

The divergence begins **at** 187661, not below it, and it is a bounded window —
Byron's height index never rolled back a short reorg and then rejoins. Checking
only *below* the line would have found nothing.

Note the third column: **our own node agrees with the good source at every
height, including the divergent ones.** That is the evidence that an easyNode can
be a correct witness, rather than the hope that it could.

## The hostname decision — recommendation

The wallet ships a hardcoded curated list, and every origin must appear in both
`OFFICIAL_EXPLORERS` and `PRODUCTION_EXPLORER_ORIGINS` or the Rust egress gate
refuses the request. The two move in lockstep and changing them means an
app-store release. A fleet of easyNodes on changing home IPs cannot be hardcoded.

**Recommendation: (a), with the hostnames under a domain we control.**

The usual objection to (a) is that hardcoding means an app release whenever the
set changes. That objection dissolves if the hardcoded names are *ours*:
hardcode `esplora-1.easybtx.com`, `esplora-2.easybtx.com`, and repoint **DNS** at
a different operator whenever one retires. The wallet's list never changes; the
machine behind it does. That is the flexibility (b) was meant to buy, at none of
its cost.

What it costs: DNS plus a TLS certificate per name, and the operators behind
those names are trusted by every wallet user. So the verification gate must run
**continuously**, not once at onboarding — an endpoint that was correct in
September can develop Byron's exact defect in October, and nothing about the
name would change.

Why not (b): a signed endpoint directory is a change to the wallet's *trust
model*, not just its configuration. It needs a signing key, key distribution,
revocation, and an egress gate that accepts origins it has never seen — which is
precisely the thing the current gate exists to prevent. That is worth building
when the fleet is large enough for a curated list to be the bottleneck. Today the
bottleneck is that there is **one** source, and (a) fixes that this month.

## What is built here, and what is not

*Updated 2026-09-06. The earlier version of this section said the electrs
fork, the decode crate, the Caddy configuration, the units and the guardian
were "not present on this machine" and "not built here". They are now.*

**Built and tested in this repository:**

- [`deploy/esplora/`](../deploy/esplora/): the whole serving stack, ported from
  the deployment behind api.btxscan.io at commit `c77fa40` of the private
  `btx-esplora` repository. electrs and rust-btx are vendored verbatim
  (`PROVENANCE.md` there records the commit, the exclusions and every
  hand-made difference), the Caddy front was verified against the original by
  a comment-stripped diff, and the build scripts, units, guardian, health
  check and decoder scan were ported by hand. rust-btx's suite passes in its
  new home; `.github/workflows/esplora.yml` runs it and checks electrs
  whenever the trees change.
- `crates/btx-core/src/esplora.rs`: the precondition gate, with the three-way
  distinction above and its tests, plus the two measurements it needs
  (`conf_prune`, `node_prune_posture`).
- `crates/btx-core/src/esplora_freshness.rs`: the freshness guardian, judged
  against the chain census rather than any explorer (next section), pure and
  tested against the feed as read on 2026-09-05.
- `crates/btx-core/src/esplora_sidecar.rs`: electrs and the Caddy front as
  children of the app, beside btxd.
- The app: a "Serve wallets (Esplora API)" switch in Settings that runs the
  gate and shows its sentence, refuses on a pruned datadir or a missing
  binary rather than staying on and inert, starts the two sidecars with the
  node, runs the guardian every 30 s, and shows the verdict beside the switch.
- `scripts/verify-esplora.sh`: the acceptance gate, now checking the reference
  and the candidate against the census's heaviest chain before it compares
  anything.
- [`esplora-api-contract.md`](esplora-api-contract.md): the API the electrs
  fork serves, verbatim from the source repository.

**Not built, and said plainly:**

- An acceptance run against a real endpoint (below).
- Bundling electrs and Caddy in the AppImage. Both are built, not downloaded;
  `deploy/esplora/build-electrs.sh` and `build-caddy.sh` are the route, and the
  app names the missing one. Shipping them in the release is a packaging
  change for another day, and it should wait for the acceptance run.
- `recentHashes` in the public census feed, which would remove the one-block
  orphan caveat in the guardian.

## Freshness comes from the census, not from an explorer

The guardian ported from api.btxscan.io compared the local tip height with one
explorer's. That failed three separate ways: explorer.minebtx.com died and its
absence was read as health (2026-08-13); esplora.btxbyronbay.com followed the
unattested branch, so its height meant nothing (2026-08-14); and on 2026-09-05
api.btxscan.io itself sat on a minority branch for a day, which as a witness
would have called a live-chain node "stale" and a dead-branch node "fresh".

Since 2026-09-05 the site's `/api/nodes` publishes `chains`: every chain any
reachable node follows, measured from the nodes' own headers, with the one
carrying the most work marked `heaviest`, its tip height, a 16-character prefix
of its tip hash, and the height at which it left the others. That is a
measurement of the network, and it is the witness now.

### What the census can and cannot witness, measured

The first version of these rules compared the served block at the census's
heaviest tip and called a mismatch "another chain". Running it found that
wrong, twice in half an hour:

| read | census says heaviest | this box's validator, same minute |
|---|---|---|
| 2026-09-05 23:27Z | chain B, tip 211381 (`2218b55a…`) | `2218b55a…` is a one-block `valid-headers` side tip; active chain at 211391 |
| 2026-09-06 00:00Z | chain A, tip 211404 (`d5cdc194…`) | `d5cdc194…` is a one-block `valid-headers` side tip; active chain at 211416, and its block at 211404 is `a433ed21…` |

At 00:00Z `api.btxscan.io` served `a433ed21…` at 211404 too, agreeing with this
node at every settled height. The first rules would have called it "on another
chain", and the acceptance gate did exactly that: it aborted.

So the census is a **strong** witness for "this endpoint is on a deep minority
branch", which is the 2026-09-05 shape (chain C, forked 389 blocks down, and
still there a day later). It is a **weak** witness for "this endpoint holds the
exact best block", because BTX mines races and a race flips both the heaviest
flag and the published tip hash within a block or two. The rules follow that
distinction now, and the threshold between the two is `RACE_DEPTH`, six blocks.

### Settled blocks made this provable

The paragraph that used to end this section asked for exactly one thing: hashes
below the racing window, so an endpoint could be placed on a chain positively
rather than by elimination. [EasyBTX#468](https://github.com/MendeMatthias/EasyBTX/pull/468)
publishes them. Each chain in the feed now carries up to ten
`(height, hash-prefix)` pairs, every one at least six blocks below that chain's
tip and above its fork, drawn from the chain's own witness headers.

Six is `SPLIT_MIN_LEAD` on the site, the number of blocks it already required
before calling a branch a chain, and `RACE_DEPTH` here. The two were chosen
independently and agree, which is the right answer for the same reason in both
places: it is btxd's own emergency park depth.

The **newest askable pair decides**. Below a fork every chain is byte-identical,
so a match deep down proves nothing about which side an endpoint is on; the
deepest useful question is the shallowest settled one.

### The rules

Implemented in `esplora_freshness.rs` and identically in
`deploy/esplora/btx-staleness-check.sh`; the acceptance gate applies the same
deep-branch test. Both are executed by tests —
`deploy/esplora/test-guardian.sh` runs the shell against stubs and pins that
the two agree.

| in this order | evidence | verdict |
|---|---|---|
| 1 | the served tip is unknown | `unverified` |
| 2 | no census, older than 30 min, no heaviest chain with a usable tip, or a heaviest chain the census marks `invalid` | `unverified` |
| 3 | a settled block of the heaviest chain **matches** | `fresh`, or `stale` when more than 3 below its tip |
| 4 | a settled block of the heaviest chain **differs** | `unverified`, a real divergence; the chain it is on is named when the feed allows |
| 5 | the endpoint holds the tip of a competing chain that forked more than 6 blocks below the heaviest tip | `unverified`, and the chain and its fork height are named |
| 6 | at or past the census tip, and the block served there IS the census tip | `fresh` |
| 7 | at or past the census tip, and it is not | `unverified`, said as a probable race, not an accusation |
| 8 | more than 3 blocks below the census tip | `stale` |
| 9 | within 3 blocks, not comparable | `unverified` |

Rules 3 and 4 are the only ones that prove anything; everything below them is
inference from heights and from a tip hash that is regularly an orphan. They
run first for that reason. Rules 5 to 9 remain because a feed published before
#468 carries no settled pairs, and a guardian that broke on an older feed would
be worse than one that is merely less certain.

Rule 5 still runs before any height comparison: an endpoint on a minority
branch is `unverified` however current it looks, because an overstated balance
from the wrong chain reaching a signing wallet is worse than a stale one. The
Caddy front answers `unverified` when no marker exists at all
(`PROVENANCE.md` says why that differs from the original).

**Invalid chains.** The feed marks a chain `invalid` and names its first
invalid block (`invalidBlock`, a height and a hash prefix). Work on such a
chain is no witness. Rule 2 treats a heaviest chain so marked as no witness,
and picks no other chain in its place: the feed carries no figure that
ranks chains forked at different heights. Between rules 2 and 3, an endpoint
that serves an invalid chain's first invalid block, or its tip, is
`unverified`, and the chain is named. That test runs before the settled one
because a branch that left inside the racing window shares every settled pair
of the chain it left. Read on 2026-09-26, the census already left the invalid
branch out of `heaviest` although, by its own figures, that branch carried more
work since the height both share; the rules do not rely on that.

The measured case, end to end: an endpoint at 211416 that does **not** hold the
census's heaviest tip 211404, because that tip was a one-block orphan. Before
settled pairs it read `unverified`. It now reads `fresh`, proven at the settled
block 211398, and both the Rust and the shell say so with the height that
proved it.

## The software is proven; the deployment is not

Those are different claims and this document used to have no way to make the
first one. `deploy/esplora/test-stack.sh` runs the whole stack against a real
BTX node on a throwaway **regtest** chain: btxd mines it, the vendored electrs
indexes it and serves the wallet's routes, and the Caddy front sits in front.

That matters because until it ran, the fork of Blockstream's indexer and the
BTX consensus decode crate beside it had been vendored, compiled and
unit-tested, and never once asked to index a chain and answer a wallet. Eleven
checks, all passing, in about thirty seconds:

| | |
|---|---|
| btxd on regtest | answers RPC; a P2MR address encodes to something it accepts |
| mining | 20 blocks — regtest needs no GPU for the MatMul proof |
| electrs | indexes to the tip |
| **`/block-height/<h>`** | **equals btxd's own `getblockhash`** |
| `/blocks`, `/mempool` | 200 |
| `/address/<a>/utxo` | lists the coinbase outputs: the address index works |
| the front | same tip end to end, `X-Btx-Freshness: fresh`, CORS exactly once |

The fourth row is the one worth pausing on. It is `rust-btx` decoding real BTX
blocks — a 182-byte header with a trailing MatMul payload, a shape upstream
rust-bitcoin cannot read — and arriving at the same hash as the node that made
them. That is the assumption the whole port rests on, and it had never been
checked outside the crate's own tests.

**What it does not prove**, said plainly so nobody quotes it as an acceptance:
nothing about mainnet scale, nothing about a mainnet index, and nothing about
an endpoint's correctness against another source. Regtest blocks are trivial
and there are twenty of them. That is `scripts/verify-esplora.sh` against a
full unpruned node, below.

## Acceptance status, 2026-09-06

`scripts/verify-esplora.sh` was **not** run against an easyNode endpoint,
because none exists yet that can pass its precondition:

- The release box's validator is the project's signer and its datadir is
  pruned (`getblockchaininfo` read at 23:25:42Z on 2026-09-05: `pruned: true`,
  `pruneheight: 184942`). It cannot serve Esplora without a resync and it will
  not be resynced.
- The box has 54 GB free against a 124 GiB chain plus an unmeasured index, so
  a second unpruned datadir cannot live there either.

What was run instead, all on 2026-09-05/06 and all in the pull requests:

- the whole stack on a regtest chain (above): 11 checks, including electrs
  agreeing with btxd on a block hash and the address index returning real
  outputs;
- the Caddy front against stubs: 17 checks. Its first run found the per-IP rate
  limit had never been in force, because a bare `rate_limit` beside `handle`
  blocks is ordered after a directive that terminates routing. A 300-request
  burst was served in full; it is now 184 served and 116 refused;
- the freshness guardian against stubs: 10 checks, pinning that the shell
  agrees with the Rust, which had been asserted since the port and never
  tested;

- rust-btx's suite in its vendored location: 25 tests, pass.
- `build-electrs.sh` on this box with no root, which is how it found that the
  pip `libclang` ships no builtin headers and needs gcc's include directory;
  the script now handles that. The binary runs.
- That binary against this box's validator: it read the cookie, connected, and
  refused with `pruned node is not supported (use '-prune=0' bitcoind flag)`,
  which is the precondition `crates/btx-core/src/esplora.rs` exists to catch
  before an operator spends hours on it.
- btx-core (339 tests) and the app (40) with clippy's correctness and
  suspicious lints; the web layer's typecheck, 55 tests and bundle.
- The gate against `api.btxscan.io`, twice: once to find the false abort
  described above, and once after the fix, where it passes 19 checks including
  a UTXO set comparison and a `POST /tx` round-trip. Note what that run is and
  is not: with no second endpoint to compare against, candidate and reference
  were the same host, so the set comparison compared it with itself. It
  exercises the gate; it accepts nothing.

The acceptance run needs a machine with the whole chain: sync one with
`prune=0` (140 GiB free, a qualified GPU for blocks past 185,000), build
electrs and Caddy with the two scripts, switch the setting on, let electrs
index, then run the gate with two or three addresses that have spend history.
Only a PASS is a reason to give the endpoint a name.

## Hostnames and DNS: the runbook

**Start with a witness.** It needs no acceptance run, no full chain and no GPU,
and it closes the gap that actually hurts: the wallet's only witness has been
frozen since before 2026-09-04, so its fork check has not run for days. An
Esplora endpoint can follow whenever a machine exists for it.

Option (a) from the decision above. Nothing here has been done yet; it is the
owner's to do, in this order, after an acceptance PASS:

1. Pick the operator behind `esplora-1.easybtx.com`. Their app's "Esplora
   address" setting becomes that hostname; Caddy obtains the certificate, so
   ports 80 and 443 must reach the machine.
2. Create the DNS `A`/`AAAA` record for `esplora-1.easybtx.com` at the
   provider that serves `easybtx.com`.
3. Re-run the gate against `https://esplora-1.easybtx.com`. PASS, or stop.
4. Repeat for `esplora-2` with a different operator, so the wallet has two
   sources to compare hashes between.
5. Only then: the wallet change, a wallet release, and the link from the site.
   The change is two list entries, not machinery — the machinery is already
   there (the correction above). A node that has passed the gate goes in
   `CHAIN_WITNESSES`; one that should also serve balances goes in
   `OFFICIAL_EXPLORERS` **and** `PRODUCTION_EXPLORER_ORIGINS`, which
   `ui/endpoints.test.js` keeps in lockstep. Witnessing is the scarcer job:
   `CHAIN_WITNESSES` has one entry today and it is Byron Bay, which is
   retiring.

Repointing a name at another operator later is a DNS change, not an app
release. That is the whole reason for (a).
