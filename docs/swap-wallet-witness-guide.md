# What a swap wallet reads from a witness, and how it feeds qID

For people who build a phone or browser wallet that takes part in a BTX HTLC
swap (SwapNet's taker side, or any wallet that uses qID's swap guards). Such a
wallet runs no node. It reads the chain from easyNode witnesses, and qID judges
the swap by the values the wallet passes it. qID has no view of the chain of its
own, so what this page describes is the wallet's job.

The routes and their exact answers are in [esplora-mode.md](esplora-mode.md),
section "The swap routes". This page says how to use them.

## What to read

| The wallet needs | Ask the witness | Notes |
|---|---|---|
| Tip height | `GET /blocks/tip/height` | A bare decimal. |
| Same chain across witnesses | `GET /block-height/<h>` | The block hash at that height. Compare it across witnesses. |
| Funding confirmations | `GET /tx/<txid>/status` | Gives `block_height`. See the sum below. |
| Is the lock still unspent | `GET /tx/<txid>/outspend/<vout>` | "Spent" names the spender, mempool included. "Unspent" is never proof on its own. |
| A claim waiting in the mempool, and its secret | `outspend` names it, `GET /tx/<txid>/hex` returns its bytes | The secret is in the claim's witness data. |
| The tip each answer was read at | Headers `X-Btx-Tip-Height` and `X-Btx-Tip-Hash` on every swap answer | See "One tip per decision". |
| How far the witness trails its peers | Header `X-Btx-Blocks-Behind` on every swap answer | Hold it to your own limit. |
| The ML-DSA switch-off height | `GET /chain/pq-signing` | `mldsa_disable_height` is a number or `null`. See below. |

A browser can read the `X-Btx-*` headers only when the front in front of the
witness exposes them. The front in `deploy/esplora` does.

## The confirmations sum

```
confirmations = tip_height - block_height + 1
```

`block_height` comes from `/tx/<txid>/status`. Take `tip_height` from the
`X-Btx-Tip-Height` header of that same answer, not from a separate
`/blocks/tip/height` read: then both numbers belong to one tip. A transaction
in the tip block has one confirmation.

## One tip per decision

qID refuses values taken from two different tips in one call. Every swap answer
names the tip it was read at. A witness reads the tip before and after it
answers, and when a block arrived in between it answers
`503 the chain moved while this was answered; ask again` instead. So two answers
that carry the same `X-Btx-Tip-Hash` were read at the same tip. The one case
this cannot see is a reorg away and back to the same block within a single
answer. When they do not match, read again until they do, or treat the decision
as not ready. Swap answers carry `Cache-Control: no-store`.

## The ML-DSA switch-off height: null, never missing

btxd leaves `mldsa_disable_height` out of `getblockchaininfo` when no
switch-off height is set, which is the case on every network today. qID wants
`mldsaDisableHeight: null` for "none", and refuses a missing or `undefined`
field with `bad_chain_state`. A wallet that copies the field as btxd gives it
passes on regtest, where a height is set, and is refused on mainnet.

`/chain/pq-signing` does this copy for you:

```json
{"mldsa_disable_height": null, "mldsa_relay_window_blocks": 960,
 "mldsa_mempool_cutoff_height": null, "next_block_height": 300001,
 "tip_hash": "...", "tip_height": 300000, ...}
```

Pass `mldsa_disable_height` to qID as it comes, once witnesses from different
operators agree on it at the same `tip_hash`; treat any disagreement as not
ready. One witness that is stale, or lying, can say `null` where a height is
set. If you read btxd yourself, copy
it as `pq_signing.mldsa_disable_height ?? null`. A witness whose node is older
than BTX 0.34.18 answers 503: it cannot say whether a height is set, and `null`
would claim that none is.

## Three fresh reads before the secret goes out

Revealing the secret is the one step that cannot be undone. Before it, read
again, fresh from the witnesses, three times:

1. when you sign the claim;
2. at the finish step, right before you hand the secret to the finalizer;
3. right before the first broadcast.

Each time, check the same things: the lock is still unspent (or spent only by
your own claim), the refund is not yet possible, and the witnesses agree on the
tip.

## The broadcast rule

A broadcast has three outcomes:

- **accepted**: the node took the claim. The secret is public.
- **refused**: the node said no, with a reason. The secret may still be private,
  if no other endpoint got the bytes.
- **unknown**: a timeout, a dropped connection, any answer you cannot read.
  **Unknown counts as "the secret is public".** Act as if the other side can
  claim with it now.

## Rules that are not optional

- Read from several independent witnesses and compare. Operators count, not
  hosts: two names on one operator's machine are one witness.
- Never take a chain value from the other side of the swap.
- Never send the secret to someone else's server to ask whether a claim would
  be safe. Once it has left your device it cannot be taken back.
- Pass your policy depth and your margin to qID. SwapNet uses 20 confirmations
  on BTX. One confirmation is qID's floor, not a safe setting.
- A witness says "unspent" only when its node is keeping up, and allows a lag
  of a few blocks (`X-Btx-Blocks-Behind`). "Unspent" from one witness is never
  proof.

## What a witness does not do

A witness holds no keys and no secrets, keeps no swap journal, and sets no
swap policy: depths, caps, quote times and outage limits belong to the wallet
and the maker. Median time past is not served yet; SwapNet v1 uses height
locks, so a wallet does not need it.
