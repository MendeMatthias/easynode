//! easyBTX Node commands: the first-run setup pipeline, node start/stop, and
//! the status snapshot the UI polls. All heavy lifting lives in btx-core; this
//! file is orchestration + phase reporting.

use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, State};

use btx_core::backend::Backend;
use btx_core::error::AppError;
use btx_core::esplora_sidecar::{find_binary, missing_binary_message, CADDY_BIN, ELECTRS_BIN};
use btx_core::installer::{
    install_dir, resolve_bundled_node_pkg, returning_launch_paths, FaststartResult,
};
use btx_core::node::{DatadirHolder, NodeController};
use btx_core::node_api::{get_blockchain_info, get_chainstates};
use btx_core::rpc::RpcClient;
use btx_core::setup::{
    enough_free_disk, ensure_addnodes_in_conf, free_disk_bytes, remove_addnodes_in_conf, rpc_url,
    wait_for_node_rpc_watching, RpcWait,
};
use btx_core::snapshot::SnapshotSpec;
use btx_core::snapshot_serve as snap;

use crate::state::{
    node_datadir, AppState, AttachedTo, NodeAppSettings, NodeAppSnapshotFlags, NodePhase,
    SignerOfferStatus,
};

/// The BTX release this app installs and runs — the network's current version
/// (btxprice.com network_update_notice signals when this must move). The
/// bundled package tree is staged by `scripts/stage-node-pkg.sh`.
///
/// **v0.33.2 was not optional** — it carried the MatMul v4.7 proof-of-work
/// change that activated unconditionally at mainnet block 185,000. A v0.33.1
/// node does not fork off so much as stop: it cannot evaluate the new work and
/// simply stalls at the activation height.
///
/// **v0.33.3 is not optional either, for a different reason.** v0.33.2 shipped
/// with a networking defect upstream calls "the single worst failure mode since
/// Epoch-A activation": an in-memory MatMul async-verification marker never
/// expired, so blocks could be permanently skipped for download and the node
/// wedged until someone restarted it by hand. v0.33.3 expires those markers,
/// stops the consensus tier deadlocking CPU-only nodes, and demotes that tier
/// from a hard gate to a preference.
///
/// ⚠ **This is built from upstream PR #105 (`pr/0.33.3-network-stability`), not
/// a tagged release**, because the network needed the stall fix before upstream
/// tagged anything. Re-pin to the real tag the moment it lands.
///
/// **`-pr105b` advances the pin to branch commit `1e51f0d1`** (2026-08-12).
/// The earlier `-pr105` build (b3bf6911) still carried the defect that wedged
/// the fleet one block below Epoch-A: `PreferTrustAdjustedHeader` scores
/// unattested header work as zero, so the best-header pointer parked at 184,999
/// and the continuing chain's bodies were never requested. 1e51f0d1 adds the
/// bounded escape valve + download-eligibility-by-claimed-work fixes (verified
/// here: headers advanced 184,999 → network tip within minutes of the swap),
/// plus root-first block download and a snapshot-RPC crash fix.
///
/// The tag carries a `-pr105` suffix on purpose. The branch never bumped
/// `CLIENT_VERSION_BUILD`, so the binary still reports `v0.33.2` — identical to
/// the released node it replaces. Our upgrade path only re-provisions when THIS
/// constant changes, so the tag has to differ even though the version does not.
/// The package declares the version it really carries in `.btxd-version`, and
/// provisioning verifies against that.
///
/// ⚠ Do NOT close that gap by patching BTX's source to report 0.33.3. btxd
/// embeds whether its source tree was dirty and then fails its own production
/// canary with `build_provenance_mismatch`, leaving a node that runs and syncs
/// but refuses to validate. Measured here: editing one line of CMakeLists.txt
/// turned a passing canary (`ready=1`) into `ready=0`.
///
/// Returning users are carried across by the upgrade path in `start_node_inner`,
/// which re-provisions from the bundle whenever this constant moves — the chain
/// in `~/.easybtx` is untouched, so this costs one copy of the engine out of
/// the app's own files, not a resync. Nothing is downloaded. The copy was about
/// 25 MB up to 0.34.15 on a Mac; since 0.34.16 the engine carries a Python
/// runtime and the copy is about 700 MB on Linux (776 files) and 191 files on
/// Windows.
// v0.33.4.1: the OFFICIAL upstream release tag (2026-08-24), self-built on this
// Mac at the tag commit `0d3e384f` from a CLEAN tree.
//
// Self-built for the same reason every release since 0.6.2 is: upstream's macOS
// tarball dynamically links Homebrew libevent/libomp, which a consumer Mac does
// not have, so it cannot run inside the app bundle. This build vendors nothing
// and links only system frameworks and /usr/lib — verified identical `otool -L`
// output to the v0.33.3 package this replaces.
//
// ⚠ Timing note, because it caught this release out. When the pin was chosen
// the tag carried ONLY `btx-0.33.4.1-linux-x86_64-{cpu,cuda}.tar.gz` and no
// macOS asset at all. `btx-0.33.4.1-macos-arm64-metal.tar.gz` appeared later
// the same day. It does not change the decision above, but "upstream ships no
// Mac binary" is a claim with a shelf life of hours — re-read the asset list
// before repeating it. Whether that tarball has the Homebrew linkage is NOT
// measured here; the self-build sidesteps the question either way.
//
// 🔴 THIS PIN IS FORKED. Read before choosing any successor. Corrected
// 2026-08-28; the paragraph that stood here said the opposite and it is left
// described rather than deleted so the mistake is legible.
//
// It used to say: "v0.33.4 bakes EncDr stall recovery at mainnet height 199299
// and a node still on v0.33.3 at that height forks off." That was written on
// 2026-08-25 when the re-anchor was believed to be the correct rule. It is
// backwards now. Upstream WITHDREW the re-anchor on 2026-08-27 (commit
// 1a58e07a, first shipped in v0.34.2) after measuring that it partitioned its
// own nodes onto a minority branch. The majority chain is the plain-ASERT
// chain, so it is v0.33.4.x that forks off and v0.33.3 that does not.
//
// Measured per tag, mainnet, 2026-08-28:
//
//     v0.33.3                                        absent
//     v0.33.4 v0.33.4.1 v0.33.4.2 v0.34 v0.34.1      = 199'299
//     v0.34.2 v0.34.3 v0.34.4                        = int32 max
//
// pow.cpp applies it with no version gate, and MatMulAsert compares
// next_height with `==`, so divergence begins at exactly 199299. The anchor
// code is byte identical between v0.33.4.1 and v0.34.1.
//
// RESOLVED 2026-08-31. NODE_RELEASE_TAG below is v0.34.5, which sets the
// constant to INT32_MAX on mainnet and therefore does not diverge. Verified by
// grepping the TAG object, not the working tree, which sits at v0.33.2:
//
//     v0.33.4  v0.33.4.1  v0.33.4.2  v0.34.1   = 199'299   (forked)
//     v0.34.2  v0.34.4    v0.34.5              = INT32_MAX (clean)
//
// The old text here said "0.34.5 is not tagged. Engine bumps are FROZEN." Both
// premises are dead. The tag exists and upstream's own STOP banner now ends
// "0.34.5 is the sealed binary that actually bootstraps". We measured that
// ourselves rather than taking it: a fresh datadir on this engine reached
// headers 204385, past the fork, and began downloading blocks.
//
// ⚠ Two things still hold and must not be dropped.
//   1. Run scripts/check-engine-tag.sh AND scripts/check-engine-fleet-ready.sh
//      on any candidate. The first only checks the constant; a tag can pass it
//      and still have no startable mode on most of the fleet, which is exactly
//      what v0.34.4 does.
//   2. snapshot_spec() moves WITH this constant, and since the v0.34.9 engine a
//      test holds it there:
//      the_snapshot_pin_is_the_newest_base_the_pinned_engine_carries. The
//      219000 assumeutxo base is compiled into v0.34.9 and is absent from
//      v0.34.6 and older, so an engine downgrade without a matching spec
//      downgrade makes loadtxoutset refuse.
//
// Read docs/node-release-recipe.md before cutting a release; it covers the
// assumeutxo and trusted-mirror conditions the constant check does not.
//
// Still true and still useful: height 199298 is unchanged from 0.33.3 and sits
// on the attested 199297 parent
// `6a651911077a52f9488607da23a85a62532e4945dc23f54dc92080d2a6f8c775`
// (re-verified 2026-08-28 against esplora.btxbyronbay.com/block-height/199297).
// Upstream names 199298 `be78622c…` as the last block common to both chains.
//
// ⚠ Use `.1`, not the bare `v0.33.4` tag. v0.33.4.1 is a provenance RESEAL
// (upstream #120): same consensus, same ExactReplay digest (`b4777985…`),
// resealed golden manifest. A binary built from `v0.33.4` fails its own
// production canary with `canary=build_provenance_mismatch` and then runs and
// syncs while silently refusing to validate — the worst available failure mode.
// Verified on the build this pin ships: the canary does NOT report a provenance
// mismatch, and the embedded revision is the tag commit.
//
// `btxd --version` reports the full `v0.33.4.1` here even though CLIENT_VERSION
// stays 0.33.4, so the provisioning version gate matches on the tag directly.
// The `.btxd-version` marker in the staged package is what that gate actually
// reads — keep the staging script's regex able to capture four segments.
// ── THE SECOND QUESTION: CAN THIS ENGINE KEEP UP? ──────────────────────────
//
// Everything above answers "does this tag diverge at 199299". It does not, and
// two gates enforce that. Nothing above answers a question that matters just as
// much to somebody running a node, and the answer is uncomfortable.
//
// Measured 2026-09-02 on one box, ONE variable changed — same datadir, same
// arguments, same peers, only the binary swapped:
//
//     v0.34.5    0.68 blocks/min while connected
//     v0.34.6    3.80 blocks/min while connected
//     the chain  0.95 blocks/min produced
//
// v0.34.5 ingests more slowly than the chain produces. A node on it that falls
// behind does not catch up — it loses ground permanently, and it does so
// QUIETLY. It does not error. It downloads blocks, reports itself healthy, and
// the gap grows. One was watched sitting 950 behind with in_flight_global=0 on
// 45,298 of 45,914 log samples.
//
// ⚠ SO WHY IS THE PIN STILL v0.34.5? Because there is nothing to move it to.
// Verified against the upstream API on 2026-09-04: the newest TAG on
// btxchain/btx is v0.34.5 and the newest RELEASE is v0.34.5. `release/0.34.6`
// exists only as a BRANCH, head 9eb4e005. This constant names a tag that
// staging fetches a release tarball for and that both gates read files from, so
// pointing it at an untagged branch breaks the release path rather than fixing
// the fleet.
//
// The machine that measured this runs a source build of that branch installed
// over the shipped binaries, which is why it converges and why its app UI still
// says v0.34.5. That is a local workaround on one box, not a shipped fix, and
// it should not be mistaken for one.
//
// DECIDED 2026-09-05, by the owner, for 0.6.18: ship the 0.34.6 branch build.
//
// Upstream has still not tagged 0.34.6; `release/0.34.6` is a branch whose tip
// is NODE_RELEASE_COMMIT below. The reason to ship it anyway is measured, not
// argued: on one box, same datadir, same arguments, only the binary changed,
// v0.34.5 connected 0.68 blocks/min against a chain producing 0.95 and fell
// behind for good while reporting itself healthy; this build did 3.80. It held
// the tip on the Linux validator from 2026-09-02 until 2026-09-05, when a
// longer header chain forking at height 210496 appeared that no connected peer
// serves blocks for (docs/incident-2026-09-05-fork.md; the node is in
// consensus mode and has nothing to validate, so this says nothing about the
// engine), with dirty=0 and execution policy ready=1 on sm_86; at least one
// other operator on the network runs the same build (109.199.124.187,
// /BTX:0.34.6/). A release on
// v0.34.5 would have put the biggest fleet-wide problem into every fresh
// install with a fresh coat of paint on it.
//
// Both gates verify the COMMIT: the guards fetch chainparams.cpp, init.cpp and
// the golden manifest by SHA when the tag string does not exist upstream, so
// an untagged pin gets the same fork check and fleet-start check a tagged one
// gets. If upstream later tags 0.34.6 at a different commit, this pin does not
// move by itself; that is a deliberate re-check, not a rename.
//
// snapshot_spec() is unchanged on purpose: the 203000 assumeutxo base is
// compiled into this commit (chainparams.cpp, "main assumeutxo snapshot at
// height 203'000 (0.34.5 release …)"), verified in the tree at this SHA.
//
// ── 2026-09-15: UPSTREAM TAGGED v0.34.6, ONE COMMIT PAST OUR PIN ────────────
//
// Tag `v0.34.6` = `3013c2c22a9a453e778d6cc426734567d819fa59`, tagged 2026-09-13.
// `git log 9eb4e005..3013c2c2` is exactly one commit, "Make SHA-256 the only
// new HTLC lock and stop treating header-only peers as replacement body
// sources": net_processing.cpp (a peer that only sent headers no longer counts
// as a replacement body source; `PeerCountsAsAlternativeBodyDownloadSource`
// requires `has_served_block`), validation.cpp/.h (`RefreshDeferredReorgHeartbeat`
// keeps the mining-guard deferred-reorg window armed), policy.cpp (SHA-256 HTLC
// leaves standard), script/pqm.*, descriptor.cpp, sign.cpp, wallet code, tests,
// and a COMMENT in consensus/params.h. No consensus rule moves. chainparams.cpp
// is byte-identical to 9eb4e005, so the 203000 assumeutxo base and the
// assumeutxo table (clean of 199299/199300) are unchanged and snapshot_spec()
// stays where it is. The golden manifest and contrib/matmul-v4 are
// byte-identical to the pin; two-step seal check: field 8 `855f220b`, field 9
// `b9c6e4852ab1dc1cc7f998c7199a16f4b9fbd37af16fe00872f1fad2491adbc3`, and the
// recomputed seal of 855f220b matches. Both guards pass on the literal SHA
// (check-engine-tag.sh 5/5 sentinel; check-engine-fleet-ready.sh: degraded
// consensus start, 1-of-1 mirror refused, manifest rows cuda/sm_120 and
// metal/m4_class). CI built it: btxd-linux.yml run 34914768284, tree pristine,
// BUILD_GIT_DIRTY 0, sm_75/86/89/100/120 present, `BTX daemon version v0.34.6`,
// SMOKE PASSED. Upstream's release notes say "CLIENT_VERSION is 0.34.6"; its
// official binaries need glibc 2.38, so we keep building from source.
//
// ── 2026-09-23: v0.34.9, BECAUSE 0.34.6 CANNOT SETTLE THE 227313 SPLIT ──────
//
// Tag `v0.34.9` = `84b998b4f3272775aaf8c241ac11dc683f4c4e23` (annotated tag
// object 5a5bf643, tagged 2026-09-23 06:17Z), 63 commits past 3013c2c2. The
// network split at 227313 that night, and the census at 13:07Z had every
// 0.34.5/0.34.6 consensus node it reached on the branch parked at 227355 and
// the signers and mirrors on the heavier one. The engine difference that
// matters, read in matmul_v4_rc_gkr.cpp: when a strict-device node's GPU digest
// disagrees with a header, 0.34.6 (and 0.34.8) record UnconfirmedDigestMismatch,
// "portable retry disabled in strict mode", and leave the block for a second
// qualified device to settle, which a one-GPU machine does not have. 0.34.9
// (2bfc9716) recomputes it with the portable CPU ExactReplay and rules Valid or
// InvalidConsensus. That is a
// mechanism that can hold a node on the lighter branch, not a proof that it is
// what holds each one there, or that every parked node recovers: the same
// census had one 0.34.9 consensus node on the parked branch and three sitting
// at 227312.
//
// Verified at the SHA, 2026-09-23. chainparams.cpp keeps the 203000 assumeutxo
// entry byte-identical and adds 219000, with no 199299/199300 base. So a node
// that loaded 203000 keeps working, and snapshot_spec() moves up to 219000 with
// this engine (v0_34_9_spec; upstream publishes its file only on its
// `assumeutxo-219000` pre-release, and the pin downloads our byte-identical
// mirror on EasyBTX-releases). The golden manifest and contrib/matmul-v4 are
// byte-identical to v0.34.6 (rows cuda/sm_120 and metal/m4_class; two-step seal
// field 8 855f220b, recomputed seal matches field 9). No btxd option was
// removed, every one this app passes on argv or in the conf is still
// registered, and only -matmultrustedpubkey's help text moved (it now mentions
// ML-DSA-44 pins beside secp). CLIENT_VERSION_BUILD is 9, so btxd reports
// v0.34.9. Consensus-adjacent changes 0.34.6 lacks, none height-gated:
// WitnessSigOps now counts OP_CHECKSIGFROMSTACK (477b4e63) and no longer lets an
// annex zero-rate a P2MR leaf (cd4301fc), an unresolvable ASERT anchor fails
// closed (cd4301fc), and a consensus signer no longer rolls a heavier validated
// tip back onto a lower-work attested sibling (2ac77d56).
//
// ⚠ Built with -DWITH_MODELNET=OFF on all three platforms. 0.34.7 made the
// Native Model Network default ON (upstream CMakeLists.txt:172), and it needs
// OpenSSL 3.5, which neither ubuntu-22.04 nor the mingw depends tree has. OFF
// compiles out every `#ifdef ENABLE_MODELNET` block, so btxd never spawns
// btx-modeld and `-modelnet` is not a registered option at all: do NOT pass
// -modelnet=0 to this engine, it refuses an unknown parameter at init.
//
// ⚠ This engine refuses to start a node that holds a local signing key and
// pins no key (upstream 235d39be), which is every validating host since 0.6.26.
// crates/btx-core/src/node.rs `signing_key_self_pin` is what lets them start;
// the first smoke test of this pin, without it, died three times at init.
// check-engine-fleet-ready.sh fails any future pin that brings the refusal
// back without the self-pin.
//
// THE INSTALL KEY IS BARE AGAIN: `v0.34.9`. It is the install-directory key
// (`~/.local/btx/<key>/<platform>`), and `start_node_inner` re-provisions an
// existing install ONLY when it changes. It carried `-3013c2c2` from
// 2026-09-15 because every 0.6.18 through 0.6.22 install already sat in a
// directory named `v0.34.6` holding the untagged 9eb4e005 build, and keeping
// that name would have left every returning user on it with nothing on screen
// saying so. No commit in this repository ever set the key to `v0.34.9`, so the
// bare tag moves every install and names no directory a release created. The
// convention stands for the next time the commit moves under an unchanged
// version (the `-pr105b` and `-3013c2c2` shape): the key is `<version btxd
// reports>[-<qualifier>]`, the qualifier is the commit's short SHA so the
// directory says which engine is inside and never collides with an upstream
// tag, the staged package declares what its btxd really reports in
// `.btxd-version` (installer.rs, BTXD_VERSION_MARKER), and `engine_pin_version`
// in apps/node/scripts/lib/engine-pin.sh strips the qualifier. node.rs
// `parse_tag_version` stops at the first non-digit, so every version gate reads
// 0.34.9 from either shape.
//
// ── 2026-09-30: v0.34.12, IN LEGACY REORG MODE ──────────────────────────────
//
// Tag `v0.34.12` = `5f32c4c4d1cb033180bcd40a461deae2c1bc1ee1` (annotated tag
// object ef04751, tagged 2026-09-29 09:13Z), decided by the owner on
// 2026-09-30 for 0.7.0. Why: 0.34.10 to 0.34.12 fix what the app cannot fix
// from outside the engine. A body the engine rejects now retires its whole
// branch of headers (c74c9456; on 0.34.9 the false 227313 tower showed as a
// longer headers-only tip). The acquisition escape admits one frontier body at
// a time instead of failing retryable forever. A trusted mirror follows a
// signed frontier across a header-only hole and pages authority headers past
// a lower-work prefix (dc2d4d7c, 433abc30, ab8116da).
//
// ⚠ LEGACY REORG MODE, NOT THE ENGINE'S DEFAULT. 0.34.12 added
// `-reorgpolicy=bounded|observe|legacy` with bounded as the default, and
// bounded refuses the -parkdeepreorg=0 every launch passes, as an InitError
// (node/chainstatemanager_args.cpp:182-186). Bounded on a trusted mirror can
// also spin at 100% CPU holding cs_main when a signed competing prefix is
// deeper than 6; upstream PR 211 (0.34.13rc1, not merged on 2026-09-30) fixes
// that. So crates/btx-core/src/node.rs passes `-reorgpolicy=legacy` beside
// -parkdeepreorg=0 to every engine at 0.34.12 or newer, gated on the tag in
// the install path because 0.34.9 refuses the argument, and nodes keep
// following the most-work chain as they did on 0.34.9.
// `the_pinned_engine_launches_in_legacy_reorg_mode` holds it. The next step is
// 0.34.13 once PR 211 is merged and tagged; whether any role moves to bounded
// then is a separate decision.
//
// ⚠ A QUALIFIED DEVICE NOW DECIDES A DIGEST MISMATCH ALONE. The reason for the
// 0.34.9 pin above was its CPU ExactReplay second opinion when a GPU's digest
// disagreed with a header. fa878338 took that away for a qualified device: on
// 0.34.12 a qualified, fully accelerated device's mismatch is a final
// InvalidConsensus with no CPU replay (matmul/matmul_v4_rc_gkr.cpp:5085-5097),
// and -matmulrcconfirmcpu (default 0, init.cpp:666) is diagnostic only and is
// never sent that case. A qualified GPU that computes a digest wrong therefore
// rejects a valid block, and nothing on the machine overrules it. No CUDA or
// Metal source changed between the two tags; a check on the 3060 (sm_86) and
// on an M-series Mac with this build is still owed.
//
// Verified at the SHA, 2026-09-30. chainparams.cpp keeps 219000
// byte-identical and adds a 228000 checkpoint and assumeutxo base (:1063,
// :1286-1295). snapshot_spec() STAYS on 219000 for 0.7.0: no mirror of the
// 228000 file is published, and 228000 is above the refused block at 227313,
// which `the_pinned_compiled_base_is_below_every_refused_block` forbids until a
// compiled load checks for refused blocks after loading. No option was
// removed, and every one this app passes is still registered. Both guards pass
// on the tag (check-engine-tag.sh: 5 of 5 assignments on the sentinel,
// shielded commitment 94343b76; check-engine-fleet-ready.sh: degraded
// consensus start, 1-of-1 mirror refused, signer self-pin present, manifest
// rows cuda/sm_120 and metal/m4_class).
//
// THE INSTALL KEY WAS `v0.34.12`, bare, equal to what btxd reports. No release
// ever used it, so every install re-provisioned on update and fetched the
// engine once, as the move to `v0.34.9` did.
//
// ── 2026-10-10: v0.34.15, BECAUSE BLOCK 244000 IS A FLAG DAY ────────────────
//
// Tag `v0.34.15` = `476f3f23e15228bb3e6119ed1e139a9b25424ce8` (annotated tag,
// tagged 2026-10-06; upstream PR 223). Why it cannot wait: 0.34.14 schedules
// three consensus checks at mainnet height 244000
// (BTX_SECURITY_ACTIVATION_HEIGHT, chainparams.cpp:181): a 32-byte HTLC
// preimage, recovery proofs counted in the shielded block budget, and
// nMatMulPhase1HeaderNotMostWorkHeight, so a MatMul header that only passed
// the compact-target precheck can no longer become the best header (5be6edd6).
// 0.34.12 has none of the three, so past 244000 it can follow headers and
// accept blocks every 0.34.14+ node refuses. The chain passed 244000 before
// this pin moved (easybtx.com measured 244282 on 2026-10-10). 0.34.15 rather
// than 0.34.14 because 0.34.14 can sit without connecting blocks after a
// restart or outage (a unique followed tip-child waited for a fresh rcadmit
// ticket); 0.34.15 ExactReplays it. Upstream's notice also warns that a block
// 0.34.12 accepts could split 0.34.13 nodes, so no install should stop there.
//
// What else moved, read at the SHA. PR 211 (the bounded-mode livelock named
// above) is in. An unset `-reorgpolicy` is legacy again from 0.34.14
// (node/chainstatemanager_args.cpp:155); node.rs still passes
// `-reorgpolicy=legacy` explicitly, which is the same mode and keeps the launch
// line independent of the default. The qualified-device warning above is
// REVERSED: a qualified GPU digest that disagrees with a header is now a
// retryable local failure (`qualified_device_digest_mismatch_retryable`,
// matmul/matmul_v4_rc_gkr.cpp), not a final InvalidConsensus, so a GPU that
// computes wrong no longer rejects a valid block for good. chainparams.cpp
// adds no assumeutxo base: 219000 and 228000 are unchanged, so snapshot_spec()
// stays on 219000 for the reasons above. Both guards pass on the tag
// (check-engine-tag.sh: 5 of 5 on the sentinel, shielded commitment 94343b76;
// check-engine-fleet-ready.sh: degraded consensus start, 1-of-1 mirror
// refused, signer self-pin present, manifest rows cuda/sm_120 and
// metal/m4_class, the same two as 0.34.12). Upstream publishes no SHA256SUMS
// for 0.34.15; the archive hashes the staging scripts pin are GitHub's asset
// digests, which equal the ones numair lists on PR 223.
//
// THE INSTALL KEY WAS `v0.34.15`, bare, equal to what btxd reports. No release
// ever used it, so every install re-provisioned on update and fetched the
// engine once.
//
// ── 2026-11-25: v0.34.16, THE SAME NODE ON UPSTREAM'S FINAL 0.34 TAG ────────
//
// Tag `v0.34.16` = `074dac167c26c1e091198f691ed5727817dba88a`, GitHub "Latest"
// on 2026-11-25. ⚠ THE TAG MOVED, SO THE SHA IS THE PIN. Upstream first cut
// `v0.34.16` at `d27530af` and then moved the tag to 074dac16 ("release: keep
// the CPython termios extension out of the Linux archive"). A clone that
// fetched the tag before the move still resolves `v0.34.16` to d27530af, so
// nothing here, in the guards or in CI may resolve this engine by tag name.
// Not 0.34.17: on 2026-11-25 that is a prerelease upstream has re-cut three
// times, its sums are unsigned, trusted-mirror defects are open against it, and
// it turns SwapNet on by default.
//
// This move is PARITY: the same roles and the same launch posture on the newer
// engine, nothing switched on. What the engine adds (SwapNet, the model
// network's swarm) stays off; turning any of it on is a later release.
//
// Read at the SHA against v0.34.15, 2026-11-25:
//
// * No consensus change. chainparams.cpp gains `vModelSeeds.clear()` and the
//   `consteval_ctor` spelling on the assumeutxo rows' shielded commitments,
//   and nothing else: no height, no checkpoint, no assumeutxo base. The
//   newest bases are still 219000 and 228000, so snapshot_spec() stays on
//   219000 for the reasons given under 0.34.12. PROTOCOL_VERSION is 800002 and
//   MIN_PEER_PROTO_VERSION 800001, both unchanged. `6b94704b` (the 32-byte HTLC
//   rule on all three leaves) is an ancestor.
// * No option removed: 453 registered at v0.34.15, 460 here. Every flag this
//   app passes and every conf key it writes is still registered. Added:
//   -swapnet, -swapnetwallet, -swapnetowner, -offerattestedutxosnapshot,
//   -offerattestedutxosnapshotmanifest, -lightwatchdir, and -modellandiscovery
//   (model-network builds only).
// * `-swapnet` defaults to 0 at this commit (swapnet/node.cpp:96, :106) and to
//   1 on 0.34.17. crates/btx-core/src/node.rs passes `-swapnet=0` to every
//   engine at 0.34.16 or newer, gated on the tag in the install path because
//   0.34.15 refuses the unknown argument.
//   `the_pinned_engine_launches_with_swapnet_off_and_the_swarm_off` holds it.
// * Two arguments became fatal: an unknown `-resourcegovernor` value
//   (and so `-noresourcegovernor`), and `-v2pqonly` without v2 transport. The
//   app passes neither, and passes `-v2transport=1`.
// * `-autoupdate` still defaults to 1 on mainnet (node/autoupdate.cpp:1434;
//   new: 0 behind `-proxy` or an `-onlynet` without ipv4 and ipv6), so the
//   launch keeps `-autoupdate=0`. `-reorgpolicy=legacy` and `-parkdeepreorg=0`
//   stay as they are; an unset `-reorgpolicy` is still legacy.
// * The trusted-mirror rule is unchanged: N>=2 and M>=2 on mainnet unless
//   `-allowsinglekeytrustedmirror=1`, which the mirror arm still passes.
// * No datadir migration, and no RPC removed. No result field was removed from
//   any call this app makes: rpc/net.cpp changes only addminingpeermeshnode;
//   getblockchaininfo, getchaintips, dumptxoutset and dumptxoutsetattested are
//   untouched; getmatmultrustedstatus is unchanged; the blocklist calls gain
//   `blocked_pq_pubkeys` and `persisted`.
//
// ⚠ `signutxosnapshotmanifest` NO LONGER SIGNS BLINDLY (upstream PR 225,
// commit af9020cd, an ancestor of this tag). It refuses a tip without the ExactReplay bit, rebuilds the
// statement from the node's OWN ACTIVE TIP by exporting the UTXO set into
// `<datadir>/utxo-snapshot-sign/`, and signs only when every field of the
// manifest it was handed equals that (rpc/blockchain.cpp:4673-4800). So it
// signs a statement only while the node's tip IS the statement's block. What
// that means here:
//   - The producer (btx_core::snapshot_serve) is untouched: it calls
//     `dumptxoutsetattested` at its own tip, which did not change.
//   - Loading is untouched: confirmed_snapshot.rs and confirmed_load.rs check
//     manifests in Rust and load through `loadtxoutsetattested`.
//   - The confirmer (btx_core::snapshot_confirmer, and the btx-confirmer
//     binary) can no longer co-sign or dissent, so on this engine it does
//     not try. It signs a statement 144 blocks deep, and a dissent with
//     zeroed file fields; this engine would answer both with "Refusing to
//     sign manifest: consensus fields do not match this node's active-chain
//     statement", after writing and deleting a full UTXO export, every ten
//     minutes per waiting statement. `snapshot_confirmer::why_not_on_engine`
//     reads the engine's version from `getnetworkinfo` and stands the
//     confirmer down at 0.34.16 and newer, before anything is asked of the
//     website or of the engine: Copy diagnostics says "confirmer: off, this
//     engine signs only at its own tip, ...", and the btx-confirmer binary
//     refuses to run. ⚠ So with this engine NO node can dissent from a wrong
//     statement any more; confirmation rests on two PRODUCERS cutting the
//     same height (this project's 3060 and Jarek's node; 287,000 was
//     confirmed that way on 2026-11-24), which needs no co-signature.
//     Giving the dissent a form that works at the tip, or retiring it, is
//     open work (NEXT-SESSION.md). `confirmed_snapshot_regtest` and
//     `snapshot_network_regtest` stop at their co-signing steps on this
//     engine until then.
//
// ⚠ THE ENGINE BUILD NEEDS PYTHON NOW. SwapNet is compiled into btxd with no
// build switch: cmake/SwapNet.cmake requires Python 3.11 or newer with its
// development files and the `cryptography` and `sqlite3` modules at configure
// time, and links libpython into btxd. Still built with -DWITH_MODELNET=OFF on
// all three platforms, so `-modelnet` is still not a registered option: never
// pass it.
//
// Not fixed in this tag: btxchain/btx#280 (a GPU-less mirror frozen on a
// signed one-block twin). #285, the header-only skip, was not re-tested:
// 46bb199c resizes the HEADER_ONLY skip sets and may narrow it. The log lines
// btx_core::twin_freeze reads for both are byte-identical here, so the module
// stays, and `engine_pin_still_needs_twin_freeze` keeps passing. A sync from
// genesis still stops at 126,978 (#272 closed unmerged); nodes that start
// from a snapshot are unaffected.
//
// Both guards pass on the SHA (check-engine-tag.sh, check-engine-fleet-ready.sh).
//
// THE INSTALL KEY IS `v0.34.16`, bare, equal to what btxd reports. No release
// ever used it, so every install re-provisions on update and fetches the
// engine once. If the engine ever has to move under the same reported version
// (upstream moves the tag again and we follow), the key takes the commit's
// short SHA as a qualifier, the `-3013c2c2` shape described above.
//
// ── 2026-12-20: v0.34.18, UPSTREAM'S NEXT FINAL, THE ENGINE SWAPNET NEEDS ─────
//
// Tag `v0.34.18` = `6a971bc6190155bb3204bcf7fdac9389916c31a4`, GitHub "Latest"
// since 2026-12-15. ⚠ THE TAG MOVED AGAIN, SO THE SHA IS THE PIN: upstream
// first published `v0.34.18` at `12d49e6a` (a prerelease, 2026-11-29) and
// moved it to 6a971bc6 when it made the release final ("swapnet: set the
// embedded Python prefix on macOS"). Upstream `main` contains it. Not 0.34.19:
// on 2026-12-20 that is a branch under review (btxchain/btx#1492).
//
// Read at the SHA against v0.34.16 (615 commits), 2026-12-19:
//
// * One consensus change, a relaxation: 32fe4143 applies the unshield-velocity
//   cap only to blocks that carry a shielded bundle, so a sync from genesis no
//   longer stops at 126,979 (#272). A node past that range does not reorg, and
//   a 0.34.16 node at the tip does not fork from this one. No height, no
//   checkpoint, no assumeutxo base (newest still 228000, so snapshot_spec()
//   stays on 219000), PROTOCOL_VERSION 800002, nMLDSADisableHeight INT32_MAX
//   on every network (so `getblockchaininfo.pq_signing` carries no
//   `mldsa_disable_height`). No chainstate, block-index or wallet format bump.
// * `-swapnet` now DEFAULTS TO 1 and a SwapNet start that fails is an init
//   error. node.rs keeps passing `-swapnet=0` unless the owner switched
//   SwapNet on. New SwapNet options: -swapnetmode, -swapnetdirectory,
//   -swapneturl, -swapnetendpoint, -swapnetprivate*. `-autoupdate` is
//   unchanged (still 1 on mainnet), so the launch keeps `-autoupdate=0`.
// * Newly fatal: `-acceptstalefeeestimates` off regtest. The app never passes it.
// * Trusted mirror: attestation requests for a block still validating are no
//   longer refusal strikes, the per-netgroup budget no longer bans an honest
//   attestor, and a block index with HAVE_DATA but no file position no longer
//   aborts a trusted-mode restart. Upstream asks to move the SIGNER FIRST and
//   to clear stale incident bans on each mirror by hand (`listbanned`,
//   doc/attestation-refusal-recovery.md).
// * The SwapNet worker's Python modules moved: upstream tests cryptography
//   51.0.1 with cffi 2.1.1 (contrib/swapnet/requirements-tested-runtime.txt),
//   and the three engine builds pin the same.
// * Not fixed: btxchain/btx#280, so btx_core::twin_freeze stays.
//
// Both guards pass on the SHA (check-engine-tag.sh, check-engine-fleet-ready.sh).
//
// THE INSTALL KEY IS `v0.34.18`, bare, equal to what btxd reports. No release
// ever used it, so every install re-provisions on update and fetches the
// engine once.
pub const NODE_RELEASE_TAG: &str = "v0.34.18";

/// The exact upstream commit NODE_RELEASE_TAG names: the commit upstream's
/// tag `v0.34.18` pointed at on 2026-12-20, AFTER upstream moved that tag once
/// (from `12d49e6a`). Kept set although the key is itself an upstream tag, so
/// the guards, `engine_pin_ref` and the engine build workflows check out a SHA
/// that cannot move under us, and the CI artifacts are named for the commit
/// (`btxd-<os>-<sha>`), which is what the installer workflows' identity checks
/// compare. A re-tag does not move this by itself, as 0.34.16 showed; re-run
/// both guards on the new commit and choose a new key.
pub const NODE_RELEASE_COMMIT: &str = "6a971bc6190155bb3204bcf7fdac9389916c31a4";

/// The pinned assumeutxo snapshot this app bootstraps from: height 219000,
/// [`btx_core::snapshot::v0_34_9_spec`], pinned from upstream's manifest and
/// downloaded from our byte-identical mirror on EasyBTX-releases, because
/// upstream publishes the file only on a pre-release. It moves WITH
/// NODE_RELEASE_TAG, because the base must be one the pinned engine compiles
/// in; `the_snapshot_pin_is_the_newest_base_the_pinned_engine_carries` holds the
/// two together. Upstream has regenerated assets in place before (v0.32.11's),
/// so the SHA gate is what catches a file that is no longer the pinned one.
pub fn snapshot_spec() -> SnapshotSpec {
    btx_core::snapshot::v0_34_9_spec()
}

/// The backend btxd is launched with, and since 2026-09-15 the input to the
/// launch-mode split in `node::build_node_command`: Metal on Apple Silicon,
/// Cuda where the NVIDIA driver library is present, Cpu where it is not. The
/// node app never mines, so the env this becomes steers nothing; the MODE it
/// selects is what matters, and `btx_core::backend::node_host_backend` says
/// what each answer means and does not mean.
///
/// ⚠ "btxd falls back to CPU safely if Metal is unavailable" USED to be true and
/// is not true after the MatMul v4.7 fork (mainnet block 185,000). Under the
/// default `strict-device` RC execution policy a CPU fallback is exactly what
/// btxd refuses: the GEMM backend is zeroed and the node stalls instead of
/// validating. `node::rc_execution_mode` hands every non-Metal host
/// `strict-device` — NOT `auto-fallback`, which a 16-hour field run showed
/// pegging a core, deadlocking `btx-cli stop`, and bricking a datadir on the
/// forced kill. The UI reports btxd's OWN policy rather than assuming this
/// function's choice succeeded.
fn node_backend() -> Backend {
    btx_core::backend::node_host_backend()
}

/// This machine's backend as the setup screen sees it, asked of the host once
/// per app run. `node_host_backend` reads the loader cache on a PC and logs its
/// answer, which is too much for a status poll every 1.5 s, and the hardware
/// does not change while the app is open.
fn setup_backend() -> Backend {
    static BACKEND: std::sync::OnceLock<Backend> = std::sync::OnceLock::new();
    *BACKEND.get_or_init(node_backend)
}

/// Whether this machine may check blocks itself (`Backend::may_check_blocks`):
/// whether the setup screen lets the owner pick Full check.
fn full_check_possible() -> bool {
    setup_backend().may_check_blocks()
}

/// Whether the setup screen selects Full check first
/// (`Backend::full_check_first`): on an NVIDIA machine, not on a Mac, where
/// Quick start comes first (the owner's decision of 2026-09-29).
fn full_check_first() -> bool {
    setup_backend().full_check_first()
}

/// The Settings line for one attempt to offer the public signing key.
///
/// Every outcome gets a sentence a person can act on, including the ones that
/// are not failures: 429 means the directory already has a recent offer from
/// this node, which is exactly what a node checking in every fifteen minutes
/// should expect after a restart, and reporting it as an error would send
/// people hunting a problem that does not exist.
pub(crate) fn offer_status(
    outcome: &btx_core::checkin::CheckinOutcome,
    at: &str,
) -> SignerOfferStatus {
    use btx_core::checkin::CheckinOutcome as O;
    let (delivered, detail) = match outcome {
        O::Accepted => (
            true,
            "Your public key is with easybtx.com, where mirror operators pick \
             up keys to trust. Pinning it is their decision, and it is not \
             automatic."
                .to_string(),
        ),
        O::TooSoon => (
            true,
            "easybtx.com already has a recent copy of your key.".to_string(),
        ),
        O::Unavailable => (
            false,
            "easybtx.com could not take the key just now. Your node keeps \
             signing; it will try again."
                .to_string(),
        ),
        O::Rejected { status, .. } => (
            false,
            format!(
                "easybtx.com refused the key ({status}). Your node keeps signing. \
                 This is a bug in this app rather than something you can fix; \
                 the log has the detail."
            ),
        ),
    };
    SignerOfferStatus {
        delivered,
        at: at.to_string(),
        detail,
    }
}

/// The Settings line for one check-in sent because the operator chose to be
/// counted in the network stats: the same outcomes as [`offer_status`], about
/// numbers instead of a key.
pub(crate) fn share_status(
    outcome: &btx_core::checkin::CheckinOutcome,
    at: &str,
) -> SignerOfferStatus {
    use btx_core::checkin::CheckinOutcome as O;
    let (delivered, detail) = match outcome {
        O::Accepted => (
            true,
            "Your node's numbers reached easybtx.com and count toward the network's totals."
                .to_string(),
        ),
        O::TooSoon => (
            true,
            "easybtx.com already has your node's numbers from a few minutes ago.".to_string(),
        ),
        O::Unavailable => (
            false,
            "easybtx.com could not take your node's numbers just now. It will try again."
                .to_string(),
        ),
        O::Rejected { status, .. } => (
            false,
            format!(
                "easybtx.com refused your node's numbers ({status}). This is a bug in this app \
                 rather than something you can fix; the log has the detail."
            ),
        ),
    };
    SignerOfferStatus {
        delivered,
        at: at.to_string(),
        detail,
    }
}

/// A btxd path that carries this build's engine tag and nothing else, for the
/// rules that read only the tag (`btx_core::node::host_follows_signatures` and
/// the degraded-start gate behind it) before the real install path is resolved.
/// The same shape node.rs's own tests use.
pub fn nominal_btxd_path() -> PathBuf {
    PathBuf::from(format!("/nominal/btx/{NODE_RELEASE_TAG}/bin/btxd"))
}

/// Wait budget for a freshly-spawned node's RPC: 360 × 500 ms = 3 min covers a
/// cold start / slow disk; a node that is ALIVE but warming (RPC_IN_WARMUP)
/// keeps the wait going inside wait_for_node_rpc_watching's poll loop, and a
/// healthy node proceeds in 1–3 s. A child that exits ends the wait at the
/// next poll (since 0.7.1), so this budget is only ever spent on a live one.
const RPC_WAIT_POLLS: u32 = 360;
const RPC_WAIT_POLL_MS: u64 = 500;
/// Warmup budget: a node answering RPC_IN_WARMUP is ALIVE (an unclean
/// shutdown's shielded-state rebuild runs ~8+ min; slow disks and a large
/// chain much longer). 8 HOURS: the 45-min ceiling proved too small in the
/// field — a healthy "Verifying blocks…" rebuild timed into a red error card
/// that reads as broken. The warmup watcher (spawned alongside the wait)
/// surfaces the calm Warming phase the whole time, so the long budget never
/// leaves the user staring at a silent "Starting".
const RPC_WAIT_WARMUP_POLLS: u32 = 57_600; // × 500 ms = 8 h

/// SIGTERM-to-kill grace for a btxd that never opened its RPC in the whole
/// wait. Short on purpose: before RPC there is no chainstate loaded to flush
/// (it loads after the cookie, init.cpp:3414 at v0.34.12), and a process that
/// ignored three minutes of polling is not about to finish in the next ten
/// seconds. See `NodeController::stop_without_rpc`.
const NO_RPC_STOP_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// Extra no-answer polls for a launch still inside the engine's GPU check
/// when the ordinary budget runs out (Task A review M3): 840 × 500 ms = 7
/// min, so ten minutes in all before the node is stopped or moved to
/// following signatures.
///
/// The step (`InitializeMatMulRCReadinessPostDaemon`, init.cpp:2928 at
/// v0.34.12) runs before RPC and has no timeout. On a Mac its canary runs one
/// full production episode, measured at 102, 172 and 218 s on an M2 Pro, and
/// self-qualification runs a medium episode on the CPU and the device on top.
/// So three minutes is not "stuck" there, and Task A's stop at three minutes
/// would have killed a slow but healthy start every time. Ten minutes is the
/// same bound validation.ts gives its "Checking…" copy, comfortably past
/// twice the slowest measurement, and still bounded: a card that never
/// answers ends in the GPU fallback, not an endless "Starting".
const GPU_CHECK_EXTRA_POLLS: u32 = 840;

/// What the window says during that extension. `word` is
/// `btx_core::node::graphics_word`: chip on a Mac, card elsewhere.
fn gpu_check_warming(word: &str) -> String {
    format!(
        "Your node is checking this machine's {word} before it opens. On some machines this \
         takes several minutes."
    )
}

/// Whether the launch loop gives this launch [`GPU_CHECK_EXTRA_POLLS`]: it
/// runs the GPU check (`btx_core::node::launch_runs_gpu_check`, final review
/// M6), its wait ran out without an answer, the node is still in the slot,
/// and its own part of debug.log stops inside the GPU check. Pure, pinned by
/// a test.
fn extends_for_gpu_check(
    gpu_check_launch: bool,
    wait: &RpcWait,
    slot_empty: bool,
    stage: btx_core::node::PreRpcStage,
) -> bool {
    gpu_check_launch
        && !slot_empty
        && matches!(wait, RpcWait::TimedOut { warming: false, .. })
        && stage == btx_core::node::PreRpcStage::GpuCheck
}

/// What the launch loop does once a watched RPC wait ends.
#[derive(Debug, PartialEq, Eq)]
enum AfterRpcWait {
    /// The node answered: the start succeeded.
    Ready,
    /// A stop or a quit took the node out of the slot while it was starting.
    /// Nothing to retry and nothing to stop.
    StoppedMeanwhile,
    /// The child exited: read its log and take the next attempt, exactly as
    /// for an exit inside the launch watch.
    Exited,
    /// The child is still alive at the end of the budget. It is stopped
    /// before the error is returned; `graceful` when its RPC is up (it
    /// answered warmup), so `btx-cli stop` can reach it.
    StopAlive { graceful: bool },
}

/// Pure so the launch loop's choice is pinned by a test. `slot_empty` is
/// whether `state.node` was emptied under the wait, which only a stop or a
/// quit does.
fn after_rpc_wait(wait: &RpcWait, slot_empty: bool) -> AfterRpcWait {
    match wait {
        RpcWait::Ready(_) => AfterRpcWait::Ready,
        _ if slot_empty => AfterRpcWait::StoppedMeanwhile,
        RpcWait::Exited { .. } => AfterRpcWait::Exited,
        RpcWait::TimedOut { warming, .. } => AfterRpcWait::StopAlive { graceful: *warming },
    }
}

/// The error for a start whose btxd was alive but never became ready, after
/// the app stopped it. `doing` is the last line this launch wrote to
/// debug.log; `None` when it wrote nothing, which is expected for a btxd
/// stuck before `StartLogging` (init.cpp:2924 at v0.34.12, every line before
/// it is held in memory).
///
/// `stopped` is how the no-RPC stop ended (`None`: the graceful stop, for a
/// node whose RPC was up). One that outlived the kill is not called stopped:
/// the app could not end it, and only a restart of the computer does
/// (Task A review I2).
fn rpc_timeout_error(
    last: &str,
    doing: Option<&str>,
    stopped: Option<btx_core::node::NoRpcStop>,
    datadir: &Path,
) -> String {
    let stop = if stopped == Some(btx_core::node::NoRpcStop::StillRunning) {
        "The app could not stop it, and restarting the computer clears it"
    } else {
        "The app stopped it"
    };
    let doing = match doing {
        Some(line) => format!("{stop}; its last log line was \"{line}\"."),
        None => format!("{stop}; the engine had not written anything to its log yet."),
    };
    // `last` may already end a sentence: btxd's warmup text ends in "…".
    let stop_mark = if last.ends_with(['.', '…', '!', '?']) {
        ""
    } else {
        "."
    };
    format!(
        "the node didn't become ready: {last}{stop_mark} {doing} See easybtx-node.log in {} for \
         details.",
        datadir.display()
    )
}

/// When a launch's btxd exited, for the log line: inside the launch watch,
/// during the RPC wait before it ever answered, or after it had answered
/// warmup, so with its RPC up (Task A review M6).
fn exit_when(after_watch: bool, warming: bool) -> String {
    match (after_watch, warming) {
        (false, _) => format!("within {}s of spawning", LAUNCH_SURVIVAL_WATCH.as_secs()),
        (true, false) => "before its RPC came up".to_string(),
        (true, true) => "while it was warming up".to_string(),
    }
}

/// The RPC wait's "is the child gone?" probe over the node slot: an empty
/// slot (a stop or a quit took it) or a child that exited is gone.
///
/// `try_lock`, not `lock().await`: the probe is a plain closure asked once
/// per poll. A slot held elsewhere at that instant (the warmup watcher looks
/// at it every 2 s) reads as "still there", the safe direction, and the next
/// poll looks again.
fn slot_child_gone(slot: &tokio::sync::Mutex<Option<NodeController>>) -> bool {
    match slot.try_lock() {
        Ok(mut guard) => guard
            .as_mut()
            .is_none_or(|c| c.child_has_exited() == Some(true)),
        Err(_) => false,
    }
}

/// How the spawned engine ended, when it ended badly: by a signal, or with a
/// code other than 0. `None` while it runs, after a clean exit (a stop asked
/// for from outside the app, `btx-cli stop`, ends with 0), and while the slot
/// is held.
fn slot_child_crashed(slot: &tokio::sync::Mutex<Option<NodeController>>) -> Option<String> {
    let mut guard = slot.try_lock().ok()?;
    let status = guard.as_mut()?.exit_status()?;
    (!status.success()).then(|| btx_core::node::describe_exit(status))
}

/// Hold the spawned engine at normal priority for a step that must not be
/// slowed by the background policy (`NodeController::hold_normal_priority`),
/// with one log line. No child, no hold.
async fn hold_engine_normal(slot: &tokio::sync::Mutex<Option<NodeController>>, why: &str) {
    if let Some(c) = slot.lock().await.as_mut() {
        if c.child_pid().is_none() {
            return;
        }
        match c.hold_normal_priority() {
            Ok(()) => eprintln!("[node-app] btxd runs at normal priority while {why}"),
            Err(e) => eprintln!("[node-app] could not lift btxd's priority while {why}: {e}"),
        }
    }
}

/// End such a hold: back to the spawn policy, which the status refresher
/// re-decides from the chain within 30 s. A no-op without a hold.
async fn release_engine_hold(slot: &tokio::sync::Mutex<Option<NodeController>>) {
    if let Some(c) = slot.lock().await.as_mut() {
        if c.priority_held() {
            if let Err(e) = c.release_priority_hold() {
                eprintln!("[node-app] could not put btxd back under its policy: {e}");
            }
        }
    }
}

/// What [`retune_spawned_engine`] found in the node slot.
#[derive(Debug, PartialEq, Eq)]
enum SpawnedRetune {
    /// A child this app spawned: its policy was re-decided (or left alone
    /// under a hold).
    Handled,
    /// No child: nothing spawned, or a node this app adopted instead.
    NoChild,
    /// The slot was held elsewhere at that instant; looked at again 30 s later.
    Busy,
}

/// Re-decide the scheduling policy of the btxd this app spawned from how far
/// behind it is (`btx_core::engine_priority`): the background policy at the
/// tip, normal priority while far behind, so a long catch-up is not confined
/// to the efficiency cores. One log line when it changes.
///
/// The controller remembers what was last set on its child. A hold (the
/// GPU-check extension, a snapshot load) is left alone. The slot stays
/// locked across the `setpriority` call, so the child cannot be reaped and
/// its pid reused in between. `try_lock`, as in [`slot_child_gone`].
fn retune_spawned_engine(
    slot: &tokio::sync::Mutex<Option<NodeController>>,
    blocks_behind: u64,
) -> SpawnedRetune {
    use btx_core::engine_priority::engine_priority_for;
    let Ok(mut guard) = slot.try_lock() else {
        return SpawnedRetune::Busy;
    };
    let Some(c) = guard.as_mut().filter(|c| c.child_pid().is_some()) else {
        return SpawnedRetune::NoChild;
    };
    if c.priority_held() {
        return SpawnedRetune::Handled;
    }
    let current = c.engine_priority();
    let wanted = engine_priority_for(std::env::consts::OS, Some(blocks_behind), current);
    if wanted != current {
        let pid = c.child_pid().unwrap_or_default();
        match c.set_engine_priority(wanted) {
            Ok(()) => eprintln!(
                "[node-app] btxd (pid {pid}) is {blocks_behind} blocks behind; it now runs at {}",
                wanted.describe()
            ),
            Err(e) => eprintln!("[node-app] could not change btxd's (pid {pid}) priority: {e}"),
        }
    }
    SpawnedRetune::Handled
}

/// The same for a btxd this app ADOPTED (`AttachedTo::OurOrphan`: the node a
/// previous instance left running across a self-update). `pid` is its
/// verified pidfile pid (`btx_core::node::verified_btxd_pidfile_pid`), or
/// `None` when there is none. `policy` is what this refresher last set on it,
/// per pid; a pid it has not set yet gets the chosen policy APPLIED, not
/// assumed, because the previous app may have left it either way.
fn retune_adopted_engine(
    pid: Option<u32>,
    policy: &mut Option<(u32, btx_core::engine_priority::EnginePriority)>,
    blocks_behind: u64,
) {
    use btx_core::engine_priority::retune_engine_priority;
    let Some(pid) = pid else {
        *policy = None;
        return;
    };
    let known = policy.filter(|(seen, _)| *seen == pid).map(|(_, p)| p);
    match retune_engine_priority(pid, blocks_behind, known) {
        Ok(now) => {
            if known != Some(now) {
                eprintln!(
                    "[node-app] adopted btxd (pid {pid}) is {blocks_behind} blocks behind; it now \
                     runs at {}",
                    now.describe()
                );
            }
            *policy = Some((pid, now));
        }
        Err(e) => {
            eprintln!("[node-app] could not change the adopted btxd's (pid {pid}) priority: {e}");
            // Unknown again, so the next look applies rather than assumes.
            *policy = None;
        }
    }
}

/// What the launch loop does after it stopped a btxd that never opened its
/// RPC (0.7.1).
#[derive(Debug, PartialEq, Eq)]
enum AfterNoRpcTimeout {
    /// Report the timeout ([`rpc_timeout_error`]), no retry.
    Fail,
    /// The start was stuck in the engine's GPU check: record it, take the
    /// key line out, and take the next attempt, which is a mirror.
    RetryAsMirror,
    /// Stuck in the GPU check, and the btxd outlived even the kill, so it
    /// still holds the datadir lock: record it, spawn nothing, and ask for a
    /// restart of the computer ([`GPU_HOLDS_NODE_ERROR`]).
    RestartComputer,
}

/// Pure so the choice is pinned by a test. `stuck_in_gpu` is
/// `btx_core::node::stuck_in_gpu_check` for this launch; `stopped` is how
/// `stop_without_rpc_outcome` ended, `None` when the node answered warmup and
/// got the graceful stop instead (its RPC was up, so it was not stuck before
/// it). `operator_word` is `EASYBTX_NODE_TRUSTED_MIRROR`: at `=0` the record
/// would not make the next launch a mirror, so a retry would hang the same
/// way.
fn after_no_rpc_timeout(
    stuck_in_gpu: bool,
    stopped: Option<btx_core::node::NoRpcStop>,
    operator_word: Option<bool>,
) -> AfterNoRpcTimeout {
    use btx_core::node::NoRpcStop;
    if !stuck_in_gpu || operator_word == Some(false) {
        return AfterNoRpcTimeout::Fail;
    }
    match stopped {
        Some(NoRpcStop::StillRunning) => AfterNoRpcTimeout::RestartComputer,
        Some(NoRpcStop::OnSigterm | NoRpcStop::Killed) => AfterNoRpcTimeout::RetryAsMirror,
        None => AfterNoRpcTimeout::Fail,
    }
}

/// Did a stop arrive since the launch loop began? `stop_node_inner` moves
/// `refresher_gen` first thing, and nothing else moves it during a start
/// (the status refresher's own move comes only after the spawn returns). A
/// retry the loop would take after stopping a btxd itself checks this, or a
/// Stop pressed during that stop, which waited for the slot and found it
/// empty, would be followed by a fresh mirror nobody asked for (final review
/// M1).
fn stopped_since(gen_at_start: u64, gen_now: u64) -> bool {
    gen_now != gen_at_start
}

/// Is there an attempt left in the launch loop for the mirror that follows a
/// GPU hang? Not on the last one (final review M9).
fn mirror_attempt_left(attempt: u32) -> bool {
    attempt < LAUNCH_ATTEMPTS
}

/// The error for a GPU hang on the last attempt: the record is written, so
/// the next Start follows signatures; "kept exiting right after launch"
/// would say something that did not happen.
fn gpu_hung_on_last_attempt(word: &str) -> String {
    format!(
        "this machine's {word} did not finish the node engine's start-up check, so the node \
         now follows signatures; press Start to start it that way."
    )
}

/// The pid of a btxd this app run left held by the graphics driver
/// ([`AfterNoRpcTimeout::RestartComputer`]), 0 for none. In memory on
/// purpose: a restart of the computer, the only thing that frees it, also
/// ends this app run.
static GPU_HELD_PID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Is the process holding this datadir the btxd the graphics driver still
/// holds? Then a Start without a reboot says the restart error again,
/// rather than blaming "another easyBTX app" after half a minute of
/// rechecks (final review M8). Pure, pinned by a test.
fn holder_is_gpu_held(record: bool, holder: DatadirHolder, held_pid: Option<u32>) -> bool {
    let pid = match holder {
        DatadirHolder::ManagedBtxd { pid } | DatadirHolder::OrphanedBtxd { pid } => pid,
        DatadirHolder::Free | DatadirHolder::Unidentifiable { .. } => return false,
    };
    record && held_pid == Some(pid)
}

/// How long a btxd that outlived the kill is watched before the app asks for
/// a restart of the computer (final review I1). A wedged NVIDIA card can hold
/// a killed process well past the kill's own 5 s while the driver tears down
/// its context; a minute covers that without leaving the person waiting on
/// a process that will never go.
const DRIVER_RELEASE_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// What the window says during that minute (`word` as for
/// [`gpu_check_warming`]).
fn driver_release_warming(word: &str) -> String {
    format!(
        "The {word} is slow to let go of the stopped node. Waiting up to a minute before \
         starting it again."
    )
}

/// After a start stuck in the GPU check whose btxd outlived the kill: gone
/// by the end of [`DRIVER_RELEASE_WAIT`] is the mirror attempt, still there
/// is the restart. Pure, pinned by a test.
fn after_driver_wait(alive_after_kill: bool, alive_after_wait: bool) -> AfterNoRpcTimeout {
    if alive_after_kill && alive_after_wait {
        AfterNoRpcTimeout::RestartComputer
    } else {
        AfterNoRpcTimeout::RetryAsMirror
    }
}

/// The error for [`AfterNoRpcTimeout::RestartComputer`]. One sentence, on
/// purpose: nothing in the app can free a process the graphics driver holds,
/// and the next start after a restart follows signatures by itself. `word`
/// as for [`gpu_check_warming`].
fn gpu_holds_node_error(word: &str) -> String {
    format!(
        "the {word} stopped answering and is holding the node, so restart the computer, then \
         press Start."
    )
}

/// Record or withdraw the owner's choice to follow signatures, as Settings
/// sends it. Withdrawing it ("check blocks") also clears the record of a
/// start that hung in the GPU check (`btx_core::node::gpu_start_hung`): that
/// is the owner asking the card to try again, and it must take one click.
fn apply_follow_signatures_choice(datadir: &Path, on: bool) -> std::io::Result<()> {
    if !on {
        btx_core::node::clear_gpu_start_hung(datadir);
    }
    btx_core::node::set_follows_signatures_by_choice(datadir, on)
}

/// Post-stop wait for an unmanaged btxd to actually free the datadir lock
/// before we spawn (force-kill fallback only after this): btxd's flush after
/// `stop` ran 90–120 s on the dev M2 Pro at height ~185k, so this is the
/// controller's own 90 s stop grace plus slow-disk headroom. Bounded so a
/// truly wedged holder can't hang an upgrade start forever.
const UNMANAGED_STOP_GRACE: std::time::Duration = std::time::Duration::from_secs(180);
/// A btxd that loses the datadir-lock race prints "Cannot obtain a lock on
/// directory…" and exits in well under a second; a child alive this long owns
/// the lock and deserves the full RPC wait.
const LAUNCH_SURVIVAL_WATCH: std::time::Duration = std::time::Duration::from_secs(5);
/// Spawn attempts before giving up. The 2026-08-12 0.6.1→0.6.2 self-update
/// failure ended with NO node running precisely because the old flow had zero
/// retries after a lost lock race.
const LAUNCH_ATTEMPTS: u32 = 3;
/// How many times a launch looks again at a holder it must not disturb before
/// it stops waiting and decides. Six looks, five seconds apart, is about half a
/// minute: long enough for another app's btxd to finish binding RPC after its
/// own start (the legitimate reason for this wait), short enough that a person
/// watching "Starting" does not conclude the app is wedged. Zero would be the
/// old behaviour — refuse on the first look — which is the bug.
const HOLDER_RECHECKS: u32 = 6;
const HOLDER_RECHECK_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
/// Flush budget when stopping a node we ATTACHED to rather than spawned. Must
/// match the managed path's grace: after a self-update relaunch the app is
/// always attached (it adopted the orphan), so this is the budget most quits
/// actually use.
const ATTACHED_STOP_GRACE: std::time::Duration =
    std::time::Duration::from_secs(btx_core::node::SHUTDOWN_GRACE_SECS);
/// Backstop on the whole graceful quit: a wedged btxd must never turn "quit"
/// back into a force-quit. Strictly larger than the stop grace, so a healthy
/// flush finishes while the app still waits. A flush that runs longer is no
/// longer killed when the backstop abandons the wait: the stop leaves btxd to
/// finish on its own (`NodeController::stop`), and the next start recognises
/// the orphan, as it always has after a Windows self-update.
const QUIT_GRACE: std::time::Duration = std::time::Duration::from_secs(95);

/// Single writer for the phase: also mirrors it onto the tray, so tray text
/// can never go stale (reflecting at call sites proved easy to forget — the
/// setup pipeline's Downloading/Preparing phases never reached the tray).
pub(crate) async fn set_phase(app: &AppHandle, state: &AppState, phase: NodePhase) {
    *state.phase.lock().await = phase.clone();
    crate::tray::reflect_phase(app, &phase);
}

/// One quick probe: does a node already answer RPC against this datadir?
/// (Shared-datadir reality: a previous run of this app, or any btxd someone
/// started by hand, may already be serving — attaching beats churning it.)
pub(crate) async fn rpc_already_answering(datadir: &Path) -> Option<RpcClient> {
    let cookie = datadir.join(".cookie");
    let client = RpcClient::from_cookie(&rpc_url(datadir), &cookie).ok()?;
    get_blockchain_info(&client).await.ok()?;
    Some(client)
}

/// How `start_node_inner` must reconcile with whatever btxd may already hold
/// the shared datadir, BEFORE it launches from the tag it resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PreLaunchPlan {
    /// A node is serving RPC with the binaries we'd launch (or a live app
    /// owns it): use it as-is.
    Attach,
    /// A node is serving RPC, but THIS start just provisioned new binaries
    /// under it (tag migration): stop it gracefully, wait for the datadir
    /// lock, then spawn from the new tag.
    RestartForUpgrade,
    /// No RPC answer, but an ORPHANED btxd still holds the datadir (mid-
    /// shutdown flush, or busy past the probe timeout): stop/wait it out,
    /// then spawn — never race its `.lock`.
    ClearStaleHolder,
    /// No RPC answer and the holder is PROVEN to be a btxd belonging to a live
    /// parent app (the miner's solo node, or another instance of this app),
    /// and it stayed that way across the whole recheck budget: hands off —
    /// error out honestly instead of stopping it or racing its lock.
    ManagedElsewhereNoRpc,
    /// No RPC answer and a holder we must not disturb — but not one we have
    /// watched long enough to be sure of. Wait `HOLDER_RECHECK_WAIT` and
    /// evaluate the whole picture again.
    RecheckHolder,
    /// The recheck budget is spent and `btxd.pid` still names a live process we
    /// could not identify: launch anyway. See `pre_launch_plan` for why this
    /// beats standing down.
    AdoptUnprovenHolder,
    /// Nothing holds the datadir: plain spawn.
    SpawnFresh,
}

/// The tag-migration + attach decision, pure and regression-tested.
///
/// THE 2026-08-12 REGRESSION (0.6.1 → 0.6.2 self-update, dev M2 Pro): after
/// the updater relaunched the app, the tag migration provisioned the new
/// btxd, and the old btxd — still healthy, orphaned by the relaunch as
/// designed — held `~/.easybtx`. The old code attached whenever RPC answered
/// (running pre-upgrade binaries forever), and when the probe missed (the old
/// node was busy validating post-fork blocks past the RPC timeout, or already
/// mid-shutdown) it spawned straight into the held lock: the new btxd died
/// ("Cannot obtain a lock…"), the old one was stopped by `stop_stale`'s
/// side-effect, and NOTHING was left running until a manual restart.
///
/// THE 2026-09-04 STAND-DOWN (Linux signer rig). The holder used to be a pair
/// of booleans derived from `kill(pid, 0)` on `<datadir>/btxd.pid`. After a
/// restart that file still read 717 from a btxd that had died without cleaning
/// up, the OS had recycled 717 onto an unrelated process, and so a start with
/// no btxd on the machine at all — nothing listening on 19334 — planned
/// `ManagedElsewhereNoRpc`, returned an error naming an app that was not
/// running, and did it again on every subsequent start. Two things were wrong,
/// and both are fixed here:
///
///   * The holder was COUNTED, not identified. `btx_core::node::datadir_holder`
///     now requires the pid to be a live process actually named btxd, the same
///     standard `stop_stale` and the force-kill path already applied before
///     they signal anything. A recycled pid classifies as `Free` and we launch.
///   * The refusal was PERMANENT. `ManagedElsewhereNoRpc` disarms the launch
///     record and returns `Err`, so nothing retried; the app's own message
///     ("give it a moment") described a wait it never performed. A holder we
///     must not disturb now buys a bounded wait — `RecheckHolder`, at most
///     `HOLDER_RECHECKS` looks — and the decision is taken again each time,
///     because "another app's node is still warming up" is a state that ends.
///
/// WHAT HAPPENS WHEN THE BUDGET RUNS OUT depends on what we could prove, and
/// this is the deliberate part:
///
///   * A PROVEN live app's btxd keeps the hands-off refusal. That is not a
///     failure to recover: bouncing the miner's solo node would fight its own
///     recovery supervisor, and the message is now true when it prints, so the
///     user has something they can act on.
///   * An UNIDENTIFIABLE holder (`ps`/`tasklist` could not name a live pid) is
///     adopted instead — `AdoptUnprovenHolder`, which spawns. We refuse to keep
///     a home node off the network on the strength of a number we could not
///     even attach a name to. The downside is bounded and self-announcing: if
///     some real btxd does hold the lock, our spawn loses the race, says so,
///     and `spawn_node_with_lock_retry` retries. Never starting is the only
///     failure with no way out. Note what this does NOT do: no process is ever
///     stopped, signalled or killed on the strength of an unproven holder.
///
/// Inputs:
///   - `rpc_answering`: a node answered `getblockchaininfo` on this datadir.
///   - `upgraded_this_start`: THIS call provisioned new-tag binaries (the
///     persisted tag moved to `NODE_RELEASE_TAG`); a serving node therefore
///     runs the OLD binaries and must be restarted to pick the upgrade up.
///   - `holder`: what actually holds the datadir, identified — see
///     [`DatadirHolder`]. An unidentifiable holder counts as hands-off for the
///     upgrade-restart question too, which is a small deliberate change: we no
///     longer bounce a serving node on behalf of an upgrade when we cannot name
///     the process holding its pidfile. The upgrade lands on its next restart.
///   - `rechecks_exhausted`: the caller has already spent its `RecheckHolder`
///     budget on this start, so this decision is final.
pub(crate) fn pre_launch_plan(
    rpc_answering: bool,
    upgraded_this_start: bool,
    holder: DatadirHolder,
    rechecks_exhausted: bool,
) -> PreLaunchPlan {
    // A holder we must not disturb: a btxd another live app supervises, or one
    // we could not identify at all.
    let hands_off = matches!(
        holder,
        DatadirHolder::ManagedBtxd { .. } | DatadirHolder::Unidentifiable { .. }
    );
    if rpc_answering {
        if upgraded_this_start && !hands_off {
            PreLaunchPlan::RestartForUpgrade
        } else {
            PreLaunchPlan::Attach
        }
    } else {
        match holder {
            DatadirHolder::Free => PreLaunchPlan::SpawnFresh,
            DatadirHolder::OrphanedBtxd { .. } => PreLaunchPlan::ClearStaleHolder,
            _ if !rechecks_exhausted => PreLaunchPlan::RecheckHolder,
            DatadirHolder::ManagedBtxd { .. } => PreLaunchPlan::ManagedElsewhereNoRpc,
            DatadirHolder::Unidentifiable { .. } => PreLaunchPlan::AdoptUnprovenHolder,
        }
    }
}

/// What a start says when another start holds `AppState::start_in_flight`.
pub(crate) const ALREADY_STARTING: &str = "the node is already starting, give it a moment";

/// Spawn (or attach to) the node and bring the app to a running state:
/// RPC client armed, snapshot-load guaranteed in the background, keep-awake
/// held, and the status refresher loop driving the phase.
/// What a start does when this release's engine could not be provisioned over
/// the one already installed under `installed`. It used to launch `installed`
/// whatever it was, which is the failure the upgrade branch exists to prevent:
/// past a flag day the old engine forks off while the screen says Ready. Since
/// mainnet block 244000 that is every engine below 0.34.14, including the
/// 0.34.12 every 0.7.x install holds, so such a start stops here with the
/// reason on screen, and the next Start tries the upgrade again. An installed
/// engine that still follows the rules keeps the old fallback.
fn after_failed_engine_upgrade(installed: &str, err: &str) -> Result<(), String> {
    if btx_core::node::engine_follows_network_rules(installed) {
        return Ok(());
    }
    Err(format!(
        "The node engine could not be updated to {NODE_RELEASE_TAG}: {err}. The engine \
         installed now, {installed}, does not follow the network's rules since block \
         244,000 and could end up on its own chain while looking healthy, so it is not \
         started. Fix the cause above if it names one (often free disk space), then press \
         Start to try the update again."
    ))
}

pub(crate) async fn start_node_inner(app: &AppHandle, state: &AppState) -> Result<(), String> {
    // One start at a time, held through a drop guard so a panic releases it.
    // The double-spawn guard further down keys on a live child in
    // `state.node`, and there is none between a stop and the next spawn,
    // during which `Stopped` is actionable on both surfaces. Two starts in
    // that window race for btxd.pid; the loser lands on ManagedElsewhereNoRpc,
    // disarms the shared launch record, and the winner's healthy btxd gets
    // SIGKILLed at the next stop for want of it.
    if state
        .start_in_flight
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err(ALREADY_STARTING.to_string());
    }
    struct InFlight<'a>(&'a std::sync::atomic::AtomicBool);
    impl Drop for InFlight<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }
    let _in_flight = InFlight(&state.start_in_flight);
    start_node_held(app, state).await
}

/// How many times one start begins again from the top after a rung of the
/// read-block recovery (`crate::read_block_recovery`): one per rung that
/// starts the node again, signatures and then chain data. The third rung
/// rolls back and ends the start, so the record bounds this already; the
/// count is the second fence.
const MAX_LADDER_RESTARTS: u32 = 2;

/// [`start_node_inner`] for a caller that already holds
/// `AppState::start_in_flight`: Fast-forward's driver, which keeps it from
/// the move of the chain data through its own start, so no other start
/// comes between them (review M10).
///
/// A launch that died on the engine's "Failed to read block" fatal takes a
/// rung of the read-block recovery and answers its `STEP_TAKEN`; the start
/// then begins again from the top, so the step's start is an ordinary one
/// (a fresh chain gets the header bootstrap and first load a new install
/// gets), each with its own launch attempts.
pub(crate) async fn start_node_held(app: &AppHandle, state: &AppState) -> Result<(), String> {
    let datadir = node_datadir();
    crate::read_block_recovery::before_start(&datadir).await?;
    let mut passes = StartPasses::default();
    loop {
        match passes.after(start_node_once(app, state).await) {
            AfterPass::Again => {}
            AfterPass::Started => {
                crate::read_block_recovery::after_start(app, state);
                return Ok(());
            }
            AfterPass::Failed {
                error,
                withdraw_hold,
            } => {
                if withdraw_hold {
                    withdraw_swarm_hold(&datadir, &error);
                }
                return Err(error);
            }
        }
    }
}

/// What [`start_node_held`] does after one pass of the start.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AfterPass {
    /// Begin again from the top.
    Again,
    Started,
    /// The start ends with `error`. `withdraw_hold`: this start set the swarm
    /// engine aside and the default engine then did not start either, so the
    /// failure was not the swarm engine's and the hold made for it goes.
    Failed {
        error: String,
        withdraw_hold: bool,
    },
}

/// The passes of one start, counted. Two things begin a start again from the
/// top: a rung of the read-block recovery (`crate::read_block_recovery`,
/// at most [`MAX_LADDER_RESTARTS`]), and a swarm engine that was launched and
/// did not come up ([`SWARM_ENGINE_FELL_BACK`], once: by then the engine is
/// held back, so the next pass is the default engine's, and a second such
/// answer ends the start instead of going round).
///
/// A third: a swarm engine that failed and was repaired on the spot
/// ([`SWARM_ENGINE_REPAIRED`], once: the repair is spent until the swarm
/// engine comes up, so its next failure in this start holds it back).
#[derive(Debug, Default)]
struct StartPasses {
    ladder_restarts: u32,
    fell_back: bool,
    repaired: bool,
}

impl StartPasses {
    fn after(&mut self, result: Result<(), String>) -> AfterPass {
        let error = match result {
            Ok(()) => return AfterPass::Started,
            Err(e) => e,
        };
        if error == crate::read_block_recovery::STEP_TAKEN {
            self.ladder_restarts += 1;
            if self.ladder_restarts <= MAX_LADDER_RESTARTS {
                return AfterPass::Again;
            }
            return AfterPass::Failed {
                error: "the node kept stopping on a known engine error; see setup.log in the \
                        node folder."
                    .to_string(),
                withdraw_hold: self.fell_back,
            };
        }
        if error == SWARM_ENGINE_REPAIRED {
            if !self.repaired {
                self.repaired = true;
                return AfterPass::Again;
            }
            // Not reachable while `SWARM_REPAIR_SPENT` works: said as a
            // sentence rather than going round.
            return AfterPass::Failed {
                error: "the swarm engine was repaired and still did not start; see setup.log in \
                        the node folder."
                    .to_string(),
                withdraw_hold: self.fell_back,
            };
        }
        if error == SWARM_ENGINE_FELL_BACK {
            if !self.fell_back {
                self.fell_back = true;
                return AfterPass::Again;
            }
            // Not reachable while the hold works; said as a sentence, and
            // the hold stays, because the swarm engine is what failed twice.
            return AfterPass::Failed {
                error: "the swarm engine did not start and the node could not be started on \
                        its usual engine either; see setup.log in the node folder."
                    .to_string(),
                withdraw_hold: false,
            };
        }
        AfterPass::Failed {
            error,
            withdraw_hold: self.fell_back,
        }
    }
}

/// One pass of [`start_node_held`].
async fn start_node_once(app: &AppHandle, state: &AppState) -> Result<(), String> {
    let datadir = node_datadir();
    // Before anything reads the chain data or the settings: a Fast-forward
    // run a previous start left is carried on from its record, and one cut
    // off while its chain data moved is put back first. The node is not
    // started while that cannot be done (`crate::fast_forward`).
    crate::fast_forward::before_start(&datadir).await?;
    let settings = NodeAppSettings::load(&datadir);
    let mut tag = settings
        .btx_release_tag
        .clone()
        .unwrap_or_else(|| NODE_RELEASE_TAG.to_string());
    let tag_before = tag.clone();
    let mut upgraded_this_start = false;

    // Node upgrade path for RETURNING users: when an app update ships a newer
    // bundled node package (NODE_RELEASE_TAG moved, e.g. for a network flag
    // day), provision it before launch — otherwise the persisted tag keeps
    // resolving the old binaries forever and the node forks off at the flag
    // height while the UI shows Ready.
    if tag != NODE_RELEASE_TAG {
        let resource_dir = app.path().resource_dir().ok();
        if let Some(pkg) = resolve_bundled_node_pkg(
            resource_dir.as_deref(),
            &[Path::new(env!("CARGO_MANIFEST_DIR"))],
        ) {
            if let Some(install_root) = install_dir(NODE_RELEASE_TAG) {
                // Which conf goes in is a DISK question before it is a profile
                // question. This path rewrites faststart.conf wholesale and used
                // to do so with no free-space check at all, so a keeper who had
                // switched to Full and then took an app update got `prune=0`
                // written here and started backfilling ~124 GiB, silently, into
                // a disk that had held 25. The engine upgrade itself must still
                // land (it is what keeps the node on the right side of a flag
                // day), so when the disk cannot take the posture change the
                // datadir keeps the posture it has, and the change is deferred
                // with a line in setup.log saying so.
                let selected =
                    btx_core::installer::conf_for_profile(&settings.node_profile, NODE_RELEASE_TAG);
                let conf_path = datadir.join("faststart").join("faststart.conf");
                let was_pruned = btx_core::setup::conf_is_pruned(&conf_path);
                let need = btx_core::setup::disk_required_for_conf(
                    datadir.join("blocks").exists(),
                    was_pruned,
                    selected != btx_core::installer::NODE_FASTSTART_CONF,
                );
                let disk_ok = match free_disk_bytes(&datadir) {
                    Some(free) => enough_free_disk(free, need),
                    None => true, // unmeasured never blocks, as in the preflight
                };
                let choice = upgrade_conf_choice(selected, was_pruned, disk_ok);
                if choice != Some(selected) {
                    let gib = 1024 * 1024 * 1024;
                    let msg = format!(
                        "profile change to '{}' deferred: it needs about {} GiB free and this \
                         volume has {} GiB; the node keeps its current prune posture",
                        settings.node_profile,
                        need / gib,
                        free_disk_bytes(&datadir).unwrap_or(0) / gib
                    );
                    eprintln!("[node-app] {msg}");
                    setup_log(&datadir, &msg);
                }
                let dd = datadir.clone();
                let provisioned = match choice {
                    Some(conf) => tauri::async_runtime::spawn_blocking(move || {
                        btx_core::installer::provision_node_package(&pkg, &install_root, &dd, conf)
                    })
                    .await
                    .map_err(|e| format!("upgrade provisioning panicked: {e}"))?,
                    None => Err(btx_core::error::AppError::Config(
                        "this engine cannot keep the datadir pruned and there is not enough \
                         disk to un-prune it; leaving the installed engine alone"
                            .to_string(),
                    )),
                };
                match provisioned {
                    Ok(_) => {
                        eprintln!(
                            "[node-app] provisioned node binaries {tag} → {NODE_RELEASE_TAG}"
                        );
                        // A new engine may ship the ExactReplay golden this Mac
                        // was missing, so re-measure instead of inheriting the
                        // old verdict. Without this a Mac downgraded to a
                        // trusted mirror once would stay one across every
                        // future upgrade, silently declining to be the
                        // independent validator it had become capable of being.
                        btx_core::node::clear_matmul_consensus_refused(&datadir);
                        // Its twin for a card that hung the GPU check: a new
                        // engine may drive the card differently, so it gets
                        // a try.
                        btx_core::node::clear_gpu_start_hung(&datadir);
                        // The persisted tag flips only after the new-tag node
                        // actually RUNS (end of this function). If this start
                        // dies half-way (quit mid-stop, lost lock race), the
                        // next start re-enters this branch instead of treating
                        // a leftover old-binaries node as already upgraded.
                        // Re-entering is cheap: `provision_node_package`
                        // leaves a finished install of this package alone
                        // and only writes the conf. Until 0.8.1 it copied
                        // the whole engine again each time, 700 MB on Linux
                        // since 0.34.16, on every app start for as long as
                        // another app's node kept the tag from moving.
                        // (The 2026-08-12 0.6.1→0.6.2 failure mode; see
                        // `pre_launch_plan`.)
                        upgraded_this_start = true;
                        tag = NODE_RELEASE_TAG.to_string();
                    }
                    Err(e) => {
                        // Non-fatal only while the installed engine still
                        // follows the network's rules; see
                        // `after_failed_engine_upgrade`.
                        eprintln!(
                            "[node-app] node upgrade provisioning failed (installed {tag}): {e}"
                        );
                        setup_log(
                            &datadir,
                            &format!("engine upgrade to {NODE_RELEASE_TAG} failed (installed {tag}): {e}"),
                        );
                        after_failed_engine_upgrade(&tag, &e.to_string())?;
                    }
                }
            }
        }
    }

    // Is the installed engine all there? `returning_launch_paths` below asks
    // only for btxd and btx-cli, and the engine is 776 files on Linux and 191
    // on Windows since it carries a Python runtime. One of them gone (antivirus
    // software taking python314.dll is the usual way) and btxd ends before it
    // prints a line. So the files are compared with the engine's own list:
    // one `stat` each, about a millisecond for the lot on the project's own
    // Linux install, nothing read and nothing hashed.
    //
    // What may be COPIED is narrow, and `btx_core::engine_files` holds the
    // rules: a file that is missing or not the size the list says, only when
    // the app's package is the same build, and only when no node is running
    // from the folder. A relaunch after a self-update adopts the btxd that is
    // already running, so whether one runs is asked first: with a holder, or
    // with RPC answering, the check reports and copies nothing.
    // The engine itself gone: a computer that was set up, and the folder of
    // the engine this app carries has no btxd or btx-cli (deleted by hand, by
    // a cleaner, by antivirus software). The start used to end here on "node
    // binaries not installed yet; run setup first", with no setup to run and
    // a Start button that did the same again. It is installed again now, the
    // way setup installs it, with the window saying so; when that fails, the
    // reason is the error and Start node tries again.
    //
    // Whether a node runs here is asked once, before anything may copy into
    // an engine folder, and both copies below obey it: the file check, and
    // putting back a missing engine. A node that holds the node folder or
    // answers its RPC is the one the start will attach to, and nothing is
    // copied under it (`put_back_pinned_engine`, `engine_check_mode`).
    let holder_free = btx_core::node::datadir_holder(&datadir).await == DatadirHolder::Free;
    let rpc_answering = rpc_already_answering(&datadir).await.is_some();
    let node_running = !holder_free || rpc_answering;
    let owner_asked = owner_asked_this_start();
    let setup_done = settings.setup_complete || settings.btx_release_tag.is_some();
    let mut reinstalled_this_start = false;
    let mut attach_without_cli = false;
    if engine_missing(&datadir, &tag) {
        let pinned_btxd = install_dir(NODE_RELEASE_TAG)
            .map(|root| root.join("bin").join(btx_core::platform::exe_name("btxd")));
        match missing_engine_step(&tag, setup_done) {
            MissingEngine::Reinstall
                if adopt_without_cli(
                    node_running,
                    pinned_btxd.as_deref().is_some_and(Path::is_file),
                ) =>
            {
                // A node runs from the folder and only btx-cli is gone: adopt
                // it as the start always does, and stop it over RPC when it
                // must stop (`stop_unmanaged_node` asks over RPC when btx-cli
                // cannot). Nothing is copied under it; the next start with no
                // node running puts the file back (#249).
                attach_without_cli = true;
                let msg = "btx-cli is missing from the node engine's folder, and a node is \
                           running from it: that node is adopted, and stopped over RPC when it \
                           must stop. Nothing was copied; the next start with no node running \
                           puts the file back";
                eprintln!("[node-app] {msg}");
                setup_log(&datadir, msg);
            }
            MissingEngine::Reinstall => {
                put_back_pinned_engine(
                    app,
                    state,
                    &datadir,
                    &settings.node_profile,
                    node_running,
                    owner_asked,
                )
                .await?;
                reinstalled_this_start = true;
            }
            MissingEngine::NotOurs => return Err(missing_engine_not_ours(&tag)),
            MissingEngine::NotSetUp => {}
        }
    }

    if engine_check_wanted(
        &tag,
        upgraded_this_start || reinstalled_this_start || attach_without_cli,
        settings.btx_release_tag.is_some(),
    ) {
        let mode = engine_check_mode(holder_free, rpc_answering, cfg!(target_os = "macos"));
        heal_installed_engine(app, &datadir, mode).await;
    }

    let paths: FaststartResult = returning_launch_paths(&datadir, &tag)
        .or_else(|| {
            attach_without_cli
                .then(|| paths_without_cli(&datadir))
                .flatten()
        })
        .ok_or_else(|| no_engine_message(setup_done))?;

    // Double-spawn guard: a controller whose child is still alive means a
    // previous start is in flight (e.g. a long warmup). Overwriting it would
    // DROP the old controller and kill_on_drop would SIGKILL the warming btxd
    // mid-rebuild — the exact corruption the graceful paths exist to avoid.
    if let Some(controller) = state.node.lock().await.as_mut() {
        if controller.child_has_exited() == Some(false) {
            return Err(
                "the node is still starting up (this can take a while after an unclean shutdown); give it a moment"
                    .to_string(),
            );
        }
    }

    // Discovery relays used to be dialled as manual (`-addnode`) peers, and an
    // earlier version's conf may still carry those lines. They cannot serve a
    // block. Measured on mainnet 30 September 2026, dialled that way they
    // held a fresh mirror to one block in 3.5 minutes, and the same node
    // gained 561 blocks in the following 5.5 minutes once they were removed:
    // so this build dials them with `-seednode=` instead (`build_node_command`)
    // and cleans up the stale lines here, ahead of the manual set below, so a
    // returning conf converges on the new shape rather than keeping both.
    let removed_relays =
        remove_addnodes_in_conf(&paths.faststart_conf, btx_core::node::BTX_DISCOVERY_PEERS);
    if removed_relays > 0 {
        eprintln!(
            "[node-app] conf: dropped {removed_relays} discovery-relay addnode line(s) left by \
             an earlier version; they are dialled with -seednode now"
        );
    }

    // The manual peer set belongs in the conf on every start (idempotent) so
    // even a hand-started btxd against this datadir reaches the sparse BTX
    // network. It is the SAME set `build_node_command` passes on the CLI —
    // `btx_core::node::manual_peers()` — deduplicated, capped at
    // MAX_MANUAL_PEERS and live-chain first, because the engine merges the
    // conf and the command line into one list and grants only eight manual
    // slots. Writing a different (or longer) set here is how the conf and the
    // CLI between them produced eleven distinct peers for eight slots.
    let manual = btx_core::node::manual_peers();
    let _ = ensure_addnodes_in_conf(&paths.faststart_conf, &manual);

    // NO SILENT CAP. The engine dials eight manual peers and no more, so a
    // shipped seat past the eighth is not dialled — that was already true, it
    // was just btxd dropping the tail instead of us. Say which ones out loud,
    // because the list order is now a decision and a decision nobody can see is
    // one nobody revisits.
    //
    // Discovery relays are deliberately excluded from this count: they are
    // not past the cap, they are never manual peers at all (dialled instead
    // with `-seednode=`, above), so listing them here would call a decision
    // an eviction.
    let dropped: Vec<&str> = btx_core::node::BTX_BOOTSTRAP_PEERS
        .iter()
        .chain(btx_core::node::BTX_ARCHIVE_PEERS.iter())
        .copied()
        .filter(|p| !manual.contains(p))
        .collect();
    if !dropped.is_empty() {
        eprintln!(
            "[node-app] {} shipped peer(s) past the {}-slot manual cap, not dialled: {}",
            dropped.len(),
            btx_core::node::MAX_MANUAL_PEERS,
            dropped.join(" ")
        );
    }

    // The archives keep their authority even when the cap costs them an
    // `addnode` seat: on a trusted mirror `IsTrustedMirrorAuthorityPeer()`
    // accepts `noban` OR `manual` (net_processing.cpp — `archive && (m_noban ||
    // m_manual)`), and `fPreferredDownload` runs the same check. Without one of
    // the two a post-#331 trusted mirror can sit at a frozen height with
    // healthy-looking peers (the api.btxscan.io incident class,
    // 2026-08-14..17). So the whitelist below is what carries an archive that
    // did not make the manual cut — it is asserted on every start.
    //
    // The whitelist is a MANAGED BLOCK, not an append: noban is a security
    // grant and must stay revocable — the block is rewritten each start to
    // the pinned IPs plus a live DNS resolution of the hostname archives, so
    // an address that leaves the census loses its grant on the next start
    // (see set_managed_whitelist_block). DNS runs off the executor.

    // ...and then PRUNE, which is the half that was missing. The ensure call
    // above only ever appends, so until now the peer set btxd dialled was
    // the union of every census we have ever shipped: adding a seed reached
    // existing installs, retiring one never did. Measured on a real install on
    // 0.6.17, the release whose whole point was the corrected census, the conf
    // still carried the stale branch seed 0.6.14 removed.
    //
    // The whitelist a few lines below already had this property and says so:
    // "an address that leaves the census loses its grant on the next start".
    // The addnode list now behaves the same way, so a seat we give up is
    // actually given up.
    //
    // `keep` is the manual set above and nothing else. It used to be the union
    // of both peer constants, which let the conf carry every peer this build
    // ships even when that was more than the eight the engine will dial. The
    // conf now converges on exactly the set that gets dialled.
    let pruned = btx_core::setup::prune_retired_addnodes_in_conf(&paths.faststart_conf, &manual);
    if pruned > 0 {
        eprintln!(
            "[node-app] conf: dropped {pruned} retired addnode line(s) left by an earlier version"
        );
    }

    let mut whitelist_ips =
        tauri::async_runtime::spawn_blocking(btx_core::node::resolve_managed_whitelist_ips)
            .await
            .unwrap_or_else(|_| {
                // DNS failed: keep the pinned half of the grant, both lists.
                btx_core::node::BTX_ARCHIVE_WHITELIST_IPS
                    .iter()
                    .chain(btx_core::node::BTX_LIVE_BODY_SOURCE_IPS.iter())
                    .map(|s| s.to_string())
                    .collect()
            });

    // A validating node on a fresh chain loads a signed snapshot in one
    // mirror launch (the confirmed-snapshot decision, section 7 step 5); a
    // datadir that already holds a chain is left alone. Decided here, before
    // the signing key goes in or out of the conf, because that launch is a
    // mirror and a mirror holds no key.
    mark_first_load_if_fresh(&datadir);
    let began_mirror_load = prepare_mirror_load(app, state, &paths.btxd, &datadir).await?;

    // ── The signer role (btx_core::signer) ──────────────────────────────────
    // Decided here, before the conf is finished, from the same rule the
    // launch uses for the -matmulvalidation arm: a launch that will follow
    // signatures cannot make them, so it gets no key line whatever the
    // setting says. A host that validates gets the key (generated once,
    // adopted if already there) in the conf, the mirror it feeds in the
    // whitelist (the mirror asks for attestations in bursts while catching
    // up, and the engine bans aggressive askers), and its public key kept
    // where the status poll can show it. The UI is told the host's lasting
    // role, so a validating node's one mirror launch still reads as a host
    // that can sign (`signer_for_launch`).
    let launches_mirror = btx_core::node::launches_as_mirror(&paths.btxd, &datadir, node_backend());
    let (signer_applies_here, signs_here) = signer_for_launch(
        settings.signer_enabled,
        btx_core::node::host_follows_signatures(&paths.btxd, &datadir, node_backend()),
        launches_mirror,
    );
    *state.signer_applies_here.lock().await = Some(signer_applies_here);
    // This launch is a validating node's one mirror launch. Read here, where
    // the key decision is made, and not after the RPC wait, which can
    // outlast the marker's age limit and would then leave a mirror running
    // with nothing to restart it validating.
    let mirror_load_marked = launches_mirror && signer_applies_here;
    // Until the node serves: a marked launch whose start fails ends here.
    let mut abort_mirror_load = MirrorLoadAbort {
        datadir: &datadir,
        quitting: &state.quitting,
        armed: mirror_load_marked,
        launched: std::sync::atomic::AtomicBool::new(false),
    };
    let signer_pubkey = write_signer_key_line(
        &datadir,
        &paths.faststart_conf,
        signs_here,
        &mut whitelist_ips,
    );
    *state.signer_pubkey.lock().await = signer_pubkey;
    let _ = btx_core::setup::set_managed_whitelist_block(&paths.faststart_conf, &whitelist_ips);

    // Re-assert the app-owned conf keys on EVERY start, not just after setup.
    //
    // Before the opt-in keys below: put back anything missing from the BASE
    // conf. Nothing on this path used to do that. `provision_node_package`
    // writes faststart.conf once — at first setup, or when the pinned tag moves
    // — and after that the only writers read-modify-rewrite it, plus the miner
    // through the shared datadir. So a conf that loses its body never got it
    // back, and btxd launched with the datadir's own remembered `prune` value
    // and no reorg parking, silently and with nothing on screen.
    //
    // Only ever ADDS a missing key; a present value is never overwritten, so a
    // keeper stays pruned and a hand-tuned value survives. See
    // `ensure_base_conf_keys` for why these five and not the whole conf.
    // `&tag`, not NODE_RELEASE_TAG: the binaries this start launches come from
    // `tag`, which only advances to the pin when this start's provisioning
    // succeeded. Judging the keeper gate against an engine that is not
    // installed could restore prune=10000 for one of the four engines the gate
    // exists to keep the pruned conf away from.
    match btx_core::setup::ensure_base_conf_keys(
        &paths.faststart_conf,
        btx_core::installer::conf_for_profile(&settings.node_profile, &tag),
    ) {
        Ok(added) if !added.is_empty() => {
            // Loud on purpose. Healing this silently would hide a conf that is
            // being damaged repeatedly by something we have not found yet.
            eprintln!(
                "[node-app] faststart.conf was missing {} base key(s), restored: {}",
                added.len(),
                added.join(" ")
            );
            setup_log(
                &datadir,
                &format!("restored missing conf keys: {}", added.join(" ")),
            );
        }
        Ok(_) => {}
        Err(e) => eprintln!("[node-app] could not restore base conf keys: {e}"),
    }

    // `provision_node_package` writes faststart.conf unconditionally, so the
    // node-upgrade path above (which fires whenever NODE_RELEASE_TAG moves —
    // e.g. v0.33.1 → v0.33.2 for the MatMul v4.7 fork) silently drops
    // `txindex=1` while `NodeAppSettings.txindex_enabled` stays true. The user
    // then sees Explorer mode ON in Settings while `ask_transaction` answers
    // "not found" for transactions that plainly exist. Re-applying here is
    // idempotent, costs one small file read, and also self-heals a conf the
    // MINER rewrote through the shared ~/.easybtx datadir.
    //
    // Not part of NODE_FASTSTART_CONF, which the keeper conf replaces
    // wholesale. Applied only where no pruning is in effect: BTX v0.34.15
    // refuses to start with pruning and a transaction index together
    // (src/init.cpp:2077), so `txindex=1` on a keeper or a pruned folder
    // would leave the node unable to start at all.
    let explorer_on =
        settings.txindex_enabled && btx_core::setup::explorer_mode_possible_here(&datadir);
    if let Err(e) =
        btx_core::setup::set_conf_kv(&paths.faststart_conf, "txindex", explorer_on.then_some("1"))
    {
        // Never fatal: a node that starts without the index is still a node.
        eprintln!("[node-app] could not re-apply txindex to the conf: {e}");
    }

    // The public nickname, asserted for the same reason as txindex above: a
    // provision or an engine upgrade rewrites faststart.conf wholesale and
    // would otherwise silently drop it, so a user who named their node would
    // quietly go back to being anonymous at the next release. Empty removes the
    // key rather than writing `uacomment=`, which btxd renders as `()`.
    //
    // Two rules, both learned the hard way in this same function. The value is
    // VALIDATED here, not only in the Settings command: this is the path that
    // runs unattended on every launch, and a settings file edited by hand (or
    // by the miner, which shares the datadir) is the one route by which a
    // comment btxd rejects could reach the conf and stop the node starting,
    // persistently, with nothing on screen naming the cause. And an EMPTY
    // setting leaves the key alone rather than deleting it: the attestation
    // block below was fixed for exactly that asymmetry, which silently stripped
    // an operator's hand-added value on every start. Clearing a nickname is
    // done explicitly by `set_node_nickname`, where it belongs.
    match conf_nickname(&settings.node_nickname) {
        Some(nick) => {
            if let Err(e) =
                btx_core::setup::set_conf_kv(&paths.faststart_conf, "uacomment", Some(&nick))
            {
                // Never fatal: a node without its nickname is still a node.
                eprintln!("[node-app] could not re-apply the nickname to the conf: {e}");
            }
        }
        None if !settings.node_nickname.trim().is_empty() => {
            setup_log(
                &datadir,
                "the saved nickname is not one btxd would accept; not writing it to the conf",
            );
            eprintln!(
                "[node-app] saved nickname {:?} rejected by the validator; leaving uacomment alone",
                settings.node_nickname
            );
        }
        None => {}
    }

    // Attestation serving (opt-in): asserted like txindex so the provision/
    // upgrade path can't silently drop it — but NEVER deleted here. The old
    // `set_conf_kv(.., None)` call REMOVED the key whenever the setting was
    // off, which silently stripped a hand-added `matmulattestationserve=1`
    // from operators' confs on every start. A hand-set flag is instead
    // ADOPTED into settings, so the UI and the service report tell the truth;
    // the only place the key is ever removed is the explicit Settings toggle
    // (`set_attestation_serve`).
    let conf_serve_on = btx_core::setup::conf_kv(&paths.faststart_conf, "matmulattestationserve")
        .map(|v| v != "0")
        .unwrap_or(false);
    let mut serve_on = settings.attestation_serve_enabled;
    if conf_serve_on && !serve_on {
        NodeAppSettings::update(&datadir, |s| s.attestation_serve_enabled = true);
        serve_on = true;
        eprintln!("[node-app] adopted matmulattestationserve=1 from the conf into settings");
    }
    if serve_on {
        if let Err(e) =
            btx_core::setup::set_conf_kv(&paths.faststart_conf, "matmulattestationserve", Some("1"))
        {
            eprintln!("[node-app] could not re-apply matmulattestationserve to the conf: {e}");
        }
    }

    // A datadir that has never held a block gets its first headers from the
    // curated block sources alone (btx_core::node, HEADER BOOTSTRAP), and the
    // refresher restarts it into the ordinary launch past the snapshot anchor.
    // Marked here, before the launch plan, because the spawn below reads the
    // marker; a start that stops half-way leaves it for the next one.
    if btx_core::node::header_bootstrap_wanted(&datadir) {
        btx_core::node::begin_header_bootstrap(&datadir);
        setup_log(
            &datadir,
            "fresh datadir: the first header sync uses the curated block sources only",
        );
    }

    // Which engine this launch runs, and the swarm's marker with it. The
    // swarm engine (`btx_core::swarm_engine`, a btxd built with the model
    // network) runs only on Linux, with the swarm switched on, on a node that
    // does not sign, and with a finished install on disk; in every other case
    // the launch is the default engine's, which is where a failed or missing
    // download leaves the node. The marker says "on" exactly when the swarm
    // engine is the one launched, so the two cannot disagree: the spawn below
    // reads it (`btx_core::swarm::launch_args`).
    //
    // Two things keep a switched-on swarm on the default engine, and both are
    // written to setup.log here so neither happens silently: an install that
    // was finished once and now has files missing or cut off, and a swarm
    // engine held back because it failed (`hold_swarm_engine_back`).
    //
    // "Signs" is asked of the node folder too (`swarm_signs_in`): a signing
    // key the operator put in a conf signs whatever the app's own switch says.
    let swarm_held = swarm_hold(&datadir);
    let swarm_signs = swarm_signs_in(&datadir, settings.signer_enabled, signer_applies_here);
    // A switched-on swarm engine that is damaged or gone (files missing or
    // cut off, or not this build's archive) is downloaded again by itself,
    // once, while this start goes on on the usual engine
    // (`swarm_refetch_before_launch`); the switch is no longer the only cure.
    let swarm_prelaunch = swarm_refetch_before_launch(
        app,
        state,
        &datadir,
        settings.swarm_enabled,
        swarm_signs,
        swarm_held.is_some(),
        node_running,
    );
    if cfg!(target_os = "linux")
        && settings.swarm_enabled
        && !swarm_signs
        && swarm_prelaunch == SwarmPrelaunch::Quiet
    {
        if let Some((root, damage)) = swarm_engine_damage() {
            setup_log(&datadir, &swarm_damage_line(&root, &damage));
        } else if let Some(why) = &swarm_held {
            setup_log(
                &datadir,
                &format!(
                    "the swarm engine is held back after it failed ({why}); starting on the \
                     usual engine. Switching the swarm off and on in Settings tries it again"
                ),
            );
        }
    }
    let swarm_root = swarm_engine_for_launch(
        cfg!(target_os = "linux"),
        settings.swarm_enabled,
        swarm_signs,
        swarm_held.is_some(),
        swarm_engine_installed(),
    );
    if let Err(e) = btx_core::swarm::set_wanted(&datadir, swarm_root.is_some()) {
        setup_log(
            &datadir,
            &format!("the swarm's launch marker could not be changed: {e}"),
        );
    }
    // SwapNet's launch marker (`btx_core::swapnet`), from the owner's switch
    // and the same signer gate as the swarm (`swapnet_launch_choice`). The
    // spawn below reads it (`btx_core::swapnet::launch_args`): off is
    // `-swapnet=0`, as on every launch before the switch existed.
    let swapnet_choice = swapnet_launch_choice(
        &datadir,
        settings.swapnet_enabled,
        swapnet_switch_allowed_here(),
        swarm_signs,
        settings.wallet_enabled,
        settings.wallet_name.as_deref(),
    );
    if let Some(line) = &swapnet_choice.log {
        setup_log(&datadir, line);
    }
    if let Err(e) = btx_core::swapnet::set_wanted(&datadir, swapnet_choice.wanted.as_ref()) {
        setup_log(
            &datadir,
            &format!("SwapNet's launch marker could not be changed: {e}"),
        );
    }
    // The spawn reads the marker, not `swapnet_choice`: a marker that would not
    // go would start SwapNet past the switch, the signer gate and a hold. Stop
    // here instead. One that is missing where it was wanted only means off.
    if btx_core::swapnet::marker_overreaches(&datadir, swapnet_choice.wanted.as_ref()) {
        let said = btx_core::swapnet::stuck_marker_sentence(&datadir);
        setup_log(&datadir, &said);
        return Err(said);
    }
    let paths = match &swarm_root {
        Some(root) => {
            setup_log(
                &datadir,
                &format!("starting on the swarm engine in {}", root.display()),
            );
            FaststartResult {
                btxd: btx_core::swarm_engine::btxd_in(root),
                btx_cli: btx_core::swarm_engine::btx_cli_in(root),
                ..paths
            }
        }
        None => paths,
    };

    // Record the stop paths BEFORE anything can fail: if the RPC wait times
    // out below, quit must still be able to stop btxd gracefully (btx-cli
    // stop + the 90 s flush grace) instead of dropping into a SIGKILL.
    *state.launch.lock().await = Some((paths.btx_cli.clone(), datadir.clone()));

    // A new run re-qualifies from scratch (different hardware state, a repaired
    // Metal toolchain, a different -matmulrcexecution): never inherit the last
    // run's verdict. Same rule for the stall verdict and the peer census — a
    // previous run's stall verdict otherwise survives a manual stop/start and
    // renders as a CURRENT stall on a node that just booted.
    *state.rc_status_cache.lock().await = None;
    *state.stall_verdict.lock().await = None;
    *state.archive_peers_cache.lock().await = None;
    *state.tx_relay_cache.lock().await = None;
    state.peer_nicknames_cache.lock().await.clear();
    *state.archive_service.lock().await = None;
    *state.matmul_trusted.lock().await = None;
    *state.signature_window.lock().await = Default::default();
    *state.signed_frontier.lock().await = None;
    *state.chain_agreement.lock().await = None;
    *state.catch_up_help.lock().await = Default::default();
    *state.recent_signers.lock().await = None;
    *state.fork.lock().await = None;
    *state.tip_median_time.lock().await = None;
    state.engine_warnings.lock().await.clear();
    *state.history_check.lock().await = Default::default();
    *state.started_from.lock().await = None;

    set_phase(app, state, NodePhase::Starting).await;

    // Reconcile with whatever btxd may already hold the shared datadir. Two
    // observed facts feed ONE pure, regression-tested decision
    // (`pre_launch_plan`) — see its doc comment for the two failures this
    // exists to prevent.
    //
    // The loop is the second half of the 2026-09-04 fix: a holder we must not
    // disturb gets looked at again rather than ending the start on the spot.
    // Both facts are re-read every pass, because either can change — the other
    // app's node finishes warming up and answers RPC, or its btxd exits.
    let mut rechecks = 0u32;
    let (plan, probe, holder) = loop {
        let probe = rpc_already_answering(&datadir).await;
        let holder = btx_core::node::datadir_holder(&datadir).await;
        let held = match GPU_HELD_PID.load(Ordering::SeqCst) {
            0 => None,
            pid => Some(pid),
        };
        if holder_is_gpu_held(btx_core::node::gpu_start_hung(&datadir), holder, held) {
            // Still the btxd the graphics driver would not let go of. Nothing
            // the app can do frees it, and a Quit must not wait out a stop
            // grace on it either, so the launch record is disarmed as for a
            // node that is not ours.
            *state.launch.lock().await = None;
            eprintln!("[node-app] the btxd the graphics driver holds (pid {held:?}) still holds this datadir");
            return Err(gpu_holds_node_error(btx_core::node::graphics_word(
                node_backend(),
            )));
        }
        let plan = pre_launch_plan(
            probe.is_some(),
            upgraded_this_start,
            holder,
            rechecks >= HOLDER_RECHECKS,
        );
        if plan != PreLaunchPlan::RecheckHolder {
            if rechecks > 0 {
                set_phase(app, state, NodePhase::Starting).await;
            }
            break (plan, probe, holder);
        }
        rechecks += 1;
        eprintln!(
            "[node-app] {holder:?} holds this datadir and nothing is answering RPC yet; \
             looking again in {}s ({rechecks}/{HOLDER_RECHECKS})",
            HOLDER_RECHECK_WAIT.as_secs()
        );
        // A silent "Starting" through this wait reads as a hang. Say what is
        // being waited for, the same way the lock-race wait does.
        set_phase(
            app,
            state,
            NodePhase::Warming {
                message: "Waiting for the node already using this folder…".to_string(),
            },
        )
        .await;
        tokio::time::sleep(HOLDER_RECHECK_WAIT).await;
    };

    let rpc = match plan {
        PreLaunchPlan::Attach => {
            // Invariant: `pre_launch_plan` only answers Attach when the probe
            // answered (shared datadir: never spawn a second daemon).
            let client = probe.expect("Attach implies an answering RPC probe");
            eprintln!("[node-app] a node is already serving RPC on this datadir; attaching");
            // Remember WHOSE node this is. `state.rpc` will hold its client
            // from here on, and that slot is what the destructive commands
            // used to read as "ours", which in this arm is exactly wrong.
            *state.attached_to.lock().await = Some(match holder {
                DatadirHolder::ManagedBtxd { .. } => AttachedTo::AnotherApp,
                DatadirHolder::OrphanedBtxd { .. } => AttachedTo::OurOrphan,
                DatadirHolder::Free | DatadirHolder::Unidentifiable { .. } => AttachedTo::Unknown,
            });
            if upgraded_this_start {
                // Only reachable when the serving node is another live app's:
                // never bounce a node out from under its supervisor. The new
                // binaries are provisioned; they apply on its next restart.
                eprintln!(
                    "[node-app] node upgrade to {NODE_RELEASE_TAG} provisioned, but a live app \
                     (the miner?) manages the running node — leaving it; the upgrade applies \
                     on that node's next restart"
                );
            }
            client
        }
        PreLaunchPlan::RecheckHolder => {
            unreachable!("the loop above only breaks on a final plan")
        }
        PreLaunchPlan::ManagedElsewhereNoRpc => {
            // Reachable only for a holder we PROVED is a btxd with a live
            // parent app, and only after the whole recheck budget: every word
            // of the message below is now something we checked.
            let DatadirHolder::ManagedBtxd { pid } = holder else {
                unreachable!("ManagedElsewhereNoRpc is only planned for a proven btxd holder")
            };
            let waited = HOLDER_RECHECKS as u64 * HOLDER_RECHECK_WAIT.as_secs();
            eprintln!(
                "[node-app] a live app's btxd (pid {pid}) holds this datadir and did not answer \
                 RPC in {waited}s; standing down instead of stopping it or racing its lock"
            );
            // Hands-off includes quit: with the launch record armed, quitting
            // after this error would gracefully stop the OTHER app's node via
            // the attached-mode stop path. We never adopted it — disarm.
            *state.launch.lock().await = None;
            return Err(format!(
                "another easyBTX app (the miner, or a second window of this app) is running the \
                 node in this folder — btxd, process {pid} — and it did not answer in {waited}s. \
                 Give it another moment, or quit that app and try again"
            ));
        }
        PreLaunchPlan::RestartForUpgrade
        | PreLaunchPlan::ClearStaleHolder
        | PreLaunchPlan::AdoptUnprovenHolder
        | PreLaunchPlan::SpawnFresh => {
            match plan {
                PreLaunchPlan::RestartForUpgrade => eprintln!(
                    "[node-app] node upgrade: a node from the previous binaries ({tag_before}) is \
                     still serving this datadir — stopping it gracefully, then launching {NODE_RELEASE_TAG}"
                ),
                PreLaunchPlan::ClearStaleHolder => eprintln!(
                    "[node-app] a btxd nobody manages still holds this datadir without answering \
                     RPC (mid-shutdown, or busy past the probe timeout) — stopping it before launch"
                ),
                PreLaunchPlan::AdoptUnprovenHolder => eprintln!(
                    "[node-app] btxd.pid names a live process we could not identify and nothing \
                     answered RPC in {}s — launching rather than refusing forever. If a real btxd \
                     holds the lock this spawn loses the race and says so, which is recoverable; \
                     never starting is not",
                    HOLDER_RECHECKS as u64 * HOLDER_RECHECK_WAIT.as_secs()
                ),
                _ => {}
            }
            // A node we spawn is ours by construction.
            *state.attached_to.lock().await = None;
            let launched = &abort_mirror_load.launched;
            // Filled in by the launch when what failed was the engine itself.
            let why = std::sync::Mutex::new(None);
            let spawned =
                spawn_node_with_lock_retry(app, state, &datadir, &paths, launched, &why).await;
            match spawned {
                Ok(client) => client,
                // The owner's rule: a node comes back by itself, and never
                // stays down because the optional engine is broken. This is
                // the one call that runs an engine, so it is the one place
                // that knows the swarm engine was run and did not come up:
                // attaching to a node already serving runs nothing, and what
                // fails before this line fails on either engine.
                //
                // Decided from the KIND of failure the launch wrote down
                // (`EngineFailure`), never from its sentence: the engine's
                // file could not be run, it exited before it answered, it
                // never answered, or the system could not load one of its
                // files. A Quit, a Stop, a snapshot that could not be moved
                // aside, a full disk, the graphics check and the read-block
                // recovery write nothing down, and the swarm engine stays
                // as it is for them.
                //
                // The swarm engine is then held back in a file and the start
                // begins again from the top on the default engine, once
                // (`StartPasses`). If that start fails too, its error is the
                // one shown and the hold is withdrawn: what stops both
                // engines is not the swarm engine's fault.
                //
                // NOT covered here: a swarm engine that starts, answers and
                // then stays up while misbehaving (a helper that is down, a
                // node that stops syncing). The card reports the helper; the
                // node is not moved off the engine for it. One that ends
                // badly while running is the status refresher's
                // (`swarm_crash_step`).
                Err(e) => {
                    let failure = why.lock().map(|w| *w).unwrap_or(None);
                    if falls_back_from_swarm_engine(
                        swarm_root.is_some(),
                        failure,
                        state.quitting.load(Ordering::SeqCst),
                        GPU_HELD_PID.load(Ordering::SeqCst) != 0,
                    ) {
                        // Before it is held back for good: are its files what
                        // the pin says, and can its programs run? Lost execute
                        // bits are given back and it is launched once more;
                        // damaged or missing files are downloaded again while
                        // the node runs on its usual engine. One repair per
                        // failure (`SWARM_REPAIR_SPENT`); an engine whose
                        // files are intact is held back as before.
                        match after_swarm_engine_failed(app, state, &datadir, &e) {
                            SwarmNext::LaunchAgain => {
                                return Err(SWARM_ENGINE_REPAIRED.to_string());
                            }
                            SwarmNext::FetchingAgain => {}
                            SwarmNext::HoldBack => {
                                hold_swarm_engine_back(&datadir, &e);
                            }
                        }
                        return Err(SWARM_ENGINE_FELL_BACK.to_string());
                    }
                    return Err(e);
                }
            }
        }
    };

    *state.rpc.lock().await = Some(rpc.clone());
    *state.started_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
    abort_mirror_load.armed = false;
    // The engine in that folder started and answers: a copy made after a
    // loader failure worked, or none was needed. Either way the record that
    // holds a second copy back is done with.
    if plan != PreLaunchPlan::Attach {
        let pinned_root = install_dir(NODE_RELEASE_TAG);
        btx_core::engine_files::clear_copied_again(
            &engine_repair_target(&paths.btxd, pinned_root.as_deref()).0,
        );
    }
    // A retry inside the spawn (a start stuck in the GPU check, a Mac's chip
    // refused) moved the host to following signatures and decided the signer
    // again; everything below reads that, not the value from before the
    // spawn (final review M3).
    let signer_applies_here = state
        .signer_applies_here
        .lock()
        .await
        .unwrap_or(signer_applies_here);

    // The upgrade is DONE only now — a node launched from the new tag (or a
    // fresh spawn of it) is serving. Attach-mode never flips: the running node
    // still carries the old binaries, so the next start must re-reconcile.
    if upgraded_this_start && plan != PreLaunchPlan::Attach {
        NodeAppSettings::update(&datadir, |s| {
            s.btx_release_tag = Some(NODE_RELEASE_TAG.to_string())
        });
        eprintln!("[node-app] node upgrade complete: {tag_before} → {NODE_RELEASE_TAG} is running");
    }

    // Keep-awake while the node runs (user-toggleable).
    if NodeAppSettings::load(&datadir).keep_awake {
        *state.sleep_guard.lock().unwrap_or_else(|e| e.into_inner()) = Some(
            btx_core::power::SleepAssertion::hold("easyBTX Node is supporting the BTX network"),
        );
    }

    // Guarantee the snapshot gets loaded (background, idempotent, best-effort).
    let spec = snapshot_spec();

    // UPGRADE PATH. begin_setup is the only caller of download_snapshot, and an
    // existing install never re-enters it, so a release that repins the snapshot
    // leaves the PREVIOUS release's snapshot.dat on disk while anchor_height has
    // already moved. ensure_snapshot_loaded would then wait for headers to reach
    // the NEW anchor and load the OLD file, which is strictly worse than not
    // repinning. Measured upgrading a live 0.6.12 to 0.6.13 on 2026-08-31: the
    // 452 MB height-179000 asset was still there, anchor already 203000.
    //
    // Refresh it here, BEFORE ensure_snapshot_loaded, because that function
    // returns early when snapshot.dat is absent, so the correct file has to be in
    // place first. Awaited rather than spawned for the same ordering reason. A
    // failure is logged and startup continues: the node still syncs the slow way,
    // which is exactly what it would have done with no snapshot at all.
    //
    // ...but not for a node that has already loaded one. `ensure_snapshot_loaded`
    // returns on its fast path when `snapshot_loaded` is set, so nothing would
    // ever read the file we just fetched: the download is ~452 MB spent to
    // produce a file the very next call ignores, on every start until the pin
    // moves again. The staleness refresh exists to make the LOAD correct, so it
    // is only worth doing when a load can still happen.
    let already_loaded = NodeAppSettings::load(&datadir).snapshot_loaded;
    if already_loaded && btx_core::snapshot::snapshot_file_is_stale_for_spec(&spec, &datadir) {
        eprintln!(
            "[snapshot] snapshot.dat is from an older pin, but this node has \
             already loaded one; not re-downloading a file nothing would read"
        );
    }
    if !already_loaded && btx_core::snapshot::snapshot_file_is_stale_for_spec(&spec, &datadir) {
        eprintln!(
            "[snapshot] snapshot.dat on disk is not the pinned one (anchor {}); refreshing",
            spec.anchor_height
        );
        btx_core::snapshot::clear_snapshot_marker(&datadir);
        if let Err(e) = btx_core::snapshot::download_snapshot(&spec, &datadir, &|_| {}).await {
            eprintln!("[snapshot] refresh failed ({e}); continuing without fast start");
        }
    }

    let bootstrap_launch = ends_header_bootstrap(
        btx_core::node::header_bootstrap_pending(&datadir),
        *state.attached_to.lock().await,
    );

    // Not during a header bootstrap. The load needs the headers the bootstrap
    // is fetching and would run at the moment the refresher restarts the
    // node, so it waits for the ordinary launch, which finds the headers
    // already past the anchor and loads at once.
    let mut load_watch = None;
    if bootstrap_launch {
        eprintln!(
            "[snapshot] header bootstrap launch: the snapshot loads after the restart that ends it"
        );
    } else {
        // Where this node starts (the confirmed-snapshot decision, sections 7
        // and 9): a validating node's one mirror launch loads a confirmed or
        // the pinned pair and is then restarted as a validating node; a node
        // that follows signatures loads one in place, else the compiled one;
        // an ordinary validating launch loads the compiled one.
        let attached = *state.attached_to.lock().await;
        let mut mirror_load_launch =
            runs_mirror_load(mirror_load_marked, began_mirror_load, attached);
        if !mirror_load_launch
            && attached.is_some()
            && attached_node_is_ours_to_stop(attached)
            && signer_applies_here
        {
            // A mirror launch an earlier run left running is ended here, or
            // this host would stay a mirror until something else restarts it.
            let engine_says_mirror = btx_core::node_api::get_matmul_trusted_status(&rpc)
                .await
                .ok()
                .map(|s| s.trusted_mirror);
            if ends_orphaned_mirror_launch(
                attached,
                signer_applies_here,
                engine_says_mirror,
                ORPHANED_MIRROR_ENDED.load(Ordering::SeqCst),
            ) {
                ORPHANED_MIRROR_ENDED.store(true, Ordering::SeqCst);
                let msg = "the node this start attached to runs as a mirror on a computer that \
                           checks blocks itself, a mirror launch an earlier run did not finish; \
                           ending it as one: its snapshot is checked, then the node restarts to \
                           check new blocks itself";
                eprintln!("[node-app] {msg}");
                setup_log(&datadir, msg);
                mirror_load_launch = true;
            }
        }
        if mirror_load_marked && !mirror_load_launch {
            // The node serving now never read the marker (this start attached
            // to it after writing one), or is another app's and not ours to
            // restart.
            btx_core::node::end_mirror_load(&datadir);
        }
        if key_line_goes_back(
            mirror_load_marked,
            mirror_load_launch,
            settings.signer_enabled,
        ) {
            // The load launch took the key line out of the shared conf; the
            // node serving is an ordinary one, so the line goes back as an
            // ordinary start writes it.
            let signer_pubkey =
                write_signer_key_line(&datadir, &paths.faststart_conf, true, &mut whitelist_ips);
            *state.signer_pubkey.lock().await = signer_pubkey;
            let _ =
                btx_core::setup::set_managed_whitelist_block(&paths.faststart_conf, &whitelist_ips);
        }
        let fast_forward = crate::fast_forward::underway(&datadir);
        let signed = signed_load_for(
            mirror_load_launch,
            !signer_applies_here,
            SIGNED_LOAD_FAILED.load(Ordering::SeqCst),
            fast_forward,
        );
        if run_load_missed(
            fast_forward,
            !signer_applies_here,
            mirror_load_launch,
            NodeAppSettings::load(&datadir).snapshot_loaded,
        ) {
            let msg = "Fast-forward: this node checks blocks and its one mirror launch did not \
                       run, so nothing loads the run's snapshot; the driver undoes the run";
            eprintln!("[node-app] {msg}");
            setup_log(&datadir, msg);
            crate::fast_forward::report_failure(crate::fast_forward::WHY_NOT_LOADED.into());
        } else {
            load_watch = Some((signed, mirror_load_launch));
        }
    }

    set_phase(app, state, NodePhase::LoadingSnapshot).await;
    spawn_status_refresher(app.clone(), state, bootstrap_launch);
    if let Some((signed, mirror_load_launch)) = load_watch {
        // This run's generation: a stop or restart moves it, and then the
        // outcome is no longer this run's to act on, and a load the task has
        // not yet begun is not made at all.
        let gen = state.refresher_gen.load(Ordering::SeqCst);
        // A load is heavy disk work: at normal priority, deterministically,
        // not behind other programs' disk I/O in the background policy and
        // not depending on whether a retune tick has seen the gap yet.
        // `spawn_load_watch` releases it when the load task ends.
        hold_engine_normal(&state.node, "the snapshot loads").await;
        let handle = btx_core::snapshot::ensure_snapshot_loaded_with(
            rpc.clone(),
            paths.btx_cli.clone(),
            datadir.clone(),
            spec.anchor_height,
            Arc::new(NodeAppSnapshotFlags {
                datadir: datadir.clone(),
                run: Some((state.refresher_gen.clone(), gen)),
            }),
            signed,
        );
        spawn_load_watch(app.clone(), handle, gen, mirror_load_launch);
    }
    // Esplora mode, if chosen: electrs and the front start beside the node.
    // Re-gated against the LIVE node, and any refusal is recorded for the
    // Settings row rather than logged away.
    maybe_start_esplora(state, &datadir).await;
    maybe_start_witness(state, &datadir).await;
    // The snapshot keeper, if chosen: re-offers the recorded pair once this
    // node is at the tip (the offer never survives a restart), and takes a
    // fresh one at every multiple of 100 blocks, offered once it is 144 blocks
    // deep. Gated against the LIVE node on every tick.
    maybe_start_snapshot_serve(state, &datadir).await;
    // A Fast-forward the app was closed in the middle of is watched to its
    // end, now that the node is up.
    crate::fast_forward::resume_if_needed(app);
    Ok(())
}

/// Silent ticks in a row of the status refresher before it says "The node
/// stopped responding" and stops the node the way Stop does (~1 min).
const SILENT_TICKS_BEFORE_STOP: u32 = 20;

/// The refresher's count of silent ticks after one tick's read. An answer
/// and `RPC_IN_WARMUP` (alive and busy) reset it. Anything else is silence,
/// a 503 "node not ready" included: a btxd that answers 503 for ever (hung
/// in shutdown, its RPC queue full) must reach the stop, not stand behind
/// the last Ready screen.
fn silent_ticks_after<T>(count: u32, read: &Result<T, AppError>) -> u32 {
    match read {
        Ok(_) | Err(AppError::Rpc { code: -28, .. }) => 0,
        Err(_) => count.saturating_add(1),
    }
}

fn stops_for_silence(count: u32) -> bool {
    count >= SILENT_TICKS_BEFORE_STOP
}

#[cfg(test)]
mod silence_tests {
    use super::{silent_ticks_after, stops_for_silence, SILENT_TICKS_BEFORE_STOP};
    use btx_core::node_api::get_blockchain_info;
    use btx_core::rpc::RpcClient;

    /// A btxd that answers every request with HTTP 503 and an HTML page,
    /// through the real client, tick after tick: the refresher's count
    /// reaches the stop in exactly its budget.
    #[tokio::test]
    async fn a_node_that_keeps_answering_503_is_stopped_for_silence() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("POST", "/")
            .with_status(503)
            .with_body("<HTML><HEAD><TITLE>503 Service Unavailable</TITLE></HEAD></HTML>")
            .expect_at_least(1)
            .create_async()
            .await;
        let client = RpcClient::new(server.url(), "u", "p");
        let (mut count, mut ticks) = (0, 0);
        while !stops_for_silence(count) {
            let read = get_blockchain_info(&client).await;
            assert!(read.is_err());
            count = silent_ticks_after(count, &read);
            ticks += 1;
            assert!(ticks <= SILENT_TICKS_BEFORE_STOP, "it never trips");
        }
        assert_eq!(ticks, SILENT_TICKS_BEFORE_STOP);
    }

    /// A node warming up (-28) for minutes is alive and is never stopped for
    /// it; one warming tick after silence starts the count again.
    #[tokio::test]
    async fn a_warming_node_is_never_stopped_for_silence() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("POST", "/")
            .with_status(500)
            .with_body(r#"{"result":null,"error":{"code":-28,"message":"Verifying"},"id":"x"}"#)
            .create_async()
            .await;
        let client = RpcClient::new(server.url(), "u", "p");
        let mut count = SILENT_TICKS_BEFORE_STOP - 1;
        for _ in 0..(2 * SILENT_TICKS_BEFORE_STOP) {
            let read = get_blockchain_info(&client).await;
            count = silent_ticks_after(count, &read);
            assert!(!stops_for_silence(count));
        }
        assert_eq!(count, 0);
    }
}

/// Does this start check the installed engine's files? Only the engine this
/// app carries (the saved tag is the pinned one), because that is the one it
/// has a copy of; not right after this same start installed it; and not on a
/// computer where setup never ran, where "not installed yet" is the answer.
fn engine_check_wanted(tag: &str, upgraded_this_start: bool, has_saved_tag: bool) -> bool {
    tag == NODE_RELEASE_TAG && !upgraded_this_start && has_saved_tag
}

/// What a start does when the engine folder for its tag has no btxd or
/// btx-cli.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MissingEngine {
    /// Setup never finished on this computer: the wizard installs it.
    NotSetUp,
    /// The engine this app carries, on a computer that was set up: install
    /// it again from the app's own package, as setup does.
    Reinstall,
    /// Another engine than the one this app carries (one a failed update
    /// left the node on). The app has no copy of it to put back.
    NotOurs,
}

fn missing_engine_step(tag: &str, setup_done: bool) -> MissingEngine {
    if !setup_done {
        MissingEngine::NotSetUp
    } else if tag == NODE_RELEASE_TAG {
        MissingEngine::Reinstall
    } else {
        MissingEngine::NotOurs
    }
}

/// The folder of the engine for `tag` has no btxd or no btx-cli: what the
/// launch below needs, and what a deleted engine lacks.
fn engine_missing(datadir: &Path, tag: &str) -> bool {
    btx_core::installer::returning_launch_paths(datadir, tag).is_none()
}

/// What the person reads when the engine could not be installed again. The
/// reason is the copy's own (no room, no package, a btxd that would not
/// report its version), and Start node is the retry: it runs this again.
fn engine_reinstall_failed(why: &str) -> String {
    let why = why.trim().trim_end_matches('.');
    format!(
        "The node engine is missing and could not be installed again: {why}. Press Start node \
         to try again."
    )
}

fn missing_engine_not_ours(tag: &str) -> String {
    format!(
        "The node engine {tag} this node was left on is missing, and this app carries only \
         {NODE_RELEASE_TAG}. Press Start node to try the update to {NODE_RELEASE_TAG} again."
    )
}

/// The record of the last time the app put the engine back by itself
/// (`btx_core::repair_bound`), in the node folder: at most once a day by
/// itself, so something that keeps deleting the engine (antivirus software)
/// does not get a 700 MB copy on every start. Start node is always allowed.
const ENGINE_PUT_BACK_RECORD: &str = "easynode-engine-reinstall";

tokio::task_local! {
    /// Set by the Start node button around the start it begins, and seen only
    /// inside that start: the owner asked, so a bound on repairs the app makes
    /// by itself does not apply. A task-local rather than one global value, so
    /// an automatic start running at the same moment cannot take it (#249).
    static OWNER_STARTED: bool;
}

/// Whether the start running on this task is one the owner began.
fn owner_asked_this_start() -> bool {
    OWNER_STARTED.try_with(|v| *v).unwrap_or(false)
}

/// May the engine be put back now?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PutBackGate {
    Go,
    /// A node holds the node folder, answers its RPC, or runs from the
    /// engine's folder: nothing is copied while it runs, whoever asks.
    NodeRunning,
    /// Put back by itself within the last day already.
    Bounded,
}

fn engine_put_back_gate(
    node_running: bool,
    last: Option<&btx_core::repair_bound::Attempt>,
    now: u64,
    owner_asked: bool,
) -> PutBackGate {
    if node_running {
        PutBackGate::NodeRunning
    } else if btx_core::repair_bound::allows_backing_off(last, now, owner_asked) {
        PutBackGate::Go
    } else {
        PutBackGate::Bounded
    }
}

fn engine_in_use_message(install_root: &Path) -> String {
    format!(
        "Files of the node engine in {} are missing, and a node is running from it, so nothing \
         was copied while it runs. Stop that node; the next start with no node running puts \
         the files back.",
        install_root.display()
    )
}

fn engine_put_back_bounded(last: &btx_core::repair_bound::Attempt) -> String {
    let next =
        btx_core::repair_bound::clock(btx_core::repair_bound::next_allowed_backing_off(last));
    match &last.failed {
        // It was never put back: say what happened, not "was put back".
        Some(why) => format!(
            "The node engine is missing, and putting it back failed at {} ({}). It is tried \
             again by itself at {next}. Press Start node to try now.",
            btx_core::repair_bound::clock(last.at),
            why.trim().trim_end_matches('.')
        ),
        None => format!(
            "The node engine is missing again: it was put back at {} and something removed it \
             since (antivirus software often does). It is not copied again by itself before \
             {next}. Press Start node to put it back now.",
            btx_core::repair_bound::clock(last.at)
        ),
    }
}

/// When the node, down because putting the engine back FAILED, may be started
/// again by itself: `None` unless the last attempt failed. Read from the
/// record, so a start after an app restart, a reboot or an update arms the
/// same retry the failed attempt did (#252 review).
fn put_back_retry_delay(last: Option<&btx_core::repair_bound::Attempt>, now: u64) -> Option<u64> {
    let last = last.filter(|a| a.failed.is_some())?;
    Some(btx_core::repair_bound::next_allowed_backing_off(last).saturating_sub(now))
}

/// Whether the error on screen is the put-back's own: the retry starts the
/// node only for that, never over another error someone should read.
fn is_put_back_error(message: &str) -> bool {
    message.starts_with("The node engine is missing")
}

/// Whether the retry, when its time comes, starts the node: not while
/// quitting, not when a node runs, and only while the put-back's own error is
/// what the window shows.
fn retry_should_start(quitting: bool, rpc_armed: bool, phase: &NodePhase) -> bool {
    !quitting
        && !rpc_armed
        && matches!(phase, NodePhase::Error { message } if is_put_back_error(message))
}

/// Wait `delay`, then start if `still_wanted` says so.
async fn run_put_back_retry<W, S>(delay: std::time::Duration, still_wanted: W, start: S)
where
    W: std::future::Future<Output = bool>,
    S: std::future::Future<Output = ()>,
{
    tokio::time::sleep(delay).await;
    if still_wanted.await {
        start.await;
    }
}

/// One retry timer at a time: every refused start would otherwise arm one.
static PUT_BACK_RETRY_ARMED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// After a failed put-back, start the node again by itself once the backoff
/// allows (`repair_bound::retry_wait`): a passing full disk or a file lock
/// must not keep an unattended node down until the next day (#249). Armed by
/// the failure and by every start the backoff refuses after it, so an app
/// restart in between does not lose it.
fn retry_put_back_later(app: &AppHandle, after_secs: u64) {
    if PUT_BACK_RETRY_ARMED.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        let wanted = async {
            PUT_BACK_RETRY_ARMED.store(false, Ordering::SeqCst);
            let rpc_armed = state.rpc.lock().await.is_some();
            let phase = state.phase.lock().await.clone();
            retry_should_start(state.quitting.load(Ordering::SeqCst), rpc_armed, &phase)
        };
        let start = async {
            let _ = start_node_projected(&app, &state).await;
        };
        run_put_back_retry(std::time::Duration::from_secs(after_secs), wanted, start).await;
    });
}

/// A node runs from the pinned engine's folder and that folder lost only
/// btx-cli (btxd is still there): the start adopts the running node instead
/// of refusing it. Anything else missing under a running node is refused, as
/// before: nothing is copied under it.
fn adopt_without_cli(node_running: bool, btxd_present: bool) -> bool {
    node_running && btxd_present
}

/// The launch paths of the pinned engine for a node adopted without btx-cli:
/// btx-cli's path is where it belongs, though it is not there.
fn paths_without_cli(datadir: &Path) -> Option<FaststartResult> {
    paths_without_cli_in(&install_dir(NODE_RELEASE_TAG)?, datadir)
}

fn paths_without_cli_in(root: &Path, datadir: &Path) -> Option<FaststartResult> {
    let btxd = root.join("bin").join(btx_core::platform::exe_name("btxd"));
    btxd.is_file().then(|| FaststartResult {
        btxd,
        btx_cli: root
            .join("bin")
            .join(btx_core::platform::exe_name("btx-cli")),
        faststart_conf: datadir.join("faststart").join("faststart.conf"),
        mining_results_dir: None,
    })
}

/// The launch paths are missing after everything above: before setup that
/// is setup's to do; after it, the engine could not be put back.
fn no_engine_message(setup_done: bool) -> String {
    if setup_done {
        "The node engine is still not installed after it was put back. Press Start node to try \
         again."
            .to_string()
    } else {
        "node binaries not installed yet; run setup first".to_string()
    }
}

/// Put back the pinned engine whose folder lacks btxd or btx-cli
/// (`btx_core::installer::put_back_missing_engine`), from the app's own
/// package, with the window saying "Installing the node engine…".
///
/// Never while a node runs: `node_running` is what the start found (a holder
/// of the node folder, or RPC answering), and a program running from the
/// engine folder counts too. At most once a day by itself
/// (`ENGINE_PUT_BACK_RECORD`); Start node (`owner_asked`) always may. A whole
/// missing engine is setup's copy; a partial one gets only its missing files
/// back, and another build is left as it is.
async fn put_back_pinned_engine(
    app: &AppHandle,
    state: &AppState,
    datadir: &Path,
    profile: &str,
    node_running: bool,
    owner_asked: bool,
) -> Result<(), String> {
    let install_root = install_dir(NODE_RELEASE_TAG).ok_or_else(|| {
        engine_reinstall_failed("this computer has no home folder to install into")
    })?;
    let record = datadir.join(ENGINE_PUT_BACK_RECORD);
    let now = unix_now_secs();
    let last = btx_core::repair_bound::read(&record);
    let in_use = node_running || btx_core::engine_files::process_runs_from(&install_root);
    let refuse = |msg: String| {
        eprintln!("[node-app] {msg}");
        setup_log(datadir, &msg);
        Err(msg)
    };
    match engine_put_back_gate(in_use, last.as_ref(), now, owner_asked) {
        PutBackGate::Go => {}
        PutBackGate::NodeRunning => return refuse(engine_in_use_message(&install_root)),
        PutBackGate::Bounded => {
            let last = last.expect("bounded implies a record");
            // After a failure, this start (an app restart since, say) arms
            // the retry the failure armed, so the node is not left down.
            if let Some(delay) = put_back_retry_delay(Some(&last), now) {
                retry_put_back_later(app, delay);
            }
            return refuse(engine_put_back_bounded(&last));
        }
    }
    set_phase(app, state, NodePhase::Installing).await;
    let resource_dir = app.path().resource_dir().ok();
    let pkg = resolve_bundled_node_pkg(
        resource_dir.as_deref(),
        &[Path::new(env!("CARGO_MANIFEST_DIR"))],
    );
    let note = format!(
        "the node engine {NODE_RELEASE_TAG} in {} is missing btxd or btx-cli; putting it back \
         from the app's own copy{}",
        install_root.display(),
        if owner_asked { " (Start node)" } else { "" }
    );
    eprintln!("[node-app] {note}");
    setup_log(datadir, &note);
    let (root, dd, profile) = (
        install_root.clone(),
        datadir.to_path_buf(),
        profile.to_string(),
    );
    let outcome = tauri::async_runtime::spawn_blocking(move || {
        let conf = btx_core::installer::conf_for_profile(&profile, NODE_RELEASE_TAG);
        btx_core::installer::put_back_missing_engine(
            pkg.as_deref(),
            &root,
            &dd,
            conf,
            cfg!(target_os = "macos"),
        )
        .map_err(|e| e.to_string())
    })
    .await
    .unwrap_or_else(|e| Err(format!("the copy stopped unexpectedly ({e})")));
    use btx_core::installer::PutBack;
    let written = |failed: Option<&str>| {
        let failures = if failed.is_some() {
            btx_core::repair_bound::failures_after(last.as_ref())
        } else {
            0
        };
        if let Err(e) = btx_core::repair_bound::record_attempt(&record, now, failed, failures) {
            setup_log(
                datadir,
                &format!("the record of the engine's reinstall could not be written: {e}"),
            );
        }
    };
    let done = match outcome {
        Ok(PutBack::Installed) => format!(
            "the node engine {NODE_RELEASE_TAG} was installed again in {}",
            install_root.display()
        ),
        Ok(PutBack::Repaired(d)) => format!(
            "the node engine's missing files were copied again into {}: {}",
            install_root.display(),
            d.describe()
        ),
        Ok(PutBack::LeftAlone(why)) => {
            return refuse(format!(
                "The node engine is missing files, and nothing was copied: {why}."
            ))
        }
        Err(e) => {
            written(Some(&e));
            let wait = btx_core::repair_bound::read(&record)
                .map(|a| btx_core::repair_bound::retry_wait(&a))
                .unwrap_or(btx_core::repair_bound::RETRY_AFTER_FAILURE_SECS);
            let failed = format!(
                "the node engine could not be installed again: {e}. It is tried again by itself \
                 in {} min",
                wait / 60
            );
            eprintln!("[node-app] {failed}");
            setup_log(datadir, &failed);
            retry_put_back_later(app, wait);
            return Err(engine_reinstall_failed(&e));
        }
    };
    written(None);
    eprintln!("[node-app] {done}");
    setup_log(datadir, &done);
    Ok(())
}

/// May the start-time check copy files, or only report?
///
/// It copies only when nothing can be running from the engine's folder:
/// nothing holds the node folder (`datadir_holder`: no live process behind
/// `btxd.pid`, of any kind, identified or not) AND nothing answers RPC there
/// (a btxd started by hand leaves no pidfile of ours). A relaunch after a
/// self-update finds its own btxd still running and adopts it, which is the
/// case this exists for: files are never swapped under a running engine.
///
/// On macOS it reports only. A copy there signs the file again, and a
/// cut-off Mach-O is not seen by a size check at all; neither has been run
/// on a Mac, so the Mac session decides when this is switched on.
fn engine_check_mode(
    holder_free: bool,
    rpc_answering: bool,
    macos: bool,
) -> btx_core::engine_files::Mode {
    use btx_core::engine_files::{Mode, NotCopied};
    if !holder_free || rpc_answering {
        Mode::ReportOnly(NotCopied::NodeRunning)
    } else if macos {
        Mode::ReportOnly(NotCopied::MacOs)
    } else {
        Mode::Repair
    }
}

/// What the start-time check of the engine's files leaves in setup.log and
/// the app's own log. Nothing when all is in place, which is every start but
/// a handful.
fn engine_check_note(outcome: &Result<btx_core::engine_files::Check, String>) -> Option<String> {
    use btx_core::engine_files::{name_some, Check, NotCopied};
    match outcome {
        Ok(Check::Complete) => None,
        Ok(Check::Adopted {
            other_build: false, ..
        }) => Some(
            "the node engine's files are all in place; their list is kept in the engine's \
             folder from now on"
                .to_string(),
        ),
        Ok(Check::Adopted {
            other_build: true,
            not_installed,
        }) => Some(format!(
            "the installed node engine is another build of {NODE_RELEASE_TAG} than the one this \
             app carries (file sizes differ), so it is left exactly as it is and its list was \
             written from the folder{}",
            if not_installed.is_empty() {
                String::new()
            } else {
                format!(
                    "; this app's build has {} the installed one does not",
                    name_some(not_installed)
                )
            }
        )),
        Ok(Check::Repaired(damage)) => Some(format!(
            "node engine files were missing or damaged and were copied again from the app's \
             own copy: {}",
            damage.describe()
        )),
        Ok(Check::Found { damage, why }) => Some(format!(
            "node engine files are missing or damaged: {}. Nothing was copied, because {}",
            damage.describe(),
            match why {
                NotCopied::NodeRunning =>
                    "a node is running from that folder; they are put back at the next start \
                     with no node running",
                NotCopied::OtherBuild =>
                    "this app carries another build of the engine than the one installed, and \
                     mixing two builds file by file is worse than either",
                NotCopied::MacOs => "on a Mac the check only reports",
            }
        )),
        Err(e) => Some(format!(
            "the node engine's files could not be checked or put back: {e}"
        )),
    }
}

/// The start-time check of the installed engine
/// (`btx_core::engine_files::check_and_repair`). Never ends the start: when
/// a file is missing and was not put back, the launch that follows fails on
/// it and [`answer_engine_loader_failure`] says which one.
async fn heal_installed_engine(
    app: &AppHandle,
    datadir: &Path,
    mode: btx_core::engine_files::Mode,
) {
    let resource_dir = app.path().resource_dir().ok();
    let Some(pkg) = resolve_bundled_node_pkg(
        resource_dir.as_deref(),
        &[Path::new(env!("CARGO_MANIFEST_DIR"))],
    ) else {
        return;
    };
    let Some(install_root) = install_dir(NODE_RELEASE_TAG) else {
        return;
    };
    let dd = datadir.to_path_buf();
    let outcome = tauri::async_runtime::spawn_blocking(move || {
        btx_core::engine_files::check_and_repair(&pkg, &install_root, &dd, mode)
            .map_err(|e| e.to_string())
    })
    .await
    .unwrap_or_else(|e| Err(format!("the check stopped unexpectedly ({e})")));
    if let Some(note) = engine_check_note(&outcome) {
        eprintln!("[node-app] {note}");
        setup_log(datadir, &note);
    }
}

/// Which folder a loader failure of `btxd` is about, and whether the app's
/// own package is a copy of that engine. The package holds the pinned engine
/// and no other, so it may be copied only over the pinned engine's folder:
/// an older engine a failed update left the node on is named in the message
/// and left as it is.
fn engine_repair_target(btxd: &Path, pinned_root: Option<&Path>) -> (PathBuf, bool) {
    match pinned_root {
        Some(root) if btxd.starts_with(root) => (root.to_path_buf(), true),
        _ => (
            // `<folder>/bin/btxd`.
            btxd.parent()
                .and_then(Path::parent)
                .unwrap_or(btxd)
                .to_path_buf(),
            false,
        ),
    }
}

/// A start ended on the loader's signature
/// (`btx_core::engine_files::answer_loader_failure`, which holds the rules
/// and their tests). `Ok` is the line for the log before the next attempt,
/// `Err` what the person reads.
async fn answer_engine_loader_failure(
    app: &AppHandle,
    datadir: &Path,
    btxd: &Path,
    loader: btx_core::engine_files::LoaderFailure,
) -> Result<String, String> {
    let pinned_root = install_dir(NODE_RELEASE_TAG);
    let (install_root, ours) = engine_repair_target(btxd, pinned_root.as_deref());
    let pkg = if ours {
        let resource_dir = app.path().resource_dir().ok();
        resolve_bundled_node_pkg(
            resource_dir.as_deref(),
            &[Path::new(env!("CARGO_MANIFEST_DIR"))],
        )
    } else {
        None
    };
    let dd = datadir.to_path_buf();
    let fallback = install_root.clone();
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    tauri::async_runtime::spawn_blocking(move || {
        btx_core::engine_files::answer_loader_failure(
            pkg.as_deref(),
            &install_root,
            &dd,
            &loader,
            now_secs,
            env!("CARGO_PKG_VERSION"),
        )
    })
    .await
    .unwrap_or_else(|e| {
        Err(btx_core::engine_files::missing_file_message(
            btx_core::engine_files::MissingFileCase::RepairFailed(&format!(
                "the copy stopped unexpectedly ({e})."
            )),
            None,
            &[],
            &fallback,
        ))
    })
}

#[cfg(test)]
mod engine_file_tests {
    use super::{
        adopt_without_cli, engine_check_mode, engine_check_note, engine_check_wanted,
        engine_in_use_message, engine_put_back_bounded, engine_put_back_gate,
        engine_reinstall_failed, engine_repair_target, missing_engine_not_ours,
        missing_engine_step, no_engine_message, owner_asked_this_start, MissingEngine, PutBackGate,
        NODE_RELEASE_TAG, OWNER_STARTED,
    };
    use super::{
        is_put_back_error, paths_without_cli_in, put_back_retry_delay, retry_should_start,
        run_put_back_retry, NodePhase,
    };
    use btx_core::engine_files::{Check, Damage, Mode, NotCopied};
    use std::path::Path;

    /// Files are copied only with nothing holding the node folder and
    /// nothing answering RPC. Every other combination reports.
    #[test]
    fn the_check_copies_only_when_no_node_can_be_running() {
        let running = Mode::ReportOnly(NotCopied::NodeRunning);
        assert_eq!(engine_check_mode(true, false, false), Mode::Repair);
        // The relaunch after a self-update: the app's own btxd holds the
        // folder and answers.
        assert_eq!(engine_check_mode(false, true, false), running);
        // A holder that is not answering yet (still warming up, or one that
        // could not be identified).
        assert_eq!(engine_check_mode(false, false, false), running);
        // A btxd started by hand: no pidfile of ours, but it answers.
        assert_eq!(engine_check_mode(true, true, false), running);
        // A Mac reports only, and a running node is still the reason given
        // when there is one.
        assert_eq!(
            engine_check_mode(true, false, true),
            Mode::ReportOnly(NotCopied::MacOs)
        );
        assert_eq!(engine_check_mode(false, true, true), running);
    }

    #[test]
    fn the_check_is_for_the_pinned_engine_on_a_computer_that_was_set_up() {
        assert!(engine_check_wanted(NODE_RELEASE_TAG, false, true));
        // An older engine a failed update left the node on: no copy of it.
        assert!(!engine_check_wanted("v0.34.15", false, true));
        // Installed a moment ago by this same start.
        assert!(!engine_check_wanted(NODE_RELEASE_TAG, true, true));
        // Setup never ran.
        assert!(!engine_check_wanted(NODE_RELEASE_TAG, false, false));
    }

    #[test]
    fn the_check_is_silent_when_all_is_in_place_and_says_why_it_copied_nothing() {
        assert_eq!(engine_check_note(&Ok(Check::Complete)), None);
        let adopted = engine_check_note(&Ok(Check::Adopted {
            other_build: false,
            not_installed: vec![],
        }))
        .unwrap();
        assert!(adopted.contains("all in place"), "{adopted}");

        let other = engine_check_note(&Ok(Check::Adopted {
            other_build: true,
            not_installed: vec!["bin/new-tool".into()],
        }))
        .unwrap();
        assert!(other.contains("another build"), "{other}");
        assert!(other.contains("left exactly as it is"), "{other}");
        assert!(other.contains("1 file (bin/new-tool)"), "{other}");

        let damage = Damage {
            missing: vec!["bin/python314.dll".into()],
            wrong_size: vec![],
        };
        let repaired = engine_check_note(&Ok(Check::Repaired(damage.clone()))).unwrap();
        assert!(
            repaired.ends_with("copied again from the app's own copy: 1 file (bin/python314.dll)"),
            "{repaired}"
        );
        for (why, word) in [
            (NotCopied::NodeRunning, "a node is running from that folder"),
            (NotCopied::OtherBuild, "another build of the engine"),
            (NotCopied::MacOs, "on a Mac"),
        ] {
            let found = engine_check_note(&Ok(Check::Found {
                damage: damage.clone(),
                why,
            }))
            .unwrap();
            assert!(found.contains("1 file (bin/python314.dll)"), "{found}");
            assert!(found.contains("Nothing was copied"), "{found}");
            assert!(found.contains(word), "{found}");
        }
        let failed = engine_check_note(&Err("disk error: no room".into())).unwrap();
        assert!(failed.ends_with("could not be checked or put back: disk error: no room"));
    }

    /// The package is the pinned engine's. It must never be copied over the
    /// folder of another engine.
    #[test]
    fn only_the_pinned_engines_folder_is_one_the_package_may_be_copied_over() {
        let pinned = Path::new("/h/.local/btx/v0.34.16/linux-x86_64");
        assert_eq!(
            engine_repair_target(&pinned.join("bin").join("btxd"), Some(pinned)),
            (pinned.to_path_buf(), true)
        );
        // The engine a failed update left the node on.
        let old = Path::new("/h/.local/btx/v0.34.15/linux-x86_64");
        assert_eq!(
            engine_repair_target(&old.join("bin").join("btxd"), Some(pinned)),
            (old.to_path_buf(), false)
        );
        // No home folder to resolve the pin against.
        assert_eq!(
            engine_repair_target(&old.join("bin").join("btxd"), None),
            (old.to_path_buf(), false)
        );
    }

    /// The 2026-11-26 click run: setup done, the engine folder deleted, and
    /// the start stopped on "run setup first". The pinned engine is installed
    /// again wherever setup ran; another engine is named, not copied over.
    #[test]
    fn a_missing_engine_is_installed_again_where_setup_ran() {
        assert_eq!(
            missing_engine_step(NODE_RELEASE_TAG, true),
            MissingEngine::Reinstall
        );
        assert_eq!(
            missing_engine_step(NODE_RELEASE_TAG, false),
            MissingEngine::NotSetUp
        );
        assert_eq!(
            missing_engine_step("v0.34.15", true),
            MissingEngine::NotOurs
        );
        let other = missing_engine_not_ours("v0.34.15");
        assert!(
            other.contains("v0.34.15") && other.contains(NODE_RELEASE_TAG),
            "{other}"
        );
        assert!(other.contains("Press Start node"), "{other}");
    }

    /// A reinstall that fails says the copy's own reason and how to retry,
    /// never "run setup first", which the window has no button for.
    #[test]
    fn a_failed_reinstall_says_why_and_how_to_try_again() {
        let msg = engine_reinstall_failed(
            "disk error: the engine needs 700 MiB in /h/.local/btx and there are 12 MiB free.",
        );
        assert!(
            msg.contains("there are 12 MiB free. Press Start node to try again."),
            "{msg}"
        );
        assert!(msg.starts_with("The node engine is missing and could not be installed again"));
        assert!(!msg.to_lowercase().contains("run setup"), "{msg}");
        assert!(!msg.contains(".."), "{msg}");
    }

    /// Putting the engine back waits for no node to run, whoever asks, and
    /// is bounded to once a day by itself: the record is a file, so a new
    /// run of the app (a new read) sees the last attempt. Start node may.
    #[test]
    fn a_put_back_waits_for_no_node_and_is_bounded_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("easynode-engine-reinstall");
        let now = 1_795_720_000;
        assert_eq!(
            engine_put_back_gate(true, None, now, true),
            PutBackGate::NodeRunning
        );
        assert_eq!(
            engine_put_back_gate(false, None, now, false),
            PutBackGate::Go
        );
        btx_core::repair_bound::record(&record, now, None).unwrap();
        let last = btx_core::repair_bound::read(&record);
        assert_eq!(
            engine_put_back_gate(false, last.as_ref(), now + 600, false),
            PutBackGate::Bounded
        );
        assert_eq!(
            engine_put_back_gate(false, last.as_ref(), now + 600, true),
            PutBackGate::Go,
            "Start node"
        );
        assert_eq!(
            engine_put_back_gate(true, last.as_ref(), now + 600, true),
            PutBackGate::NodeRunning
        );
        assert_eq!(
            engine_put_back_gate(
                false,
                last.as_ref(),
                now + btx_core::repair_bound::WINDOW_SECS,
                false
            ),
            PutBackGate::Go
        );
        let msg = engine_put_back_bounded(last.as_ref().unwrap());
        assert!(
            msg.contains("Press Start node to put it back now."),
            "{msg}"
        );
        let busy = engine_in_use_message(std::path::Path::new("/h/.local/btx/v0.34.16/x"));
        assert!(busy.contains("nothing was copied while it runs"), "{busy}");
    }

    /// #249: a put-back that FAILED is tried again in 15 minutes, then 30,
    /// not after a day, and its message does not say it "was put back".
    /// Read from the record file, as the next start reads it.
    #[test]
    fn a_failed_put_back_is_retried_soon_and_says_it_failed() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("easynode-engine-reinstall");
        let now = 1_795_720_000;
        let wait = btx_core::repair_bound::RETRY_AFTER_FAILURE_SECS;
        btx_core::repair_bound::record_attempt(&record, now, Some("disk error: no room"), 1)
            .unwrap();
        let last = btx_core::repair_bound::read(&record);
        assert_eq!(
            engine_put_back_gate(false, last.as_ref(), now + wait - 1, false),
            PutBackGate::Bounded
        );
        assert_eq!(
            engine_put_back_gate(false, last.as_ref(), now + wait, false),
            PutBackGate::Go
        );
        let msg = engine_put_back_bounded(last.as_ref().unwrap());
        assert!(msg.contains("putting it back failed at"), "{msg}");
        assert!(msg.contains("(disk error: no room)"), "{msg}");
        assert!(!msg.contains("was put back"), "{msg}");
        // A second failure in a row waits twice as long.
        let n = btx_core::repair_bound::failures_after(last.as_ref());
        btx_core::repair_bound::record_attempt(&record, now, Some("x"), n).unwrap();
        let last = btx_core::repair_bound::read(&record);
        assert_eq!(
            engine_put_back_gate(false, last.as_ref(), now + wait, false),
            PutBackGate::Bounded
        );
        assert_eq!(
            engine_put_back_gate(false, last.as_ref(), now + 2 * wait, false),
            PutBackGate::Go
        );
    }

    /// #249: only the node folder losing btx-cli alone, with a node running,
    /// adopts that node; the paths it is adopted with point btxd at the
    /// folder and btx-cli where it belongs.
    #[test]
    fn a_running_node_that_lost_only_btx_cli_is_adopted() {
        assert!(adopt_without_cli(true, true));
        assert!(!adopt_without_cli(true, false), "btxd gone too: refused");
        assert!(!adopt_without_cli(false, true), "nothing runs: put back");

        // The paths it is adopted with: the folder's btxd, btx-cli where it
        // belongs (not there), the node's own conf.
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("v0.34.16").join("plat");
        let datadir = home.path().join("dd");
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        assert!(
            paths_without_cli_in(&root, &datadir).is_none(),
            "no btxd: nothing to adopt with"
        );
        let btxd = bin.join(btx_core::platform::exe_name("btxd"));
        std::fs::write(&btxd, b"engine").unwrap();
        let paths = paths_without_cli_in(&root, &datadir).unwrap();
        assert_eq!(paths.btxd, btxd);
        assert_eq!(
            paths.btx_cli,
            bin.join(btx_core::platform::exe_name("btx-cli"))
        );
        assert!(!paths.btx_cli.exists());
        assert_eq!(
            paths.faststart_conf,
            datadir.join("faststart").join("faststart.conf")
        );
        assert!(adopt_without_cli(true, paths.btxd.is_file()));
    }

    /// #252 review: a put-back failed, the app restarted (only the record
    /// is left), the start is refused by the backoff, and the timer it arms
    /// fires and starts the node. A success record arms nothing, and the
    /// timer never starts over another error or a running node.
    #[tokio::test]
    async fn a_failed_put_back_is_retried_after_an_app_restart() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("easynode-engine-reinstall");
        let failed_at = 1_795_720_000;
        let wait = btx_core::repair_bound::RETRY_AFTER_FAILURE_SECS;
        btx_core::repair_bound::record_attempt(&record, failed_at, Some("disk error: no room"), 1)
            .unwrap();

        // The restarted app: one second before the backoff ends.
        let now = failed_at + wait - 1;
        let last = btx_core::repair_bound::read(&record);
        assert_eq!(
            engine_put_back_gate(false, last.as_ref(), now, false),
            PutBackGate::Bounded
        );
        let delay = put_back_retry_delay(last.as_ref(), now).expect("a retry is armed");
        assert_eq!(delay, 1);
        let shown = NodePhase::Error {
            message: engine_put_back_bounded(last.as_ref().unwrap()),
        };
        let started = AtomicBool::new(false);
        let began = std::time::Instant::now();
        run_put_back_retry(
            std::time::Duration::from_secs(delay),
            async { retry_should_start(false, false, &shown) },
            async { started.store(true, Ordering::SeqCst) },
        )
        .await;
        assert!(started.load(Ordering::SeqCst), "the node was started");
        assert!(began.elapsed() >= std::time::Duration::from_secs(1));
        // At that time the backoff allows the start the timer makes.
        assert_eq!(
            engine_put_back_gate(false, last.as_ref(), now + delay, false),
            PutBackGate::Go
        );

        // Not over another error, a running node, or a quit.
        let other = NodePhase::Error {
            message: "The node stopped responding. Press Start to relaunch it.".into(),
        };
        assert!(!retry_should_start(false, false, &other));
        assert!(!retry_should_start(false, true, &shown));
        assert!(!retry_should_start(true, false, &shown));
        let not_started = AtomicBool::new(false);
        run_put_back_retry(
            std::time::Duration::from_millis(1),
            async { retry_should_start(false, false, &other) },
            async { not_started.store(true, Ordering::SeqCst) },
        )
        .await;
        assert!(!not_started.load(Ordering::SeqCst));
        // And the immediate failure's own message is the put-back's too.
        assert!(is_put_back_error(&engine_reinstall_failed(
            "disk error: no room"
        )));

        // A put-back that succeeded (something removed the engine since)
        // arms no retry: that is the day-long bound, by design.
        btx_core::repair_bound::record(&record, failed_at, None).unwrap();
        assert_eq!(
            put_back_retry_delay(btx_core::repair_bound::read(&record).as_ref(), now),
            None
        );
    }

    /// #249: the owner's Start node is seen only by the start it began. An
    /// automatic start running at the same moment on another task does not
    /// take it.
    #[tokio::test]
    async fn only_the_start_the_owner_began_counts_as_asked() {
        let owner = OWNER_STARTED.scope(true, async {
            tokio::task::yield_now().await;
            let first = owner_asked_this_start();
            tokio::task::yield_now().await;
            (first, owner_asked_this_start())
        });
        let automatic = async {
            tokio::task::yield_now().await;
            let first = owner_asked_this_start();
            tokio::task::yield_now().await;
            (first, owner_asked_this_start())
        };
        let (o, a) = tokio::join!(owner, automatic);
        assert_eq!(o, (true, true));
        assert_eq!(a, (false, false));
        let spawned = tokio::spawn(async { owner_asked_this_start() });
        assert!(!spawned.await.unwrap());
    }

    /// Before setup the answer is still setup's; after it, never.
    #[test]
    fn without_setup_a_missing_engine_is_still_setups_to_install() {
        assert_eq!(
            missing_engine_step(NODE_RELEASE_TAG, false),
            MissingEngine::NotSetUp
        );
        assert!(no_engine_message(false).contains("run setup first"));
        let after = no_engine_message(true);
        assert!(!after.contains("run setup"), "{after}");
        assert!(after.contains("Press Start node"), "{after}");
    }

    /// Wiring only; the decisions are tested above and in
    /// `btx_core::engine_files`. The start asks who holds the node folder
    /// before the check may copy, and the launch loop honours a Stop before
    /// it answers a loader failure.
    #[test]
    fn the_holder_is_asked_before_the_check_and_a_stop_before_the_copy() {
        let src = include_str!("commands.rs");
        // Put together here so that this test's own text is not what the
        // other tests in this file find when they look for the functions.
        let start = src
            .split(concat!("\nasync fn start_node", "_once("))
            .nth(1)
            .expect("start_node_once is in this file");
        let holder = start
            .find("btx_core::node::datadir_holder(&datadir).await == DatadirHolder::Free")
            .expect("the holder is asked");
        let heal = start
            .find("heal_installed_engine(app, &datadir, mode).await;")
            .expect("the check");
        let resolve = start
            .find("returning_launch_paths(&datadir, &tag)")
            .expect("the launch paths");
        assert!(holder < heal && heal < resolve);

        let spawn_fn = src
            .split(concat!("\nasync fn spawn_node_with", "_lock_retry("))
            .nth(1)
            .and_then(|s| s.split("\nfn spawn_warmup_watcher(").next())
            .expect("the launch loop is in this file");
        let answer = spawn_fn
            .find("btx_core::engine_files::loader_failure(&tail, exit_code)")
            .expect("the loop reads the loader's signature");
        let ordinary = spawn_fn
            .find("let when = exit_when(exited_after_watch, exited_warming);")
            .expect("the ordinary exit line");
        assert!(answer < ordinary);
        let block = &spawn_fn[answer..ordinary];
        let stop_check = block
            .find("stopped_since(start_gen")
            .expect("a Stop is honoured");
        let copy = block
            .find("answer_engine_loader_failure(")
            .expect("the copy");
        assert!(stop_check < copy);
        assert!(block.contains("after_failed_launch(datadir, said)"));
    }
}

/// Spawn btxd with the datadir-lock discipline the 2026-08-12 self-update
/// failure demanded: make sure any unmanaged holder has actually RELEASED the
/// lock (graceful stop + bounded wait, force-kill only as a last resort),
/// spawn, then watch the child briefly — a btxd that lost a residual lock
/// race dies in under a second, and burning the full 3-minute RPC wait on a
/// dead child is exactly how the old flow ended with no node running at all.
/// Bounded attempts, then an honest error.
async fn spawn_node_with_lock_retry(
    app: &AppHandle,
    state: &AppState,
    datadir: &Path,
    paths: &FaststartResult,
    launched: &std::sync::atomic::AtomicBool,
    engine_failure: &std::sync::Mutex<Option<EngineFailure>>,
) -> Result<RpcClient, String> {
    // How the last attempt's btxd ended, when it exited.
    let mut last_exit: Option<String> = None;
    // A Stop moves this; see `stopped_since`.
    let start_gen = state.refresher_gen.load(Ordering::SeqCst);
    for attempt in 1..=LAUNCH_ATTEMPTS {
        // A quit that started mid-retry must win: spawning after the graceful
        // quit's stop pass has already run would orphan a fresh btxd.
        if state.quitting.load(Ordering::SeqCst) {
            return Err("the app is quitting, so the node is not starting".to_string());
        }
        // Whether this attempt had to clear a holder decides two things: the
        // long stop-wait below, and whether the post-spawn survival watch runs
        // at all — a CLEAN datadir can't lose a lock race, so the ordinary
        // boot path keeps its instant hand-off to the RPC wait.
        // Identified, not counted (2026-09-04): a `btxd.pid` whose number has
        // been recycled onto an unrelated process would otherwise cost every
        // attempt the full stop grace — minutes of waiting out a daemon that
        // does not exist — before a spawn that was safe from the first second.
        let raced_holder = btx_core::node::datadir_holder(datadir).await != DatadirHolder::Free;
        if raced_holder {
            eprintln!(
                "[node-app] waiting out the btxd holding this datadir (attempt \
                 {attempt}/{LAUNCH_ATTEMPTS}, up to {}s before force-kill)…",
                UNMANAGED_STOP_GRACE.as_secs()
            );
            // The wait can legitimately run minutes (the previous node's disk
            // flush); a silent "Starting" that long reads as a hang. Surface
            // it the same calm way btxd's own warmup is surfaced.
            set_phase(
                app,
                state,
                NodePhase::Warming {
                    message: "Waiting for the previous node to finish shutting down. If it is \
                              in the middle of checking a block, this can take a while…"
                        .to_string(),
                },
            )
            .await;
            btx_core::node::stop_unmanaged_node(datadir, &paths.btx_cli, UNMANAGED_STOP_GRACE)
                .await;
            set_phase(app, state, NodePhase::Starting).await;
        }

        // Automatic housekeeping on a fresh spawn (btxd is down right here, so
        // the LevelDB deletes and debug.log truncation can't race a writer):
        // strip unused indexes, sweep a loaded snapshot.dat, cap the log. Same
        // launch-reclaim habit as the miner. First attempt only — a retry's
        // job is the lock, not more housekeeping.
        if attempt == 1 {
            // A snapshot the app refused that a stop, a quit, a second
            // refusal in one run or a failed move left in place goes aside
            // now, before the loaded flag below is read (it would let the
            // reclaim sweep the compiled snapshot the node then needs) and
            // before the launch reads the pin rule's file.
            honour_pending_set_aside(datadir)?;
            let dd = datadir.to_path_buf();
            let conf = paths.faststart_conf.clone();
            let loaded = NodeAppSettings::load(datadir).snapshot_loaded;
            let report = tauri::async_runtime::spawn_blocking(move || {
                btx_core::disk::reclaim_disk(&dd, &conf, loaded)
            })
            .await
            .unwrap_or_default();
            if report.freed_mb > 0 || !report.items.is_empty() {
                eprintln!(
                    "[node-app] auto-reclaimed {} MB on start ({})",
                    report.freed_mb,
                    report.items.join(", ")
                );
            }
        }

        // A marked mirror launch counts as failed only from here on
        // (`mirror_launch_failed`): btxd is being started.
        launched.store(true, Ordering::SeqCst);
        // debug.log is appended across runs; its length now marks where this
        // launch's own lines begin, for the timeout's "last doing" sentence.
        let log_offset = btx_core::node::debug_log_len(datadir);
        let mut controller = NodeController::new();
        controller
            .start(
                &paths.btxd,
                datadir,
                &paths.faststart_conf,
                node_backend(),
                &paths.btx_cli,
            )
            .await
            .map_err(|e| {
                // The engine's file could not be run at all. A disk too full
                // to start a node on is refused before anything is run, and
                // is not that.
                if !matches!(e, AppError::Disk(_)) {
                    note_engine_failure(engine_failure, EngineFailure::CouldNotRun);
                }
                format!("couldn't start the node: {e}")
            })?;
        // The arguments this attempt ran with, for the read-block recovery:
        // whether it ran as a trusted mirror is read from what ran.
        let launch_args = controller.launch_args().to_vec();
        // Did this launch run the engine's GPU check before RPC? Read from the
        // arguments it actually passed, for the GPU-hang fallback below.
        let gpu_check_launch =
            btx_core::node::launch_runs_gpu_check(node_backend(), controller.launch_args());
        // "graphics chip" on a Mac, "graphics card" elsewhere (final review M7).
        let gpu_word = btx_core::node::graphics_word(node_backend());
        // Park the controller in the shared slot BEFORE the survival watch so
        // a quit landing inside the watch still finds — and gracefully stops —
        // the child instead of orphaning it.
        *state.node.lock().await = Some(controller);

        // Watch the child on EVERY attempt, not just one that cleared a holder.
        //
        // This used to be `if !raced_holder { true }`, on the reasoning that a
        // clean datadir cannot lose a lock race. True, and beside the point: a
        // lock race is not the only thing that kills btxd inside a second. An
        // engine that refuses to start as a MatMul consensus validator exits
        // during init too, and skipping the watch sent that case into the full
        // RPC wait — three silent minutes ending in "the node didn't become
        // ready", which names neither the cause nor the fix.
        //
        // The cost is bounded and small: `LAUNCH_SURVIVAL_WATCH` (5s) against
        // an RPC budget of 180s plus warmup, and only on a start that is
        // already underway. This function's own doc comment argued for exactly
        // this ("burning the full 3-minute RPC wait on a dead child is exactly
        // how the old flow ended with no node running at all"); the code just
        // scoped it too narrowly.
        let survived = {
            let mut guard = state.node.lock().await;
            match guard.as_mut() {
                Some(c) => {
                    btx_core::node::child_survives_launch_watch(c, LAUNCH_SURVIVAL_WATCH).await
                }
                // The slot emptied under us: a stop/quit took the node — done.
                None => return Err("the node was stopped while it was starting".to_string()),
            }
        };
        // Surviving the watch is not the same as starting. Engine v0.34.12
        // runs its GPU readiness (init.cpp:2928) and opens the attestation
        // archive (init.cpp:2888-2900) before it binds RPC (init.cpp:3102),
        // which on a CUDA consensus host takes well over the 5 s watch. So
        // the RPC wait watches the child too, and a btxd that dies inside it
        // goes down the same path as one that died inside the watch: its log
        // read, the chip-refusal fallback, the next attempt. Before
        // 2026-10-01 the wait never looked, and Zan's two Linux nodes sat
        // three minutes on a dead process each start and then said only "no
        // .cookie yet".
        let mut exited_after_watch = false;
        let mut exited_warming = false;
        if survived {
            spawn_warmup_watcher(app.clone(), state, datadir.to_path_buf());
            // Asked once per poll; see `slot_child_gone` for why a held slot
            // reads as still there.
            let node_slot = state.node.clone();
            let child_gone = move || slot_child_gone(&node_slot);
            let mut wait = wait_for_node_rpc_watching(
                datadir,
                &rpc_url(datadir),
                RPC_WAIT_POLLS,
                RPC_WAIT_POLL_MS,
                RPC_WAIT_WARMUP_POLLS,
                child_gone,
            )
            .await;
            let mut slot_empty = state.node.lock().await.is_none();
            let mut waited_secs = RPC_WAIT_POLLS as u64 * RPC_WAIT_POLL_MS / 1000;
            // Slow in the GPU check is not stuck in it (Task A review M3):
            // one bounded extension, said on screen, before anything is
            // stopped or moved.
            let stage = btx_core::node::pre_rpc_stage(&btx_core::node::debug_log_since(
                datadir, log_offset,
            ));
            if extends_for_gpu_check(gpu_check_launch, &wait, slot_empty, stage) {
                let extra_secs = GPU_CHECK_EXTRA_POLLS as u64 * RPC_WAIT_POLL_MS / 1000;
                let msg = format!(
                    "the node engine is still in its {gpu_word} check after {waited_secs}s; \
                     waiting up to {extra_secs}s more before deciding"
                );
                eprintln!("[node-app] {msg}");
                setup_log(datadir, &msg);
                let note = NodePhase::Warming {
                    message: gpu_check_warming(gpu_word),
                };
                set_phase(app, state, note.clone()).await;
                // The extension's ten minutes were sized at normal priority
                // (2.75x the slowest measured check); the background policy
                // makes the check 1.5-2.1x slower. So past the ordinary wait
                // the engine gets the chip at normal priority, and a slow Mac
                // is never moved to following signatures because of the
                // policy (docs/mac-engine-priority.md).
                hold_engine_normal(&state.node, "its GPU check runs past the ordinary wait").await;
                let node_slot = state.node.clone();
                wait = wait_for_node_rpc_watching(
                    datadir,
                    &rpc_url(datadir),
                    GPU_CHECK_EXTRA_POLLS,
                    RPC_WAIT_POLL_MS,
                    RPC_WAIT_WARMUP_POLLS,
                    move || slot_child_gone(&node_slot),
                )
                .await;
                slot_empty = state.node.lock().await.is_none();
                waited_secs += extra_secs;
                // Back to Starting only if nothing else (a stop, the warmup
                // watcher) has taken the phase meanwhile.
                let still_ours = *state.phase.lock().await == note;
                if still_ours {
                    set_phase(app, state, NodePhase::Starting).await;
                }
            }
            match (after_rpc_wait(&wait, slot_empty), wait) {
                (AfterRpcWait::Ready, RpcWait::Ready(client)) => {
                    // RPC is up: the GPU check is over, so a hold it took
                    // ends here.
                    release_engine_hold(&state.node).await;
                    return Ok(client);
                }
                (AfterRpcWait::StoppedMeanwhile, _) => {
                    return Err("the node was stopped while it was starting".to_string())
                }
                (AfterRpcWait::StopAlive { graceful }, RpcWait::TimedOut { last, .. }) => {
                    // What the engine was doing, read BEFORE it is stopped:
                    // afterwards the last line is its own "Shutdown: done"
                    // (Task A review I1).
                    let since = btx_core::node::debug_log_since(datadir, log_offset);
                    // Never leave a live btxd behind the error, and never
                    // leave the slot holding a start that did not happen.
                    // Stopped while the slot is held (review M2): a Quit
                    // meanwhile waits for this stop instead of finding the
                    // slot empty and leaving the process behind.
                    let mut slot = state.node.lock().await;
                    let Some(c) = slot.as_mut() else {
                        return Err("the node was stopped while it was starting".to_string());
                    };
                    let stopped = if graceful {
                        // It answered warmup, so its RPC is up and the
                        // graceful stop (btx-cli, flush grace) reaches it.
                        let _ = c.stop(&paths.btx_cli, datadir).await;
                        None
                    } else {
                        let outcome = c.stop_without_rpc_outcome(NO_RPC_STOP_GRACE).await;
                        eprintln!(
                            "[node-app] btxd never opened its RPC in {waited_secs}s; stopped it \
                             ({})",
                            match outcome {
                                btx_core::node::NoRpcStop::OnSigterm => "it exited on SIGTERM",
                                btx_core::node::NoRpcStop::Killed => "it had to be killed",
                                btx_core::node::NoRpcStop::StillRunning => {
                                    "it is still there after the kill"
                                }
                            },
                        );
                        Some(outcome)
                    };
                    // A validating start stuck in the engine's GPU check
                    // (0.7.1, the leading reading of Zan's two NVIDIA nodes):
                    // the step has no timeout, and a card that hung once can
                    // hang it on every start. A mirror launch does no GPU
                    // work before RPC, so the same machine can still start
                    // and follow signatures. The record keeps it that way
                    // until an engine upgrade or the owner's "check blocks".
                    let stuck =
                        !graceful && btx_core::node::stuck_in_gpu_check(gpu_check_launch, &since);
                    let mut next = after_no_rpc_timeout(
                        stuck,
                        stopped,
                        btx_core::node::trusted_mirror_override(),
                    );
                    if next == AfterNoRpcTimeout::RestartComputer {
                        // Outlived the kill. A wedged NVIDIA card can take
                        // well over 5 s to let a killed process go while the
                        // driver tears its context down, so it is watched for
                        // a minute, still from the slot, before a restart of
                        // the computer is asked for (final review I1).
                        let note = NodePhase::Warming {
                            message: driver_release_warming(gpu_word),
                        };
                        set_phase(app, state, note.clone()).await;
                        let gone = c.wait_after_kill(DRIVER_RELEASE_WAIT).await;
                        if !gone {
                            // Remembered so a Start without a reboot names
                            // it again (final review M8).
                            if let Some(pid) = c.child_pid() {
                                GPU_HELD_PID.store(pid, Ordering::SeqCst);
                            }
                        }
                        let still_ours = *state.phase.lock().await == note;
                        if still_ours {
                            set_phase(app, state, NodePhase::Starting).await;
                        }
                        eprintln!(
                            "[node-app] the btxd that outlived the kill {} within {}s",
                            if gone { "exited" } else { "is still there" },
                            DRIVER_RELEASE_WAIT.as_secs()
                        );
                        next = after_driver_wait(true, !gone);
                    }
                    *slot = None;
                    drop(slot);
                    if next != AfterNoRpcTimeout::Fail {
                        btx_core::node::record_gpu_start_hung(datadir, node_backend());
                        // The next launch is a mirror, and a mirror holds no
                        // key: the key line written for the validating
                        // launch comes out, as after the Mac's refusal.
                        let (applies_here, pubkey) = signer_after_chip_refusal(
                            &paths.btxd,
                            datadir,
                            &paths.faststart_conf,
                            node_backend(),
                            NodeAppSettings::load(datadir).signer_enabled,
                        );
                        *state.signer_applies_here.lock().await = Some(applies_here);
                        *state.signer_pubkey.lock().await = pubkey;
                    }
                    match next {
                        AfterNoRpcTimeout::RetryAsMirror => {
                            let msg = format!(
                                "This machine's {gpu_word} did not finish the node engine's \
                                 start-up check in {waited_secs}s, so the node was stopped and \
                                 now starts following signatures (attempt \
                                 {attempt}/{LAUNCH_ATTEMPTS}). Check blocks in Settings tries \
                                 it again."
                            );
                            eprintln!("[node-app] {msg}");
                            setup_log(datadir, &msg);
                            if stopped_since(start_gen, state.refresher_gen.load(Ordering::SeqCst))
                            {
                                return Err(
                                    "the node was stopped while it was starting".to_string()
                                );
                            }
                            if !mirror_attempt_left(attempt) {
                                return Err(gpu_hung_on_last_attempt(gpu_word));
                            }
                            // It did not exit on its own; no exit to quote.
                            last_exit = None;
                            continue;
                        }
                        AfterNoRpcTimeout::RestartComputer => {
                            let msg = format!(
                                "This machine's {gpu_word} did not finish the node engine's \
                                 start-up check, and the stopped node is still held by the \
                                 graphics driver, so nothing new was started. After a restart \
                                 of the computer the node follows signatures."
                            );
                            eprintln!("[node-app] {msg}");
                            setup_log(datadir, &msg);
                            // Disarmed as on the pre-launch path above: a Stop or
                            // Quit after this error must not wait out a stop grace
                            // on a btxd nothing can free.
                            *state.launch.lock().await = None;
                            return Err(gpu_holds_node_error(gpu_word));
                        }
                        AfterNoRpcTimeout::Fail => {}
                    }
                    let doing = btx_core::node::last_log_line(&since);
                    let said = rpc_timeout_error(&last, doing.as_deref(), stopped, datadir);
                    let made = said.clone();
                    let ended =
                        crate::read_block_recovery::after_failed_launch(datadir, said).await;
                    // An engine that answered "warming up" through the whole
                    // wait is working, slowly, on this chain data; one that
                    // never opened its RPC did not come up.
                    if !graceful {
                        engine_did_not_come_up(
                            engine_failure,
                            EngineFailure::NeverAnswered,
                            &made,
                            &ended,
                        );
                    }
                    return Err(ended);
                }
                // `after_rpc_wait` maps each outcome to exactly one of these,
                // so what is left is an exit: fall through to the exit path.
                (_, RpcWait::Exited { warming, .. }) => {
                    exited_after_watch = true;
                    exited_warming = warming;
                }
                _ => exited_after_watch = true,
            }
        }
        // How it ended, kept for the cause sentence when its log names
        // nothing (Task A review M4).
        let exit_status = state
            .node
            .lock()
            .await
            .take()
            .and_then(|mut c| c.exit_status());
        let exit_code = exit_status.and_then(|s| s.code());
        last_exit = exit_status.map(btx_core::node::describe_exit);

        // Did the engine refuse to be an independent MatMul consensus
        // validator on this machine? That is not a lock race and retrying it
        // unchanged fails identically three times. Record the verdict so
        // `build_node_command` adds the trusted-mirror flags, and let the loop
        // take the next attempt — which is the one that starts.
        //
        // Measured on an Apple M5 (Mac17,2) against btxd v0.33.4.1: upstream's
        // golden manifest carries `metal|m4_class` and nothing for `m5_class`,
        // so consensus mode exits during init while the same binary with
        // `-matmulvalidation=trusted` reaches "Done loading". v0.33.3 behaves
        // the same, so this covers the engine already in the field as well.
        let tail = btx_core::node::node_log_tail(datadir, 64 * 1024);
        if btx_core::node::log_shows_matmul_consensus_refused(&tail)
            && !btx_core::node::matmul_consensus_was_refused(datadir)
        {
            btx_core::node::record_matmul_consensus_refused(datadir);
            // The retry is a mirror, and a mirror holds no key: without this
            // the key line written for the consensus launch stays in the conf
            // and attempts 2 and 3 exit too (`signer_after_chip_refusal`).
            let (applies_here, pubkey) = signer_after_chip_refusal(
                &paths.btxd,
                datadir,
                &paths.faststart_conf,
                node_backend(),
                NodeAppSettings::load(datadir).signer_enabled,
            );
            *state.signer_applies_here.lock().await = Some(applies_here);
            *state.signer_pubkey.lock().await = pubkey;
            eprintln!(
                "[node-app] this Mac has no reviewed ExactReplay golden in the bundled \
                 engine, so btxd refused to start as an independent consensus validator. \
                 Retrying as a trusted mirror (attempt {attempt}/{LAUNCH_ATTEMPTS})."
            );
            if stopped_since(start_gen, state.refresher_gen.load(Ordering::SeqCst)) {
                return Err("the node was stopped while it was starting".to_string());
            }
            continue;
        }

        // SwapNet did not start (`btx_core::swapnet::start_failure`): btxd
        // 0.34.17+ stops at init with "SwapNet could not start (...)", and
        // starting it again unchanged ends the same way every time. So
        // SwapNet is held back, which stops the retries for this cause, and
        // this start goes on without it: the marker is cleared, so the next
        // attempt launches with -swapnet=0 (the owner's rule that a node
        // comes back by itself). The switch stays where the owner put it;
        // the card says, in this app's words and with SwapNet's own reason,
        // that SwapNet could not start and that switching it off and on in
        // Settings tries again.
        if launch_args.iter().any(|a| a == "-swapnet=1") {
            let since = btx_core::node::debug_log_since(datadir, log_offset);
            if let Some(why) = btx_core::swapnet::start_failure(&tail)
                .or_else(|| btx_core::swapnet::start_failure(&since))
            {
                let said = btx_core::swapnet::start_failure_sentence(&why);
                eprintln!("[node-app] {said}");
                setup_log(datadir, &said);
                let held = btx_core::swapnet::hold_back(datadir, &why)
                    .and_then(|()| btx_core::swapnet::set_wanted(datadir, None));
                if let Err(e) = held {
                    let msg = format!("SwapNet could not be held back after it failed: {e}");
                    setup_log(datadir, &msg);
                    return Err(format!("{said} {msg}"));
                }
                if stopped_since(start_gen, state.refresher_gen.load(Ordering::SeqCst)) {
                    return Err("the node was stopped while it was starting".to_string());
                }
                continue;
            }
        }

        // The engine's "Failed to read block" fatal: every start after it
        // dies the same way, so retrying unchanged cannot help. The ladder
        // takes its next rung (and this start begins again from the top) or
        // rolls back; either way this start ends here. The log is this
        // attempt's alone (rotated per run).
        if btx_core::node::log_shows_read_block_fatal(&tail) {
            if stopped_since(start_gen, state.refresher_gen.load(Ordering::SeqCst)) {
                return Err("the node was stopped while it was starting".to_string());
            }
            let rw_conf = datadir.join("btx_rw.conf");
            let said = crate::read_block_recovery::after_fatal(
                app,
                state,
                datadir,
                &launch_args,
                &[paths.faststart_conf.as_path(), rw_conf.as_path()],
            )
            .await;
            return Err(said);
        }

        // The operating system could not load a file the engine needs: the
        // loader's line in the log, or one of the exit codes that mean it
        // (Windows names no file, only 0xC0000135). Starting again unchanged
        // ends the same way three times, and "it exited with code
        // -1073741515" names neither the cause nor the fix.
        //
        // `engine_files::answer_loader_failure` decides, and its tests cover
        // each case: a file of the engine's own gets one copy from the app's
        // package and the next attempt launches it; a file that is not the
        // engine's (every engine file in place) gets a sentence and no copy;
        // and a copy already made, in this start or an earlier one, is not
        // made again until a start has worked or a day has passed. That
        // record is a file in the engine's folder, not a variable here.
        if let Some(loader) = btx_core::engine_files::loader_failure(&tail, exit_code) {
            if stopped_since(start_gen, state.refresher_gen.load(Ordering::SeqCst)) {
                return Err("the node was stopped while it was starting".to_string());
            }
            match answer_engine_loader_failure(app, datadir, &paths.btxd, loader).await {
                Ok(line) => {
                    eprintln!("[node-app] {line} (attempt {attempt}/{LAUNCH_ATTEMPTS})");
                    setup_log(datadir, &line);
                    continue;
                }
                Err(said) => {
                    eprintln!("[node-app] {said}");
                    setup_log(datadir, &said);
                    let made = said.clone();
                    let ended =
                        crate::read_block_recovery::after_failed_launch(datadir, said).await;
                    engine_did_not_come_up(
                        engine_failure,
                        EngineFailure::FileNotLoaded,
                        &made,
                        &ended,
                    );
                    return Err(ended);
                }
            }
        }

        let when = exit_when(exited_after_watch, exited_warming);
        eprintln!(
            "[node-app] btxd exited {when}, attempt {attempt}/{LAUNCH_ATTEMPTS}. \
             Cause read from its log: {}",
            btx_core::node::launch_failure_cause_or_exit(&tail, last_exit.as_deref())
                .unwrap_or_else(|| "not recognised, and it printed no error line".to_string()),
        );
    }
    // Report what btxd's own log says, not a guess.
    //
    // This used to end on a fixed sentence blaming the datadir lock, on every
    // early exit, whether or not anything had ever looked at a lock. On
    // 2026-08-31 that sentence was wrong on a real install: nothing held the
    // lock, and btxd had refused because the datadir was pruned while the conf
    // asked to keep every block. btxd had printed both the cause and the fix;
    // the app overwrote them with a cause it had not checked.
    //
    // Re-read the tail here because the one inside the loop is scoped to the
    // attempt that produced it, and the last attempt is the one worth quoting.
    //
    // Nothing recognised no longer means nothing said: the engine's own last
    // error line is quoted (`launch_failure_cause`), then how the last
    // attempt ended, and only with none of those the sentence below.
    let tail = btx_core::node::node_log_tail(datadir, 64 * 1024);
    let cause = btx_core::node::launch_failure_cause_or_exit(&tail, last_exit.as_deref())
        .unwrap_or_else(|| "its log does not say why in a way this app recognises.".to_string());
    let said = format!(
        "the node kept exiting right after launch: {cause} \
         See easybtx-node.log in {} for details.",
        datadir.display()
    );
    let made = said.clone();
    let ended = crate::read_block_recovery::after_failed_launch(datadir, said).await;
    engine_did_not_come_up(
        engine_failure,
        EngineFailure::ExitedBeforeAnswering,
        &made,
        &ended,
    );
    Err(ended)
}

/// While the (long) startup RPC wait runs, surface warmup as a CALM phase:
/// probe the node every 2 s and, whenever it answers RPC_IN_WARMUP (-28),
/// project btxd's own progress line ("Verifying blocks…") into
/// `NodePhase::Warming`. Without this, a long post-crash rebuild sat behind a
/// silent "Starting" until the old 45-min budget expired into a red error —
/// a screenshot of a WORKING node that looked broken. Exits as soon as the
/// RPC is armed (start succeeded), the node slot clears (stop/error), or the
/// warmup probe starts succeeding.
fn spawn_warmup_watcher(app: AppHandle, state: &AppState, datadir: PathBuf) {
    let rpc_slot = state.rpc.clone();
    let node_slot = state.node.clone();
    let phase_slot = state.phase.clone();
    tauri::async_runtime::spawn(async move {
        let cookie = datadir.join(".cookie");
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            if rpc_slot.lock().await.is_some() || node_slot.lock().await.is_none() {
                return; // started, stopped, or errored — the main path owns the phase now
            }
            let Ok(client) = btx_core::rpc::RpcClient::from_cookie(&rpc_url(&datadir), &cookie)
            else {
                continue; // no cookie yet — still booting
            };
            match get_blockchain_info(&client).await {
                Err(AppError::Rpc { code: -28, message }) => {
                    // Only step on Starting/Warming — any other phase means a
                    // later owner (error path, stop) took over: stand down.
                    let mut guard = phase_slot.lock().await;
                    if !matches!(*guard, NodePhase::Starting | NodePhase::Warming { .. }) {
                        return;
                    }
                    let p = NodePhase::Warming { message };
                    *guard = p.clone();
                    drop(guard);
                    crate::tray::reflect_phase(&app, &p);
                }
                Ok(_) => return, // healthy — wait_for_node_rpc lands momentarily
                Err(_) => {}     // transient; keep watching
            }
        }
    });
}

/// "Same chain as other sources" (btx_core::chain_agreement): every
/// `CHECK_EVERY_SECS` while this run lasts, compare this node's block at a
/// height below every tip with the public sources'. Read-only GETs with a
/// short timeout, and display only: nothing it finds changes what the node
/// accepts, its peers or its keys. Ends with the run (the refresher's
/// generation) and does nothing without a node.
fn spawn_chain_agreement_checker(state: &AppState, gen: u64) {
    let gen_counter = state.refresher_gen.clone();
    let rpc_slot = state.rpc.clone();
    let slot = state.chain_agreement.clone();
    tauri::async_runtime::spawn(async move {
        let client = btx_core::chain_agreement::client();
        // The first comparison a minute in, once the node answers; a node
        // still warming up is asked again a minute later, not five.
        let mut wait = 60;
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
            if gen_counter.load(Ordering::SeqCst) != gen {
                return; // superseded by a restart / stop
            }
            let Some(rpc) = rpc_slot.lock().await.clone() else {
                return; // node stopped
            };
            let Ok(chain) = get_blockchain_info(&rpc).await else {
                wait = 60;
                continue;
            };
            wait = btx_core::chain_agreement::CHECK_EVERY_SECS;
            // SwapNet's mode at the next start reads this
            // (`btx_core::swapnet::mode_for`); one more read-only call every
            // five minutes.
            btx_core::swapnet::note_from_node(&rpc, &node_datadir()).await;
            // SwapNet's wallet, which btxd does not reload after a restart;
            // never while the owner has the Wallet switched off.
            if NodeAppSettings::load(&node_datadir()).wallet_enabled {
                if let Some(name) =
                    btx_core::swapnet::keep_wallet_loaded(&rpc, &node_datadir()).await
                {
                    eprintln!(
                        "[node-app] SwapNet: loaded its wallet {name} after the node started"
                    );
                }
            }
            let ask = rpc.clone();
            let agreement = btx_core::chain_agreement::check(
                &client,
                &btx_core::chain_agreement::SOURCES,
                chain.blocks,
                |h| async move {
                    btx_core::rpc::Rpc::call(&ask, "getblockhash", serde_json::json!([h]))
                        .await
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_string))
                },
            )
            .await;
            if gen_counter.load(Ordering::SeqCst) != gen {
                return;
            }
            if let Some(a) = agreement {
                *slot.lock().await = Some(a);
            }
        }
    });
}

/// The status screen's "Same chain as other sources" row: only while the
/// node runs and once a comparison exists. The sentences are the core's.
pub(crate) fn chain_agreement_row(
    running: bool,
    agreement: Option<&btx_core::chain_agreement::Agreement>,
    now: u64,
) -> Option<btx_core::chain_agreement::ScreenRow> {
    if !running {
        return None;
    }
    agreement.map(|a| a.screen(now))
}

/// The status refresher: every 3 s read chain info + chainstates + peers and
/// project them into the phase (Syncing / Ready). Exits when superseded by a
/// newer generation (restart) or when the node is stopped. Repeated RPC
/// failures surface a calm error phase instead of a silent freeze.
///
/// The refresher is also the app's ONE peer-census pipeline (a single
/// getpeerinfo per tick feeds the status cache, the watchdog and the service
/// report) and it arms the stall watchdog ITSELF — it must never depend on
/// the UI polling `get_node_status` for any of its inputs, because with the
/// window hidden nothing polls.
///
/// `bootstrap_launch` arms the one restart it ever makes on its own: the end
/// of a header bootstrap (btx_core::node, HEADER BOOTSTRAP), at the snapshot
/// anchor or after a stall. See [`end_header_bootstrap_with_restart`].
fn spawn_status_refresher(app: AppHandle, state: &AppState, bootstrap_launch: bool) {
    let gen = state.refresher_gen.fetch_add(1, Ordering::SeqCst) + 1;
    let gen_counter = state.refresher_gen.clone();
    let rpc_slot = state.rpc.clone();
    let phase_slot = state.phase.clone();
    let stall_slot = state.stall_verdict.clone();
    let rc_cache_slot = state.rc_status_cache.clone();
    let archive_slot = state.archive_peers_cache.clone();
    let tx_relay_slot = state.tx_relay_cache.clone();
    let nickname_slot = state.peer_nicknames_cache.clone();
    let archive_service_slot = state.archive_service.clone();
    let matmul_trusted_slot = state.matmul_trusted.clone();
    let last_verifier_restart_slot = state.last_verifier_restart.clone();
    let signature_window_slot = state.signature_window.clone();
    let signed_frontier_slot = state.signed_frontier.clone();
    let catch_up_slot = state.catch_up_help.clone();
    let recent_signers_slot = state.recent_signers.clone();
    let signer_pubkey_slot = state.signer_pubkey.clone();
    let signer_offer_slot = state.signer_offer.clone();
    let stats_share_slot = state.stats_share.clone();
    let fork_slot = state.fork.clone();
    let tip_time_slot = state.tip_median_time.clone();
    let engine_warnings_slot = state.engine_warnings.clone();
    let snapshot_network_slot = state.snapshot_network.clone();
    let history_slot = state.history_check.clone();
    let started_from_slot = state.started_from.clone();
    let node_slot = state.node.clone();
    let attached_slot = state.attached_to.clone();
    let anchor = snapshot_spec().anchor_height;
    spawn_chain_agreement_checker(state, gen);

    tauri::async_runtime::spawn(async move {
        // This run's start, for the service report's uptime field (the
        // command layer's started_at lives behind a non-Arc sync Mutex; the
        // refresher is spawned at the same moment, so this is the same
        // clock to within milliseconds).
        let run_started = std::time::Instant::now();
        let mut consecutive_failures: u32 = 0;
        // A bad end of this run's swarm engine is judged once, not at every
        // tick that finds the node silent (`swarm_crash_step`).
        let mut swarm_bad_end_judged = false;
        // The last peer count actually measured this run, so a lost getpeerinfo
        // holds the number instead of claiming zero. Starts at 0, which is the
        // truth before the first successful read.
        let mut last_peers: i64 = 0;
        let mut snapshot_swept = false;
        // The snapshot block's own height, read from its header once per
        // snapshot (btx_core::node_api::refresh_history_check).
        let mut history_base = btx_core::node_api::HistoryBase::default();
        // Trusted-mirror stall watchdog state (Paper 3 §3, progress rule
        // refined — see btx_core::watchdog): while a connectable gap exists,
        // only BLOCK movement is progress; at the frontier and during
        // presync, any change counts. A verdict requires a sustained freeze.
        // Remediation is peer dialling only, rate-limited; a restart is
        // never automated.
        let mut wd_prev_heights: Option<(u64, u64)> = None;
        let mut wd_frozen_since: Option<std::time::Instant> = None;
        let mut wd_last_dial: Option<std::time::Instant> = None;
        let mut wd_last_dial_ok = true;
        // Service report (opt-in, local JSON): write every ~100 ticks (~5 min).
        let mut report_tick: u32 = 0;
        // Offering the public signing key to the directory
        // (`btx_core::checkin`), on a SIGNING node only. One POST every
        // CHECKIN_INTERVAL_SECS, which is 300 ticks at this period; the
        // counter starts near the top so the first offer goes out about a
        // minute in, once the node has peers and real service bits, rather
        // than fifteen minutes after a machine is switched on.
        const CHECKIN_EVERY: u32 = (btx_core::checkin::CHECKIN_INTERVAL_SECS / 3) as u32;
        let mut checkin_tick: u32 = CHECKIN_EVERY.saturating_sub(20);
        // Fork detector state (btx_core::fork). getchaintips is read every
        // FORK_CHECK_EVERY ticks; the headers/blocks gap window and the moment
        // the current verdict was first seen persist across ticks.
        const FORK_CHECK_EVERY: u32 = 10;
        let mut fork_tick: u32 = 0;
        // The adopted node's policy, per pid (`retune_adopted_engine`).
        let mut adopted_policy: Option<(u32, btx_core::engine_priority::EnginePriority)> = None;
        let mut gap_since: Option<(std::time::Instant, u64)> = None;
        let mut fork_first_seen: Option<std::time::Instant> = None;
        let mut fork_tips: Vec<btx_core::fork::ChainTip> = Vec::new();
        // Until getchaintips has answered once this run, `fork_tips` is no
        // read at all, and the catch-up help must not take it for one.
        let mut fork_tips_read = false;
        // Known-invalid blocks (btx_core::known_invalid): refused with
        // invalidateblock on the fork tick until every entry is refused, then
        // not again this run. Off the tick, because on a mirror that followed
        // the refused branch it disconnects every block above it (about 900
        // for the 2026-09-23 split), which outlasts both the tick and the RPC
        // client's 60-second timeout; a timed-out attempt is simply retried,
        // and the retry finds the block already failed and returns at once.
        let refusal_done = Arc::new(std::sync::atomic::AtomicBool::new(
            !btx_core::known_invalid::refusal_enabled(),
        ));
        let refusal_in_flight = Arc::new(std::sync::atomic::AtomicBool::new(false));
        // Refreshed with the tips, on the same tick, from the node's own log.
        let mut at_served_body_tip = false;
        // Header bootstrap: the last header count seen and when it last
        // CHANGED, which is what the stall rule measures.
        let mut bootstrap_headers: Option<u64> = None;
        let mut bootstrap_moved_at = std::time::Instant::now();
        // The snapshot network (btx_core::diary, btx_core::snapshot_confirmer):
        // the chain's genesis, read once; whether a diary step or a confirmer
        // round is running; the confirmer's counter, which starts near the
        // top so the first round goes out about two minutes in.
        let mut snapshot_genesis: Option<String> = None;
        let diary_in_flight = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let confirm_in_flight = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut confirm_tick: u32 = CONFIRM_FIRST_TICK;
        // Catch-up help (btx_core::catchup_assist, decision 2026-09-29 §11):
        // while the node is behind and its newest block has stood still for
        // 30 seconds, whatever requests the engine has out, ask this app's
        // archive peers for the next blocks by name. Its memory (the walked
        // headers, the batch out, the peers that dropped us over old blocks)
        // lasts for this run only.
        let mut catch_up = btx_core::catchup_assist::CatchUp::for_this_app();
        // Twin-freeze recovery (btx_core::twin_freeze). REMOVE WHEN 0.35
        // SHIPS: btxchain/btx#280 and #285 fix the engine side.
        let mut twin_freeze = btx_core::twin_freeze::TwinFreeze::new();
        // The block height at this run's first answer, so the rule below can
        // tell a verifier lost mid-run (blocks were connected) from one that
        // never qualified, and when the engine's "cannot verify" warning
        // first stood (cleared the moment it goes).
        let mut run_first_blocks: Option<u64> = None;
        let mut verifier_lost_since: Option<std::time::Instant> = None;
        // The engine's last answer to "did you lose a card you had in use",
        // so the refresher asks it at most once a minute.
        let mut engine_card_answer: Option<(std::time::Instant, bool)> = None;
        // The chain-state write (btx_core::state_flush): when it was last
        // asked for (this run's start counts, so the first is five minutes
        // in), whether that request still waits, and whether the last one
        // worked, so the log says the first result and then only changes.
        let mut flush_asked = std::time::Instant::now();
        let flush_in_flight = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flush_last_ok: Arc<std::sync::Mutex<Option<bool>>> = Arc::default();
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            if gen_counter.load(Ordering::SeqCst) != gen {
                return; // superseded by a restart / stop
            }
            let Some(rpc) = rpc_slot.lock().await.clone() else {
                return; // node stopped — the stop path owns the phase
            };
            let read = get_blockchain_info(&rpc).await;
            consecutive_failures = silent_ticks_after(consecutive_failures, &read);
            match read {
                Ok(chain) => {
                    if bootstrap_launch {
                        if bootstrap_headers != Some(chain.headers) {
                            bootstrap_headers = Some(chain.headers);
                            bootstrap_moved_at = std::time::Instant::now();
                        }
                        let verdict = btx_core::node::header_bootstrap_verdict(
                            chain.headers,
                            anchor,
                            bootstrap_moved_at.elapsed(),
                        );
                        if verdict != btx_core::node::HeaderBootstrapVerdict::Continue {
                            let msg = header_bootstrap_end_message(verdict, chain.headers, anchor);
                            eprintln!("[node-app] {msg}");
                            setup_log(&node_datadir(), &msg);
                            let restart_app = app.clone();
                            tauri::async_runtime::spawn(async move {
                                let state = restart_app.state::<AppState>();
                                if let Err(e) =
                                    end_header_bootstrap_with_restart(&restart_app, &state).await
                                {
                                    eprintln!(
                                        "[node-app] the restart that ends the header bootstrap \
                                         failed: {e}"
                                    );
                                }
                            });
                            // The restart's stop supersedes this refresher;
                            // returning now keeps it from projecting a phase
                            // over the restart's own.
                            return;
                        }
                    }
                    // The one chain signal here that does not come from our
                    // peers. Recorded on every successful poll, judged at
                    // render time against the clock then.
                    *tip_time_slot.lock().await = Some(chain.median_time);
                    // What the engine is warning about, from the same answer.
                    let warnings_now = btx_core::engine_warnings::from_node(&chain);
                    let cannot_verify_now = warnings_now.iter().any(|w| {
                        matches!(
                            w,
                            btx_core::engine_warnings::EngineWarning::CannotVerifyBlocks { .. }
                        )
                    });
                    *engine_warnings_slot.lock().await = warnings_now;
                    // A verifier lost mid-run gets a restart, which re-runs the
                    // startup qualification in a new process; on the 3060 the
                    // engine's in-process re-tests failed for 13 hours
                    // (btx_core::engine_warnings::restart_for_lost_verifier).
                    // Inside WSL the restart is of WSL itself, since an engine
                    // restart does not bring the card back there
                    // (btx_core::engine_warnings::lost_verifier_remedy).
                    let first = *run_first_blocks.get_or_insert(chain.blocks);
                    verifier_lost_since = if cannot_verify_now {
                        Some(verifier_lost_since.unwrap_or_else(std::time::Instant::now))
                    } else {
                        None
                    };
                    if !cannot_verify_now {
                        engine_card_answer = None;
                    }
                    let validating = matmul_trusted_slot.lock().await.as_ref().is_some_and(|t| {
                        t.matmul_validation_mode.eq_ignore_ascii_case("consensus")
                    });
                    let verified_this_run = chain.blocks > first;
                    let lost_for = verifier_lost_since.map(|t| t.elapsed());
                    let settings_now = NodeAppSettings::load(&node_datadir());
                    // Never restart WSL under a node another app owns: its
                    // stop only detaches, and `wsl --shutdown` would kill that
                    // app and its btxd uncleanly (audit of #205).
                    let ours = attached_node_is_ours_to_stop(*attached_slot.lock().await);
                    let remedy = btx_core::engine_warnings::lost_verifier_remedy(
                        btx_core::wsl::this_host_runs_in_wsl(),
                        settings_now.gpu_recovery_restarts_wsl && ours,
                    );
                    let wsl_path =
                        remedy == btx_core::engine_warnings::LostVerifierRemedy::RestartWsl;
                    // A run that verifies blocks ends a streak of WSL restarts.
                    if verified_this_run && settings_now.gpu_wsl_restart_streak > 0 {
                        NodeAppSettings::update(&node_datadir(), |s| s.gpu_wsl_restart_streak = 0);
                    }
                    let since_wsl_restart = settings_now
                        .gpu_wsl_restart_last_unix
                        .map(|t| std::time::Duration::from_secs(unix_now_secs().saturating_sub(t)));
                    let since_last = last_verifier_restart_slot.lock().await.map(|t| t.elapsed());
                    let streak = settings_now.gpu_wsl_restart_streak;
                    let rule = |engine_lost_card: bool| {
                        validating
                            && if wsl_path {
                                btx_core::engine_warnings::restart_wsl_for_lost_verifier(
                                    lost_for,
                                    verified_this_run,
                                    engine_lost_card,
                                    since_wsl_restart,
                                    since_last,
                                    streak,
                                )
                            } else {
                                btx_core::engine_warnings::restart_for_lost_verifier(
                                    lost_for,
                                    verified_this_run,
                                    engine_lost_card,
                                    since_last,
                                )
                            }
                    };
                    // An app started after the card was lost adopts the same
                    // engine and never connects a block in its own run, so the
                    // rule alone would leave it frozen (end-to-end run of
                    // 2026-10-14). The engine remembers losing a card it had in
                    // use. Asked only when its answer would change what
                    // happens, and at most once a minute: a card refused at
                    // startup carries the same warning for as long as it runs.
                    let mut engine_lost_card = false;
                    let mut fire = rule(false);
                    if !fire && rule(true) {
                        engine_lost_card = match engine_card_answer {
                            Some((at, lost))
                                if at.elapsed() < std::time::Duration::from_secs(60) =>
                            {
                                lost
                            }
                            _ => {
                                use btx_core::rpc::Rpc as _;
                                let lost = rpc
                                    .call("getmininginfo", serde_json::json!([]))
                                    .await
                                    .is_ok_and(|v| {
                                        btx_core::engine_warnings::engine_lost_its_card(&v)
                                    });
                                engine_card_answer = Some((std::time::Instant::now(), lost));
                                lost
                            }
                        };
                        fire = engine_lost_card;
                    }
                    if fire {
                        *last_verifier_restart_slot.lock().await = Some(std::time::Instant::now());
                        let mins = lost_for.map(|t| t.as_secs() / 60).unwrap_or(0);
                        let what = if wsl_path {
                            "stopping the node and restarting WSL, which is what brings the \
                             graphics card back after a driver update"
                        } else {
                            "restarting the node so the engine checks the graphics card again"
                        };
                        let msg = if verified_this_run {
                            format!(
                                "the block verifier has been unavailable for {mins} min in a run \
                                 that had been checking blocks (stopped at {}); {what}",
                                chain.blocks
                            )
                        } else if engine_lost_card {
                            format!(
                                "the block verifier has been unavailable for {mins} min, and the \
                                 engine reports losing the graphics card it had in use (stopped \
                                 at {}); {what}",
                                chain.blocks
                            )
                        } else {
                            format!(
                                "the block verifier is still unavailable {mins} min into the run \
                                 after easyNode's own WSL restart, as when a driver install was \
                                 still going; {what}, once more"
                            )
                        };
                        eprintln!("[node-app] {msg}");
                        setup_log(&node_datadir(), &msg);
                        let restart_app = app.clone();
                        // What this decision was made on: the owner's Stops
                        // and the run (every stop and start moves the
                        // generation).
                        let (owner_mark, decided_gen) = {
                            let state = app.state::<AppState>();
                            (
                                owner_stop_mark(&state),
                                state.refresher_gen.load(Ordering::SeqCst),
                            )
                        };
                        tauri::async_runtime::spawn(async move {
                            let state = restart_app.state::<AppState>();
                            // The restart claim, waited for, as the header
                            // bootstrap's restart takes it: no other restart
                            // stops the node this one starts (#242).
                            let restarting = crate::tools::restart_claim_when_free().await;
                            // A restart that ran while this one waited (Tools',
                            // the swarm switch's) started a fresh run: this
                            // decision was about the old one.
                            if state.rpc.lock().await.is_none()
                                || state.quitting.load(Ordering::SeqCst)
                                || stop_under_way(&state)
                                || owner_stopped_since(&state, owner_mark)
                                || state.refresher_gen.load(Ordering::SeqCst) != decided_gen
                            {
                                return; // stopped, restarted or quitting meanwhile
                            }
                            if wsl_path {
                                recover_by_restarting_wsl(
                                    &restart_app,
                                    &state,
                                    owner_mark,
                                    restarting,
                                )
                                .await;
                                return;
                            }
                            if let Err(e) =
                                restart_node_projected_since(&restart_app, &state, owner_mark).await
                            {
                                eprintln!(
                                    "[node-app] the restart for a lost block verifier failed: {e}"
                                );
                            }
                        });
                        // The restart's stop supersedes this refresher.
                        return;
                    }
                    // Housekeeping: free the ~450 MB bootstrap snapshot the
                    // moment its load is confirmed (C3-gated; safe while btxd
                    // runs — it never holds the file after loadtxoutset).
                    // Without this it sat until the next restart's reclaim.
                    if !snapshot_swept {
                        let dd = node_datadir();
                        let loaded = NodeAppSettings::load(&dd).snapshot_loaded;
                        // "loadtxoutset returned ok" is not "the node can build
                        // on it". The file is the only local copy of a 450 MB
                        // download, so it goes only once this node has actually
                        // connected blocks past the snapshot base and has not
                        // died failing to rewind one — see
                        // `snapshot::snapshot_sweep_allowed`.
                        // Measured from the signed pair's base when one is on
                        // disk: it sits above the compiled anchor, and "built
                        // on it" means past the snapshot actually loaded.
                        let base = btx_core::attested_snapshot::pair_height_on_disk(&dd)
                            .map_or(snapshot_spec().anchor_height, |h| {
                                h.max(snapshot_spec().anchor_height)
                            });
                        let allowed = btx_core::snapshot::snapshot_sweep_allowed(
                            chain.blocks,
                            base,
                            &btx_core::node::node_log_tail(&dd, 64 * 1024),
                        );
                        let swept = btx_core::disk::sweep_loaded_snapshot(&dd, loaded, allowed);
                        if let Some(bytes) = swept {
                            eprintln!(
                                "[node-app] swept loaded snapshot.dat ({} MB)",
                                bytes / (1024 * 1024)
                            );
                        }
                        // Stop probing when the work is DONE, not when the flag
                        // says the load happened. Those were the same thing
                        // while the flag was the only gate; now that the sweep
                        // can legitimately defer, `snapshot_swept = loaded`
                        // would turn "not yet" into "never this session".
                        snapshot_swept = swept.is_some()
                            || (!dd.join("faststart").join("snapshot.dat").exists()
                                && !btx_core::attested_snapshot::pair_dir(&dd).exists());
                    }
                    // Independent reads — one round-trip instead of two.
                    // getpeerinfo replaces getconnectioncount (its length IS
                    // the peer count), and its summary lands in the shared
                    // cache: ONE census per tick for the status snapshot,
                    // the watchdog and the service report, instead of the
                    // three duplicate pipelines this used to run (the UI
                    // poll fetched its own full getpeerinfo every ~1.5 s).
                    let (chainstates, peer_infos) = tokio::join!(
                        get_chainstates(&rpc),
                        btx_core::node_api::get_peer_info(&rpc)
                    );
                    // Whether a snapshot's older history is still being
                    // checked, and how far that has got, for the role
                    // sentence and the status screen's line and bar. A failed
                    // getchainstates keeps the last answer (btx_core).
                    let previous = *history_slot.lock().await;
                    let history = btx_core::node_api::refresh_history_check(
                        &rpc,
                        &chainstates,
                        &mut history_base,
                        previous,
                    )
                    .await;
                    *history_slot.lock().await = history;
                    // Where the chain the node runs on started, and who
                    // confirmed it, for the history line's second sentence:
                    // from the start record, only while it describes this
                    // chain (btx_core::snapshot_start). A failed
                    // getchainstates keeps the last answer, as above.
                    if let Ok(cs) = &chainstates {
                        let dd = node_datadir();
                        *started_from_slot.lock().await =
                            btx_core::snapshot_start::started_from_current(&dd, cs);
                    }
                    let chainstates = chainstates.unwrap_or_default();
                    let peer_infos = peer_infos.ok();
                    // A FAILED MEASUREMENT IS NOT ZERO PEERS. `peers` is an i64
                    // on the phase, so it cannot carry "unknown" the way
                    // bytes_sent, inbound_peers and archive_peers do — and this
                    // file's own rule for those is "no measurement, no claim".
                    // Collapsing a failed getpeerinfo to 0 broke that: one lost
                    // RPC on a healthy long-running node showed PEERS 0 and
                    // replaced the "Helping the network" card with "Looking for
                    // peers — this usually takes a minute or two on a new
                    // install". Hold the last number we actually measured
                    // instead; it is the honest answer to "how many peers did
                    // we last see", and it self-corrects on the next tick.
                    let peers = match peer_infos.as_ref() {
                        Some(p) => {
                            last_peers = p.len() as i64;
                            last_peers
                        }
                        None => last_peers,
                    };
                    let archive_summary = peer_infos
                        .as_ref()
                        .map(|ps| btx_core::node_api::summarize_archive_peers(ps));
                    *archive_slot.lock().await = archive_summary.clone();
                    // Free, from the same peer objects: is this node actually
                    // exchanging transactions, or only blocks? A node can be
                    // synced, well peered and serving, and never receive one.
                    // A node in initial block download asks for none, so the
                    // judge is told and answers "not known yet" then.
                    let tx_relay = peer_infos.as_ref().map(|ps| {
                        btx_core::node_api::judge_tx_relay(
                            &btx_core::node_api::summarize_tx_relay(
                                ps,
                                std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_secs() as i64)
                                    .unwrap_or(0),
                            ),
                            chain.initial_block_download,
                        )
                    });
                    *tx_relay_slot.lock().await = tx_relay.clone();
                    // Free: the peer objects are already in hand this tick.
                    *nickname_slot.lock().await = peer_infos
                        .as_ref()
                        .map(|ps| {
                            btx_core::nickname::peer_nicknames(ps.iter().map(|p| p.subver.as_str()))
                        })
                        .unwrap_or_default();
                    let readiness = btx_core::health::sync_readiness(&chainstates, &chain, anchor);
                    let new_phase = if readiness.is_near_tip() {
                        NodePhase::Ready {
                            height: readiness.height(),
                            peers,
                            // Already in hand at this tick and, until now, used
                            // only to discriminate stalls ninety lines below —
                            // never shown to the person reading the badge.
                            // The network height, not headers alone: after
                            // mainnet 244,000 headers stay near blocks while a
                            // node catches up (`phase_target`).
                            blocks_behind: phase_target(&chain, readiness.height())
                                .saturating_sub(readiness.height()),
                        }
                    } else {
                        let mut headers = phase_target(&chain, readiness.height());
                        let mut progress = readiness.progress();
                        // Headers phase (chain height still 0): RPC reports
                        // headers=0 through PRE-sync and a ~0 verification
                        // progress through all of it — the only LIVE percent
                        // is btxd's own log line. Surface it so the first
                        // minutes visibly count instead of sitting at
                        // "headers at 0" (a dead-looking screen reads as
                        // "not working" — field feedback).
                        if readiness.height() == 0 {
                            if let Some((h, pct)) =
                                btx_core::node::read_header_presync(&node_datadir())
                            {
                                headers = headers.max(h);
                                progress = progress.max(pct);
                            }
                        }
                        NodePhase::Syncing {
                            height: readiness.height(),
                            headers,
                            progress,
                            peers,
                        }
                    };
                    *phase_slot.lock().await = new_phase.clone();
                    // The tray says "not following" on the facts the window's
                    // headline turns amber on without the window's trend: the
                    // watchdog's verdict (last tick's), or an old tip with
                    // nothing newer known (tray::stuck_for_tray). The window
                    // may be hidden, so the tray cannot wait for it.
                    let stuck = match &new_phase {
                        NodePhase::Ready { blocks_behind, .. } => {
                            let now_unix = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs() as i64)
                                .unwrap_or(0);
                            crate::tray::stuck_for_tray(
                                stall_slot.lock().await.is_some(),
                                btx_core::node_api::tip_is_stale(chain.median_time, now_unix),
                                *blocks_behind,
                            )
                        }
                        _ => false,
                    };
                    crate::tray::reflect_status(&app, &new_phase, stuck);

                    // Latch btxd's rc verdict OURSELVES (bounded tail read,
                    // only until latched — same rule as get_node_status).
                    // The cache used to be filled solely by the UI poll, so
                    // with the window hidden/tray'd nothing polled, the cache
                    // stayed empty and the watchdog below was silently
                    // unarmed on exactly the unattended mirrors it guards.
                    let trusted_mirror = {
                        let mut cache = rc_cache_slot.lock().await;
                        if cache.is_none() {
                            let fresh = btx_core::node::node_rc_status(&node_datadir());
                            if fresh.0.is_some() || fresh.1 {
                                *cache = Some(fresh);
                            }
                        }
                        cache
                            .as_ref()
                            .and_then(|c| c.0.as_ref().map(|p| p.trusted_mirror))
                            .unwrap_or(false)
                    };

                    // ── What is this node actually providing? ───────────────
                    // frontier.rs could answer this from the day it was written
                    // and nothing called it. get_attested_tip was reachable ONLY
                    // from the watchdog branch below — inside `else`, inside a
                    // trusted_mirror test, inside a sustained-freeze test — so
                    // the signed frontier was read only on a mirror that had
                    // ALREADY frozen. A healthy node could advertise the archive
                    // bit, sit far enough behind the frontier that btxd had
                    // quietly narrowed it to the live window, and say nothing.
                    // That is the one state worth reporting, and it was the one
                    // state unreachable.
                    //
                    // The fix costs one RPC. Measured on the release box
                    // 2026-09-04: getmatmulattestedtip runs ~10 ms, the same
                    // order as the getblockchaininfo (7 ms), getnetworkinfo
                    // (6 ms) and getpeerinfo (8 ms) this tick already makes,
                    // against a 3-second period. About a third of one percent.
                    //
                    // Every node pays it since 0.7.0, serving or not. The
                    // archive verdict still needs it only when serving (a
                    // node that does not serve is NotServing whatever the
                    // frontier says, pinned in frontier.rs), but the role
                    // card's chain position needs it on every node: one that
                    // knows of no newer headers said "At the tip" while
                    // stranded on another branch, and the signed frontier is
                    // the witness that sees it. Only a successful answer
                    // overwrites the slot, as with the trusted status below.
                    //
                    // The signature counters from THIS tick's trusted status,
                    // `None` when it did not answer: the fork tick below
                    // samples them, and a missed answer must not enter the
                    // window as a stale reading at a new time.
                    let signature_counters: Option<(u64, u64, u64)>;
                    {
                        let serving =
                            NodeAppSettings::load(&node_datadir()).attestation_serve_enabled;
                        let attested = btx_core::node_api::get_attested_tip(&rpc).await.ok();
                        let blocks_behind = attested
                            .as_ref()
                            .filter(|_| serving)
                            .and_then(|t| t.blocks_behind);
                        if attested.is_some() {
                            *signed_frontier_slot.lock().await = attested;
                        }
                        // Whether we hold a signing key decides what the
                        // archive bit actually delivers, so it is read here
                        // rather than assumed. An engine that does not know the
                        // method leaves this false, which is the pre-existing
                        // behaviour and only ever over-reports capability the
                        // same way it always did.
                        //
                        // The WHOLE answer is kept now, not just the key flag.
                        // This call was already being made every tick and its
                        // validation mode was being dropped on the floor — the
                        // one field that says whether a key on this node can
                        // sign anything at all. A mirror consumes attestations
                        // rather than producing them, so a key pinned on one
                        // signs nothing; on 2026-09-03 exactly that happened and
                        // went unnoticed for eleven days because no surface
                        // showed the role. `btx_core::role` renders it from
                        // this slot. Only a successful answer overwrites: a
                        // transient failure keeps the last known role rather
                        // than flickering to "unknown" for one tick.
                        let trusted_status = btx_core::node_api::get_matmul_trusted_status(&rpc)
                            .await
                            .ok();
                        signature_counters = trusted_status
                            .as_ref()
                            .map(|s| (s.accepted, s.rejected, s.duplicates));
                        let has_local_signer =
                            trusted_status.as_ref().is_some_and(|s| s.local_signer);
                        // Whether to keep the signer window, decided ONLY on a
                        // tick that actually got an answer. `Some(false)` means
                        // the engine told us this node does not need one;
                        // `None` means it did not answer, and a failed RPC must
                        // not throw away a hundred-block window that takes four
                        // ticks to refill and drive the role line off for it.
                        let keep_signer_window = trusted_status.as_ref().map(|s| {
                            s.local_signer
                                || matches!(
                                    btx_core::role::validation_mode(Some(s)),
                                    btx_core::role::ValidationMode::Trusted
                                )
                        });
                        if trusted_status.is_some() {
                            *matmul_trusted_slot.lock().await = trusted_status;
                        }
                        *archive_service_slot.lock().await =
                            Some(btx_core::frontier::archive_service(
                                serving,
                                blocks_behind,
                                has_local_signer,
                            ));

                        // ── Is the key actually signing, and how many keys
                        //    is this node standing on? ─────────────────────
                        // Two questions off one window. The first only makes
                        // sense with a key: does MINE sign? The second makes
                        // sense to every trusted mirror and matters most to
                        // the ones with no key at all: how many DIFFERENT keys
                        // carried the recent blocks, which is the same as
                        // asking how many machines have to stay up for this
                        // node to keep working.
                        //
                        // Until 2026-09-20 the window was kept only when the
                        // engine reported a local key, so a plain mirror never
                        // measured, `distinct_signers` was never set, and the
                        // "Following ONE signer" line that role.rs has carried
                        // since #113 could not fire on the nodes it was
                        // written for. btxscan.io was the worked example: four
                        // pinned keys, 552 of its last 600 blocks carried by
                        // exactly one of them, nothing at all from the other
                        // three, and it had stopped twice that way with every
                        // other indicator green.
                        //
                        // A consensus node checks proofs itself and depends on
                        // no signer, so it still keeps no window unless it
                        // holds a key.
                        //
                        // Cost is two RPCs per NEW block once the window is
                        // full, plus the settle band at the top that
                        // `heights_to_read` re-reads because attestations
                        // arrive late. A fresh start fills the hundred-block
                        // window over four ticks at 25 a tick (~0.5 s of RPC
                        // at 10 ms a call, against a 3 s period), then idles.
                        if let Some(keep) = keep_signer_window {
                            let mut window = recent_signers_slot.lock().await;
                            if keep {
                                let w =
                                    window.get_or_insert_with(btx_core::signer::RecentSigners::new);
                                btx_core::signer::refresh_recent_signers(&rpc, w, chain.blocks, 25)
                                    .await;
                            } else {
                                *window = None;
                            }
                        }
                    }

                    // ── Is there a longer chain this node cannot obtain? ────
                    // The 2026-09-05 failure: a green status on a minority
                    // branch for hours (docs/incident-2026-09-05-fork.md).
                    // btx_core::fork decides; this only feeds it. getchaintips
                    // costs 30–40 ms on the release box against a 3-second
                    // tick, so it is read every tenth tick — a fork is a
                    // matter of minutes, not seconds — while the gap window
                    // advances every tick from the getblockchaininfo this tick
                    // already made. Never judged during initial block
                    // download, when headers lead blocks by design.
                    {
                        // The network height (btx_core::network_height): after
                        // mainnet 244,000 headers alone stay near blocks while
                        // a node catches up, and this window, the alarm below
                        // and the engine's priority all went quiet with them.
                        let network = chain.network_height();
                        let behind = network.saturating_sub(chain.blocks);
                        if behind > btx_core::fork::HEADERS_AHEAD_ALARM {
                            gap_since.get_or_insert((std::time::Instant::now(), behind));
                        } else {
                            gap_since = None;
                        }
                        fork_tick = fork_tick.wrapping_add(1);
                        // Catching up far behind at normal priority, giving
                        // way at the tip: every 30 s, from this tick's gap.
                        // macOS only: elsewhere the policy is always Normal,
                        // so there is nothing to retune and no reason to
                        // spawn `ps`/`tasklist` for an adopted engine.
                        if cfg!(target_os = "macos")
                            && fork_tick % FORK_CHECK_EVERY == 2
                            && retune_spawned_engine(&node_slot, behind) == SpawnedRetune::NoChild
                            && *attached_slot.lock().await == Some(AttachedTo::OurOrphan)
                        {
                            let pid =
                                btx_core::node::verified_btxd_pidfile_pid(&node_datadir()).await;
                            retune_adopted_engine(pid, &mut adopted_policy, behind);
                        }
                        if fork_tick % FORK_CHECK_EVERY == 1 {
                            // The signature window (btx_core::watchdog::
                            // SignatureWindow), on this slow tick: 45 samples
                            // 30 s apart hold ~22 minutes, past the watchdog's
                            // 15-minute verdict. No extra RPC: the counters
                            // are this tick's trusted status.
                            if let Some((accepted, rejected, duplicates)) = signature_counters {
                                signature_window_slot.lock().await.push(
                                    gen,
                                    run_started.elapsed().as_secs(),
                                    accepted,
                                    rejected,
                                    duplicates,
                                );
                            }
                            if !refusal_done.load(Ordering::SeqCst)
                                && !refusal_in_flight.swap(true, Ordering::SeqCst)
                            {
                                let rpc = rpc.clone();
                                let done = refusal_done.clone();
                                let in_flight = refusal_in_flight.clone();
                                tauri::async_runtime::spawn(async move {
                                    use btx_core::known_invalid::{
                                        lift_all, refuse_all, refuse_held, Lift, Refusal,
                                    };
                                    let mut all_refused = true;
                                    for (block, outcome) in refuse_all(&rpc).await {
                                        match outcome {
                                            Refusal::Refused => eprintln!(
                                                "[node] refused known-invalid block {} at {} \
                                                 (the valid chain has {} there)",
                                                block.hash, block.height, block.valid_sibling
                                            ),
                                            Refusal::NotKnownYet | Refusal::Waiting => {
                                                all_refused = false
                                            }
                                            Refusal::Failed(e) => {
                                                all_refused = false;
                                                eprintln!(
                                                    "[node] could not refuse known-invalid block {} \
                                                     at {} yet: {e}",
                                                    block.hash, block.height
                                                );
                                            }
                                        }
                                    }
                                    // Held branches: refused by decision, in order, B before
                                    // the dead branch (btx_core::known_invalid, 2026-09-27).
                                    for (branch, outcome) in refuse_held(&rpc).await {
                                        match outcome {
                                            Refusal::Refused => eprintln!(
                                                "[node] holding this node off the branch from {} \
                                                 at {}: {}",
                                                branch.root, branch.height, branch.why
                                            ),
                                            Refusal::NotKnownYet | Refusal::Waiting => {
                                                all_refused = false
                                            }
                                            Refusal::Failed(e) => {
                                                all_refused = false;
                                                eprintln!(
                                                    "[node] could not hold this node off {} at {} \
                                                     yet: {e}",
                                                    branch.root, branch.height
                                                );
                                            }
                                        }
                                    }
                                    // A hold a release has lifted: reconsidered, so the node
                                    // follows the most-work chain again.
                                    for (root, outcome) in lift_all(&rpc).await {
                                        match outcome {
                                            Lift::Lifted => eprintln!(
                                                "[node] lifted the hold on the branch from {root}"
                                            ),
                                            Lift::NotKnownYet => {}
                                            Lift::Failed(e) => {
                                                all_refused = false;
                                                eprintln!(
                                                    "[node] could not lift the hold on {root} yet: {e}"
                                                );
                                            }
                                        }
                                    }
                                    if all_refused {
                                        done.store(true, Ordering::SeqCst);
                                    }
                                    in_flight.store(false, Ordering::SeqCst);
                                });
                            }
                            if let Ok(tips) = btx_core::node_api::get_chain_tips(&rpc).await {
                                fork_tips = tips;
                                fork_tips_read = true;
                            }
                            // btxd's own answer to the question `getchaintips`
                            // cannot answer: is anyone actually serving us the
                            // next body? Both the 09-05 split and the 09-06
                            // propagation race show up as `headers-only`
                            // branches; only the engine knows which it is, and
                            // it says so in the log. Read on the same tick as
                            // the tips so the two facts describe one moment.
                            //
                            // 64 KiB of a log this chatty is the last few
                            // minutes, which is the window that should count:
                            // a note from an hour ago is not evidence about
                            // now, and a bounded tail is what keeps it from
                            // becoming one.
                            at_served_body_tip = btx_core::fork::at_served_body_tip(
                                &btx_core::node::node_log_tail(&node_datadir(), 64 * 1024),
                            );
                        }
                        let gap = gap_since.map(|(t, b)| btx_core::fork::GapWindow {
                            since_secs: t.elapsed().as_secs(),
                            behind_at_start: b,
                        });
                        let verdict = if chain.initial_block_download {
                            None
                        } else {
                            btx_core::fork::fork_alarm(
                                &fork_tips,
                                chain.blocks,
                                network,
                                gap,
                                at_served_body_tip,
                            )
                        };
                        let verdict = match verdict {
                            Some(v) => {
                                let first =
                                    *fork_first_seen.get_or_insert_with(std::time::Instant::now);
                                // Only LongerBranch needs a clock from us: it is
                                // built with `since_secs: 0` because a branch in
                                // `getchaintips` carries no age. HeadersAhead
                                // already knows how long its gap has been open —
                                // the detector measured it, and cannot even fire
                                // before 10 minutes.
                                //
                                // Overwriting BOTH made the one sentence the fork
                                // detector exists to produce contradict itself at
                                // the exact moment the user is asked to act on it:
                                // `fork_first_seen` is None until the verdict first
                                // appears, so on that tick `first.elapsed()` is ~0
                                // and the card read "...beyond its own blocks for 0
                                // minutes and the gap is not closing", on a
                                // condition that by definition had held for ten.
                                match v {
                                    btx_core::fork::ForkAlarm::HeadersAhead { .. } => Some(v),
                                    btx_core::fork::ForkAlarm::LongerBranch { .. }
                                    | btx_core::fork::ForkAlarm::WaitingForBodies { .. } => {
                                        Some(v.with_since(first.elapsed().as_secs()))
                                    }
                                }
                            }
                            None => {
                                fork_first_seen = None;
                                None
                            }
                        };
                        *fork_slot.lock().await = verdict;
                    }

                    // ── Catch-up help ───────────────────────────────────────
                    // Every node, every tick, from the reads above, the signed
                    // frontier included: the slot this tick already filled
                    // (#160), so no second getmatmulattestedtip. It reads more
                    // from the node only while a header it knows is 20 or more
                    // blocks above the tip. Not during a header bootstrap,
                    // which ends in a restart: this app's own launch, or one
                    // the marker still names (`node::build_node_command` reads
                    // it, so another app's launch on this datadir is one too).
                    // Never on a read that failed (`catch_up_tick`). No slot
                    // is locked while it asks: the frontier is copied out
                    // first, the report written after.
                    let frontier = signed_frontier_slot.lock().await.clone();
                    if let Some(tick) = catch_up_tick(
                        bootstrap_launch
                            || btx_core::node::header_bootstrap_pending(&node_datadir()),
                        chain.blocks,
                        chain.headers,
                        fork_tips_read.then_some(fork_tips.as_slice()),
                        peer_infos.as_deref(),
                        frontier.as_ref(),
                    ) {
                        for line in btx_core::catchup_assist::tick(
                            &rpc,
                            &mut catch_up,
                            &tick,
                            std::time::Instant::now(),
                        )
                        .await
                        {
                            let msg = format!("catch-up help: {line}");
                            eprintln!("[node-app] {msg}");
                            setup_log(&node_datadir(), &msg);
                        }
                        // A stop or restart that came while the help was out
                        // asking has superseded this refresher: nothing below
                        // (the watchdog's slot, its redial) is this run's to
                        // do any more.
                        if !keep_catch_up_report(
                            &catch_up_slot,
                            &gen_counter,
                            gen,
                            catch_up.report(),
                        )
                        .await
                        {
                            return;
                        }
                    }

                    // ── Twin-freeze recovery (REMOVE WHEN 0.35 SHIPS) ───────
                    // A GPU-less mirror on 0.34.15 can sit for hours on the
                    // losing block of a one-block race (btxchain/btx#280,
                    // #285). btx_core::twin_freeze sets that one block aside
                    // with invalidateblock under strict conditions, and puts
                    // it back with reconsiderblock if the node does not move
                    // on. It reads nothing more unless the frontier this tick
                    // already read is 2+ ahead on another branch.
                    {
                        let dd = node_datadir();
                        let tag = NodeAppSettings::load(&dd)
                            .btx_release_tag
                            .unwrap_or_else(|| NODE_RELEASE_TAG.to_string());
                        let own_signing_key = btx_core::read_block_recovery::has_own_signing_key(
                            &dd,
                            &[&dd.join("btx.conf"), &dd.join("btx_rw.conf")],
                        );
                        let facts = btx_core::twin_freeze::NodeFacts {
                            trusted_mirror,
                            own_signing_key,
                            engine_tag: &tag,
                            initial_block_download: chain.initial_block_download,
                            blocks: chain.blocks,
                            frontier: frontier.as_ref(),
                        };
                        let now_unix = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        for line in btx_core::twin_freeze::run(
                            &rpc,
                            &dd,
                            &mut twin_freeze,
                            &facts,
                            || btx_core::node::node_log_tail(&dd, 64 * 1024),
                            std::time::Instant::now(),
                            now_unix,
                        )
                        .await
                        {
                            let msg = format!("twin-freeze recovery: {line}");
                            eprintln!("[node-app] {msg}");
                            setup_log(&dd, &msg);
                        }
                    }

                    // ── Trusted-mirror stall watchdog tick ──────────────────
                    // The network height, not headers alone: after mainnet
                    // 244,000 headers stay near blocks while a node catches
                    // up, and the stall diagnosis below never saw a gap.
                    let heights = (readiness.height(), chain.network_height());
                    // Progress rule (refined — see btx_core::watchdog): while
                    // a connectable gap exists, only BLOCK movement counts.
                    // BTX mints a header every ~90 s, so the old any-change
                    // rule reset the freeze window on every header and the
                    // watchdog could never fire while the network was alive —
                    // precisely the starving-mirror case it exists for. At
                    // the frontier and during presync, any change still
                    // resets (pre-sync laps and paused networks must never
                    // accumulate freeze).
                    let progressed = match wd_prev_heights {
                        None => true,
                        Some(prev) => {
                            let gap = heights.0 > 0 && heights.1 > heights.0;
                            if gap {
                                prev.0 != heights.0
                            } else {
                                prev != heights
                            }
                        }
                    };
                    wd_prev_heights = Some(heights);
                    if progressed {
                        // Progress resets the window and clears any published
                        // verdict — the UI must never show a stale stall.
                        wd_frozen_since = None;
                        if stall_slot.lock().await.take().is_some() {
                            eprintln!("[node-app] watchdog: progress resumed, verdict cleared");
                        }
                    } else {
                        let frozen_secs = wd_frozen_since
                            .get_or_insert_with(std::time::Instant::now)
                            .elapsed()
                            .as_secs();
                        // Mirrors only: the strict-device stall has its own
                        // existing path (rc_stalled), and non-mirror sync
                        // hiccups are not this discriminator's business.
                        if trusted_mirror && frozen_secs >= btx_core::watchdog::FROZEN_VERDICT_SECS
                        {
                            // This tick's census — the shared fetch above, no
                            // second getpeerinfo.
                            let summary = archive_summary.clone();
                            // The signed frontier: is there anything to fetch at
                            // all? Without this the watchdog treats every attestor
                            // pause as this node's stall (measured 2026-08-19: a
                            // ~100-minute quiet frontier had field nodes redialling
                            // archives on a loop with nothing signed to collect).
                            // Both fields matter: the lag alone cannot be trusted
                            // when the frontier we can see sits on a fork.
                            let attested = btx_core::node_api::get_attested_tip(&rpc).await.ok();
                            let frontier_lag = attested.as_ref().and_then(|t| t.blocks_behind);
                            let frontier_on_active_chain =
                                attested.as_ref().and_then(|t| t.on_active_chain);
                            let facts = btx_core::watchdog::StallFacts {
                                blocks: heights.0,
                                headers: heights.1,
                                frontier_lag,
                                frontier_on_active_chain,
                                frozen_secs,
                                retryable_marker: btx_core::node::node_log_has_retryable_marker(
                                    &node_datadir(),
                                ),
                                archive_authority: summary.as_ref().map(|s| s.authority),
                                // From the SAME census fetched above, so this
                                // costs no extra RPC. Separates "nobody will
                                // serve me" from "I am asking nobody"; see
                                // StallFacts::blocks_in_flight.
                                blocks_in_flight: summary.as_ref().map(|s| s.blocks_in_flight),
                                // v1: no per-process CPU sampler yet — class D
                                // (spin) stays undetectable here; classes A–C,
                                // the remediable ones, classify without it.
                                cpu_pct_one_core: None,
                                trusted_mirror: true,
                                // The engine's signature counters over the
                                // window, sampled on the fork tick from the
                                // status this refresher already fetches. Sees
                                // the node that hears signatures and accepts
                                // none, which reads as "at the frontier"
                                // above; see StallFacts::signatures.
                                signatures: {
                                    let deltas = signature_window_slot.lock().await.deltas();
                                    let live_pin = matmul_trusted_slot
                                        .lock()
                                        .await
                                        .as_ref()
                                        .map(|s| s.trusted_signer_pubkeys.clone())
                                        .unwrap_or_default();
                                    let dd = node_datadir();
                                    let outcome =
                                        NodeAppSettings::load(&dd).last_update_check_outcome;
                                    signature_evidence(deltas, &live_pin, &dd, outcome.as_deref())
                                },
                            };
                            let verdict = btx_core::watchdog::discriminate(&facts);
                            let key_mismatch = verdict.as_ref().is_some_and(|v| {
                                v.class == btx_core::watchdog::StallClass::PinsRejectEverySignature
                            });
                            if key_mismatch {
                                // The redial below runs for this verdict only
                                // with no authority peer (watchdog_redials).
                                // The app never touches btx_rw.conf or the
                                // conf. One line when the verdict first
                                // appears, not every tick.
                                let shown_before =
                                    stall_slot.lock().await.as_ref().is_some_and(|v| {
                                        v.class
                                        == btx_core::watchdog::StallClass::PinsRejectEverySignature
                                    });
                                if !shown_before {
                                    let ev = facts.signatures.as_ref();
                                    eprintln!(
                                        "[node-app] watchdog: PinsRejectEverySignature after {}s frozen at {:?}: accepted +{} rejected +{} over {}s, {} shipped key(s) not pinned, {} authority peer(s)",
                                        frozen_secs,
                                        heights,
                                        ev.map_or(0, |e| e.accepted_delta),
                                        ev.map_or(0, |e| e.rejected_delta),
                                        ev.map_or(0, |e| e.span_secs),
                                        ev.map_or(0, |e| e.shipped_keys_missing),
                                        facts
                                            .archive_authority
                                            .map_or("unknown".to_string(), |n| n.to_string()),
                                    );
                                }
                            }
                            if let Some(v) = verdict
                                .as_ref()
                                .filter(|v| watchdog_redials(v, facts.archive_authority))
                            {
                                // Remediation — the ONE automated action, from
                                // the one mechanism with a production receipt
                                // (archive handshake → unstuck in 21 s): dial
                                // the archive list via RPC addnode (manual ⇒
                                // passes the authority gate, no restart).
                                // At most once per 10 minutes after a dial
                                // that reached the node; once per minute
                                // after one that failed outright — a failed
                                // redial must not burn the whole budget (the
                                // node dialled NOTHING). Never restarts.
                                let retry_after: u64 = if wd_last_dial_ok { 600 } else { 60 };
                                let due = wd_last_dial
                                    .map(|t| t.elapsed().as_secs() >= retry_after)
                                    .unwrap_or(true);
                                if due {
                                    wd_last_dial = Some(std::time::Instant::now());
                                    let mut dialled = 0usize;
                                    // BLOCK SOURCES, not the archive list. Until
                                    // 2026-09-09 that list held three
                                    // MATMUL_DISCOVERY relays — no NETWORK bit,
                                    // cannot answer a getdata — so this
                                    // remediation spent three of its four dials
                                    // on peers that could not possibly unstick
                                    // the node it was trying to rescue.
                                    let sources = btx_core::node::block_source_peers();
                                    for host in &sources {
                                        match btx_core::node_api::add_node(&rpc, host).await {
                                            Ok(()) => dialled += 1,
                                            Err(e) => eprintln!(
                                                "[node-app] watchdog: redial {host} failed: {e}"
                                            ),
                                        }
                                    }
                                    wd_last_dial_ok = dialled > 0;
                                    eprintln!(
                                        "[node-app] watchdog: {:?} after {}s frozen at {:?} — redialled {}/{} block sources",
                                        v.class,
                                        frozen_secs,
                                        heights,
                                        dialled,
                                        sources.len()
                                    );
                                }
                            }
                            *stall_slot.lock().await = verdict;
                        }
                    }

                    // ── Opt-in local service report (~ every 5 min) ─────────
                    report_tick += 1;
                    if report_tick >= 100 {
                        report_tick = 0;
                        let dd = node_datadir();
                        let settings = NodeAppSettings::load(&dd);
                        if settings.service_report_enabled {
                            let now_unix = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs())
                                .unwrap_or(0);
                            let mut r = btx_core::service_report::ServiceReport::new(now_unix);
                            r.uptime_secs = run_started.elapsed().as_secs();
                            r.blocks = readiness.height();
                            r.headers = chain.headers;
                            r.peers = peers;
                            r.bytes_sent = btx_core::node_api::get_net_totals(&rpc)
                                .await
                                .ok()
                                .map(|t| t.total_bytes_sent);
                            // This tick's shared census — no dedicated fetch.
                            r.archive_peers = archive_summary.clone();
                            r.tx_relay = tx_relay.clone();
                            r.stall = stall_slot.lock().await.clone();
                            r.trusted_mirror = trusted_mirror;
                            r.serving_attestations = settings.attestation_serve_enabled;
                            r.nickname = settings.node_nickname.clone();
                            if let Err(e) = btx_core::service_report::write_service_report(&dd, &r)
                            {
                                eprintln!("[node-app] service report write failed: {e}");
                            }
                        }
                    }

                    // ── Offer the public signing key (~ every 15 min) ───────
                    //
                    // The whole reason this app has a check-in at all. A
                    // signing key nobody pins signs into the void, and until
                    // 0.6.26 getting one to a mirror operator meant a person
                    // copying 66 characters into a chat. A node that does not
                    // sign sends no key: that gate is the engine's own answer
                    // that a key is loaded, not a setting, so a machine that
                    // cannot sign cannot offer one. The same check-in without
                    // the key goes out when the operator chose to be counted
                    // in the network stats. A node that does neither sends
                    // NOTHING.
                    checkin_tick += 1;
                    if checkin_tick >= CHECKIN_EVERY {
                        checkin_tick = 0;
                        let dd = node_datadir();
                        let settings = NodeAppSettings::load(&dd);
                        let holds_key = matmul_trusted_slot
                            .lock()
                            .await
                            .as_ref()
                            .is_some_and(|s| s.local_signer);
                        let pubkey = signer_pubkey_slot.lock().await.clone();
                        let offering_key = settings.signer_enabled
                            && settings.signer_publish_enabled
                            && holds_key
                            && pubkey.is_some();
                        let sharing_stats = settings.stats_share_enabled;
                        if offering_key || sharing_stats {
                            let net = btx_core::node_api::get_connection_counts(&rpc).await.ok();
                            // No service bits, no claim: the endpoint requires
                            // them and a made-up value would be a lie about
                            // what this node offers the network.
                            let services = net.as_ref().and_then(|n| {
                                btx_core::checkin::normalize_services(&n.localservices)
                            });
                            let node_id = btx_core::checkin::load_or_create_node_id_os(&dd)
                                .map_err(|e| {
                                    eprintln!("[node-app] no node id, not offering the key: {e}");
                                })
                                .ok();
                            if let (Some(services), Some(node_id)) = (services, node_id) {
                                let tag = settings
                                    .btx_release_tag
                                    .clone()
                                    .unwrap_or_else(|| NODE_RELEASE_TAG.to_string());
                                let checkin = btx_core::checkin::Checkin {
                                    schema: btx_core::checkin::CHECKIN_SCHEMA,
                                    node_id,
                                    agent: format!("easynode/{}", env!("CARGO_PKG_VERSION")),
                                    btxd_version: btx_core::checkin::engine_version_for_checkin(
                                        &tag,
                                    ),
                                    uptime_secs: run_started.elapsed().as_secs(),
                                    blocks: readiness.height(),
                                    headers: chain.headers,
                                    peers,
                                    bytes_sent: btx_core::node_api::get_net_totals(&rpc)
                                        .await
                                        .ok()
                                        .map(|t| t.total_bytes_sent),
                                    services,
                                    trusted_mirror,
                                    serving_attestations: settings.attestation_serve_enabled,
                                    // Only when somebody has actually reached
                                    // us: the port is there for the census to
                                    // dial and verify, and an unreachable node
                                    // naming one just wastes a probe.
                                    listening_port: net
                                        .as_ref()
                                        .filter(|n| n.inbound > 0)
                                        .map(|_| btx_core::role::P2P_PORT),
                                    signer_pubkey: if offering_key { pubkey } else { None },
                                    inbound_peers: net.as_ref().map(|n| n.inbound),
                                    engine_uptime_secs: btx_core::node_api::get_engine_uptime(&rpc)
                                        .await
                                        .ok(),
                                };
                                let now_iso = crate::update_log::rfc3339_utc(
                                    std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .map(|d| d.as_secs())
                                        .unwrap_or(0),
                                );
                                // One POST serves both purposes; each Settings
                                // line reports it in its own words.
                                let outcome = btx_core::checkin::post_checkin(
                                    &btx_core::checkin::checkin_endpoint(),
                                    &checkin,
                                )
                                .await;
                                if offering_key {
                                    let status = match &outcome {
                                        Ok(outcome) => offer_status(outcome, &now_iso),
                                        Err(e) => SignerOfferStatus {
                                            delivered: false,
                                            at: now_iso.clone(),
                                            detail: format!(
                                                "Could not reach easybtx.com to offer your key ({e}). \
                                                 Your node keeps signing; it will try again."
                                            ),
                                        },
                                    };
                                    if !status.delivered {
                                        eprintln!(
                                            "[node-app] signing key not offered: {}",
                                            status.detail
                                        );
                                    }
                                    *signer_offer_slot.lock().await = Some(status);
                                }
                                if sharing_stats {
                                    let status = match &outcome {
                                        Ok(outcome) => share_status(outcome, &now_iso),
                                        Err(e) => SignerOfferStatus {
                                            delivered: false,
                                            at: now_iso.clone(),
                                            detail: format!(
                                                "Could not reach easybtx.com to report your \
                                                 node's numbers ({e}). It will try again."
                                            ),
                                        },
                                    };
                                    if !status.delivered {
                                        eprintln!("[node-app] stats not shared: {}", status.detail);
                                    }
                                    *stats_share_slot.lock().await = Some(status);
                                }
                            }
                        }
                    }

                    // ── The diary and the confirmer (snapshot network) ──────
                    //
                    // Every node that checks blocks itself writes down its own
                    // chain state when the tip is on the grid of 100
                    // (btx_core::diary); a node on the operator list also
                    // co-signs a statement waiting on easybtx.com, or dissents
                    // from it, only by that diary (btx_core::snapshot_confirmer).
                    // Both run off the tick, on a handle with a longer
                    // timeout: gettxoutsetinfo hashes the whole UTXO set, and
                    // a round of HTTP can outlast the tick. Off the grid this
                    // costs nothing: the height is already in hand.
                    if snapshot_genesis.is_none() {
                        snapshot_genesis = btx_core::diary::chain_id(&rpc).await;
                    }
                    // The refresher is the only one that sets the flags;
                    // the spawned step clears its own when it is done.
                    let steps = snapshot_steps(
                        chain.blocks,
                        confirm_tick,
                        diary_in_flight.load(Ordering::SeqCst),
                        confirm_in_flight.load(Ordering::SeqCst),
                    );
                    confirm_tick = steps.confirm_tick;
                    if steps.diary {
                        diary_in_flight.store(true, Ordering::SeqCst);
                        let rpc = rpc.with_timeout(SNAPSHOT_RPC_TIMEOUT);
                        let in_flight = diary_in_flight.clone();
                        let report = snapshot_network_slot.clone();
                        let mode = btx_core::role::validation_mode(
                            matmul_trusted_slot.lock().await.as_ref(),
                        );
                        tauri::async_runtime::spawn(async move {
                            diary_step(&rpc, mode, &report).await;
                            in_flight.store(false, Ordering::SeqCst);
                        });
                    }
                    if steps.confirm {
                        confirm_in_flight.store(true, Ordering::SeqCst);
                        let rpc = rpc.with_timeout(SNAPSHOT_RPC_TIMEOUT);
                        let in_flight = confirm_in_flight.clone();
                        let report = snapshot_network_slot.clone();
                        let trusted = matmul_trusted_slot.lock().await.clone();
                        let genesis = snapshot_genesis.clone();
                        tauri::async_runtime::spawn(async move {
                            confirm_round(&rpc, trusted, genesis, &report).await;
                            in_flight.store(false, Ordering::SeqCst);
                        });
                    }

                    // ── Write the chain state to disk (every 5 minutes) ─────
                    //
                    // btxd writes on its own only every 50 to 70 minutes, so
                    // a hard kill or a power cut used to cost up to an hour
                    // of blocks: 36 on the 3060 on 2026-10-15, after a
                    // Windows restart killed its btxd (btx_core::state_flush).
                    // Off the tick, like the diary: the write waits for the
                    // engine's main lock. Any node and any role, never during
                    // initial block download. That includes a node another
                    // app owns (the miner's): the request changes nothing but
                    // when its engine writes, and on a validating node the
                    // diary step above already sends it a gettxoutsetinfo at
                    // every grid height, whoever owns it.
                    if btx_core::state_flush::flush_due(
                        flush_asked.elapsed(),
                        chain.initial_block_download,
                        chain.blocks,
                        flush_in_flight.load(Ordering::SeqCst),
                    ) {
                        flush_asked = std::time::Instant::now();
                        flush_in_flight.store(true, Ordering::SeqCst);
                        let rpc = rpc.with_timeout(btx_core::state_flush::FLUSH_TIMEOUT);
                        let in_flight = flush_in_flight.clone();
                        let last_ok = flush_last_ok.clone();
                        tauri::async_runtime::spawn(async move {
                            let started = std::time::Instant::now();
                            let result = btx_core::state_flush::flush(&rpc)
                                .await
                                .map(|()| started.elapsed())
                                .map_err(|e| e.to_string());
                            let previous = last_ok
                                .lock()
                                .map(|mut l| l.replace(result.is_ok()))
                                .unwrap_or(None);
                            if let Some(msg) =
                                btx_core::state_flush::outcome_line(previous, &result)
                            {
                                eprintln!("[node-app] {msg}");
                                setup_log(&node_datadir(), &msg);
                            }
                            in_flight.store(false, Ordering::SeqCst);
                        });
                    }
                }
                Err(AppError::Rpc { code: -28, .. }) => {
                    // Warming up (shielded rebuild / verify) — alive, keep
                    // calm: `silent_ticks_after` counted it as an answer.
                }
                Err(_) => {
                    // A node this app spawned that died on the engine's
                    // "Failed to read block" fatal: every start after it
                    // dies the same way until the read-block recovery takes
                    // a step, so it is started again at once, by itself,
                    // and the ladder runs in that start. Once per incident,
                    // never after Stop or Quit, never while Fast-forward or
                    // a recovery step is recorded (`take_auto_start`). Any
                    // other silence keeps the "stopped responding" below.
                    let state = app.state::<AppState>();
                    let ours = attached_slot.lock().await.is_none();
                    let stopped = gen_counter.load(Ordering::SeqCst) != gen
                        || state.quitting.load(Ordering::SeqCst);
                    if crate::read_block_recovery::take_auto_start(
                        &node_datadir(),
                        slot_child_gone(&node_slot),
                        ours,
                        stopped,
                    ) {
                        let p = NodePhase::Warming {
                            message: crate::read_block_recovery::AUTO_START.into(),
                        };
                        *phase_slot.lock().await = p.clone();
                        crate::tray::reflect_phase(&app, &p);
                        // The child is gone; this clears the slot and the
                        // run's state the way Stop does, then the start.
                        stop_node_inner(&state).await;
                        let _ = start_node_projected(&app, &state).await;
                        return;
                    }
                    // A swarm engine that started, answered and then ended
                    // badly (a signal, an exit code other than 0). One such
                    // end is not evidence against the engine: a process
                    // killed for memory, by hand, by a driver swap or with
                    // its virtual machine dies the same way on the default
                    // engine. So the first one is written down and the node
                    // is left to what follows, exactly as the default
                    // engine's is, and the next start is the swarm engine's
                    // again. A second early bad end inside a day is the
                    // engine's: it is held back and the node starts again by
                    // itself on its usual engine. That start's marker is
                    // off, so this arm cannot be taken again, and nothing
                    // here starts the swarm engine again by itself. A clean
                    // exit is not this (someone stopped the node), nor is a
                    // node that is merely silent.
                    let ended_badly = slot_child_crashed(&node_slot);
                    let dd = node_datadir();
                    let step = swarm_crash_step(&SwarmCrash {
                        swarm_engine_run: btx_core::swarm::wanted(&dd),
                        ended_badly: ended_badly.is_some(),
                        ours,
                        stopped,
                        judged: swarm_bad_end_judged,
                        ran_secs: run_started.elapsed().as_secs(),
                        earlier_bad_end: btx_core::swarm::last_bad_end(&dd),
                        now: unix_now_secs(),
                    });
                    let how = ended_badly.unwrap_or_default();
                    match step {
                        SwarmCrashStep::Nothing => {}
                        SwarmCrashStep::NoteIt => {
                            swarm_bad_end_judged = true;
                            note_swarm_bad_end(&dd, &how);
                        }
                        SwarmCrashStep::HoldAndStartAgain => {
                            hold_swarm_engine_back(
                                &dd,
                                &format!(
                                    "it stopped twice within a day, each time soon after it \
                                     started; the last time {how}"
                                ),
                            );
                            let _ = btx_core::swarm::clear_bad_end(&dd);
                            let p = NodePhase::Warming {
                                message: SWARM_ENGINE_CRASH_RESTART.into(),
                            };
                            *phase_slot.lock().await = p.clone();
                            crate::tray::reflect_phase(&app, &p);
                            stop_node_inner(&state).await;
                            let _ = start_node_projected(&app, &state).await;
                            return;
                        }
                    }
                    // ~1 min of continuous silence → tell the user instead of
                    // freezing on a stale number, and stop the node the way
                    // Stop does rather than dropping it onto a SIGKILL.
                    if stops_for_silence(consecutive_failures) {
                        // Say it on screen first: the stop below can take the
                        // full flush grace, and the user should not watch a
                        // stale number for 90 s before being told.
                        let p = NodePhase::Error {
                            message: "The node stopped responding. Press Start to relaunch it."
                                .into(),
                        };
                        *phase_slot.lock().await = p.clone();
                        crate::tray::reflect_phase(&app, &p);

                        // THEN STOP IT THE WAY `Stop` DOES — btx-cli stop, wait
                        // out the flush, SIGKILL only if it never exits.
                        //
                        // This block used to do `*node_slot = None` and nothing
                        // else, under a comment that said "No destructive
                        // action". It was the most destructive line in the file:
                        // the controller is built with `kill_on_drop(true)`
                        // (btx_core::node), so dropping it SIGKILLs btxd on the
                        // spot, with no `btx-cli stop` and no grace, after ~60 s
                        // of RPC silence.
                        //
                        // RPC silence is not death. btxd holds cs_main through
                        // the background `loadtxoutset` this same start path
                        // kicks off, through a heavy ConnectBlock and through a
                        // large reorg, and answers nothing meanwhile. So the
                        // node most likely to be killed here was a HEALTHY one
                        // in the middle of the longest operation it ever does.
                        // node.rs sizes the grace for exactly that: 90 s,
                        // because "a too-small grace turns a graceful stop of a
                        // HEALTHY node into a SIGKILL mid-flush, and the next
                        // start into a long Verifying blocks rebuild" — and on
                        // a pruned keeper that rebuild cannot read the blocks it
                        // needs at all.
                        //
                        // `stop_node_inner` is that path, and it also clears the
                        // state this arm used to leave standing: the macOS
                        // keep-awake assertion (held forever with no node
                        // running, so the Mac never idle-slept again), the
                        // uptime clock, and the stall, fork and archive-service
                        // verdicts, which otherwise kept rendering as CURRENT
                        // facts about a node that was gone. One canonical stop,
                        // so "the refresher gave up" and "the user pressed
                        // Stop" leave the app in the same state.
                        let state = app.state::<AppState>();
                        stop_node_inner(&state).await;
                        return;
                    }
                }
            }
        }
    });
}

/// What the catch-up help (`btx_core::catchup_assist::tick`) is given this
/// refresher tick, or `None` for no tick. `blocks` and `headers` are this
/// tick's `getblockchaininfo`, which the refresher only gets this far with
/// when it answered. `tips` is the last `getchaintips` that answered (read
/// every `FORK_CHECK_EVERY` ticks), `None` until one has this run; `peers` is
/// this tick's `getpeerinfo`, `None` when it failed; `frontier` the
/// `signed_frontier` slot. A read that failed is never handed on as an empty
/// one: no tips would stop the help as if nothing were above the tip, no
/// peers would count the batch's peer as gone, and either would end its
/// conclusion without a line in the log. Never during a header bootstrap
/// (plan decision 9): its node has loaded no snapshot and is restarted when
/// the headers are in.
/// What the phase counts toward from one `getblockchaininfo`: the network
/// height (btx_core::network_height) once the node has blocks, because after
/// mainnet 244,000 `headers` alone stays near `blocks` while a node catches
/// up; the raw header count while it is still fetching headers (`height` 0),
/// which is the number that moves on the "Counting the chain" screen.
pub(crate) fn phase_target(chain: &btx_core::node_api::BlockchainInfo, height: u64) -> u64 {
    if height == 0 {
        chain.headers
    } else {
        chain.network_height()
    }
}

fn catch_up_tick<'a>(
    header_bootstrap: bool,
    blocks: u64,
    headers: u64,
    tips: Option<&'a [btx_core::fork::ChainTip]>,
    peers: Option<&'a [btx_core::node_api::PeerInfo]>,
    frontier: Option<&'a btx_core::node_api::AttestedTip>,
) -> Option<btx_core::catchup_assist::Tick<'a>> {
    if header_bootstrap {
        return None;
    }
    Some(btx_core::catchup_assist::Tick {
        blocks,
        headers,
        tips: tips?,
        peers: peers?,
        frontier,
    })
}

/// Writes the help's report into `AppState::catch_up_help`, unless a stop or
/// restart has superseded this refresher (`refresher_gen`) while its tick
/// was out asking peers. The stop has reset the slot by then, and a late
/// write would carry the old run's conclusion over the reset. The stop bumps
/// the generation before it resets the slot, and the generation is read here
/// under the slot's lock, so a write this lets through lands before the reset.
/// `false` when superseded: the refresher then goes no further this tick.
async fn keep_catch_up_report(
    slot: &tokio::sync::Mutex<btx_core::catchup_assist::CatchUpReport>,
    gen_counter: &std::sync::atomic::AtomicU64,
    gen: u64,
    report: btx_core::catchup_assist::CatchUpReport,
) -> bool {
    let mut kept = slot.lock().await;
    let current = gen_counter.load(Ordering::SeqCst) == gen;
    if current {
        *kept = report;
    }
    current
}

/// The status card's stall sentence. The catch-up help's conclusion
/// (btx_core::catchup_assist) outranks the watchdog's verdict: it holds on
/// any node while the tip trickles in from the engine's rescue, and it says
/// what to do. Not while the engine warns that it cannot check blocks
/// (`cannot_verify`): that is the cause, and the card shows that warning
/// only when no stall is shown. The watchdog's slot is left as it is, so its
/// progress rule and its redial are unchanged.
fn shown_stall(
    no_archive_serves_old_blocks: bool,
    cannot_verify: bool,
    watchdog: Option<btx_core::watchdog::StallVerdict>,
) -> Option<btx_core::watchdog::StallVerdict> {
    if no_archive_serves_old_blocks && !cannot_verify {
        Some(btx_core::watchdog::old_blocks_refused_verdict())
    } else {
        watchdog
    }
}

/// Whether the watchdog's archive redial runs for this verdict. Every class
/// as before, except `PinsRejectEverySignature`: peers are already handing
/// that node signatures and it refuses them all, so another peer changes
/// nothing, UNLESS no authority peer is connected at all. Then a redial
/// costs nothing and may bring a peer that relays signatures from a key the
/// node does pin, so it is kept.
fn watchdog_redials(
    v: &btx_core::watchdog::StallVerdict,
    archive_authority: Option<usize>,
) -> bool {
    v.class != btx_core::watchdog::StallClass::PinsRejectEverySignature
        || archive_authority == Some(0)
}

/// The watchdog's signature fact (`StallFacts::signatures`): the window's
/// deltas, plus what this app can see about why every signature might be
/// refused. Which of this app's shipped keys the engine's live pin lacks,
/// which file in the node folder explains that (read with the same readers
/// the launch uses, never edited), and whether the last update check found a
/// newer easyNode. `None` until the window spans two samples.
fn signature_evidence(
    deltas: Option<btx_core::watchdog::SignatureDeltas>,
    live_pin: &[String],
    datadir: &std::path::Path,
    last_update_outcome: Option<&str>,
) -> Option<btx_core::watchdog::SignatureEvidence> {
    use btx_core::watchdog::{FASTSTART_CONF, RW_CONF};
    let d = deltas?;
    let missing = btx_core::watchdog::shipped_keys_missing(live_pin);
    let missing_explained_by = if missing.is_empty() {
        None
    } else {
        btx_core::watchdog::where_missing_keys_are_set(
            &missing,
            &btx_core::node::rw_conf_pins(&datadir.join(RW_CONF)),
            &btx_core::node::conf_pins_with_includes(&datadir.join(FASTSTART_CONF), datadir),
        )
    };
    Some(btx_core::watchdog::SignatureEvidence {
        accepted_delta: d.accepted,
        rejected_delta: d.rejected,
        duplicates_delta: d.duplicates,
        span_secs: d.span_secs,
        shipped_keys_missing: missing.len(),
        missing_explained_by,
        // `found` is followed by `install-failed` when the install did not
        // land; either way a newer build with a newer key list exists.
        update_known: matches!(last_update_outcome, Some("found" | "install-failed")),
    })
}

/// May the attached-mode stop path actually stop the node it is attached to?
///
/// `None` is "we spawned it" (nothing was ever attached), which is ours.
/// `OurOrphan` is our own previous instance, adopted after a self-update
/// relaunch, which is the case the attached stop path was written for.
/// `Unknown` is a node we cannot vouch for but that no live app claims — we
/// keep stopping it, because refusing would leave the datadir held by
/// something nobody will ever stop.
///
/// `AnotherApp` is the one answer that means hands off, and it is exactly the
/// answer `AttachedTo` documents as "Never ours to stop, and never ours to
/// delete under".
fn attached_node_is_ours_to_stop(attached: Option<AttachedTo>) -> bool {
    !matches!(attached, Some(AttachedTo::AnotherApp))
}

/// Should this start end a header bootstrap (btx_core::node, HEADER BOOTSTRAP)
/// on the node it now serves, by restarting it past the snapshot anchor?
///
/// Only while the marker says one is under way, and only on a node this app
/// may restart: one it launched (which read the marker), or an orphan of its
/// own (a self-update relaunch in the middle of a bootstrap attaches to one,
/// and nothing else would ever end it). Never on another live app's node; the
/// marker then waits for this app's next launch.
fn ends_header_bootstrap(marker_pending: bool, attached: Option<AttachedTo>) -> bool {
    marker_pending && attached_node_is_ours_to_stop(attached)
}

/// What the window says while a stop runs past its grace. The node is still
/// working: saving its state, or on the 0.34.9 engine a block check that a
/// stop cannot cancel and that can take hours on a CPU. Waiting is the safe
/// choice, and quitting is too: a quit leaves the node to finish on its own.
const STILL_STOPPING: &str = "Your node is finishing its work before it stops. This can take \
     a while. You can quit easyNode in the meantime; the node finishes on its own.";

/// When [`STILL_STOPPING`] goes up: a little past the stop's own grace, which
/// starts only once `btx-cli stop` has answered, so a node that is forced at
/// the grace never flashes it.
const STILL_STOPPING_AFTER: std::time::Duration =
    std::time::Duration::from_secs(btx_core::node::SHUTDOWN_GRACE_SECS + 5);

/// Runs `stop`. If it outlasts `after` (the stop's grace), the window shows
/// [`STILL_STOPPING`] until it returns, and then whatever it showed before,
/// unless something else has changed the phase meanwhile. Without this a long
/// stop left the last status on screen, frozen, since the refresher is
/// stopped first.
async fn stop_with_note(
    state: &AppState,
    after: std::time::Duration,
    stop: impl std::future::Future<Output = ()>,
) {
    let mut stop = std::pin::pin!(stop);
    if tokio::time::timeout(after, &mut stop).await.is_ok() {
        return;
    }
    let note = NodePhase::Warming {
        message: STILL_STOPPING.to_string(),
    };
    let before = std::mem::replace(&mut *state.phase.lock().await, note.clone());
    stop.await;
    let mut phase = state.phase.lock().await;
    if *phase == note {
        *phase = before;
    }
}

/// Whether a stop signals the node (`stop_without_rpc_outcome`) instead of
/// asking it through btx-cli: only when the app never armed its RPC and it
/// does not answer now, which is a start hung before RPC. Pure, pinned by a
/// test.
fn stop_needs_no_rpc(rpc_armed: bool, rpc_answers: bool) -> bool {
    !rpc_armed && !rpc_answers
}

/// Does the node's RPC answer at all right now, warmup (-28) included? One
/// quick call with the cookie; no cookie or no answer is `false`.
async fn rpc_answers_at_all(datadir: &Path) -> bool {
    let Ok(client) = RpcClient::from_cookie(rpc_url(datadir), &datadir.join(".cookie")) else {
        return false;
    };
    matches!(
        get_blockchain_info(&client).await,
        Ok(_) | Err(AppError::Rpc { code: -28, .. })
    )
}

/// Counts one `stop_node_inner` in `AppState::stops_under_way` for as long
/// as it lives, and uncounts it on every way out, a panic included.
pub(crate) struct StopUnderWay<'a>(&'a std::sync::atomic::AtomicUsize);

impl<'a> StopUnderWay<'a> {
    fn new(count: &'a std::sync::atomic::AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for StopUnderWay<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Whether a stop of the node is running right now (any caller of
/// `stop_node_inner`: the owner's Stop, a restart's, Quit's). Every restart
/// that waits for others counts it as busy (#242).
pub(crate) fn stop_under_way(state: &AppState) -> bool {
    state.stops_under_way.load(Ordering::SeqCst) > 0
}

/// The owner's Stop (the button and the tray): counted, so that a restart
/// that decided before it does not start the node again after it (#242),
/// then the ordinary stop.
pub(crate) async fn stop_node_by_owner(state: &AppState) {
    // Under way BEFORE it is counted: whoever reads a mark that includes
    // this Stop then also sees a stop under way (`settled_owner_mark`), and
    // never decides on a node whose RPC is still armed only because the
    // Stop's flush has not begun (review of #248).
    let _under_way = StopUnderWay::new(&state.stops_under_way);
    state.owner_stops.fetch_add(1, Ordering::SeqCst);
    stop_node_inner(state).await;
}

/// The owner-stop mark once no stop is under way, read so that a Stop that
/// lands while it is read is seen: wait out stops, read the mark, and read
/// again if a stop began meanwhile. A Stop counted in the mark is then over,
/// so RPC says what it left (`stop_node_by_owner` counts itself as under way
/// before it bumps the mark).
async fn settled_owner_mark(state: &AppState) -> u64 {
    loop {
        while stop_under_way(state) {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let mark = owner_stop_mark(state);
        if !stop_under_way(state) {
            return mark;
        }
    }
}

/// Where the owner's Stops stand now; read when a restart decides to run.
pub(crate) fn owner_stop_mark(state: &AppState) -> u64 {
    state.owner_stops.load(Ordering::SeqCst)
}

/// Whether the owner pressed Stop since `mark` was read. Only this holds a
/// node down: a Stop from before the decision does not, so a restart the
/// owner asks for after a Stop starts the node, and no restart the app makes
/// leaves a node stopped that nobody stopped meanwhile.
pub(crate) fn owner_stopped_since(state: &AppState, mark: u64) -> bool {
    owner_stop_mark(state) != mark
}

/// Stop the node, run `stopped`, then `start` it, unless the owner pressed
/// Stop after `mark` was read (it lands while this stop runs, or waits on
/// the node slot behind it): then the node stays stopped and this is `Ok`.
/// The one place every restart's "start again" is decided, so it is tested
/// without a window.
pub(crate) async fn restart_unless_owner_stopped<P, S, F>(
    state: &AppState,
    mark: u64,
    stopped: P,
    start: S,
) -> Result<(), String>
where
    P: std::future::Future<Output = ()>,
    S: FnOnce() -> F,
    F: std::future::Future<Output = Result<(), String>>,
{
    stop_node_inner(state).await;
    stopped.await;
    if owner_stopped_since(state, mark) {
        eprintln!("[node-app] the owner stopped the node during a restart; not starting it");
        return Ok(());
    }
    start().await
}

/// Graceful stop shared by the command, the tray, and app exit.
pub async fn stop_node_inner(state: &AppState) {
    // Counted for the whole stop, its flush included (`stop_under_way`).
    let _under_way = StopUnderWay::new(&state.stops_under_way);
    // Kill the refresher first so it can't overwrite the Stopped phase.
    state.refresher_gen.fetch_add(1, Ordering::SeqCst);
    stop_esplora(state).await;
    stop_witness(state).await;
    // The node is going down and takes the offer with it; the keeper is told
    // to stop rather than asked to withdraw from a node that is stopping.
    stop_snapshot_serve(state, false).await;
    let launch = state.launch.lock().await.clone();
    let attached = *state.attached_to.lock().await;
    // Before the node slot is locked, never while it is held.
    let rpc_armed = state.rpc.lock().await.is_some();
    {
        let mut guard = state.node.lock().await;
        if let Some(controller) = guard.as_mut() {
            if let Some((btx_cli, datadir)) = launch.as_ref() {
                let answers = rpc_armed || rpc_answers_at_all(datadir).await;
                if stop_needs_no_rpc(rpc_armed, answers) {
                    // A start hung before RPC (Task A review M1): btx-cli
                    // stop cannot reach it, and waiting out the 90 s flush
                    // grace for a node with nothing loaded left it running
                    // behind a Quit.
                    let outcome = controller.stop_without_rpc_outcome(NO_RPC_STOP_GRACE).await;
                    eprintln!(
                        "[node-app] stopped a node that had not opened its RPC ({outcome:?})"
                    );
                } else {
                    stop_with_note(state, STILL_STOPPING_AFTER, async {
                        let _ = controller.stop(btx_cli, datadir).await;
                    })
                    .await;
                }
            }
            *guard = None;
        } else if let Some((btx_cli, datadir)) = launch.as_ref() {
            if attached_node_is_ours_to_stop(attached) {
                // Attached mode (we never spawned it): ask it to stop gracefully
                // and wait out the SAME flush budget a node of our own gets. This
                // is the common case, not the exotic one — after a self-update
                // relaunch the app has adopted the previous instance's orphan, so
                // the very next quit takes this branch. The old 10 s wait here
                // (inherited from stop_foreign_node) force-killed btxd mid-flush
                // and cost a multi-minute shielded-state rebuild on the next start.
                stop_with_note(
                    state,
                    STILL_STOPPING_AFTER,
                    btx_core::node::stop_unmanaged_node(datadir, btx_cli, ATTACHED_STOP_GRACE),
                )
                .await;
            } else {
                // ATTACHED TO SOMEONE ELSE'S NODE. Detach, do not stop.
                //
                // `state.launch` is armed at the top of `start_node_inner`,
                // BEFORE the holder is classified, so it is armed on the Attach
                // path too — including when the holder is another live app's
                // node. This branch used to act on `launch` alone and never read
                // `attached_to`, so Stop, the tray's Stop and Quit all ran
                // `stop_unmanaged_node` against the MINER's btxd on the shared
                // `~/.easybtx` datadir: `btx-cli stop`, then a force-kill once
                // the 90 s grace expired. `AttachedTo::AnotherApp` says what the
                // rule is in one line — "Never ours to stop, and never ours to
                // delete under" — and `node_ownership`/`destructive_allowed`
                // already enforce it for `reclaim_disk_now` and
                // `remove_node_data_now`. The ordinary stop path was the hole.
                //
                // A force-kill there is not a theoretical cost: node.rs measures
                // the shielded-state flush at 90–120 s on an M2 Pro, which is
                // longer than the grace, so the miner's node could be killed
                // mid-flush and pay a multi-minute rebuild on its next start.
                eprintln!(
                    "[node-app] the node serving this datadir belongs to another live app \
                     (the miner, or another window) — detaching without stopping it"
                );
            }
        }
    }
    *state.rpc.lock().await = None;
    *state.attached_to.lock().await = None;
    *state.started_at.lock().unwrap_or_else(|e| e.into_inner()) = None;
    // A stopped node has no CURRENT stall verdict or peer census — leaving
    // them made get_node_status report the dead run's stall as live.
    *state.stall_verdict.lock().await = None;
    *state.archive_peers_cache.lock().await = None;
    *state.tx_relay_cache.lock().await = None;
    state.peer_nicknames_cache.lock().await.clear();
    *state.archive_service.lock().await = None;
    *state.matmul_trusted.lock().await = None;
    *state.signature_window.lock().await = Default::default();
    *state.signed_frontier.lock().await = None;
    *state.chain_agreement.lock().await = None;
    *state.catch_up_help.lock().await = Default::default();
    *state.fork.lock().await = None;
    *state.tip_median_time.lock().await = None;
    state.engine_warnings.lock().await.clear();
    *state.history_check.lock().await = Default::default();
    *state.started_from.lock().await = None;
    // Release the keep-awake assertion — the Mac may sleep again.
    *state.sleep_guard.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Gracefully stop the node OFF the main thread, then exit. This is the whole
/// fix for "I have to force-quit": the old path ran the (up to ~90s) shielded
/// flush synchronously in the ExitRequested handler, freezing the UI. Here the
/// stop is awaited on the async runtime while the window shows "stopping…", and
/// only then does the process exit. Idempotent — the first caller wins.
pub fn spawn_graceful_quit(app: &AppHandle) {
    let state = app.state::<AppState>();
    if state.quitting.swap(true, Ordering::SeqCst) {
        return; // a quit is already in flight
    }
    // Every quit, the red X's included: a launch from now on is told
    // "exiting" and waits for this app to be gone (second_launch, #250).
    crate::second_launch::exiting();
    // Show progress instead of a frozen dock icon — reassuring even on a tray
    // quit where the window was hidden.
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.emit("app-quitting", ());
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        // Backstop: normally the graceful stop is quick, and btxd's shielded
        // flush is worth waiting for (a clean stop = an instant next start). But
        // a wedged btxd must NEVER turn "quit" back into a force-quit — so if the
        // stop overruns the grace window, exit anyway. btxd's pidfile/lock
        // recovery handles the hard stop on the next launch.
        let _ = tokio::time::timeout(QUIT_GRACE, stop_node_inner(&state)).await;
        // The node is stopped: a launch waiting on the socket may start now.
        crate::second_launch::release();
        app.exit(0);
    });
}

/// Settings: change what the red X does. Only the three known modes are
/// accepted, so a bad value from the UI can't wedge the close handler.
#[tauri::command]
pub fn set_on_close(mode: String) -> Result<(), String> {
    if !matches!(mode.as_str(), "ask" | "tray" | "quit") {
        return Err(format!("unknown close mode: {mode}"));
    }
    NodeAppSettings::update(&node_datadir(), |s| s.on_close = mode.clone());
    Ok(())
}

/// The close dialog's answer. `quit` stops the node and exits; otherwise the
/// window hides to the tray and the node keeps running. `remember` persists the
/// choice so the red X stops asking.
#[tauri::command]
pub fn close_choice(app: AppHandle, quit: bool, remember: bool) -> Result<(), String> {
    if remember {
        let mode = if quit { "quit" } else { "tray" };
        NodeAppSettings::update(&node_datadir(), |s| s.on_close = mode.to_string());
    }
    if quit {
        spawn_graceful_quit(&app);
    } else if let Some(w) = app.get_webview_window("main") {
        let _ = w.hide();
    }
    Ok(())
}

// ── The status snapshot the UI polls ────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct NodeStatusInfo {
    /// Whether a node run is active (rpc armed).
    pub running: bool,
    /// The current phase (tagged enum — carries height/peers/progress).
    pub phase: NodePhase,
    /// Seconds since this run started (0 when stopped).
    pub uptime_secs: u64,
    /// Free MB on the datadir volume (0 = not measured).
    pub disk_free_mb: u64,
    /// Low-disk warning thresholds (MB free), from the ONE canonical definition
    /// in btx_core::disk — the frontend compares against these instead of
    /// hardcoding numbers that could drift from the Rust side.
    pub disk_warn_mb: u64,
    pub disk_critical_mb: u64,
    /// What a fresh install of the CURRENTLY SELECTED profile needs free,
    /// from the same `disk_required` the preflight applies, so a keeper reads
    /// 20 GiB and a full node 140. The wizard renders this instead of a
    /// hardcoded string: "~105 GB" and 140 GiB were on screen at the same time
    /// once, and then 140 was shown to keepers the preflight would pass at 20.
    ///
    /// Always the FRESH figure, even for a resume gated at 2 GiB: overstating
    /// is the safe direction, and the resume figure is not what the disk will
    /// hold once the sync finishes.
    pub disk_required_mb: u64,
    /// Size of the datadir in MB (cached, refreshed ≤ every 60 s).
    pub datadir_size_mb: u64,
    /// The datadir path (Settings display).
    pub datadir: String,
    /// The btxd release tag installed/launched.
    pub node_tag: String,
    /// Whether the node binaries are present for that tag.
    pub installed: bool,
    /// Whether first-run setup has completed.
    pub setup_complete: bool,
    /// False only on a brand new install that has not yet seen the welcome
    /// panel. See `NodeAppSettings::welcome_shown`.
    pub welcome_shown: bool,
    /// Keep-awake toggle state.
    pub keep_awake: bool,
    /// Whether "keep awake" does anything on this build. The guard is an inert
    /// zero-sized value off macOS, so on Linux and Windows this switch was
    /// shown, defaulted ON, and prevented nothing — and toggling it off and
    /// back on, the obvious recovery, also did nothing and still returned Ok.
    pub keep_awake_supported: bool,
    /// Whether this app runs inside WSL2, where the GPU recovery switch
    /// applies (`btx_core::wsl::this_host_runs_in_wsl`). Settings shows the
    /// switch only here.
    pub in_wsl: bool,
    /// The GPU recovery switch: restart WSL when the block verifier is lost.
    pub gpu_recovery_restarts_wsl: bool,
    /// What this platform calls the place a closed window keeps running: the
    /// "menu bar" on macOS, the "system tray" everywhere else.
    ///
    /// The copy said "menu bar" unconditionally - in the first-run pitch, the
    /// close dialog, the close-behaviour setting and a button label. On Windows
    /// and Linux that is a place the user does not have, in a dialog asking
    /// them to choose it. The frontend has no platform signal of its own, so
    /// the noun is supplied here and swapped into the sentence rather than the
    /// sentences being duplicated per platform.
    pub tray_term: String,
    /// Explorer mode (txindex) — the persisted user choice.
    pub txindex_enabled: bool,
    /// Whether Explorer mode can run on this node at all: no pruning in
    /// effect or chosen (`ask::explorer_mode_available`). Settings greys the
    /// switch out with the reason when it cannot.
    pub explorer_available: bool,
    /// Attestation serving (`matmulattestationserve=1`) — the persisted user
    /// choice, or a hand-set conf flag the start path adopted. A change
    /// applies on the next node (re)start.
    pub attestation_serve_enabled: bool,
    /// The signer role (`btx_core::signer`): the persisted switch; whether it
    /// can mean anything on this host, decided at the last start from the
    /// same rule as the launch (`None` before the first start); the public key
    /// of the key on disk, for the copy button (`None` when there is none, or
    /// the switch is off); and whether the engine reports this node holding a
    /// key AND validating, which is the only state in which it signs. The
    /// close dialog warns on the last one, not on the setting: a setting is
    /// what WILL be true, and a mirror freezing because this window closed is
    /// about what IS.
    pub signer_enabled: bool,
    pub signer_applies_here: Option<bool>,
    pub signer_pubkey: Option<String>,
    pub signing_live: bool,
    /// Offer the public key to easybtx.com so a mirror operator can pin it
    /// (`btx_core::checkin`), and what came of the last attempt this run.
    /// `None` until a signing node has tried once.
    pub signer_publish_enabled: bool,
    pub signer_offer: Option<SignerOfferStatus>,
    /// Be counted in the network stats (`stats_share_enabled`), and what came
    /// of the last check-in that sent this run. `None` until one went out.
    pub stats_share_enabled: bool,
    pub stats_share: Option<SignerOfferStatus>,
    /// What this node is really providing to other nodes right now: at the
    /// signed frontier and serving history, advertising the archive bit while
    /// silently degraded to the live window, or not serving at all. `None`
    /// until the refresher has completed one tick.
    pub archive_service: Option<btx_core::frontier::ArchiveService>,
    /// The same verdict as one sentence for a human, and whether it is the
    /// state that deserves attention.
    ///
    /// Carried BESIDE the tagged enum rather than inside it, on purpose. The
    /// enum's wire shape is pinned field-by-field by a test in btx-core, and
    /// the sentences live in `ArchiveService::message()` — so shipping the
    /// rendered string keeps the copy in one place instead of growing a second
    /// copy in TypeScript that drifts from the first.
    pub archive_service_message: Option<String>,
    pub archive_service_needs_attention: bool,
    /// Which role this node actually fills on the network (`btx_core::role`):
    /// how it validates, whether the key it holds produces anything, what it
    /// serves, whether anyone can reach it, where it stands on the chain.
    /// Decided from the engine's own answers — `getmatmultrustedstatus` kept
    /// whole from the refresher tick, and `localservices` / `connections_in`
    /// from the `getnetworkinfo` this poll already makes — never from a
    /// setting, which is what WILL be true at the next start.
    ///
    /// `None` when the node is stopped or `getnetworkinfo` did not answer: no
    /// measurement, no claim, the same discipline as `inbound_peers`. Inside a
    /// `Some`, an unanswered `getmatmultrustedstatus` is reported as unknown
    /// on the lines that depend on it, never as "no key" — absence of an
    /// answer was exactly how a key pinned on a mirror on 2026-09-03 signed
    /// nothing for eleven days without anybody being told.
    pub role: Option<btx_core::role::NodeRole>,
    /// The same role as one line per fact, with the sentence about whether it
    /// helps rendered in Rust. Empty when `role` is `None`. Shipped beside the
    /// struct for the reason `archive_service_message` is: the copy lives in
    /// one place, with tests, instead of growing a TypeScript twin that drifts.
    pub role_lines: Vec<btx_core::role::RoleLine>,
    /// A longer chain this node cannot obtain blocks for (`btx_core::fork`),
    /// or `None` when healthy or not yet measured. The 2026-09-05 lesson: a
    /// node on a minority branch must not look like a healthy node on a quiet
    /// network. The tagged value for machines and the rendered sentence for
    /// people, for the same reason `archive_service` ships both.
    pub fork: Option<btx_core::fork::ForkAlarm>,
    pub fork_message: Option<String>,
    /// The tip's own age, measured against the wall clock rather than against
    /// what our peers believe. `true` once the newest block is older than
    /// `btx_core::node_api::TIP_STALE_AFTER_SECS` (2 h).
    ///
    /// A node whose peers are stuck with it reports `blocks == headers`, no
    /// `fork`, and looks healthy. This is the field that does not.
    pub tip_stale: bool,
    /// Seconds since the tip's median time, or `None` when the node is stopped
    /// or has not answered. Shipped next to the flag for the same reason
    /// `fork` ships next to `fork_message`: the number for machines, the
    /// sentence for people.
    pub tip_age_secs: Option<u64>,
    pub tip_stale_message: Option<String>,
    /// The network's signers have confirmed blocks this node has not even
    /// received (`btx_core::engine_warnings`). For the chain card when neither
    /// the tip's age nor a known longer branch says anything, which is exactly
    /// the case it exists for: blocks equal headers, no branch is known, and
    /// the tip is not old enough to be stale yet. `None` otherwise.
    pub behind_signers_message: Option<String>,
    /// Everything else btxd is warning about, one sentence each, those that
    /// ask for attention first. Empty when stopped or when there is nothing.
    pub engine_notes: Vec<btx_core::engine_warnings::EngineNote>,
    /// How far the background check of the snapshot's older history has got
    /// (`btx_core::node_api::HistoryCheck`), for the status screen's
    /// "Checking older history" line and bar. `None` when the node is stopped,
    /// never loaded a snapshot, or the engine reports the check done, and
    /// while the snapshot's own height (the check's base) has not been read
    /// yet: the line is never shown against a guessed base.
    pub history_check: Option<btx_core::node_api::HistoryCheck>,
    /// The history line's second sentence: where the chain the node runs on
    /// started, and who confirmed it ("Started from block 233,800, confirmed
    /// by Mende and jpp."), from the start record, and only while that record
    /// describes this chain (`btx_core::snapshot_start::started_from_current`).
    /// `None` when the node is stopped or there is no such record.
    pub started_from: Option<String>,
    /// The nickname the user has chosen (empty = none). This is what WILL be
    /// broadcast; `subversion` below is what IS.
    pub node_nickname: String,
    /// Our user agent exactly as peers see it, e.g. `/BTX:0.34.6(alice)/`.
    /// `None` when the node is not running or did not answer. Shown rather than
    /// derived, because btxd builds this once at init: a nickname set after the
    /// node started is not live until the next start, and the honest way to say
    /// that is to display the real string beside the setting.
    pub subversion: Option<String>,
    /// The nickname btxd is broadcasting RIGHT NOW, parsed out of `subversion`.
    /// `None` when the node is down, has not answered, or carries no comment.
    /// This, not `node_nickname`, is what "you are X" must be rendered from: a
    /// name saved on a running node is not on the wire until the next start,
    /// and a name cleared on a running node is still on it.
    pub broadcast_nickname: Option<String>,
    /// Nicknames of the peers we are connected to. Untrusted display text
    /// chosen by strangers — filtered and capped by `btx_core::nickname`.
    pub peer_nicknames: Vec<String>,
    /// The local service report (`service-report.json` in the datadir) — the
    /// persisted user choice. Local file only; nothing is uploaded.
    pub service_report_enabled: bool,
    /// Wallet view toggle (Settings) — drives the header icon's visibility.
    pub wallet_enabled: bool,
    /// What the red X does: "ask" | "tray" | "quit" (Settings segmented control).
    pub on_close: String,
    /// How btxd is executing MatMul RC ExactReplay — its OWN reported mode
    /// (`strict-device` / `auto-fallback` / `cpu-diagnostic`), not our guess.
    /// `None` until btxd has logged it (early startup, or a pre-v0.33.2 node).
    pub rc_mode: Option<String>,
    /// True only when this node validates MatMul consensus independently, i.e.
    /// strict-device on a qualified device. This is the honest answer to "am I
    /// a real full node?" after the v4.7 fork.
    pub rc_validates_independently: bool,
    /// True when the node keeps validating but may drift behind the tip because
    /// it is replaying RC episodes without a qualified accelerator.
    pub rc_may_fall_behind: bool,
    /// btxd's own reason string for the mode it picked, when it gave one.
    pub rc_reason: Option<String>,
    /// btxd is in `strict-device` mode with a provider that did NOT qualify —
    /// the stall. The node is up and looks healthy but cannot advance past the
    /// fork height. Derived from btxd's own `ready=` flag, not from scanning
    /// for a failure string (see `node::node_rc_status`), or from btxd's
    /// standing warning that it cannot check the next block, which it keeps up
    /// for as long as that is true.
    pub rc_stalled: bool,
    /// That standing warning as the sentence the Block checking card shows in
    /// place of its generic one, with btxd's reason (`btx_core::engine_warnings`).
    /// `None` when the engine is not saying it.
    pub rc_unverifiable_message: Option<String>,
    /// This node follows the chain past the MatMul v4.7 fork through a quorum
    /// of signed attestations rather than replaying the proof itself. True on
    /// machines btxd will not accept, which would otherwise park at 184,999.
    pub rc_trusted_mirror: bool,
    /// The owner chose to follow signatures on a machine that could check
    /// blocks itself (`btx_core::node::follows_signatures_by_choice`). Drives
    /// the Settings switch that takes it back.
    pub follow_signatures: bool,
    /// Whether this machine may check blocks itself, as far as the app can
    /// know before the engine's first start (`full_check_possible`). The setup
    /// screen greys out Full check when it is false.
    pub full_check_possible: bool,
    /// Whether the setup screen selects Full check first (`full_check_first`):
    /// true on an NVIDIA machine, false on a Mac, where Quick start comes
    /// first and Full check can still be picked. Read only while
    /// `full_check_possible` is true.
    pub full_check_first: bool,
    /// The engine refused this Mac's graphics chip at a start, and the app
    /// moved the node to following signatures
    /// (`btx_core::node::matmul_consensus_was_refused`). The status screen
    /// says so once.
    pub chip_refused: bool,
    /// A validating start hung in the engine's GPU check and the app moved
    /// the node to following signatures (`btx_core::node::gpu_start_hung`).
    /// The Block checking card says why, and the Settings switch shows so the
    /// owner can try the card again.
    pub gpu_start_hung: bool,
    /// How the window names this machine's GPU: "graphics chip" on a Mac,
    /// "graphics card" elsewhere (`btx_core::node::graphics_word`).
    pub graphics_word: String,
    /// Bytes this node has uploaded to peers this run (`getnettotals`).
    ///
    /// Feeds the "Helping the network" card: chain data other people actually
    /// took from this machine. `None` (not 0) when the node is stopped or did
    /// not answer, so the UI hides the claim instead of rendering "0 B served"
    /// at the user who is deciding whether any of this is worth it.
    pub bytes_sent: Option<u64>,
    /// Peers that connected to US this run (`getnetworkinfo.connections_in`),
    /// or `None` when the node is stopped or did not answer.
    ///
    /// The direction is the point. Outbound peers are ones we dialled and take
    /// the chain FROM. Inbound are ones that reached us, which is only possible
    /// if this machine is actually reachable, and it is the only way an ordinary
    /// node supplies the network instead of only consuming it. The contribution
    /// card used to read the TOTAL and say "N nodes are connected to you", which
    /// on a normal home Mac was the wrong way round for every one of them.
    ///
    /// `None`, not 0, on no measurement: same discipline as `bytes_sent`, so the
    /// card says nothing rather than accusing a node of being unreachable on the
    /// strength of a failed RPC call.
    pub inbound_peers: Option<u64>,
    /// Trusted-mirror peer health: how many archive peers we see, how many
    /// pass the authority gate (manual/noban — the ones the node will actually
    /// ask), and live attestation flow both ways. `authority == 0` on a
    /// trusted mirror is the root cause of the silent-stall class and should
    /// be surfaced BEFORE the height freezes. `None` when stopped/unanswered.
    pub archive_peers: Option<btx_core::node_api::ArchivePeerSummary>,
    /// Whether the node is exchanging transactions with its peers, not just
    /// blocks (`receiving` | `isolated` | `unknown`). The role card shows it as
    /// its "Transactions" line, rendered in Rust; this is the verdict itself.
    /// `None` when stopped or the peer census did not answer.
    pub tx_relay: Option<btx_core::node_api::TxRelayHealth>,
    /// The stall discriminator's verdict once the tip has been frozen past the
    /// verdict window (mirrors only). `None` = healthy or no verdict. The
    /// refresher clears it the moment progress resumes.
    pub stall: Option<btx_core::watchdog::StallVerdict>,
    /// The user's node profile CHOICE ("full" | "keeper").
    pub node_profile: String,
    /// Whether this datadir has already deleted blocks, read from the folder
    /// rather than from the conf the app itself wrote. The two disagree on any
    /// datadir that pruned before this app managed it, and the folder wins:
    /// a pruned datadir cannot be talked into keeping everything, so a profile
    /// that says "keep it all" is a claim the app cannot make good on.
    pub datadir_pruned: bool,
    /// Whether the bundled engine can honour the keeper profile. When the
    /// choice is "keeper" and this is false, the UI says the profile arrives
    /// with the next engine update — the choice is stored, not lost.
    pub keeper_engine_ready: bool,
    /// Esplora mode: serve wallets from this node. The choice, the address,
    /// whether both sidecars are up, the guardian's freshness verdict
    /// (`fresh` | `stale` | `unverified`), and the sentence to show beside the
    /// switch: the verdict's reason while running, else why it is not.
    pub esplora_enabled: bool,
    pub esplora_listen: String,
    /// The address the RUNNING front is actually bound to, which is not the
    /// same thing as the setting: the setting can be changed while the front
    /// is up, and it applies at the next start. `None` when nothing is
    /// running. The row must name this one, or it tells an operator to point a
    /// wallet at a port nothing is listening on.
    pub esplora_serving_on: Option<String>,
    pub esplora_running: bool,
    /// Both sidecars are alive but the endpoint is not answering yet, which on
    /// a first run means electrs is building its index. That takes hours on a
    /// full chain, and it is not an error — the alternative is telling an
    /// operator their working node "did not answer" for an afternoon.
    pub esplora_indexing: bool,
    pub esplora_freshness: Option<String>,
    pub esplora_message: Option<String>,
    /// Why Esplora cannot run on this machine at all, said calmly; `None`
    /// when it can, or when it is off.
    pub esplora_unavailable: Option<String>,
    /// "Same chain as other sources" (btx_core::chain_agreement), its
    /// sentences rendered in Rust. `None` when stopped or before the first
    /// comparison of this run.
    pub chain_agreement: Option<btx_core::chain_agreement::ScreenRow>,
    /// Serve the two routes a wallet needs to settle a fork. Unlike Esplora
    /// mode this needs no second binary and no particular prune posture, so
    /// `witness_running` is simply whether it is on and the node is up.
    pub witness_enabled: bool,
    /// The saved setting, which the text input round-trips.
    pub witness_listen: String,
    /// The address the running server is actually BOUND to, when one is
    /// running. It can differ from the setting for a whole session, and the
    /// difference is the one that matters: narrowing the setting back to
    /// loopback does not close a port that is already open.
    pub witness_serving_on: Option<String>,
    pub witness_running: bool,
    /// True when the bind address accepts connections from outside this
    /// machine, so the UI can say what the setting actually does.
    pub witness_public: bool,
    /// Why it is not running when it is on. `None` otherwise.
    pub witness_message: Option<String>,
    /// Produce and serve an attested snapshot of the chain state
    /// (`btx_core::snapshot_serve`): the choice, and the keeper's last word,
    /// which is `None` while the role is off or the node is down.
    pub snapshot_serve_enabled: bool,
    pub snapshot_serve: Option<btx_core::snapshot_serve::ServeStatus>,
    /// The last self-update check: when it finished (RFC 3339, UTC), how it
    /// ended (one of `update_log::UPDATE_CHECK_OUTCOMES`), and the short
    /// detail recorded with it. `None`/empty until the first check finishes.
    /// The pane's "Last check" line is rendered from these on every tick, so
    /// the automatic check is no longer silent about what it did, and the line
    /// reads the same after the relaunch an install causes. From the settings
    /// file, where `record_update_check` keeps them.
    pub last_update_check_at: Option<String>,
    pub last_update_check_outcome: Option<String>,
    pub last_update_check_detail: String,
}

#[tauri::command]
pub async fn get_node_status(state: State<'_, AppState>) -> Result<NodeStatusInfo, String> {
    let datadir = node_datadir();
    let settings = NodeAppSettings::load(&datadir);
    let tag = settings
        .btx_release_tag
        .clone()
        .unwrap_or_else(|| NODE_RELEASE_TAG.to_string());

    let phase = state.phase.lock().await.clone();
    let running = state.rpc.lock().await.is_some();
    let uptime_secs = state
        .started_at
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .map(|t| t.elapsed().as_secs())
        .unwrap_or(0);

    // Cheap every poll: statvfs. On a true first run the datadir doesn't exist
    // yet (setup creates it) and statvfs would report 0 ("not measured") on
    // exactly the screen whose job is "do I have enough space?" — probe the
    // nearest existing ancestor instead.
    let disk_probe = if datadir.exists() {
        datadir.clone()
    } else {
        btx_core::platform::home_dir().unwrap_or_else(|| PathBuf::from("."))
    };
    let disk_free_mb = btx_core::disk::free_disk_mb(&disk_probe);
    // Heavy (recursive walk of a ~124 GiB tree on a full node): refresh at most
    // once a minute,
    // OFF the async executor (spawn_blocking) and WITHOUT holding the cache
    // lock during the walk — a cold-cache walk can take seconds and would
    // otherwise stall every concurrent status poll behind the mutex.
    let datadir_size_mb = {
        let (cached_mb, measured_at) = *state
            .datadir_size_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let stale = measured_at
            .map(|t| t.elapsed().as_secs() >= 60)
            .unwrap_or(true);
        let walking = state.size_walk_running.clone();
        if stale
            && walking
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            let dd = datadir.clone();
            let cache = state.datadir_size_cache_handle();
            tauri::async_runtime::spawn_blocking(move || {
                let bytes = btx_core::disk::dir_size_bytes(&dd);
                *cache.lock().unwrap_or_else(|e| e.into_inner()) =
                    (bytes / (1024 * 1024), Some(std::time::Instant::now()));
                walking.store(false, Ordering::SeqCst);
            });
        }
        cached_mb // serve the last measurement; the walk lands for a later poll
    };

    // How is btxd actually validating MatMul RC? Ask btxd, don't infer it from
    // the platform: a Mac whose Metal shaders fail to build at runtime falls
    // back to CPU and would then stall under strict-device, while a
    // platform-based guess would still claim "qualified".
    //
    // Read the log only until btxd has told us, then cache for the rest of the
    // run. btxd logs its verdict ONCE at startup, behind a production canary
    // that takes minutes, and the poll can only afford a bounded tail read — so
    // on a node up for hours that line has long scrolled out of the window.
    // Without the cache the Block-checking card would vanish on exactly the
    // long-running nodes it exists to describe. Caching also drops the per-poll
    // file read to zero once the answer is known.
    let (rc_policy, rc_stalled) = if running {
        let cached = state.rc_status_cache.lock().await.clone();
        match cached {
            Some(hit) => hit,
            None => {
                let fresh = btx_core::node::node_rc_status(&datadir);
                // Only latch once btxd has actually said something: a `None`
                // policy just means "not logged yet" (early startup), and
                // latching that would freeze the card hidden forever.
                if fresh.0.is_some() || fresh.1 {
                    *state.rc_status_cache.lock().await = Some(fresh.clone());
                }
                fresh
            }
        }
    } else {
        (None, false)
    };

    // What btxd itself is warning about (btx_core::engine_warnings). Two of
    // them have a card of their own; the rest are listed as notes.
    let engine_warnings = if running {
        state.engine_warnings.lock().await.clone()
    } else {
        Vec::new()
    };
    let cannot_verify = engine_warnings.iter().find(|w| {
        matches!(
            w,
            btx_core::engine_warnings::EngineWarning::CannotVerifyBlocks { .. }
        )
    });
    // The engine's standing warning outranks the startup log line cached
    // above. That line is written once, so a chip quarantined an hour into a
    // run is reported here and nowhere else.
    let rc_stalled = rc_stalled || cannot_verify.is_some();
    let rc_unverifiable_message = cannot_verify.map(|w| w.message());
    let behind_signers_message = engine_warnings
        .iter()
        .find(|w| {
            matches!(
                w,
                btx_core::engine_warnings::EngineWarning::BehindSigners { .. }
            )
        })
        .map(|w| w.message());
    let mut engine_notes: Vec<_> = engine_warnings
        .iter()
        .filter(|w| w.is_note())
        .map(|w| w.note())
        .collect();
    // The read-block recovery's own line: a step being watched, or one that
    // worked in the last day. Calm: it asks nothing of the person.
    if let Some(message) = crate::read_block_recovery::status_note(&datadir) {
        engine_notes.push(btx_core::engine_warnings::EngineNote {
            message,
            needs_attention: false,
        });
    }
    // The twin-freeze recovery's line (REMOVE WHEN 0.35 SHIPS): a block set
    // aside and being watched, or one handled in the last day.
    if let Some((message, needs_attention)) = btx_core::twin_freeze::status_note(
        &datadir,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    ) {
        engine_notes.push(btx_core::engine_warnings::EngineNote {
            message,
            needs_attention,
        });
    }

    // Take a CLONE of the handle and drop the guard before any await. Holding
    // `state.rpc` across a network round-trip is what every other call site in
    // this file avoids (ask.rs, wallet.rs, and the refresher below all clone
    // first), and this was the one place that did not: two of these blocks in
    // a row each held the shared mutex across an RPC whose timeout is 60 s.
    // A btxd that accepts the connection and never answers therefore froze the
    // dashboard on stale numbers and starved the refresher that is supposed to
    // notice and say "The node stopped responding."
    let rpc = if running {
        state.rpc.lock().await.clone()
    } else {
        None
    };

    // Cheap counter read on a live node; skipped entirely when stopped. Any
    // failure degrades to None so a node that does not answer simply drops the
    // claim rather than reporting a zero it never earned.
    let bytes_sent = match rpc.as_ref() {
        Some(rpc) => btx_core::node_api::get_net_totals(rpc)
            .await
            .ok()
            .map(|t| t.total_bytes_sent),
        None => None,
    };

    // Same shape and the same degrade-to-None discipline as bytes_sent above.
    // The whole struct is kept because `subversion` rides along on the same
    // getnetworkinfo — showing a user exactly what the network sees them as
    // therefore costs no extra RPC.
    let net = match rpc.as_ref() {
        Some(rpc) => btx_core::node_api::get_connection_counts(rpc).await.ok(),
        None => None,
    };
    let inbound_peers = net.as_ref().map(|c| c.inbound);

    // Read the frontier verdict ONCE: the payload carries the tagged value for
    // machines and the rendered sentence for people, and taking the lock twice
    // could ship two different ticks in one status.
    let archive_service = state.archive_service.lock().await.clone();

    // ── Which role does this node fill? ─────────────────────────────────────
    // Decided by btx_core::role from three things this poll and the refresher
    // already hold: the engine's own getmatmultrustedstatus (kept whole in its
    // slot by the tick), the service bits and inbound count riding on the
    // getnetworkinfo above, and the frontier verdict just read. No new RPC.
    //
    // Gated on `net`, not only on `running`: a running node whose
    // getnetworkinfo failed has no service bits to judge, and an empty hex
    // string would read as "advertises nothing", which is the degraded-start
    // sentence aimed at a healthy node over one lost call. No measurement, no
    // claim — the same rule inbound_peers follows a few lines up.
    let matmul_trusted = if running {
        state.matmul_trusted.lock().await.clone()
    } else {
        None
    };
    // Headers beyond blocks, from the phase the refresher already computed.
    let blocks_behind_headers = match &phase {
        NodePhase::Ready { blocks_behind, .. } => Some(*blocks_behind),
        NodePhase::Syncing {
            height, headers, ..
        } => Some(headers.saturating_sub(*height)),
        _ => None,
    };
    // The signed-block window, read only while a key is on the wire; the role
    // line renders it. The public key is the one the start path derived, so a
    // switch flipped since then shows what the RUNNING node signs as.
    let signer_pubkey = state.signer_pubkey.lock().await.clone();
    // One lock, both answers. `signed_recent` needs a key of our own;
    // `distinct_signers` does not and is the one number that says whether this
    // node survives losing a machine, so a keyless mirror gets it too.
    //
    // Only a node that has CAUGHT UP may answer the second one. A node still
    // syncing is reading a window of old blocks, or of blocks below the height
    // where attestations begin at all, and would report zero distinct keys;
    // role.rs renders that as "Following signed attestations, none arriving",
    // which on a first install is both alarming and wrong. The window keeps
    // filling while it syncs, so the answer is ready the moment it is allowed
    // to be given. A check that cannot yet be evaluated says nothing.
    let caught_up = matches!(phase, NodePhase::Ready { .. });
    let (signed_recent, distinct_signers) = {
        let window = state.recent_signers.lock().await;
        match window.as_ref() {
            Some(w) if running => (
                signer_pubkey.as_ref().map(|pk| w.signed_by(pk)),
                caught_up
                    .then(|| w.distinct_signers_if_conclusive())
                    .flatten(),
            ),
            _ => (None, None),
        }
    };
    // The newest block's age and the signed frontier: the two witnesses that
    // can overrule "At the tip" (btx_core::role). Read before the role so the
    // card and the stale banner below use the same age.
    let tip_median_time = *state.tip_median_time.lock().await;
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let tip_stale = tip_median_time
        .map(|mt| btx_core::node_api::tip_is_stale(mt, now_unix))
        .unwrap_or(false);
    let tip_age_secs = tip_median_time
        .filter(|mt| *mt > 0)
        .map(|mt| now_unix.saturating_sub(mt).max(0) as u64);
    let signed_frontier = if running {
        state.signed_frontier.lock().await.clone()
    } else {
        None
    };
    let history = if running {
        *state.history_check.lock().await
    } else {
        Default::default()
    };
    let history_check = history.check;
    let started_from = if running {
        state.started_from.lock().await.clone()
    } else {
        None
    };
    let role = net.as_ref().filter(|_| running).map(|n| {
        btx_core::role::node_role(
            matmul_trusted.as_ref(),
            &n.localservices,
            &n.localservicesnames,
            n.inbound,
            uptime_secs,
            blocks_behind_headers,
            archive_service.as_ref(),
        )
        .with_signed_recent(signed_recent)
        .with_distinct_signers(distinct_signers)
        .with_tip_age(tip_age_secs)
        .with_signed_frontier(signed_frontier.as_ref())
        // A validating node says its older history is still being checked
        // for as long as the engine reports it unchecked, whichever snapshot
        // it started from: the engine's compiled one leaves that history as
        // unchecked as a signed one, and the status screen shows the check
        // for both (btx_core::role). Not gated on the line's base height:
        // the sentence needs none, and a getblockheader that keeps failing
        // would hold it back.
        .with_unchecked_history(history.unchecked)
    });
    // Whether the node exchanges transactions, from the refresher's per-tick
    // census like archive_peers below. It rides the role card as one more line,
    // after where the node stands on the chain; no line when there is no
    // measurement, and none on a card that is not shown.
    let tx_relay = if running {
        state.tx_relay_cache.lock().await.clone()
    } else {
        None
    };
    let mut role_lines = role.as_ref().map(|r| r.lines()).unwrap_or_default();
    if let (false, Some(h)) = (role_lines.is_empty(), tx_relay.as_ref()) {
        role_lines.push(btx_core::node_api::tx_relay_line(h));
    }
    let signing_live = role.as_ref().is_some_and(|r| r.signs_for_mirrors());
    let signer_applies_here = *state.signer_applies_here.lock().await;

    let subversion = net.map(|c| c.subversion).filter(|s| !s.is_empty());
    let fork = state.fork.lock().await.clone();
    let tip_stale_message = if tip_stale {
        tip_age_secs.map(|secs| {
            let hours = secs / 3600;
            format!(
                "The newest block this node has is {} hours old. That is measured against \
                 the clock, not against what its peers report, so it holds even when every \
                 peer agrees with it. The node is not following the chain.",
                hours
            )
        })
    } else {
        None
    };

    // Archive-peer census for the trusted-mirror health card: served from the
    // refresher's per-tick cache (≤3 s old) instead of running a second full
    // getpeerinfo on every ~1.5 s UI poll. Same degrade-to-None discipline as
    // bytes_sent: no measurement, no claim.
    let peer_nicknames = if running {
        state.peer_nicknames_cache.lock().await.clone()
    } else {
        Vec::new()
    };

    let archive_peers = if running {
        state.archive_peers_cache.lock().await.clone()
    } else {
        None
    };

    // Esplora: both sidecars alive, and what the guardian last said. A dead
    // child is reported as not running even while the setting is on.
    let (esplora_running, esplora_serving_on) = {
        let mut guard = state.esplora.lock().await;
        match guard.as_mut() {
            Some(s) => (s.health().all_up(), Some(s.listen.clone())),
            None => (false, None),
        }
    };
    let esplora_verdict = state.esplora_verdict.lock().await.clone();
    // electrs binds its HTTP port only once the initial index is built, so
    // "running, and no tip yet" is the signature of a first index rather than
    // of a fault. Only the app can tell those apart: it spawned the processes
    // and knows they are alive.
    let esplora_indexing = esplora_running
        && esplora_verdict
            .as_ref()
            .is_some_and(|v| v.served_tip.is_none());
    let esplora_message = if esplora_indexing {
        Some(
            "electrs is building its index. On a full chain the first run takes hours; \
             the node keeps working throughout, and the log is in the esplora folder \
             inside your data folder."
                .to_string(),
        )
    } else if esplora_running {
        esplora_verdict.as_ref().map(|v| v.reason.clone())
    } else {
        state.esplora_error.lock().await.clone()
    };

    // Read the slot once for both facts. `witness_public` is computed from the
    // BOUND address whenever there is one: reporting it from the saved setting
    // made the exposure warning switch off the moment somebody saved
    // 127.0.0.1, while the live server went on answering 0.0.0.0 for the rest
    // of the session. The Esplora row above already gets this right.
    let chain_agreement = chain_agreement_row(
        running,
        state.chain_agreement.lock().await.as_ref(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    );
    let (witness_running, witness_serving_on) = match &*state.witness.lock().await {
        Some(s) => (true, Some(s.addr.to_string())),
        None => (false, None),
    };
    let witness_public = btx_core::witness::is_public_bind(
        witness_serving_on
            .as_deref()
            .unwrap_or(&settings.witness_listen),
    );
    // The catch-up help's conclusion that no archive peer serves old blocks
    // outranks the watchdog's verdict, unless the engine cannot check blocks
    // (`shown_stall`). Read here, so neither lock is held while the rest of
    // the answer is gathered.
    let old_blocks_refused = state
        .catch_up_help
        .lock()
        .await
        .no_archive_serves_old_blocks;
    let stall = shown_stall(
        old_blocks_refused,
        cannot_verify.is_some(),
        state.stall_verdict.lock().await.clone(),
    );

    Ok(NodeStatusInfo {
        running,
        phase,
        uptime_secs,
        bytes_sent,
        inbound_peers,
        disk_free_mb,
        disk_warn_mb: btx_core::disk::NODE_DISK_WARN_MB,
        disk_critical_mb: btx_core::disk::NODE_DISK_CRITICAL_MB,
        disk_required_mb: btx_core::setup::disk_required(
            true,
            btx_core::installer::conf_for_profile(&settings.node_profile, NODE_RELEASE_TAG)
                != btx_core::installer::NODE_FASTSTART_CONF,
        ) / (1024 * 1024),
        datadir_size_mb,
        datadir: datadir.display().to_string(),
        // setup_complete implies provisioned binaries; the recursive
        // returning_launch_paths walk (2 full install-dir traversals) is only
        // worth paying while setup hasn't happened yet.
        installed: settings.setup_complete || returning_launch_paths(&datadir, &tag).is_some(),
        node_tag: tag.clone(),
        setup_complete: settings.setup_complete,
        welcome_shown: settings.welcome_shown,
        keep_awake: settings.keep_awake,
        keep_awake_supported: btx_core::power::sleep_assertion_supported(),
        in_wsl: btx_core::wsl::this_host_runs_in_wsl(),
        gpu_recovery_restarts_wsl: settings.gpu_recovery_restarts_wsl,
        tray_term: if cfg!(target_os = "macos") {
            "menu bar".to_string()
        } else {
            "system tray".to_string()
        },
        txindex_enabled: settings.txindex_enabled,
        explorer_available: crate::ask::explorer_mode_available(&datadir),
        attestation_serve_enabled: settings.attestation_serve_enabled,
        signer_enabled: settings.signer_enabled,
        signer_applies_here,
        signer_pubkey: if settings.signer_enabled {
            signer_pubkey
        } else {
            None
        },
        signing_live,
        signer_publish_enabled: settings.signer_publish_enabled,
        signer_offer: state.signer_offer.lock().await.clone(),
        stats_share_enabled: settings.stats_share_enabled,
        stats_share: state.stats_share.lock().await.clone(),
        archive_service: archive_service.clone(),
        archive_service_message: archive_service.as_ref().map(|a| a.message()),
        role,
        role_lines,
        fork_message: fork.as_ref().map(|f| f.message()),
        tip_stale,
        tip_age_secs,
        tip_stale_message,
        behind_signers_message,
        engine_notes,
        history_check,
        started_from,
        fork,
        node_nickname: settings.node_nickname.clone(),
        broadcast_nickname: subversion
            .as_deref()
            .and_then(btx_core::nickname::nickname_from_subver),
        subversion,
        peer_nicknames,
        archive_service_needs_attention: archive_service
            .as_ref()
            .is_some_and(|a| a.needs_attention()),
        service_report_enabled: settings.service_report_enabled,
        wallet_enabled: settings.wallet_enabled,
        on_close: settings.on_close.clone(),
        rc_mode: rc_policy.as_ref().map(|p| p.mode.clone()),
        rc_validates_independently: rc_policy
            .as_ref()
            .map(|p| p.validates_independently())
            .unwrap_or(false),
        rc_may_fall_behind: rc_policy
            .as_ref()
            .map(|p| p.may_fall_behind())
            .unwrap_or(false),
        rc_reason: rc_policy.as_ref().and_then(|p| p.reason.clone()),
        rc_stalled,
        rc_unverifiable_message,
        rc_trusted_mirror: rc_policy.as_ref().is_some_and(|p| p.trusted_mirror),
        follow_signatures: btx_core::node::follows_signatures_by_choice(&datadir),
        full_check_possible: full_check_possible(),
        full_check_first: full_check_first(),
        chip_refused: btx_core::node::matmul_consensus_was_refused(&datadir),
        gpu_start_hung: btx_core::node::gpu_start_hung(&datadir),
        graphics_word: btx_core::node::graphics_word(setup_backend()).to_string(),
        archive_peers,
        tx_relay,
        stall,
        node_profile: settings.node_profile.clone(),
        datadir_pruned: btx_core::node::datadir_has_pruned(&datadir),
        // `&tag`, not NODE_RELEASE_TAG — the same choice `start_node_inner`
        // makes and for the same reason: the binaries in play come from the
        // PERSISTED tag, which only advances to the compiled pin once a start's
        // provisioning succeeded. They disagree on two ordinary paths: a failed
        // provision (swallowed as "keep launching the old, known-good tag") and
        // attach mode. Judging the pin there told a keeper "Applies fully at the
        // next node start" forever, suppressing the "switches on with the next
        // node engine update" wording written for exactly that case.
        keeper_engine_ready: btx_core::installer::engine_supports_keeper_profile(&tag),
        esplora_enabled: settings.esplora_enabled,
        esplora_listen: settings.esplora_listen.clone(),
        esplora_serving_on,
        witness_enabled: settings.witness_enabled,
        witness_listen: settings.witness_listen.clone(),
        witness_serving_on,
        witness_running,
        witness_public,
        witness_message: if witness_running {
            None
        } else {
            state.witness_error.lock().await.clone()
        },
        snapshot_serve_enabled: settings.snapshot_serve_enabled,
        snapshot_serve: state.snapshot_serve.lock().ok().and_then(|g| g.clone()),
        esplora_running,
        esplora_indexing,
        esplora_freshness: esplora_verdict.map(|v| v.freshness.as_str().to_string()),
        chain_agreement,
        esplora_message,
        esplora_unavailable: state.esplora_unavailable.lock().await.clone(),
        last_update_check_at: settings.last_update_check_at.clone(),
        last_update_check_outcome: settings.last_update_check_outcome.clone(),
        last_update_check_detail: settings.last_update_check_detail.clone(),
    })
}

// ── First-run setup pipeline ────────────────────────────────────────────────

/// `choice` is the setup screen's Quick start or Full check. `None` (an older
/// window, the E2E seam) is setup as it was before the choice existed.
#[tauri::command]
pub async fn begin_setup(
    app: AppHandle,
    state: State<'_, AppState>,
    choice: Option<btx_core::node::StartChoice>,
) -> Result<(), String> {
    guarded_setup(&app, &state, choice).await
}

/// Append a timestamped line to `<datadir>/setup.log`. A GUI app has no
/// visible stderr — on Windows especially, a failed or stalled first-run
/// setup used to leave ZERO trace on the machine. This file is the durable
/// answer to "it's stuck, what happened?": every step and every error lands
/// here. Best-effort by design; logging must never break setup itself.
pub(crate) fn setup_log(datadir: &Path, msg: &str) {
    use std::io::Write;
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = btx_core::platform::open_private_append(&datadir.join("setup.log")) {
        let _ = writeln!(f, "[{secs}] {msg}");
    }
}

/// The single guarded entry to the setup pipeline — used by the wizard button
/// AND the E2E seam, so guard/error-projection fixes can never diverge.
/// "Already running" is a distinct, non-success answer: returning Ok here made
/// the frontend latch "setup done" while the real pipeline was mid-download.
pub(crate) async fn guarded_setup(
    app: &AppHandle,
    state: &State<'_, AppState>,
    choice: Option<btx_core::node::StartChoice>,
) -> Result<(), String> {
    if state
        .setup_running
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("setup is already running".to_string());
    }
    let result = run_setup_pipeline(app, state, choice).await;
    state.setup_running.store(false, Ordering::SeqCst);
    if let Err(msg) = &result {
        setup_log(&node_datadir(), &format!("ERROR: {msg}"));
        set_phase(
            app,
            state,
            NodePhase::Error {
                message: msg.clone(),
            },
        )
        .await;
    }
    result
}

async fn run_setup_pipeline(
    app: &AppHandle,
    state: &State<'_, AppState>,
    choice: Option<btx_core::node::StartChoice>,
) -> Result<(), String> {
    let datadir = node_datadir();
    std::fs::create_dir_all(&datadir)
        .map_err(|e| format!("couldn't create {}: {e}", datadir.display()))?;
    setup_log(
        &datadir,
        &format!("setup started (app v{})", env!("CARGO_PKG_VERSION")),
    );

    // 0. The owner's pick on the setup screen, recorded before the first start
    //    reads it (`launches_as_mirror`). No pick leaves the marker as it is.
    if let Some(choice) = choice {
        btx_core::node::apply_start_choice(&datadir, choice, full_check_possible()).map_err(
            |e| {
                format!(
                    "couldn't record your start choice in {}: {e}",
                    datadir.display()
                )
            },
        )?;
        setup_log(&datadir, &format!("start choice: {choice:?}"));
    }

    // 1. Disk preflight. A fresh install (no chain yet) must fit the whole
    //    un-pruned chain, so it gates on DISK_REQUIRED_FRESH; a resume needs only
    //    operating headroom. Do NOT restate the chain size here — this comment
    //    carried the pre-2026-07 18 GiB figure long after the gate moved. The
    //    number, its date and its method live on the constant.
    //    "Unknown" free space never blocks.
    let fresh = !datadir.join("blocks").exists();
    // Which chain are we about to provision? The gate has to read the same
    // inputs as the conf that gets written twenty lines below, or it judges an
    // install nobody asked for. It used to gate every fresh install on the full
    // un-pruned chain while writing `prune=10000` for a keeper — refusing a
    // ~10 GiB node for want of 140 GiB, on the tier this network is shortest of
    // and which the app's own copy calls exactly that. The settings gear is in
    // the global header, outside the wizard screen, so a first-run user can and
    // does choose Keeper before pressing Install.
    let pruned = btx_core::installer::conf_for_profile(
        &NodeAppSettings::load(&datadir).node_profile,
        NODE_RELEASE_TAG,
    ) != btx_core::installer::NODE_FASTSTART_CONF;
    let required = btx_core::setup::disk_required(fresh, pruned);
    if let Some(free) = free_disk_bytes(&datadir) {
        if !enough_free_disk(free, required) {
            let need_gib = required / (1024 * 1024 * 1024);
            let free_gib = free / (1024 * 1024 * 1024);
            return Err(format!(
                "Not enough free disk space: the node needs about {need_gib} GiB \
                 and this volume has {free_gib} GiB free. Free up some space, then try again."
            ));
        }
    }

    // 2. Download the assumeutxo snapshot (slow, failure-prone step FIRST — a
    //    failed download must leave no installed-looking state; see the miner's
    //    run_native_setup ordering rationale).
    set_phase(app, state, NodePhase::Downloading { progress: 0.0 }).await;
    {
        let phase_slot = state.phase.clone();
        let app2 = app.clone();
        // Synchronous try_lock keeps progress writes ORDERED and strictly
        // before download_snapshot returns — a spawned task per step could
        // land late and clobber the Error phase set on a failed download.
        let progress = move |ratio: f64| {
            let p = NodePhase::Downloading { progress: ratio };
            if let Ok(mut g) = phase_slot.try_lock() {
                *g = p.clone();
            }
            crate::tray::reflect_phase(&app2, &p);
        };
        setup_log(&datadir, "downloading snapshot…");
        btx_core::snapshot::download_snapshot(&snapshot_spec(), &datadir, &progress).await?;
        setup_log(&datadir, "snapshot downloaded + SHA verified");
    }

    // 3. Provision the bundled node package (fast, local).
    set_phase(app, state, NodePhase::Preparing).await;
    let resource_dir = app.path().resource_dir().ok();
    let pkg = resolve_bundled_node_pkg(
        resource_dir.as_deref(),
        &[Path::new(env!("CARGO_MANIFEST_DIR"))],
    )
    .ok_or_else(|| {
        "this build doesn't include the node package — run \
         apps/node/scripts/stage-node-pkg.sh and rebuild"
            .to_string()
    })?;
    let install_root: PathBuf = install_dir(NODE_RELEASE_TAG)
        .ok_or_else(|| "couldn't resolve the install directory (HOME unset)".to_string())?;
    {
        let pkg = pkg.clone();
        let install_root = install_root.clone();
        let dd = datadir.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let conf = btx_core::installer::conf_for_profile(
                &NodeAppSettings::load(&dd).node_profile,
                NODE_RELEASE_TAG,
            );
            btx_core::installer::provision_node_package(&pkg, &install_root, &dd, conf)
        })
        .await
        .map_err(|e| format!("provisioning task panicked: {e}"))?
        .map_err(|e| e.to_string())?
    };

    setup_log(&datadir, "node package provisioned");

    // 4. Record the tag BEFORE starting (returning_launch_paths keys on it).
    NodeAppSettings::update(&datadir, |s| {
        s.btx_release_tag = Some(NODE_RELEASE_TAG.to_string());
    });

    // 5. Start the node (spawn → RPC wait → snapshot-load guarantee → refresher).
    setup_log(&datadir, "starting btxd…");
    start_node_inner(app, state).await?;
    setup_log(&datadir, "node started, RPC up");

    // 6. Done: returning launches skip the wizard and auto-start.
    NodeAppSettings::update(&datadir, |s| s.setup_complete = true);
    setup_log(&datadir, "setup complete");
    Ok(())
}

// ── Start / stop ────────────────────────────────────────────────────────────

/// `start_node_inner`, with a failure projected into [`NodePhase::Error`].
///
/// Use this from EVERY path that restarts the node. `set_phase` is documented
/// as the single writer of the phase, and a start that fails without writing
/// one leaves whatever was there before standing — which for the restart paths
/// meant `Stopped` at best and a green `Ready { height, peers }` over a dead
/// RPC at worst. Both control surfaces key on the phase (the tray's Start/Stop
/// and the window's own button), so a failure that writes nothing disables the
/// two places a user would go to recover.
pub async fn start_node_projected(
    app: &AppHandle,
    state: &State<'_, AppState>,
) -> Result<(), String> {
    let result = start_node_inner(app, state).await;
    if let Err(msg) = &result {
        set_phase(
            app,
            state,
            NodePhase::Error {
                message: msg.clone(),
            },
        )
        .await;
    }
    result
}

/// Stop the node and start it again, leaving the phase truthful at every step.
///
/// The intermediate `Stopped` matters: without it an early bail inside the start
/// leaves the pre-stop `Ready { height, peers }` standing over an RPC that is
/// now `None`, which renders as a green LIVE readout on a node that is not
/// running. Callers that bounce the node for a config change should use this
/// rather than open-coding stop-then-start.
pub async fn restart_node_projected(
    app: &AppHandle,
    state: &State<'_, AppState>,
) -> Result<(), String> {
    restart_node_projected_since(app, state, owner_stop_mark(state)).await
}

/// [`restart_node_projected`] for a restart decided earlier, at `mark`
/// ([`owner_stop_mark`]): an owner's Stop after the decision, during this
/// restart's stop included, leaves the node stopped (#242). A Stop from
/// before it does not, so a restart asked for after a Stop starts the node.
pub(crate) async fn restart_node_projected_since(
    app: &AppHandle,
    state: &State<'_, AppState>,
    mark: u64,
) -> Result<(), String> {
    restart_unless_owner_stopped(
        state,
        mark,
        set_phase(app, state, NodePhase::Stopped),
        || start_node_projected(app, state),
    )
    .await
}

/// Recover the GPU block verifier by restarting WSL (`btx_core::wsl`), after a
/// driver update on the Windows host.
///
/// Order matters (audit of #205, 2026-10-14):
/// 1. Build the command first. A distro, user or path that cannot be
///    embedded safely must leave the node running, so the engine is
///    restarted instead and nothing is stopped for nothing.
/// 2. Record the restart in the settings file before it happens: the
///    process that makes it does not survive it, and the next run needs the
///    record to keep its gap (`restart_wsl_for_lost_verifier`).
/// 3. Stop btxd cleanly, since `wsl --shutdown` would kill it mid-flush.
/// 4. Hand the restart to Windows. If that fails, start the node again.
/// 5. Safety net: WSL normally takes this app down within seconds. If it is
///    still running two minutes later, the restart did not happen (blocked
///    by antivirus, say), so the node starts again here rather than staying
///    stopped. What the Windows side did is in `%TEMP%\easynode-wsl-restart.log`.
///
/// Decided at `owner_mark` ([`owner_stop_mark`]): an owner's Stop after that,
/// during this stop or the wait for WSL included, leaves the node stopped
/// (#242). `restarting` is the restart claim, held through the stop and the
/// hand-off and let go before the two-minute wait, so Tools' Restart is not
/// refused for it; the safety net takes the claim again before it starts.
async fn recover_by_restarting_wsl(
    app: &AppHandle,
    state: &State<'_, AppState>,
    owner_mark: u64,
    restarting: crate::tools::Claim<'static>,
) {
    let log = |note: &str| {
        eprintln!("[node-app] {note}");
        setup_log(&node_datadir(), note);
    };
    let command = match prepare_wsl_restart() {
        Ok(c) => c,
        Err(e) => {
            log(&format!(
                "cannot restart WSL ({e}); restarting the node instead"
            ));
            if let Err(e) = restart_node_projected_since(app, state, owner_mark).await {
                log(&format!(
                    "the restart for a lost block verifier failed: {e}"
                ));
            }
            return;
        }
    };
    NodeAppSettings::update(&node_datadir(), |s| {
        s.gpu_wsl_restart_last_unix = Some(unix_now_secs());
        s.gpu_wsl_restart_streak = s.gpu_wsl_restart_streak.saturating_add(1);
    });
    wsl_recovery_after_prepare(
        state,
        owner_mark,
        restarting,
        set_phase(app, state, NodePhase::Stopped),
        || run_wsl_restart(&command),
        WSL_RESTART_GRACE,
        crate::tools::restart_claim_when_free(),
        || start_node_projected(app, state),
        &log,
    )
    .await;
}

/// The part of [`recover_by_restarting_wsl`] after the command is built:
/// stop, hand the restart to Windows, and start the node again if that
/// failed or WSL did not take the app down within `grace`. Never a start
/// after an owner's Stop that came after `owner_mark`, and the safety net
/// only for a node nobody started meanwhile, under the claim `reclaim`
/// takes, and only while it is still the latest recovery handed to Windows
/// ([`next_gpu_recovery`]): a later one makes its own start (#247). A later
/// one that failed before its hand-off takes no number, so this safety net
/// still starts a node that recovery could not start again.
/// Generic so it is tested without a window or a WSL.
#[allow(clippy::too_many_arguments)]
async fn wsl_recovery_after_prepare<C, P, R, Q, G, S, F>(
    state: &AppState,
    owner_mark: u64,
    restarting: C,
    stopped: P,
    run: R,
    grace: std::time::Duration,
    reclaim: Q,
    start: S,
    log: &(dyn Fn(&str) + Sync),
) where
    P: std::future::Future<Output = ()>,
    R: FnOnce() -> Result<(), String>,
    Q: std::future::Future<Output = G>,
    S: Fn() -> F,
    F: std::future::Future<Output = Result<(), String>>,
{
    stop_node_inner(state).await;
    stopped.await;
    if let Err(e) = run() {
        if owner_stopped_since(state, owner_mark) {
            log(&format!(
                "could not restart WSL ({e}); the owner stopped the node meanwhile, so it stays \
                 stopped"
            ));
            return;
        }
        log(&format!(
            "could not restart WSL ({e}); starting the node again"
        ));
        if let Err(e) = start().await {
            log(&format!(
                "the restart for a lost block verifier failed: {e}"
            ));
        }
        return;
    }
    log("WSL restarts in a few seconds; easyNode starts again by itself about a minute later");
    // Numbered only now that Windows has the restart (review of #248).
    let recovery = next_gpu_recovery(state);
    drop(restarting);
    tokio::time::sleep(grace).await;
    let _restarting = reclaim.await;
    if state.quitting.load(Ordering::SeqCst)
        || state.rpc.lock().await.is_some()
        || state.start_in_flight.load(Ordering::SeqCst)
        || stop_under_way(state)
    {
        return;
    }
    if owner_stopped_since(state, owner_mark) {
        log("WSL was not restarted, and the owner stopped the node meanwhile; it stays stopped");
        return;
    }
    if state.gpu_recoveries.load(Ordering::SeqCst) != recovery {
        log("WSL was not restarted, and a later recovery has gone ahead; it starts the node");
        return;
    }
    log(&format!(
        "WSL was not restarted within {} s (on Windows, see %TEMP%\\{}); starting the node again",
        grace.as_secs(),
        btx_core::wsl::RESTART_LOG_NAME
    ));
    if let Err(e) = start().await {
        log(&format!(
            "the restart for a lost block verifier failed: {e}"
        ));
    }
}

/// Number a GPU recovery whose WSL restart was handed over. Only the latest
/// one's safety net may start the node: two recoveries in a row must not
/// start it twice, or start it while the second's WSL restart is due (#247).
///
/// The rule that decides a recovery already keeps two apart in practice: it
/// needs the verifier lost for `VERIFIER_LOST_RESTART_AFTER` (15 min) in the
/// current run, and a run started inside the first one's two-minute wait is
/// younger than that. This makes it hold without that timing.
fn next_gpu_recovery(state: &AppState) -> u64 {
    state.gpu_recoveries.fetch_add(1, Ordering::SeqCst) + 1
}

/// How long the app waits for `wsl --shutdown` to take it down before it
/// concludes the restart did not happen. The script waits 3 s before shutting
/// down, so two minutes is a wide margin.
const WSL_RESTART_GRACE: std::time::Duration = std::time::Duration::from_secs(120);

/// How long the outer PowerShell may take to hand the job over. It only starts
/// the inner one, which takes about a second; a hung interop call must not
/// park the recovery with the node stopped.
const WSL_HANDOFF_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Build the PowerShell command that restarts WSL and brings easyNode back,
/// without running anything: the outer script, encoded for `-EncodedCommand`.
///
/// Two PowerShell processes, so the one doing the work is not a child of WSL
/// interop: the outer one only starts the inner one detached and exits. Both
/// scripts travel as `-EncodedCommand`, so nothing in them is re-quoted.
fn prepare_wsl_restart() -> Result<String, String> {
    let user = std::env::var("USER")
        .ok()
        .filter(|u| !u.is_empty())
        .ok_or("USER is not set")?;
    let relaunch = std::env::var("APPIMAGE")
        .ok()
        .filter(|p| !p.is_empty())
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .map(|p| p.display().to_string())
        })
        .ok_or("cannot tell which program to start again")?;
    let distro = this_wsl_distro();
    let script = btx_core::wsl::restart_wsl_script(distro.as_deref(), &user, &relaunch)
        .ok_or("the distro, user or program path needs quoting")?;
    let outer = format!(
        "Start-Process -WindowStyle Hidden -FilePath powershell.exe -ArgumentList \
         '-NoProfile','-NonInteractive','-WindowStyle','Hidden','-EncodedCommand','{}'",
        encode_powershell(&script)
    );
    Ok(encode_powershell(&outer))
}

/// This distro's name: `WSL_DISTRO_NAME`, which a boot hook or a systemd unit
/// does not set, else what `wslpath -w /` says. `None` restarts the default
/// distro, which may not be this one when a PC has several.
fn this_wsl_distro() -> Option<String> {
    if let Some(d) = std::env::var("WSL_DISTRO_NAME")
        .ok()
        .filter(|d| !d.is_empty())
    {
        return Some(d);
    }
    let out = std::process::Command::new("wslpath")
        .args(["-w", "/"])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    btx_core::wsl::distro_from_unc_root(&String::from_utf8_lossy(&out.stdout))
}

/// Run the command from [`prepare_wsl_restart`]: Windows PowerShell through
/// WSL interop, and through its interpreter when the interop handler is gone.
/// Waits at most [`WSL_HANDOFF_TIMEOUT`].
fn run_wsl_restart(encoded: &str) -> Result<(), String> {
    let args = [
        "-NoProfile",
        "-NonInteractive",
        "-WindowStyle",
        "Hidden",
        "-EncodedCommand",
        encoded,
    ];
    let spawn = |program: &str, before: &[&str]| {
        std::process::Command::new(program)
            .args(before)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
    };
    let mut child = match spawn(btx_core::wsl::POWERSHELL_FROM_WSL, &[]) {
        // ENOEXEC: the WSLInterop handler is gone, which is what another
        // distro's systemd-binfmt does to the whole VM at its boot (the 3060,
        // 2026-10-13 20:14 UTC). Its interpreter still runs a Windows program.
        Err(e) if e.raw_os_error() == Some(ENOEXEC) => {
            eprintln!(
                "[node-app] Windows programs are not recognised here ({e}); starting \
                 PowerShell through {} instead",
                btx_core::wsl::INTEROP_INTERPRETER
            );
            spawn(
                btx_core::wsl::INTEROP_INTERPRETER,
                &[btx_core::wsl::POWERSHELL_FROM_WSL],
            )
        }
        other => other,
    }
    .map_err(|e| format!("cannot start Windows PowerShell through WSL interop: {e}"))?;
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(format!("Windows PowerShell exited with {status}")),
            Ok(None) if started.elapsed() >= WSL_HANDOFF_TIMEOUT => {
                let _ = child.kill();
                return Err(format!(
                    "Windows PowerShell did not hand the job over within {} s",
                    WSL_HANDOFF_TIMEOUT.as_secs()
                ));
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(200)),
            Err(e) => return Err(format!("cannot wait for Windows PowerShell: {e}")),
        }
    }
}

/// Wall-clock seconds since 1970, for records that outlive this process.
fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `execve` refused the binary format (Linux errno 8).
const ENOEXEC: i32 = 8;

/// PowerShell's `-EncodedCommand`: base64 of the script in UTF-16LE.
fn encode_powershell(script: &str) -> String {
    use base64::Engine;
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// End a header bootstrap: stop the node, clear the marker, start it again the
/// ordinary way. [`restart_node_projected`] with the marker cleared in the
/// middle.
///
/// The ORDER is the point. Cleared before the stop, an app that died in
/// between would leave a node running on `-connect` with nothing left to say
/// so, and the next launch would attach to it and never end it. Cleared after
/// the stop, the worst an interruption can do is one more bootstrap launch,
/// which finds its headers past the anchor on the refresher's first tick and
/// restarts again.
///
/// A node the user stopped between the refresher's decision and this task is
/// left stopped, and a quitting app starts nothing: the marker then stays for
/// the next start, which picks the bootstrap back up.
async fn end_header_bootstrap_with_restart(
    app: &AppHandle,
    state: &State<'_, AppState>,
) -> Result<(), String> {
    // The same claim as every other restart, waited for: a restart already
    // under way (the swarm switch's, Tools') finishes first, and none can
    // start between this stop and this start. Without it the two
    // interleaved on 2026-11-26: the switch's stop ran while this restart
    // was starting the node, and the switch's start was refused.
    let _restarting = crate::tools::restart_claim_when_free().await;
    // A stop under way (an owner's Stop still flushing, with RPC still
    // armed) is waited out before deciding, or this restart would start the
    // node again after it (#242).
    // The owner's Stops as they stand when this restart decides, not when it
    // was asked for: a Stop and Start pressed while it waited leave a
    // running bootstrap launch that still needs this restart, and a Stop
    // alone leaves no RPC, so it is not due (#247). Settled, so a Stop that
    // lands while the mark is read is waited out too.
    let owner_mark = settled_owner_mark(state).await;
    // Decided again now that the claim is held: the decision that spawned
    // this task may be stale. A restart that ran while this one waited may
    // have ended the bootstrap already, and a second task (spawned by the
    // refresher of that restart's bootstrap launch) may have waited beside
    // this one; only the first to find the marker restarts.
    if !header_bootstrap_restart_due(
        state.rpc.lock().await.is_some(),
        state.quitting.load(Ordering::SeqCst),
        btx_core::node::header_bootstrap_pending(&node_datadir()),
        owner_stopped_since(state, owner_mark),
    ) {
        return Ok(());
    }
    stop_node_inner(state).await;
    set_phase(app, state, NodePhase::Stopped).await;
    // An owner's Stop during this stop: the node stays stopped, and the
    // marker stays for the next start, as for a Stop before it.
    if owner_stopped_since(state, owner_mark) {
        return Ok(());
    }
    btx_core::node::end_header_bootstrap(&node_datadir());
    start_node_projected(app, state).await
}

/// Is the restart that ends a header bootstrap still due once it holds the
/// restart claim? Only for a running node of this app, while the app is not
/// quitting, while the bootstrap's marker is still there, and while the owner
/// has not stopped the node.
fn header_bootstrap_restart_due(
    rpc_armed: bool,
    quitting: bool,
    marker_present: bool,
    owner_stopped: bool,
) -> bool {
    rpc_armed && !quitting && marker_present && !owner_stopped
}

/// What the log says when a header bootstrap ends. Pure, so the two endings
/// are pinned by a test rather than read off a live node.
fn header_bootstrap_end_message(
    verdict: btx_core::node::HeaderBootstrapVerdict,
    headers: u64,
    anchor: u64,
) -> String {
    use btx_core::node::HeaderBootstrapVerdict as V;
    match verdict {
        V::Reached => format!(
            "header bootstrap done: headers at {headers} passed the snapshot anchor {anchor}; \
             restarting the node to dial the whole network"
        ),
        V::Stalled => format!(
            "header bootstrap gave up: headers stuck at {headers} for {} min with only the \
             curated block sources; restarting the node to dial the whole network",
            btx_core::node::HEADER_BOOTSTRAP_STALL.as_secs() / 60
        ),
        V::Continue => format!("header bootstrap continuing at {headers}/{anchor}"),
    }
}

/// Set when a signed load failed on this node in this run of the app: no
/// further mirror launch and no further signed load until the app restarts,
/// so a pair that fails cannot restart the node in a loop.
pub(crate) static SIGNED_LOAD_FAILED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Which signed load a launch makes. Pure, so every case has a test. During
/// Fast-forward (`fast_forward`, `crate::fast_forward::underway`) a node
/// that follows signatures loads the signed pair or nothing: the driver
/// rolls back on nothing, and the compiled snapshot is below the run's. A
/// node that checks blocks loads the run's pair in its mirror launch, and
/// its ordinary launch after one that was skipped loads nothing at all
/// ([`run_load_missed`]).
fn signed_load_for(
    mirror_load_launch: bool,
    follows_signatures: bool,
    failed_this_run: bool,
    fast_forward: bool,
) -> btx_core::snapshot::SignedLoad {
    use btx_core::snapshot::SignedLoad;
    if mirror_load_launch || (fast_forward && follows_signatures) {
        SignedLoad::SignedOnly
    } else if follows_signatures && !failed_this_run {
        SignedLoad::Mirror
    } else {
        SignedLoad::None
    }
}

/// Pure: during a Fast-forward run (`fast_forward`), has this ordinary
/// launch of a node that checks blocks (not `follows_signatures`) nothing to
/// load the run's snapshot with? Such a node loads a run's snapshot only in
/// its one mirror launch, signed-only as a node that follows signatures
/// loads it. When that launch was skipped (no signed pair was ready within
/// five minutes, say) and nothing is loaded (`loaded`, the setting the run
/// resets and only the loader sets), the launch would load the compiled
/// snapshot, far below the run's, for minutes, only to be rolled back: it
/// loads nothing, and the driver is told at once (review M5). The launch
/// after a mirror launch that loaded finds `loaded` set, and goes on as
/// before: the snapshot is there.
fn run_load_missed(
    fast_forward: bool,
    follows_signatures: bool,
    mirror_load_launch: bool,
    loaded: bool,
) -> bool {
    fast_forward && !follows_signatures && !mirror_load_launch && !loaded
}

/// The signer decision for one launch, as `(applies_here, key_in_conf)`.
/// `applies_here` is the host's lasting role, what the window and the
/// welcome panel say: it checks blocks itself, so it can sign
/// (`btx_core::node::host_follows_signatures`). `key_in_conf` is this
/// launch's: a mirror holds no key, a validating node's one-time load launch
/// included, or the engine refuses to start (v0.34.9 `init.cpp:1729-1731`),
/// so it follows `btx_core::node::launches_as_mirror`.
fn signer_for_launch(
    signer_enabled: bool,
    host_follows_signatures: bool,
    launches_as_mirror: bool,
) -> (bool, bool) {
    (
        !host_follows_signatures,
        signer_enabled && !launches_as_mirror,
    )
}

/// The conf half of the signer role, for one launch. With `signs_here` the
/// key (generated once, adopted if already there) goes in the conf and the
/// mirrors it feeds go in `whitelist_ips` (the mirror asks for attestations
/// in bursts while catching up, and the engine bans aggressive askers);
/// without it the key line comes out. The public key, when the key went in.
fn write_signer_key_line(
    datadir: &Path,
    conf: &Path,
    signs_here: bool,
    whitelist_ips: &mut Vec<String>,
) -> Option<String> {
    if !signs_here {
        if let Err(e) =
            btx_core::setup::set_conf_kv(conf, btx_core::signer::SIGNER_KEY_CONF_KEY, None)
        {
            eprintln!("[node-app] could not remove the signing key line from the conf: {e}");
        }
        return None;
    }
    match btx_core::signer::ensure_signer_key(datadir) {
        Ok(key) => {
            if key.created {
                eprintln!(
                    "[node-app] generated a signing key; public key {}",
                    key.pubkey_hex
                );
            }
            if let Err(e) = btx_core::setup::set_conf_kv(
                conf,
                btx_core::signer::SIGNER_KEY_CONF_KEY,
                Some(btx_core::signer::SIGNER_KEY_FILE),
            ) {
                eprintln!("[node-app] could not write the signing key line to the conf: {e}");
            }
            for ip in btx_core::signer::BTX_MIRROR_WHITELIST_IPS {
                if !whitelist_ips.iter().any(|w| w == ip) {
                    whitelist_ips.push(ip.to_string());
                }
            }
            Some(key.pubkey_hex)
        }
        Err(e) => {
            // A key that cannot be read or made must not stop the node:
            // the engine refuses to start on a bad key file, so the line
            // comes out and the node runs keyless this time. Said in the
            // log and on the Settings row (signer_pubkey stays None).
            eprintln!("[node-app] signing is on but the key is unusable, running keyless: {e}");
            let _ = btx_core::setup::set_conf_kv(conf, btx_core::signer::SIGNER_KEY_CONF_KEY, None);
            None
        }
    }
}

/// The signer decision again, after the engine refused this Mac's chip
/// inside the start loop, as `(applies_here, public key)` for
/// `AppState.signer_applies_here` and `AppState.signer_pubkey`.
///
/// The refusal marker is on disk now, so the host follows signatures and the
/// retry is a mirror ([`signer_for_launch`], from the same two rules). A
/// mirror holds no key: the engine refuses a signing key off consensus mode
/// (btx 84b998b4 `init.cpp:1729-1731`), so a key line left from the consensus
/// launch would end the retries the same way. The line comes out as it does
/// for a mirror launch.
fn signer_after_chip_refusal(
    btxd: &Path,
    datadir: &Path,
    conf: &Path,
    backend: Backend,
    signer_enabled: bool,
) -> (bool, Option<String>) {
    let (applies_here, signs_here) = signer_for_launch(
        signer_enabled,
        btx_core::node::host_follows_signatures(btxd, datadir, backend),
        btx_core::node::launches_as_mirror(btxd, datadir, backend),
    );
    let pubkey = write_signer_key_line(datadir, conf, signs_here, &mut Vec::new());
    (applies_here, pubkey)
}

/// Does the key line go back in once the launch plan is known? When this
/// launch was marked as the load launch (so the line came out), the node
/// serving now is not running it (this start attached to one that never
/// read the marker), and signing is on. The host validates whenever the
/// launch was marked.
fn key_line_goes_back(marked: bool, mirror_load_launch: bool, signer_enabled: bool) -> bool {
    marked && !mirror_load_launch && signer_enabled
}

/// Armed for a marked mirror launch until the node serves: a start that
/// ends on the way ([`abandon_mirror_load`]) does not leave the marker to
/// make every later start the same launch. `launched` is set by
/// `spawn_node_with_lock_retry` just before it starts btxd.
struct MirrorLoadAbort<'a> {
    datadir: &'a Path,
    quitting: &'a std::sync::atomic::AtomicBool,
    armed: bool,
    launched: std::sync::atomic::AtomicBool,
}

impl Drop for MirrorLoadAbort<'_> {
    fn drop(&mut self) {
        if self.armed {
            let launch_failed = mirror_launch_failed(
                self.launched.load(Ordering::SeqCst),
                self.quitting.load(Ordering::SeqCst),
            );
            abandon_mirror_load(self.datadir, &SIGNED_LOAD_FAILED, launch_failed);
        }
    }
}

/// What a start does about a validating node's one mirror launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MirrorLoadStep {
    /// None this start, and any marker goes, so none waits beside a header
    /// bootstrap (a fresh one would make that launch a mirror).
    Skip,
    /// None, because a signing key the app does not manage would stop a
    /// mirror at init. Any marker goes; the node starts validating and
    /// loads the compiled snapshot.
    KeyElsewhere,
    /// A stopped run's mirror launch, still fresh: this launch runs it again.
    Resume,
    /// Look for a pair and, when one is ready, mark this launch.
    Begin,
}

/// Pure half of [`prepare_mirror_load`]. `refused_this_run`: a signed load
/// failed ([`SIGNED_LOAD_FAILED`]), or a refused load was set aside
/// (`AppState::load_failure_restarted`), in this run of the app.
fn mirror_load_step(
    wanted: bool,
    refused_this_run: bool,
    key_elsewhere: bool,
    fresh_marker: bool,
) -> MirrorLoadStep {
    if !wanted || refused_this_run {
        MirrorLoadStep::Skip
    } else if key_elsewhere {
        MirrorLoadStep::KeyElsewhere
    } else if fresh_marker {
        MirrorLoadStep::Resume
    } else {
        MirrorLoadStep::Begin
    }
}

/// The rollback for a validating node's one mirror launch (the design's
/// Rollback): `false` and no start begins one, so every validating node
/// starts from the snapshot compiled into its engine, as before 0.7.0. The
/// other switches are the website's pointer (`latest` answering nothing:
/// every node falls back) and, on one machine,
/// `EASYBTX_NODE_TRUSTED_MIRROR=0`.
const MIRROR_LOAD_ENABLED: bool = true;

/// [`btx_core::node::mirror_load_wanted`], asked of this datadir, for a fresh
/// chain only: its first load is still to come
/// (`NodeAppSettings::first_load_pending`, never set on a datadir that
/// already held a chain), the host checks blocks itself, its next launch is
/// not a header bootstrap (the marker, or a datadir with no blocks that is
/// about to get one), it never loaded a snapshot, it holds no snapshot
/// chainstate (`chainstate_snapshot/`, not the `chainstate/` every node has;
/// one a set-aside note moves before the launch, [`set_aside_will_move`],
/// counts as gone), and the operator has not said "never a mirror". Never
/// while [`MIRROR_LOAD_ENABLED`] is off. A Fast-forward under way counts as
/// a load to come too (`crate::fast_forward::underway`): it is no first
/// load, so the setting stays off, but it loads the run's snapshot the way a
/// fresh chain loads its first (section 10, step 3).
fn mirror_load_wanted_here(btxd: &Path, datadir: &Path, backend: Backend) -> bool {
    use btx_core::node;
    let settings = NodeAppSettings::load(datadir);
    MIRROR_LOAD_ENABLED
        && (settings.first_load_pending || crate::fast_forward::underway(datadir))
        && node::mirror_load_wanted(
            !node::host_follows_signatures(btxd, datadir, backend),
            node::header_bootstrap_pending(datadir) || node::header_bootstrap_wanted(datadir),
            settings.snapshot_loaded,
            datadir.join("chainstate_snapshot").exists() && !set_aside_will_move(datadir),
            node::trusted_mirror_override() == Some(false),
        )
}

/// A start on a datadir that has never held a block (the header
/// bootstrap's own test, whether or not the bootstrap is switched on) marks
/// its first load as still to come. Nothing else ever sets it, so a datadir
/// that already holds a chain never gets the mirror launch. Not during
/// Fast-forward, whose `blocks/` is set aside: a run is no first load, and a
/// roll-back puts back what the setting was before it.
fn mark_first_load_if_fresh(datadir: &Path) {
    if !datadir.join("blocks").exists()
        && !crate::fast_forward::underway(datadir)
        && !NodeAppSettings::load(datadir).first_load_pending
    {
        NodeAppSettings::update(datadir, |s| s.first_load_pending = true);
    }
}

/// Is the first load on a fresh chain settled by this outcome? Any final
/// one: loaded, superseded (`AlreadyLoaded`), refused, and nothing loaded
/// after the one mirror launch. Nothing loaded on an ordinary launch (no
/// pair was ready, headers stalled, the engine said no) leaves it to come,
/// unless the chain has outgrown it ([`chain_outgrew_first_load`], asked in
/// [`after_snapshot_load`]).
/// When a stop, a quit or another restart got there first (`superseded`),
/// only a load settles it: a refused one is set aside before the next
/// launch, which leaves the chain fresh again, and an unanswered one says
/// nothing.
fn first_load_settled(
    mirror_load_launch: bool,
    outcome: &btx_core::snapshot::SnapshotOutcome,
    superseded: bool,
) -> bool {
    use btx_core::snapshot::SnapshotOutcome as O;
    if superseded {
        return matches!(
            outcome,
            O::SignedLoaded { .. } | O::AlreadyLoaded | O::CompiledLoaded
        );
    }
    mirror_load_launch || !matches!(outcome, O::NotLoaded(_))
}

/// Has a fresh chain outgrown its first load? When an ordinary launch loaded
/// nothing (no pair was ready, headers stalled) and the node's own chain
/// (`blocks`, its `getblockcount`; `None` when it did not answer) already
/// reaches the highest start a load could give it
/// (`btx_core::attested_snapshot::fallback_start`): a mirror launch then would
/// load nothing the chain lacks, and would only run a synced validator as a
/// mirror for a few minutes.
fn chain_outgrew_first_load(blocks: Option<u64>, anchor_height: u64) -> bool {
    blocks.is_some_and(|b| b >= btx_core::attested_snapshot::fallback_start(anchor_height))
}

/// Clear [`NodeAppSettings::first_load_pending`] when this outcome settles
/// the first load.
fn settle_first_load(
    datadir: &Path,
    mirror_load_launch: bool,
    outcome: &btx_core::snapshot::SnapshotOutcome,
    superseded: bool,
) {
    if first_load_settled(mirror_load_launch, outcome, superseded)
        && NodeAppSettings::load(datadir).first_load_pending
    {
        NodeAppSettings::update(datadir, |s| s.first_load_pending = false);
    }
}

/// The engine's names for a local signing key. It refuses every one of them
/// on a node that does not run in consensus mode (v0.34.9 `init.cpp:1729-1731`).
const SIGNING_KEY_OPTIONS: [&str; 3] = [
    btx_core::signer::SIGNER_KEY_CONF_KEY,
    "matmulattestationsignerkey",
    "matmulattestationsignerpqfile",
];

/// Does a conf the engine reads name a signing key that the start path does
/// not take out for a mirror launch? Any of [`SIGNING_KEY_OPTIONS`] in
/// `btx_rw.conf` (the engine loads it on every start, and the app never
/// writes a key there). In faststart.conf, any line the start path's
/// removal (`btx_core::setup::set_conf_kv`, which takes out a line that
/// starts `matmulattestationsignerkeyfile=` once trimmed) leaves in place:
/// the other two options, and the app's own in another spelling
/// (`key = x`, `main.key=x`), which the engine still reads.
///
/// And any of them in a file faststart.conf names with `includeconf=`
/// (`btx_core::node::included_confs`): the engine reads it as part of
/// faststart.conf, and the start path never edits it.
fn signing_key_the_app_does_not_manage(datadir: &Path) -> bool {
    let conf = datadir.join("faststart").join("faststart.conf");
    let removed = format!("{}=", btx_core::signer::SIGNER_KEY_CONF_KEY);
    !conf_key_lines(&datadir.join("btx_rw.conf"), &SIGNING_KEY_OPTIONS).is_empty()
        || conf_key_lines(&conf, &SIGNING_KEY_OPTIONS)
            .iter()
            .any(|l| !l.trim().starts_with(&removed))
        || btx_core::node::included_confs(&conf, datadir)
            .iter()
            .any(|included| !conf_key_lines(included, &SIGNING_KEY_OPTIONS).is_empty())
}

/// Would a validating node's one mirror launch even be tried here, apart
/// from whether one is wanted right now? Off while [`MIRROR_LOAD_ENABLED`]
/// is off, the operator has said `EASYBTX_NODE_TRUSTED_MIRROR=0`
/// (`btx_core::node::trusted_mirror_override`), or
/// [`signing_key_the_app_does_not_manage`]: the same three switches
/// [`mirror_load_step`]'s `KeyElsewhere` arm and a real start's plain skip
/// read. Tools asks this of a validating node before it offers
/// Fast-forward, because such a launch is always refused and the run it
/// starts always rolls back (controller note 3).
pub(crate) fn mirror_launch_available(datadir: &Path) -> bool {
    MIRROR_LOAD_ENABLED
        && btx_core::node::trusted_mirror_override() != Some(false)
        && !signing_key_the_app_does_not_manage(datadir)
}

/// The lines of `conf` that set any of `names` to a value: a line is cut at
/// the first `#`, then split at the first `=`, both halves trimmed; the bare
/// name and the `main.` prefix both count, under whatever `[section]` header
/// (unlike `btx_core::node::conf_pins`, which counts only what mainnet
/// reads: a line counted here that the engine would not read only keeps the
/// node off the mirror launch); an empty value sets nothing. Each comes back
/// as written.
fn conf_key_lines(conf: &Path, names: &[&str]) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(conf) else {
        return Vec::new();
    };
    text.lines()
        .filter(|raw| {
            let l = raw.split('#').next().unwrap_or("");
            let Some((name, value)) = l.split_once('=') else {
                return false;
            };
            let name = name.trim();
            let name = name.strip_prefix("main.").unwrap_or(name);
            names.contains(&name) && !value.trim().is_empty()
        })
        .map(str::to_string)
        .collect()
}

/// What the window says when the mirror-load marker cannot be removed. The
/// node is not started then: the marker would make it run as a mirror.
const MIRROR_MARKER_STUCK: &str = "easyNode could not remove the file \
     .load-snapshot-as-mirror from its data folder, so it is not starting the node. Make sure \
     the data folder can be written to, then start the node again.";

/// Clear the mirror-load marker, or say plainly why the node must not
/// start: a fresh marker that is still there makes the next launch a
/// mirror. A stale one, or one nothing can read, makes no launch a mirror
/// (`btx_core::node::mirror_load_pending`), so it is only logged.
fn clear_mirror_marker(datadir: &Path) -> Result<(), String> {
    btx_core::node::end_mirror_load(datadir);
    if btx_core::node::mirror_load_pending(datadir).is_some() {
        eprintln!("[node-app] the mirror-load marker could not be removed; not starting the node");
        setup_log(
            datadir,
            "could not remove .load-snapshot-as-mirror; the node is not started",
        );
        return Err(MIRROR_MARKER_STUCK.to_string());
    }
    if btx_core::node::mirror_load_marker_exists(datadir) {
        eprintln!(
            "[node-app] a stale mirror-load marker could not be removed; it makes no launch a mirror"
        );
    }
    Ok(())
}

/// A marked mirror launch whose start ended early: the marker always goes.
/// When `launch_failed` (a btxd this start launched for it did not come up;
/// the engine can refuse it at init, v0.34.9 `init.cpp:1729-1731` for a key
/// the app did not take out), `failed` ([`SIGNED_LOAD_FAILED`]) is set too,
/// so later starts in this run do not repeat it.
fn abandon_mirror_load(
    datadir: &Path,
    failed: &std::sync::atomic::AtomicBool,
    launch_failed: bool,
) {
    btx_core::node::end_mirror_load(datadir);
    let msg = if launch_failed {
        failed.store(true, Ordering::SeqCst);
        "the node did not start for its one mirror launch; no signed snapshot is tried again \
         until the app restarts"
    } else {
        "the start that was to run the mirror launch ended before the node served; its marker \
         is cleared"
    };
    eprintln!("[node-app] {msg}");
    setup_log(datadir, msg);
}

/// Did the marked launch fail, for [`abandon_mirror_load`]? Only when this
/// start launched btxd for it (`launched`) and the app is not quitting.
fn mirror_launch_failed(launched: bool, quitting: bool) -> bool {
    launched && !quitting
}

/// How long the first validating start waits for its signed pair (the
/// pointer, the manifest, a file of up to 64 MiB) before it launches the
/// node without one. The client's own timeouts only cut off a connection
/// that stalls; a slow or dripping host would otherwise hold the node
/// unstarted.
const PREPARE_START_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// `fut`'s answer if it comes within `deadline`, else `None`.
async fn prepared_within<T>(
    deadline: std::time::Duration,
    fut: impl std::future::Future<Output = Option<T>>,
) -> Option<T> {
    tokio::time::timeout(deadline, fut).await.ok().flatten()
}

/// Before a launch: begin a validating node's one mirror launch when it has
/// never loaded a snapshot and a signed pair is ready (confirmed, else the
/// pinned one). Resumes a load a stopped run began; drops any marker when no
/// mirror launch is wanted. `Ok(true)` when this start wrote the marker. An
/// `Err` is a plain sentence for the window: a marker that must go and is
/// still there, which would make this launch a mirror.
async fn prepare_mirror_load(
    app: &AppHandle,
    state: &AppState,
    btxd: &Path,
    datadir: &Path,
) -> Result<bool, String> {
    use btx_core::node;
    let step = mirror_load_step(
        mirror_load_wanted_here(btxd, datadir, node_backend()),
        SIGNED_LOAD_FAILED.load(Ordering::SeqCst)
            || state.load_failure_restarted.load(Ordering::SeqCst),
        signing_key_the_app_does_not_manage(datadir),
        node::mirror_load_pending(datadir).is_some(),
    );
    match step {
        MirrorLoadStep::Resume => return Ok(false),
        MirrorLoadStep::Skip => return clear_mirror_marker(datadir).map(|()| false),
        MirrorLoadStep::KeyElsewhere => {
            let msg = "a signing key easyNode does not manage is set in btx_rw.conf or \
                       faststart.conf, and a mirror launch cannot start with it; the node \
                       starts validating and loads the compiled snapshot";
            eprintln!("[node-app] {msg}");
            setup_log(datadir, msg);
            return clear_mirror_marker(datadir).map(|()| false);
        }
        // A marker still there now is stale.
        MirrorLoadStep::Begin => clear_mirror_marker(datadir)?,
    }
    set_phase(
        app,
        state,
        NodePhase::Warming {
            message: "Looking for a recent snapshot to start from…".to_string(),
        },
    )
    .await;
    let anchor = snapshot_spec().anchor_height;
    let view = btx_core::confirmed_snapshot::NodeView {
        start_height: btx_core::attested_snapshot::fallback_start(anchor),
        pinned: btx_core::confirmed_snapshot::pinned_keys(&node::BTX_TRUSTED_ATTESTATION_PUBKEYS),
        ..Default::default()
    };
    let ready = prepared_within(
        PREPARE_START_DEADLINE,
        btx_core::attested_snapshot::prepare_start(datadir, &view, anchor),
    )
    .await;
    match ready {
        Some(pair) => match node::begin_mirror_load(datadir, pair.kind, pair.height) {
            Ok(()) => {
                setup_log(
                    datadir,
                    &format!(
                        "signed snapshot {} ready: this launch runs as a mirror once to load it",
                        pair.height
                    ),
                );
                Ok(true)
            }
            Err(e) => {
                eprintln!("[node-app] could not mark the mirror launch: {e}");
                Ok(false)
            }
        },
        None => {
            setup_log(
                datadir,
                "no signed snapshot to start from (none was ready, or it took more than five \
                 minutes); the node starts from the one compiled into its engine",
            );
            Ok(false)
        }
    }
}

/// Is this launch the validating node's mirror launch? Only when it was
/// marked as one (`marked`, read where the key decision was made) and the
/// node serving now read the marker: one this start launched, or our own
/// that a stopped run launched with it. A node this start attached to after
/// writing a new marker never read it, and another app's node is not ours
/// to restart.
fn runs_mirror_load(marked: bool, began_this_start: bool, attached: Option<AttachedTo>) -> bool {
    marked && attached_node_is_ours_to_stop(attached) && !(began_this_start && attached.is_some())
}

/// Set once a start in this run ended a mirror launch an earlier run left
/// running ([`ends_orphaned_mirror_launch`]), so a node that does not stop
/// cannot restart in a loop.
static ORPHANED_MIRROR_ENDED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Is the node this start attached to a validating node's mirror launch an
/// earlier run of the app did not finish? A relaunch (a self-update, which
/// leaves btxd running on purpose, a crash, a force-quit) after the engine
/// began the load leaves btxd running as a mirror, and the new run neither
/// resumes the launch (a snapshot chainstate is there, so the marker goes)
/// nor would ever restart it validating. When the node is ours to stop
/// (`attached_node_is_ours_to_stop`), the host checks blocks itself
/// (`host_validates`, the lasting role), and the engine says it runs as a
/// trusted mirror (`engine_says_mirror`, `getmatmultrustedstatus`
/// `trusted_mirror`; `None` when it did not answer), this launch ends as a
/// mirror launch does: the signed-only path, then a restart as a validating
/// node. At most once per run (`ended_one_this_run`).
///
/// Two known edges, both left as they are: any orphan the engine reports as
/// a trusted mirror on a host that now checks blocks itself is ended this
/// way, including a mirror whose owner switched off following signatures
/// just before a relaunch (validating is the right end state; it may cost a
/// pair download, or a set-aside if a held root were on that chain). And a
/// node that does not answer `getmatmultrustedstatus` (`None`) is not ended;
/// v0.34.9 answers it.
fn ends_orphaned_mirror_launch(
    attached: Option<AttachedTo>,
    host_validates: bool,
    engine_says_mirror: Option<bool>,
    ended_one_this_run: bool,
) -> bool {
    attached.is_some()
        && attached_node_is_ours_to_stop(attached)
        && host_validates
        && engine_says_mirror == Some(true)
        && !ended_one_this_run
}

/// What the log says when a validating node's mirror launch ends.
fn mirror_load_end_message(outcome: &btx_core::snapshot::SnapshotOutcome) -> String {
    use btx_core::snapshot::SnapshotOutcome as O;
    match outcome {
        O::SignedLoaded { height } => format!(
            "signed snapshot {height} loaded; restarting the node to check new blocks itself"
        ),
        O::AlreadyLoaded => {
            "a snapshot was already loaded; restarting the node to check new blocks itself".into()
        }
        O::HeldRootOnChain(why) => format!(
            "{why}; setting the signed snapshot aside and restarting the node to start from the \
             compiled one"
        ),
        O::CompiledHeldRootOnChain(why) => format!(
            "{why}; setting the compiled snapshot aside and restarting the node to check new \
             blocks itself"
        ),
        O::NotLoaded(why) => format!(
            "no signed snapshot loaded ({why}); restarting the node to start from the compiled one"
        ),
        O::CompiledLoaded => "restarting the node to check new blocks itself".into(),
    }
}

/// What happens to a snapshot the app refuses, for [`refused_load_message`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AfterRefusal {
    /// Set aside now, and the node restarts.
    RestartNow,
    /// A load was already set aside once in this run: the node keeps
    /// running, and its next launch sets this one aside first.
    KeepRunning,
    /// A stop or another restart got there first: the next launch sets it
    /// aside first.
    AtNextLaunch,
    /// The node is another app's: it is left running, and the snapshot goes
    /// aside before this app next starts the node itself.
    NotOurs,
}

/// What the log says when an ordinary launch loaded a snapshot the app
/// refuses or cannot vouch for, naming which kind of load it was and what
/// happens to it. `None` for any other outcome.
fn refused_load_message(
    outcome: &btx_core::snapshot::SnapshotOutcome,
    next: AfterRefusal,
) -> Option<String> {
    use btx_core::snapshot::SnapshotOutcome as O;
    let (kind, why, restart) = match outcome {
        O::HeldRootOnChain(why) => (
            "signed",
            why,
            "restarting the node to start from the compiled snapshot",
        ),
        O::CompiledHeldRootOnChain(why) => ("compiled", why, "restarting the node"),
        _ => return None,
    };
    Some(match next {
        AfterRefusal::RestartNow => {
            format!("{kind} snapshot load not accepted ({why}); setting it aside and {restart}")
        }
        AfterRefusal::KeepRunning => format!(
            "{kind} snapshot load not accepted ({why}); a load was already set aside once in \
             this run, so the node keeps running as it is and its next launch sets this one \
             aside first"
        ),
        AfterRefusal::AtNextLaunch => format!(
            "{kind} snapshot load not accepted ({why}); the node was stopped or restarted \
             meanwhile, so it is set aside before the next launch"
        ),
        AfterRefusal::NotOurs => format!(
            "{kind} snapshot load not accepted ({why}); the node belongs to another app (the \
             miner, or another window of this app), so easyNode does not stop it and sets the \
             snapshot aside before it next starts the node itself"
        ),
    })
}

/// Move a snapshot chainstate the app refuses aside, and forget it was loaded.
/// `false` when it could not be moved: then it is written down
/// ([`mark_set_aside_pending`]) and the next launch tries again.
fn set_aside_refused_snapshot(datadir: &Path) -> bool {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    set_aside_refused_snapshot_at(datadir, now)
}

/// [`set_aside_refused_snapshot`] at a given time, which names the folder.
fn set_aside_refused_snapshot_at(datadir: &Path, now_unix: u64) -> bool {
    let moved = match btx_core::confirmed_load::set_aside_snapshot_chainstate(datadir, now_unix) {
        Ok(Some(to)) => {
            setup_log(
                datadir,
                &format!("refused snapshot chainstate moved to {}", to.display()),
            );
            true
        }
        Ok(None) => true,
        Err(e) => {
            eprintln!("[node-app] could not set the refused snapshot aside: {e}");
            setup_log(
                datadir,
                &format!("could not set the refused snapshot aside ({e}); trying again at the next launch"),
            );
            mark_set_aside_pending(datadir);
            false
        }
    };
    NodeAppSettings::update(datadir, |s| s.snapshot_loaded = false);
    btx_core::snapshot::clear_snapshot_marker(datadir);
    moved
}

/// `<datadir>/.set-aside-snapshot`: a snapshot chainstate the app refused,
/// or could not vouch for, is still in place, because a stop or another
/// restart got there first, a load was already set aside once this run, the
/// node is another app's, or the move itself failed. The next launch this
/// app spawns sets it aside before the node starts
/// ([`honour_pending_set_aside`]); a node it attaches to is running and is
/// left alone. JSON: the base block of the chainstate it is about
/// ([`snapshot_base`], `null` when there was none to read) and a sentence
/// for whoever finds it.
pub(crate) const SET_ASIDE_PENDING_FILE: &str = ".set-aside-snapshot";

/// What [`SET_ASIDE_PENDING_FILE`] holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
struct SetAsideNote {
    base_blockhash: Option<String>,
    note: String,
}

/// The plain sentence when a written-down set-aside still cannot happen:
/// the node is not started on the chainstate the app refused.
const SET_ASIDE_STUCK: &str = "easyNode could not move a snapshot it did not accept out of \
     the way in its data folder, so it is not starting the node. Make sure the data folder can \
     be written to, then start the node again.";

/// The base block of `<datadir>/chainstate_snapshot`, display order, from the
/// engine's own record of it (`base_blockhash`, 32 raw bytes, v0.34.9
/// `src/node/utxo_snapshot.cpp` `WriteSnapshotBaseBlockhash`). `None` when
/// there is no snapshot chainstate or the file is not 32 bytes.
fn snapshot_base(datadir: &Path) -> Option<String> {
    let raw = std::fs::read(datadir.join("chainstate_snapshot").join("base_blockhash")).ok()?;
    if raw.len() != 32 {
        return None;
    }
    Some(raw.iter().rev().map(|b| format!("{b:02x}")).collect())
}

/// Write [`SET_ASIDE_PENDING_FILE`], naming the snapshot chainstate there
/// now. Best-effort: a datadir that cannot take it keeps the snapshot, as
/// before this existed, and says so.
fn mark_set_aside_pending(datadir: &Path) {
    let path = datadir.join(SET_ASIDE_PENDING_FILE);
    let note = SetAsideNote {
        base_blockhash: snapshot_base(datadir),
        note: "easyNode refused the snapshot chainstate this node loaded, or could not check \
               it, and could not set it aside at the time. It sets it aside before it next \
               starts the node, and deletes this file."
            .to_string(),
    };
    let written = serde_json::to_string_pretty(&note)
        .map_err(std::io::Error::other)
        .and_then(|json| std::fs::write(&path, json));
    if let Err(e) = written {
        eprintln!("[node-app] could not write {}: {e}", path.display());
    }
}

/// Is a set-aside written down for the next launch, whatever it names? The
/// start path asks [`set_aside_will_move`] instead.
#[cfg(test)]
fn set_aside_pending(datadir: &Path) -> bool {
    datadir.join(SET_ASIDE_PENDING_FILE).exists()
}

/// The base a set-aside note names: `None` when there is no note or it
/// cannot be read, `Some(None)` for one that names no base (written with no
/// snapshot chainstate to name, or one nothing can parse).
fn set_aside_note_base(datadir: &Path) -> Option<Option<String>> {
    let raw = std::fs::read_to_string(datadir.join(SET_ASIDE_PENDING_FILE)).ok()?;
    Some(
        serde_json::from_str::<SetAsideNote>(&raw)
            .ok()
            .and_then(|n| n.base_blockhash),
    )
}

/// Will the set-aside written down move the snapshot chainstate there now?
/// When the note is there and can be read, and names no base or the base of
/// that chainstate ([`snapshot_base`]). The one rule for both the wanted
/// check ([`mirror_load_wanted_here`], which counts that chainstate as gone)
/// and the set-aside itself ([`honour_pending_set_aside`]): a note about
/// another chainstate leaves the one there in place.
fn set_aside_will_move(datadir: &Path) -> bool {
    match set_aside_note_base(datadir) {
        None => false,
        Some(None) => true,
        Some(Some(named)) => snapshot_base(datadir).as_deref() == Some(named.as_str()),
    }
}

/// Remove [`SET_ASIDE_PENDING_FILE`].
fn clear_set_aside_note(datadir: &Path) {
    let path = datadir.join(SET_ASIDE_PENDING_FILE);
    if let Err(e) = std::fs::remove_file(&path) {
        eprintln!("[node-app] could not clear {}: {e}", path.display());
    }
}

/// Before a spawn, with no node running on the datadir: do a set-aside
/// written down earlier, the way the normal path does it
/// ([`set_aside_refused_snapshot`]), then clear the note. `Ok(true)` when it
/// did (the chainstate moved, or there was none left to move), `Ok(false)`
/// when there was nothing to do: no note, a note that cannot be read, or a
/// note about another chainstate than the one there now, which stays where
/// it is (the note goes; [`set_aside_will_move`] decides). `Err` is
/// [`SET_ASIDE_STUCK`]: the move failed again, the note stays, and the node
/// is not started on it.
fn honour_pending_set_aside(datadir: &Path) -> Result<bool, String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    honour_pending_set_aside_at(datadir, now)
}

/// [`honour_pending_set_aside`] at a given time, which names the folder.
fn honour_pending_set_aside_at(datadir: &Path, now_unix: u64) -> Result<bool, String> {
    // No note, or one that cannot be read: nothing to do.
    let Some(named) = set_aside_note_base(datadir) else {
        return Ok(false);
    };
    if !set_aside_will_move(datadir) {
        let msg = format!(
            "a set-aside was written down for the snapshot chainstate based at {}, but the one \
             here now is {}; leaving it where it is",
            named.as_deref().unwrap_or("none"),
            snapshot_base(datadir).as_deref().unwrap_or("none")
        );
        eprintln!("[node-app] {msg}");
        setup_log(datadir, &msg);
        clear_set_aside_note(datadir);
        return Ok(false);
    }
    let msg = "setting aside a snapshot chainstate refused before this launch";
    eprintln!("[node-app] {msg}");
    setup_log(datadir, msg);
    if !set_aside_refused_snapshot_at(datadir, now_unix) {
        return Err(SET_ASIDE_STUCK.to_string());
    }
    clear_set_aside_note(datadir);
    Ok(true)
}

/// The datadir half of ending a load, with the node stopped: set a refused
/// snapshot aside when `set_aside`, then clear the mirror-load marker. An
/// `Err` is a plain sentence: the marker is still there, and a node started
/// now would run as a mirror.
fn finish_load(datadir: &Path, set_aside: bool) -> Result<(), String> {
    if set_aside {
        // A move that fails is written down, and the next launch retries it.
        set_aside_refused_snapshot(datadir);
    }
    clear_mirror_marker(datadir)
}

/// What the app does once a background load has come to its outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AfterLoad {
    /// Nothing: the node runs on.
    Nothing,
    /// Stop the node and start it again as what it is, setting the snapshot
    /// chainstate aside first when `set_aside`.
    Restart { set_aside: bool },
    /// A load the app refuses, after one was already set aside in this run:
    /// the log says so and the node keeps running as it is (a slow sync).
    LeaveRunning,
    /// A load the app refuses on a node another app runs: not this app's to
    /// stop, and its chainstate is not moved from under a running btxd. The
    /// set-aside waits for a launch this app spawns.
    NotOurs,
}

/// Pure half of [`after_snapshot_load`]. A validating node's mirror launch
/// always ends in a restart, so it never stays a mirror; and
/// [`prepare_mirror_load`] begins none after a set-aside, so this too is at
/// most once per run. Any other launch acts only on a load the app refuses,
/// and at most once per app run (`restarted_this_run`, controller note 3),
/// and only on a node that is this app's to stop (`ours_to_stop`,
/// `attached_node_is_ours_to_stop`).
fn after_load_plan(
    mirror_load_launch: bool,
    outcome: &btx_core::snapshot::SnapshotOutcome,
    restarted_this_run: bool,
    ours_to_stop: bool,
) -> AfterLoad {
    use btx_core::snapshot::SnapshotOutcome as O;
    let set_aside = matches!(
        outcome,
        O::HeldRootOnChain(_) | O::CompiledHeldRootOnChain(_)
    );
    if !ours_to_stop {
        // `runs_mirror_load` never gives another app's node a mirror launch.
        return if set_aside {
            AfterLoad::NotOurs
        } else {
            AfterLoad::Nothing
        };
    }
    if mirror_load_launch {
        AfterLoad::Restart { set_aside }
    } else if !set_aside {
        AfterLoad::Nothing
    } else if restarted_this_run {
        AfterLoad::LeaveRunning
    } else {
        AfterLoad::Restart { set_aside: true }
    }
}

/// Must the set-aside wait for the next launch ([`mark_set_aside_pending`])?
/// When the node keeps running after a second refusal this run, when it is
/// another app's node, and when a stop or another restart got to the node
/// first (`superseded`) on a load the app refuses.
fn set_aside_waits(plan: AfterLoad, superseded: bool) -> bool {
    match plan {
        AfterLoad::LeaveRunning | AfterLoad::NotOurs => true,
        AfterLoad::Restart { set_aside } => set_aside && superseded,
        AfterLoad::Nothing => false,
    }
}

/// Does this outcome end signed loads for this run ([`SIGNED_LOAD_FAILED`])?
/// A mirror launch that loaded nothing, and a signed load the app refuses on
/// any launch. Not a compiled load the app refuses: that was no signed load.
/// Not a mirror launch that a stop or another start got to first
/// (`superseded`) and that loaded nothing: the stop ended it, not the pair,
/// and the next start resumes it.
fn signed_load_failed(
    mirror_load_launch: bool,
    outcome: &btx_core::snapshot::SnapshotOutcome,
    superseded: bool,
) -> bool {
    use btx_core::snapshot::SnapshotOutcome as O;
    matches!(outcome, O::HeldRootOnChain(_))
        || (mirror_load_launch
            && !superseded
            && !matches!(outcome, O::SignedLoaded { .. } | O::AlreadyLoaded))
}

/// Does this outcome end a Fast-forward run (`underway`,
/// `crate::fast_forward::underway`)? Any load that came to nothing, or to a
/// snapshot the app refuses, on any launch of the run: the driver undoes the
/// run, and the restarts below would only fight it. A signed-only load
/// makes no compiled one to fall back on, and a validating node whose
/// launch loads the compiled snapshot during a run has no mirror launch to
/// come. Not one a stop or another start got to first (`superseded`): the
/// stop ended it, and the next start loads again.
fn fails_the_run(
    underway: bool,
    outcome: &btx_core::snapshot::SnapshotOutcome,
    superseded: bool,
) -> bool {
    use btx_core::snapshot::SnapshotOutcome as O;
    underway
        && !superseded
        && matches!(
            outcome,
            O::NotLoaded(_) | O::HeldRootOnChain(_) | O::CompiledHeldRootOnChain(_)
        )
}

/// What the window says a run's failed load was ([`fails_the_run`]). The
/// outcome's own text is for the log only: it can carry the website's or
/// the engine's words.
fn run_failure_reason(outcome: &btx_core::snapshot::SnapshotOutcome) -> String {
    use btx_core::snapshot::SnapshotOutcome as O;
    match outcome {
        O::HeldRootOnChain(_) | O::CompiledHeldRootOnChain(_) => {
            crate::fast_forward::WHY_REFUSED.into()
        }
        _ => crate::fast_forward::WHY_NOT_LOADED.into(),
    }
}

/// Wait for a background load and act on it ([`after_snapshot_load`]). A
/// plain function, as `spawn_status_refresher` is, so the task it spawns can
/// restart the node without the start path's future containing itself.
fn spawn_load_watch(
    app: AppHandle,
    handle: tokio::task::JoinHandle<btx_core::snapshot::SnapshotOutcome>,
    gen: u64,
    mirror_load_launch: bool,
) {
    tauri::async_runtime::spawn(async move {
        let outcome = handle.await.unwrap_or_else(|e| {
            btx_core::snapshot::SnapshotOutcome::NotLoaded(format!("the load task ended: {e}"))
        });
        let state = app.state::<AppState>();
        // The load's hold ends with it, on this run's node only: after a
        // stop or restart the slot holds another start, without a hold.
        if state.refresher_gen.load(Ordering::SeqCst) == gen {
            release_engine_hold(&state.node).await;
        }
        if let Err(e) = after_snapshot_load(&app, &state, gen, mirror_load_launch, outcome).await {
            eprintln!("[node-app] the restart after a snapshot load failed: {e}");
        }
    });
}

/// After a background load: end a validating node's mirror launch with a
/// restart as a validating node, or discard a snapshot the app refuses (a
/// signed or a compiled one) and restart, at most once per app run. The
/// outcome settles a fresh chain's first load either way
/// ([`settle_first_load`]). When a stop or another restart got here first,
/// nothing is restarted: the mirror-load marker waits for the next start,
/// which clears it or resumes the load, and a snapshot the app refuses is
/// set aside before the next launch ([`mark_set_aside_pending`]), as after
/// a second refusal in one run, when the node keeps running. During
/// Fast-forward a load that failed goes to the driver instead
/// ([`fails_the_run`]), which stops the node and puts the old chain back.
///
/// The ORDER is the header bootstrap's: stop, then clear the marker, then
/// start. An app that dies in between leaves the marker, and the next start
/// resumes the load rather than running a mirror with nothing to say so.
async fn after_snapshot_load(
    app: &AppHandle,
    state: &State<'_, AppState>,
    gen: u64,
    mirror_load_launch: bool,
    outcome: btx_core::snapshot::SnapshotOutcome,
) -> Result<(), String> {
    let datadir = node_datadir();
    let superseded = state.refresher_gen.load(Ordering::SeqCst) != gen
        || state.rpc.lock().await.is_none()
        || state.quitting.load(Ordering::SeqCst);
    if signed_load_failed(mirror_load_launch, &outcome, superseded) {
        SIGNED_LOAD_FAILED.store(true, Ordering::SeqCst);
    }
    // During Fast-forward a load that failed is the driver's to undo
    // (`crate::fast_forward`), not a reason for the restarts below. A signed
    // one still ends signed loads for this run of the app (above), so the
    // chain that comes back does not try the same pair again.
    if fails_the_run(
        crate::fast_forward::underway(&datadir),
        &outcome,
        superseded,
    ) {
        let msg =
            format!("a load during Fast-forward failed, for the driver to undo ({outcome:?})");
        eprintln!("[node-app] {msg}");
        setup_log(&datadir, &msg);
        crate::fast_forward::report_failure(run_failure_reason(&outcome));
        return Ok(());
    }
    settle_first_load(&datadir, mirror_load_launch, &outcome, superseded);
    if !mirror_load_launch
        && !superseded
        && matches!(outcome, btx_core::snapshot::SnapshotOutcome::NotLoaded(_))
        && NodeAppSettings::load(&datadir).first_load_pending
    {
        use btx_core::rpc::Rpc as _;
        let rpc = state.rpc.lock().await.clone();
        let blocks = match rpc {
            Some(rpc) => rpc
                .call("getblockcount", serde_json::json!([]))
                .await
                .ok()
                .and_then(|v| v.as_u64()),
            None => None,
        };
        if chain_outgrew_first_load(blocks, snapshot_spec().anchor_height) {
            NodeAppSettings::update(&datadir, |s| s.first_load_pending = false);
            let msg = format!(
                "the node's chain already reaches block {}, so it needs no first snapshot load",
                blocks.unwrap_or_default()
            );
            eprintln!("[node-app] {msg}");
            setup_log(&datadir, &msg);
        }
    }
    let plan = after_load_plan(
        mirror_load_launch,
        &outcome,
        state.load_failure_restarted.load(Ordering::SeqCst),
        attached_node_is_ours_to_stop(*state.attached_to.lock().await),
    );
    if plan == AfterLoad::Nothing {
        return Ok(());
    }
    let log = |msg: &str| {
        eprintln!("[node-app] {msg}");
        setup_log(&datadir, msg);
    };
    if set_aside_waits(plan, superseded) {
        mark_set_aside_pending(&datadir);
    }
    let set_aside = match plan {
        AfterLoad::Nothing => return Ok(()),
        _ if superseded => {
            // A stop or another restart got here first: the node is not
            // this run's to restart, and may be stopped, so nothing here
            // says it keeps running.
            match refused_load_message(&outcome, AfterRefusal::AtNextLaunch) {
                Some(msg) => log(&msg),
                None => log(&format!(
                    "a snapshot load ended after the node was stopped or restarted, so \
                     nothing is restarted now ({outcome:?})"
                )),
            }
            return Ok(());
        }
        AfterLoad::LeaveRunning => {
            if let Some(msg) = refused_load_message(&outcome, AfterRefusal::KeepRunning) {
                log(&msg);
            }
            return Ok(());
        }
        AfterLoad::NotOurs => {
            if let Some(msg) = refused_load_message(&outcome, AfterRefusal::NotOurs) {
                log(&msg);
            }
            return Ok(());
        }
        AfterLoad::Restart { set_aside } => set_aside,
    };
    let msg = if mirror_load_launch {
        mirror_load_end_message(&outcome)
    } else {
        refused_load_message(&outcome, AfterRefusal::RestartNow).unwrap_or_default()
    };
    log(&msg);
    if set_aside {
        state.load_failure_restarted.store(true, Ordering::SeqCst);
    }
    stop_node_inner(state).await;
    set_phase(app, state, NodePhase::Stopped).await;
    if let Err(message) = finish_load(&datadir, set_aside) {
        set_phase(
            app,
            state,
            NodePhase::Error {
                message: message.clone(),
            },
        )
        .await;
        return Err(message);
    }
    start_node_projected(app, state).await
}

#[tauri::command]
pub async fn start_node(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    if state.rpc.lock().await.is_some() {
        return Ok(()); // already running
    }
    // The owner pressed Start node: repairs the app bounds when it makes them
    // by itself (putting back a deleted engine) may be made now, in this
    // start only.
    OWNER_STARTED
        .scope(true, start_node_projected(&app, &state))
        .await
}

#[tauri::command]
pub async fn stop_node(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    stop_node_by_owner(&state).await;
    set_phase(&app, &state, NodePhase::Stopped).await;
    Ok(())
}

// ── Settings / maintenance ──────────────────────────────────────────────────

#[tauri::command]
pub async fn open_data_folder() -> Result<String, String> {
    let dir = node_datadir();
    btx_core::platform::open_path(&dir).map_err(|e| e.to_string())?;
    Ok(dir.display().to_string())
}

/// Settings: serve historical attestations back to the network
/// (`matmulattestationserve=1`: ~208 bytes/block, protocol-rate-limited, and
/// the scarcest service on today's network). Persists the choice and asserts
/// or removes the conf key EXPLICITLY: this toggle is the ONE place the key
/// is ever removed; the start path only adds or adopts, so an operator's
/// hand-set flag survives every start (it used to be deleted on each one).
/// btxd reads the flag at startup, so a change applies on the next (re)start.
#[tauri::command]
pub async fn set_attestation_serve(on: bool) -> Result<(), String> {
    let datadir = node_datadir();
    NodeAppSettings::update(&datadir, |s| s.attestation_serve_enabled = on);
    let conf = datadir.join("faststart").join("faststart.conf");
    if conf.exists() {
        btx_core::setup::set_conf_kv(&conf, "matmulattestationserve", on.then_some("1"))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Settings: sign confirmations for mirrors (`btx_core::signer`). Persists the
/// choice. Turning it on makes sure a key exists NOW, so the public key is on
/// screen the moment the switch is flipped rather than after a restart; the
/// engine picks the key up at the next node start, which the message says.
/// Turning it off leaves the key file where it is: a key that mirrors pin is
/// not something a switch deletes, and switching back on adopts it. The conf
/// line itself is written and removed by the start path, which is the only
/// place that knows whether this host validates.
#[tauri::command]
pub async fn set_signer(state: State<'_, AppState>, on: bool) -> Result<String, String> {
    let datadir = node_datadir();
    NodeAppSettings::update(&datadir, |s| s.signer_enabled = on);
    if !on {
        return Ok("Off at the next node start. The key stays in your data folder.".to_string());
    }
    let applies = *state.signer_applies_here.lock().await;
    if applies == Some(false) {
        return Ok(
            "Saved. This machine follows other nodes' signatures rather than checking blocks \
             itself, so it cannot sign; the setting will apply if it ever runs with a \
             graphics card the engine accepts."
                .to_string(),
        );
    }
    let key = btx_core::signer::ensure_signer_key(&datadir).map_err(|e| e.to_string())?;
    *state.signer_pubkey.lock().await = Some(key.pubkey_hex.clone());
    Ok(if key.created {
        "Key created. Signing starts at the next node start.".to_string()
    } else {
        "Signing starts at the next node start.".to_string()
    })
}

/// Settings: offer this node's PUBLIC signing key to easybtx.com, where a
/// mirror operator can pick it up and pin it (`btx_core::checkin`).
///
/// Turning it off stops the offer at the next cycle and leaves the node
/// signing; the key already delivered is not recalled, because a mirror that
/// pinned it has it in its own config and this app has no reach into that.
/// Said plainly in the message rather than implied.
#[tauri::command]
pub async fn set_signer_publish(state: State<'_, AppState>, on: bool) -> Result<String, String> {
    NodeAppSettings::update(&node_datadir(), |s| s.signer_publish_enabled = on);
    if on {
        return Ok(
            "Your node will offer its public key the next time it checks in, within fifteen \
             minutes."
                .to_string(),
        );
    }
    *state.signer_offer.lock().await = None;
    Ok(
        "Your node will stop offering its key. It keeps signing, and any mirror that already \
         pinned the key keeps following it; that copy lives in their configuration, not here."
            .to_string(),
    )
}

/// The swarm engine this build can fetch (`btx_core::swarm_engine`): a btxd
/// built WITH the model network, for Linux, installed beside the default
/// engine and only when the owner switches the swarm on.
///
/// The numbers are read from `apps/node/engine-modelnet-linux.pin`, the ONE
/// place they are written (the Linux engine workflow fills it in from a run's
/// `<archive>.json`, and `scripts/check-modelnet-engine-pin.sh` ties its
/// commit and version to this app's own engine). The file is compiled in, so
/// a pin that does not read, or names another engine version than
/// `NODE_RELEASE_TAG`, leaves this build with nothing to fetch, and the
/// switch says so.
const SWARM_ENGINE_PIN: &str = include_str!("../../engine-modelnet-linux.pin");

/// Where the published archive lives. A published archive is never replaced:
/// a rebuild is a new release tag here and a new pin, so this and the pin
/// move together. Its signature is at the same address plus `.sig`, made with
/// the app's update key.
const SWARM_ENGINE_RELEASE: &str =
    "https://github.com/MendeMatthias/EasyBTX-releases/releases/download/engine-modelnet-v0.34.18";

/// The folder key of the swarm engine: `~/.local/btx/<this>/<platform>/`,
/// beside the default engine's `NODE_RELEASE_TAG` folder and never the same.
const SWARM_ENGINE_KEY_SUFFIX: &str = "-modelnet";

use crate::state::SwarmFetch;

/// One `KEY="value"` line of the pin file. The file is read as data, never
/// run, the same rule its own guard script follows.
fn pin_value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|line| {
        let line = line.trim();
        let rest = line.strip_prefix(key)?.strip_prefix('=')?;
        rest.strip_prefix('"')?.strip_suffix('"')
    })
}

/// The pin, read from the pin file's text, or `None` if any value is missing
/// or does not read, or if it is for another engine version than `version`.
fn swarm_engine_pin_from(
    text: &str,
    release: &str,
    version: &str,
) -> Option<btx_core::swarm_engine::EnginePin> {
    let num = |key: &str| pin_value(text, key)?.parse::<u64>().ok();
    let pinned_version = pin_value(text, "MODELNET_ENGINE_VERSION")?;
    if pinned_version != version {
        return None;
    }
    let archive = pin_value(text, "MODELNET_ENGINE_ARCHIVE")?;
    let sha256 = pin_value(text, "MODELNET_ENGINE_ARCHIVE_SHA256")?;
    let safe_name = !archive.is_empty()
        && archive
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    if !safe_name || sha256.len() != 64 || !sha256.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Some(btx_core::swarm_engine::EnginePin {
        key: format!("{version}{SWARM_ENGINE_KEY_SUFFIX}"),
        version: version.to_string(),
        url: format!("{}/{archive}", release.trim_end_matches('/')),
        sha256: sha256.to_ascii_lowercase(),
        archive_bytes: num("MODELNET_ENGINE_ARCHIVE_SIZE").filter(|n| *n > 0)?,
        unpacked_bytes: num("MODELNET_ENGINE_UNPACKED_SIZE").filter(|n| *n > 0)?,
        files: num("MODELNET_ENGINE_FILE_COUNT").filter(|n| *n > 0)?,
    })
}

fn swarm_engine_pin() -> Option<btx_core::swarm_engine::EnginePin> {
    swarm_engine_pin_from(SWARM_ENGINE_PIN, SWARM_ENGINE_RELEASE, NODE_RELEASE_TAG)
}

/// The app's update key, as the updater plugin is configured with it: the
/// one key a swarm engine download must be signed by.
fn update_public_key() -> Option<String> {
    let conf: serde_json::Value = serde_json::from_str(include_str!("../tauri.conf.json")).ok()?;
    conf["plugins"]["updater"]["pubkey"]
        .as_str()
        .map(str::to_string)
}

/// Whether `signature` is a signature over `file` by the key `public_key`.
/// Both in the form Tauri writes them: base64 of a minisign key file and of a
/// minisign signature file, decoded the way the updater plugin decodes them.
/// The file is read in pieces: the engine archive is half a gigabyte.
fn update_signature_ok(public_key: &str, file: &Path, signature: &str) -> Result<(), String> {
    use base64::Engine;
    use std::io::Read;
    let text = |b64: &str, what: &str| -> Result<String, String> {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map_err(|_| format!("the {what} is not base64"))?;
        String::from_utf8(bytes).map_err(|_| format!("the {what} is not text"))
    };
    let key = minisign_verify::PublicKey::decode(&text(public_key, "update key")?)
        .map_err(|e| format!("the update key does not read: {e}"))?;
    let sig = minisign_verify::Signature::decode(&text(signature, "signature")?)
        .map_err(|e| format!("the signature does not read: {e}"))?;
    let mut verifier = key
        .verify_stream(&sig)
        .map_err(|e| format!("the signature cannot be checked: {e}"))?;
    let mut f = std::fs::File::open(file).map_err(|e| format!("open {}: {e}", file.display()))?;
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("read {}: {e}", file.display()))?;
        if n == 0 {
            break;
        }
        verifier.update(&buf[..n]);
    }
    verifier
        .finalize()
        .map_err(|e| format!("the signature does not match: {e}"))
}

/// The engine folder a launch uses for the swarm, or `None` for the default
/// engine. The swarm engine runs only when all five hold: this is Linux, the
/// owner switched the swarm on, the node does not sign for mirrors, the swarm
/// engine is not held back after a failure, and a finished install of it is
/// on disk. Anything else launches the default engine, which is how a failed
/// or missing download, a damaged install, an engine that failed, a signer
/// and another platform all end up: on the engine every install has.
fn swarm_engine_for_launch(
    linux: bool,
    wanted: bool,
    signs_here: bool,
    held_back: bool,
    installed_root: Option<PathBuf>,
) -> Option<PathBuf> {
    if linux && wanted && !signs_here && !held_back {
        installed_root
    } else {
        None
    }
}

/// What `start_node_once` returns when the swarm engine was launched and
/// failed, after holding it back: `start_node_held` reads it as "begin again
/// from the top", which is then a start on the default engine. Never shown.
const SWARM_ENGINE_FELL_BACK: &str =
    "the swarm engine did not start; starting again on the usual engine";

/// What `start_node_once` returns when the swarm engine was launched, failed
/// and was repaired on the spot (its programs had lost their execute bits):
/// `start_node_held` begins again from the top, once, and that pass
/// launches the repaired swarm engine. Never shown.
const SWARM_ENGINE_REPAIRED: &str = "the swarm engine was repaired; starting it once more";

/// The record of the last repair the app made to the swarm engine by itself
/// (`btx_core::repair_bound`): in the node folder, so the bound holds across
/// restarts of the app. One automatic repair per day (gives execute bits
/// back, or downloads it again); the owner's switch clears it.
const SWARM_REPAIR_RECORD: &str = "easynode-swarm-repair";

fn swarm_repair_record(datadir: &Path) -> PathBuf {
    datadir.join(SWARM_REPAIR_RECORD)
}

/// Was a repair made by itself within the last day?
fn swarm_repair_spent(datadir: &Path, now: u64) -> bool {
    !btx_core::repair_bound::allows(
        btx_core::repair_bound::read(&swarm_repair_record(datadir)).as_ref(),
        now,
        false,
    )
}

/// Write down a repair attempt (and, once known, why it failed).
fn note_swarm_repair(datadir: &Path, now: u64, failed: Option<&str>) {
    if let Err(e) = btx_core::repair_bound::record(&swarm_repair_record(datadir), now, failed) {
        setup_log(
            datadir,
            &format!("the record of the swarm engine's repair could not be written: {e}"),
        );
    }
}

/// What the row says while a failed repair download holds the next one back,
/// across restarts of the app: why, and when it is tried by itself again.
fn swarm_repair_failed_note(datadir: &Path, now: u64) -> Option<String> {
    let last = btx_core::repair_bound::read(&swarm_repair_record(datadir))?;
    let failed = last.failed.as_deref()?;
    if btx_core::repair_bound::allows(Some(&last), now, false) {
        return None;
    }
    Some(format!(
        "It was damaged and downloading it again failed at {}: {}. It is tried again by itself \
         after {}.",
        btx_core::repair_bound::clock(last.at),
        failed.trim().trim_end_matches('.'),
        btx_core::repair_bound::clock(btx_core::repair_bound::next_allowed(&last))
    ))
}

/// What the swarm row says about the last repair the app made by itself in
/// this run of the app. Empty when none; the owner's switch clears it.
static SWARM_REPAIR_NOTE: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

fn set_swarm_repair_note(note: String) {
    if let Ok(mut n) = SWARM_REPAIR_NOTE.lock() {
        *n = note;
    }
}

fn swarm_repair_note() -> String {
    SWARM_REPAIR_NOTE
        .lock()
        .map(|n| n.clone())
        .unwrap_or_default()
}

/// What a failed launch of the swarm engine calls for, from a check of its
/// files against the pin (`btx_core::swarm_engine::health`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum SwarmRepair {
    /// Hold it back, as before: its files are intact, or a repair was made
    /// by itself within the last day already.
    None,
    /// Its programs lost their execute bits: give them back, launch again.
    MakeRunnable(Vec<String>),
    /// Files missing or the wrong size, or not this build's archive:
    /// download it again (pinned sha256, update-key signature).
    FetchAgain(String),
}

fn swarm_repair_after_failure(
    repair_spent: bool,
    health: btx_core::swarm_engine::Health,
) -> SwarmRepair {
    use btx_core::swarm_engine::Health;
    match health {
        _ if repair_spent => SwarmRepair::None,
        Health::Whole => SwarmRepair::None,
        Health::NotRunnable(files) => SwarmRepair::MakeRunnable(files),
        Health::NeedsFetch(why) => SwarmRepair::FetchAgain(why),
    }
}

/// Before a launch: download the swarm engine again by itself, and why?
/// Only where it would be launched (Linux, switched on, not a signer, not
/// held back), only when the check says a fresh copy is the cure, never
/// while a download runs, never while a node runs from this node folder or
/// from the swarm engine's folder (`in_use`), and once a day.
#[allow(clippy::too_many_arguments)]
fn swarm_refetch_wanted(
    linux: bool,
    wanted: bool,
    signs_here: bool,
    held_back: bool,
    repair_spent: bool,
    fetch_busy: bool,
    in_use: bool,
    health: &btx_core::swarm_engine::Health,
) -> Option<String> {
    use btx_core::swarm_engine::Health;
    if !linux || !wanted || signs_here || held_back || repair_spent || fetch_busy || in_use {
        return None;
    }
    match health {
        Health::NeedsFetch(why) => Some(why.clone()),
        Health::Whole | Health::NotRunnable(_) => None,
    }
}

/// A download already runs (the switch's, or a repair's).
fn swarm_fetch_busy(fetch: &SwarmFetch) -> bool {
    matches!(fetch, SwarmFetch::Fetching(_) | SwarmFetch::Repairing(_))
}

/// Take the download slot for a repair: `false` while another download runs.
fn claim_swarm_repair(slot: &std::sync::Mutex<SwarmFetch>) -> bool {
    let Ok(mut fetch) = slot.lock() else {
        return false;
    };
    if swarm_fetch_busy(&fetch) {
        return false;
    }
    *fetch = SwarmFetch::Repairing(0);
    true
}

/// What `start_node_once` does after the swarm engine was launched and did
/// not come up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SwarmNext {
    /// It was repaired on the spot: launch it once more.
    LaunchAgain,
    /// It is being downloaded again: start on the usual engine, no hold.
    FetchingAgain,
    /// Hold it back, as before.
    HoldBack,
}

/// Check the swarm engine that failed against its pin, and repair it, at
/// most once a day by itself.
fn after_swarm_engine_failed(
    app: &AppHandle,
    state: &AppState,
    datadir: &Path,
    why: &str,
) -> SwarmNext {
    let Some(pin) = swarm_engine_pin() else {
        return SwarmNext::HoldBack;
    };
    let Some(root) = btx_core::swarm_engine::root(&pin) else {
        return SwarmNext::HoldBack;
    };
    let now = unix_now_secs();
    let health = btx_core::swarm_engine::health(&pin, &root);
    let spent = swarm_repair_spent(datadir, now);
    if spent && health != btx_core::swarm_engine::Health::Whole {
        let next = btx_core::repair_bound::read(&swarm_repair_record(datadir))
            .map(|a| btx_core::repair_bound::clock(btx_core::repair_bound::next_allowed(&a)))
            .unwrap_or_default();
        let msg = format!(
            "the swarm engine failed ({why}) and is damaged again; it was repaired by itself \
             within the last day already, so it is held back and not repaired again by itself \
             before {next}. Switching the swarm off and on repairs it now"
        );
        eprintln!("[node-app] {msg}");
        setup_log(datadir, &msg);
        set_swarm_repair_note(
            "The swarm engine was damaged again within a day of a repair, so it was not \
             repaired again by itself."
                .to_string(),
        );
    }
    match swarm_repair_after_failure(spent, health) {
        SwarmRepair::None => SwarmNext::HoldBack,
        SwarmRepair::MakeRunnable(files) => {
            note_swarm_repair(datadir, now, None);
            let names = btx_core::engine_files::name_some(&files);
            match btx_core::swarm_engine::make_runnable(&root, &files) {
                Ok(()) => {
                    let msg = format!(
                        "the swarm engine failed ({why}); {names} in {} could not be run, so \
                         the execute permission was given back. Starting the swarm engine once \
                         more",
                        root.display()
                    );
                    eprintln!("[node-app] {msg}");
                    setup_log(datadir, &msg);
                    set_swarm_repair_note(format!(
                        "The swarm engine was damaged ({names} could not be run) and was \
                         repaired by itself."
                    ));
                    SwarmNext::LaunchAgain
                }
                Err(e) => {
                    let msg = format!("the swarm engine could not be repaired: {e}");
                    eprintln!("[node-app] {msg}");
                    setup_log(datadir, &msg);
                    note_swarm_repair(datadir, now, Some(&msg));
                    SwarmNext::HoldBack
                }
            }
        }
        SwarmRepair::FetchAgain(what) => {
            if spawn_swarm_refetch(app, state, datadir, &what) {
                SwarmNext::FetchingAgain
            } else {
                SwarmNext::HoldBack
            }
        }
    }
}

/// What the check before a launch did, so the start does not say the same
/// thing twice in setup.log (#249).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SwarmPrelaunch {
    /// A download of the swarm engine was started: this start goes on on the
    /// usual engine and moves onto the swarm engine once it is checked.
    Fetching,
    /// It wrote why the damaged swarm engine is not downloaded now.
    Said,
    /// It did and said nothing; the start says what it always said.
    Quiet,
}

/// Why a damaged swarm engine is not downloaded now, when that is worth a
/// line: only where it would otherwise be (not a signer, not held back), so
/// a signer with the swarm saved on does not write it at every start (#249).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SwarmNotNow {
    /// A repair was tried within its window.
    Spent,
    /// A node runs from this node folder or the swarm engine's.
    InUse,
}

fn swarm_not_now(
    signs_here: bool,
    held_back: bool,
    spent: bool,
    in_use: bool,
) -> Option<SwarmNotNow> {
    if signs_here || held_back {
        None
    } else if spent {
        Some(SwarmNotNow::Spent)
    } else if in_use {
        Some(SwarmNotNow::InUse)
    } else {
        None
    }
}

/// The check before a launch (`swarm_refetch_wanted`), and the download it
/// may start. `node_running`: a node holds this node folder or answers its
/// RPC (the start then attaches to it).
fn swarm_refetch_before_launch(
    app: &AppHandle,
    state: &AppState,
    datadir: &Path,
    wanted: bool,
    signs_here: bool,
    held_back: bool,
    node_running: bool,
) -> SwarmPrelaunch {
    if !cfg!(target_os = "linux") || !wanted {
        return SwarmPrelaunch::Quiet;
    }
    let Some(pin) = swarm_engine_pin() else {
        return SwarmPrelaunch::Quiet;
    };
    let Some(root) = btx_core::swarm_engine::root(&pin) else {
        return SwarmPrelaunch::Quiet;
    };
    let health = btx_core::swarm_engine::health(&pin, &root);
    let btx_core::swarm_engine::Health::NeedsFetch(what) = &health else {
        return SwarmPrelaunch::Quiet;
    };
    let now = unix_now_secs();
    let spent = swarm_repair_spent(datadir, now);
    let in_use = node_running || btx_core::engine_files::process_runs_from(&root);
    let said = match swarm_not_now(signs_here, held_back, spent, in_use) {
        Some(SwarmNotNow::Spent) => {
            let last = btx_core::repair_bound::read(&swarm_repair_record(datadir));
            let msg = format!(
                "the swarm engine is damaged ({what}); it is not downloaded again by itself \
                 before {} (the last try was at {}{}). The node starts on its usual engine. \
                 Switching the swarm off and on tries now",
                last.as_ref()
                    .map(|a| btx_core::repair_bound::clock(btx_core::repair_bound::next_allowed(a)))
                    .unwrap_or_default(),
                last.as_ref()
                    .map(|a| btx_core::repair_bound::clock(a.at))
                    .unwrap_or_default(),
                last.as_ref()
                    .and_then(|a| a.failed.as_deref())
                    .map(|f| format!(" and failed: {f}"))
                    .unwrap_or_default()
            );
            eprintln!("[node-app] {msg}");
            setup_log(datadir, &msg);
            true
        }
        Some(SwarmNotNow::InUse) => {
            let msg = format!(
                "the swarm engine is damaged ({what}), and a node is running from this node \
                 folder or from the swarm engine's, so it is not replaced now"
            );
            eprintln!("[node-app] {msg}");
            setup_log(datadir, &msg);
            true
        }
        None => false,
    };
    let fetching = match swarm_refetch_wanted(
        true,
        wanted,
        signs_here,
        held_back,
        spent,
        swarm_fetch_busy(&swarm_fetch_now(state)),
        in_use,
        &health,
    ) {
        Some(what) => spawn_swarm_refetch(app, state, datadir, &what),
        None => false,
    };
    if fetching {
        SwarmPrelaunch::Fetching
    } else if said {
        SwarmPrelaunch::Said
    } else {
        SwarmPrelaunch::Quiet
    }
}

/// Start downloading the swarm engine again in the background, if no other
/// download runs. Writes the attempt down (`SWARM_REPAIR_RECORD`).
fn spawn_swarm_refetch(app: &AppHandle, state: &AppState, datadir: &Path, what: &str) -> bool {
    if !claim_swarm_repair(&state.swarm_fetch) {
        return false;
    }
    note_swarm_repair(datadir, unix_now_secs(), None);
    let msg = format!(
        "the swarm engine is damaged ({what}); downloading it again, checked against the same \
         pinned sha256 and the update key's signature. The node runs on its usual engine \
         meanwhile and restarts onto the swarm engine once the download has been checked. \
         This is tried by itself once a day"
    );
    eprintln!("[node-app] {msg}");
    setup_log(datadir, &msg);
    tauri::async_runtime::spawn(refetch_swarm_engine(app.clone(), what.to_string()));
    true
}

/// The download behind a repair (`btx_core::swarm_engine::fetch_and_install`,
/// never unverified), then the switch's own restart onto the swarm engine
/// (`apply_swarm_switch`, which does nothing when the owner has switched the
/// swarm off meanwhile). A failure is written down with its reason, so the
/// row says why and when it is tried again, after a restart of the app too;
/// the node stays on its usual engine.
async fn refetch_swarm_engine(app: AppHandle, what: String) {
    let state = app.state::<AppState>();
    let datadir = node_datadir();
    let failed = |why: String| {
        let msg =
            format!("the swarm engine was damaged ({what}) and downloading it again failed: {why}");
        eprintln!("[node-app] {msg}");
        setup_log(&datadir, &msg);
        note_swarm_repair(&datadir, unix_now_secs(), Some(&why));
        set_swarm_fetch(&state, SwarmFetch::Idle);
    };
    let Some(pin) = swarm_engine_pin() else {
        return failed("this version of the app names no swarm engine".to_string());
    };
    let Some(root) = btx_core::swarm_engine::root(&pin) else {
        return failed("this computer has no home folder to install into".to_string());
    };
    let Some(key) = update_public_key() else {
        return failed("this app has no update key to check the download with".to_string());
    };
    let slot = state.swarm_fetch.clone();
    let progress = move |ratio: f64| {
        if let Ok(mut f) = slot.lock() {
            *f = SwarmFetch::Repairing((ratio * 100.0).floor().clamp(0.0, 100.0) as u8);
        }
    };
    let signature_ok = move |file: &Path, sig: &str| -> Result<(), String> {
        update_signature_ok(&key, file, sig)
    };
    match btx_core::swarm_engine::fetch_and_install(&pin, &root, &signature_ok, &progress).await {
        Ok(()) => {
            set_swarm_fetch(&state, SwarmFetch::Idle);
            let msg = format!(
                "the swarm engine was damaged ({what}) and was downloaded again into {}; \
                 restarting the node onto it",
                root.display()
            );
            eprintln!("[node-app] {msg}");
            setup_log(&datadir, &msg);
            set_swarm_repair_note(format!(
                "The swarm engine was damaged ({what}) and was downloaded again by itself."
            ));
            apply_swarm_switch(app.clone(), true).await;
        }
        Err(why) => failed(why),
    }
}

/// What the window shows while the node starts again after a swarm engine
/// that ended badly while running.
const SWARM_ENGINE_CRASH_RESTART: &str =
    "The swarm engine stopped. Starting your node again on its usual engine…";

/// Set when the swarm engine was held back in this run of the app. The file
/// in the node folder is the record that lasts; this covers a folder that
/// could not take the file, so that one run of the app still cannot go back
/// and forth between the two engines.
static SWARM_ENGINE_HELD_THIS_RUN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// How a launch failed, when what failed was the engine itself: it was run
/// (or could not be run at all) and did not come up. The launch writes one
/// of these down at the place the failure is made
/// (`spawn_node_with_lock_retry`'s `engine_failure`); every other way a
/// start ends writes nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EngineFailure {
    /// The engine's file could not be run.
    CouldNotRun,
    /// Every attempt exited before it answered.
    ExitedBeforeAnswering,
    /// It ran through the whole wait without opening its RPC.
    NeverAnswered,
    /// The operating system could not load a file the engine needs.
    FileNotLoaded,
}

fn note_engine_failure(slot: &std::sync::Mutex<Option<EngineFailure>>, kind: EngineFailure) {
    if let Ok(mut s) = slot.lock() {
        *s = Some(kind);
    }
}

/// Write `kind` down for a launch that ended in its own sentence `made`.
/// `ended` is what the read-block recovery made of it
/// (`after_failed_launch`): when that is another sentence, the start that
/// failed was the recovery's start from a snapshot and it was rolled back,
/// which is the chain data's story and not the engine's, and nothing is
/// written.
fn engine_did_not_come_up(
    slot: &std::sync::Mutex<Option<EngineFailure>>,
    kind: EngineFailure,
    made: &str,
    ended: &str,
) {
    if made == ended {
        note_engine_failure(slot, kind);
    }
}

/// Does a failed launch send the node back to the default engine? Only when
/// the swarm engine was the one launched and the launch wrote down that the
/// engine itself did not come up. Never while the app is quitting (the start
/// that would follow must not run), and never beside a btxd the graphics
/// driver will not let go of (nothing can start beside it, on either
/// engine).
fn falls_back_from_swarm_engine(
    swarm_engine_launched: bool,
    failure: Option<EngineFailure>,
    quitting: bool,
    gpu_holds: bool,
) -> bool {
    swarm_engine_launched && failure.is_some() && !quitting && !gpu_holds
}

/// What the status refresher knows when a node goes silent.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SwarmCrash {
    /// The run is the swarm engine's: its launch marker is on exactly then.
    swarm_engine_run: bool,
    /// The engine this app spawned ended by a signal or a code other than 0.
    ended_badly: bool,
    /// This app's own node, not one it attached to.
    ours: bool,
    /// A Stop, a restart or a Quit is under way.
    stopped: bool,
    /// This run's bad end was judged at an earlier tick.
    judged: bool,
    /// How long the run lasted.
    ran_secs: u64,
    /// The last counted bad end on record, as a time.
    earlier_bad_end: Option<u64>,
    now: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SwarmCrashStep {
    /// Not a bad end of a swarm-engine run, or one already judged, or a run
    /// that lasted: the node is treated as the default engine's is.
    Nothing,
    /// The first early bad end inside the window: write it down, and
    /// otherwise as `Nothing`.
    NoteIt,
    /// The second: hold the swarm engine back and start the node again on
    /// its usual engine.
    HoldAndStartAgain,
}

fn swarm_crash_step(c: &SwarmCrash) -> SwarmCrashStep {
    use btx_core::swarm::BadEnd;
    if !(c.swarm_engine_run && c.ended_badly && c.ours) || c.stopped || c.judged {
        return SwarmCrashStep::Nothing;
    }
    match btx_core::swarm::judge_bad_end(c.ran_secs, c.earlier_bad_end, c.now) {
        BadEnd::NotCounted => SwarmCrashStep::Nothing,
        BadEnd::First => SwarmCrashStep::NoteIt,
        BadEnd::Repeat => SwarmCrashStep::HoldAndStartAgain,
    }
}

/// Write down the first early bad end of a swarm-engine run, with a line in
/// setup.log that says what a second one does.
fn note_swarm_bad_end(datadir: &Path, how: &str) {
    let kept = btx_core::swarm::note_bad_end(datadir, unix_now_secs());
    let mut msg = format!(
        "the swarm engine stopped soon after it started ({how}). One such stop is not held \
         against it; a second within a day sets it aside and the node goes back to its usual \
         engine"
    );
    if let Err(e) = kept {
        msg.push_str(&format!(". This could not be written down ({e})"));
    }
    eprintln!("[node-app] {msg}");
    setup_log(datadir, &msg);
}

/// Does this node sign blocks, for the swarm's rule? Two ways: the app's own
/// signer switch on a host that checks blocks itself, and a signing key the
/// app does not manage (`signing_key_the_app_does_not_manage`: one the
/// operator put in `btx_rw.conf`, or in faststart.conf under another option
/// name), which signs whatever the switch says. Read from the node folder
/// every time it is asked.
fn swarm_signs_in(datadir: &Path, signer_enabled: bool, applies_here: bool) -> bool {
    (signer_enabled && applies_here) || signing_key_the_app_does_not_manage(datadir)
}

/// Take the switch for one request: `false` while a download runs, which
/// refuses the request. One lock, so two requests cannot both pass; and a
/// request that will download says so here, before its task is spawned, so a
/// quick on, off, on cannot start two downloads into the same files.
fn claim_swarm_switch(slot: &std::sync::Mutex<SwarmFetch>, will_fetch: bool) -> bool {
    let Ok(mut fetch) = slot.lock() else {
        return false;
    };
    if swarm_fetch_busy(&fetch) {
        return false;
    }
    *fetch = if will_fetch {
        SwarmFetch::Fetching(0)
    } else {
        SwarmFetch::Idle
    };
    true
}

/// Does the switch restart a running node? Only when it changes the engine:
/// on with the node on its usual engine, off with the node on the swarm
/// engine (`running_on_swarm_engine` is the launch marker). Off on a node
/// that already runs its usual engine changes nothing that is running.
fn swarm_switch_needs_restart(on: bool, running_on_swarm_engine: bool) -> bool {
    on != running_on_swarm_engine
}

/// Why the swarm engine is held back in this node folder, or `None`. The
/// reason is empty when only this run's flag says so.
fn swarm_hold(datadir: &Path) -> Option<String> {
    match btx_core::swarm::engine_held_back(datadir) {
        Some(held) => Some(held.why),
        None => SWARM_ENGINE_HELD_THIS_RUN
            .load(Ordering::SeqCst)
            .then(String::new),
    }
}

/// Hold the swarm engine back after it failed, and say so in setup.log.
/// From here every start, by the owner, by the app or after a restart of the
/// app, is the default engine's, until the owner asks again
/// (`clear_swarm_hold`).
fn hold_swarm_engine_back(datadir: &Path, why: &str) {
    SWARM_ENGINE_HELD_THIS_RUN.store(true, Ordering::SeqCst);
    let kept = btx_core::swarm::hold_engine_back(datadir, env!("CARGO_PKG_VERSION"), why);
    let mut msg = format!(
        "the swarm engine failed ({why}); this node now starts on its usual engine and stays on \
         it until the swarm is switched off and on in Settings"
    );
    if let Err(e) = kept {
        msg.push_str(&format!(
            ". The record of this could not be written ({e}), so it holds until the app is closed"
        ));
    }
    eprintln!("[node-app] {msg}");
    setup_log(datadir, &msg);
}

/// The owner asks for the swarm engine again: the switch in Settings, or a
/// fresh install of the engine. Nothing else clears the hold, except a
/// start that finds the failure was not the swarm engine's
/// (`withdraw_swarm_hold`). The note of one bad end goes with it: the count
/// starts again.
fn clear_swarm_hold(datadir: &Path) {
    SWARM_ENGINE_HELD_THIS_RUN.store(false, Ordering::SeqCst);
    let _ = btx_core::swarm::clear_bad_end(datadir);
    if let Err(e) = btx_core::swarm::clear_engine_hold(datadir) {
        setup_log(
            datadir,
            &format!("the record that holds the swarm engine back could not be removed: {e}"),
        );
    }
}

/// Take back the hold this start made. The swarm engine did not come up,
/// was held back, and the default engine then did not start either: whatever
/// stops both is not the swarm engine's fault, and the owner should not have
/// to switch the swarm off and on for it. The next start tries the swarm
/// engine again, and falls back again if it must.
fn withdraw_swarm_hold(datadir: &Path, error: &str) {
    SWARM_ENGINE_HELD_THIS_RUN.store(false, Ordering::SeqCst);
    let msg = match btx_core::swarm::clear_engine_hold(datadir) {
        Ok(()) => format!(
            "the node did not start on its usual engine either ({error}), so the swarm engine \
             is not held back for this; the next start tries it again"
        ),
        Err(e) => format!("the record that holds the swarm engine back could not be removed: {e}"),
    };
    eprintln!("[node-app] {msg}");
    setup_log(datadir, &msg);
}

/// The swarm engine's folder and what is wrong in it, when an install that
/// was finished once now has files missing or cut off. `None` for a whole
/// install and for one never made.
fn swarm_engine_damage() -> Option<(PathBuf, btx_core::engine_files::Damage)> {
    let pin = swarm_engine_pin()?;
    let root = btx_core::swarm_engine::root(&pin)?;
    let damage = btx_core::swarm_engine::damage(&root)?;
    Some((root, damage))
}

/// The setup.log line for a start that found the swarm engine damaged.
fn swarm_damage_line(root: &Path, damage: &btx_core::engine_files::Damage) -> String {
    format!(
        "the swarm is switched on, and the swarm engine in {} is damaged: {} missing or the wrong \
         size. Starting on the usual engine. Switching the swarm off and on in Settings fetches \
         the swarm engine again",
        root.display(),
        btx_core::engine_files::name_some(&damage.files())
    )
}

/// The swarm engine's folder, if a finished install of this build's archive
/// is in it. An install made from another archive under the same tag is not
/// one (`btx_core::swarm_engine::installed`).
fn swarm_engine_installed() -> Option<PathBuf> {
    let pin = swarm_engine_pin()?;
    let root = btx_core::swarm_engine::root(&pin)?;
    btx_core::swarm_engine::installed(&pin, &root).then_some(root)
}

/// Why a node that signs may not switch the swarm on.
const SWARM_SIGNER_REFUSAL: &str =
    "This node signs blocks for mirrors, so the swarm stays off here for now. It will be \
     allowed once what it costs a signing node per block has been measured.";

/// What the Swarm card shows (`btx_core::swarm`). `state` is one word the
/// window turns into a sentence (`src/swarm-card.ts`); `report` is there only
/// while the swarm is reporting.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct SwarmCard {
    /// The saved switch.
    pub wanted: bool,
    pub state: &'static str,
    pub why: String,
    /// The download's progress, while `state` is `fetching`.
    pub percent: u8,
    /// The size of the engine download in MB, 0 when this build has none.
    pub download_mb: u64,
    pub report: Option<btx_core::swarm::Report>,
    /// The last repair the app made by itself in this run, as a sentence;
    /// empty when none.
    pub repair_note: String,
}

/// What the card is decided from, besides what the node says.
#[derive(Debug, Clone, PartialEq)]
struct SwarmFacts {
    linux: bool,
    wanted: bool,
    signs_here: bool,
    /// This build names a swarm engine to fetch.
    fetchable: bool,
    engine_installed: bool,
    /// An install that was finished once and is not whole now: which files,
    /// in `Damage::describe`'s words.
    engine_damaged: Option<String>,
    /// The swarm engine failed and is held back: why (may be empty).
    held_back: Option<String>,
    fetch: SwarmFetch,
    download_mb: u64,
    /// The switch's restart is due: waiting for another restart or start to
    /// finish, or under way (`apply_swarm_switch`).
    restarting: bool,
}

/// The card. `seen` is `None` while no node runs.
///
/// Order is the order of what a person can do about it: not on this platform,
/// not on a signer, a download running or failed, an engine found damaged, an
/// engine that failed and is held back, then the switch against what the node
/// says. Damaged comes before held back because it is what is on the disk
/// now, and fetching again is what answers both. The switch restarts the node by itself, but a restart
/// can be refused (another start in flight, a node this app does not own), so
/// the switch and the running node can disagree and the card says which way.
fn swarm_card(f: &SwarmFacts, seen: Option<btx_core::swarm::Seen>) -> SwarmCard {
    use btx_core::swarm::Seen;
    let none = String::new;
    let mut percent = 0;
    let (state, why, report) = if !f.linux {
        ("not_here", none(), None)
    } else if f.signs_here {
        ("signer", none(), None)
    } else if let SwarmFetch::Fetching(p) = f.fetch {
        percent = p;
        ("fetching", none(), None)
    } else if let SwarmFetch::Repairing(p) = f.fetch {
        percent = p;
        ("repairing", none(), None)
    } else if !f.wanted {
        match seen {
            // Still on the swarm engine (or between the stop and the start),
            // and the switch's restart is due.
            None
            | Some(
                Seen::HelperDown { .. }
                | Seen::Observing(_)
                | Seen::Unreadable { .. }
                | Seen::Starting
                | Seen::Unreachable { .. },
            ) if f.restarting => ("restarting", none(), None),
            Some(
                Seen::HelperDown { .. }
                | Seen::Observing(_)
                | Seen::Unreadable { .. }
                | Seen::Starting,
            ) => ("stops_next_start", none(), None),
            _ if !f.fetchable && !f.engine_installed => ("not_available", none(), None),
            _ => ("off", none(), None),
        }
    } else if let SwarmFetch::Failed(why) = &f.fetch {
        ("fetch_failed", why.clone(), None)
    } else if let (false, Some(what)) = (f.engine_installed, &f.engine_damaged) {
        ("engine_damaged", what.clone(), None)
    } else if let Some(why) = &f.held_back {
        ("engine_start_failed", why.clone(), None)
    } else if !f.engine_installed {
        ("engine_missing", none(), None)
    } else {
        match seen {
            // Not on the swarm engine yet, or between the stop and the
            // start, and the switch's restart is due: say that, never "did
            // not answer".
            None | Some(Seen::NoModelNetwork | Seen::Off | Seen::Unreachable { .. })
                if f.restarting =>
            {
                ("restarting", none(), None)
            }
            None => ("node_stopped", none(), None),
            Some(Seen::NoModelNetwork | Seen::Off) => ("starts_next_start", none(), None),
            Some(Seen::Starting) => ("starting", none(), None),
            Some(Seen::HelperDown { why }) => ("helper_down", why, None),
            Some(Seen::Observing(report)) => ("observing", none(), Some(report)),
            Some(Seen::Unreadable { why }) => ("unreadable", why, None),
            Some(Seen::Unreachable { why }) => ("unreachable", why, None),
        }
    };
    SwarmCard {
        wanted: f.wanted,
        state,
        why,
        percent,
        download_mb: f.download_mb,
        report,
        repair_note: String::new(),
    }
}

/// Whether this node signs for mirrors, as far as is known now
/// (`swarm_signs_in`). Before the first start of this run the host's role is
/// not decided yet, and a node with the signing switch on counts as a signer
/// until it is.
async fn swarm_signs_here(state: &AppState, settings: &NodeAppSettings, datadir: &Path) -> bool {
    let applies_here = *state.signer_applies_here.lock().await != Some(false);
    swarm_signs_in(datadir, settings.signer_enabled, applies_here)
}

fn swarm_fetch_now(state: &AppState) -> SwarmFetch {
    state
        .swarm_fetch
        .lock()
        .map(|f| f.clone())
        .unwrap_or_default()
}

fn set_swarm_fetch(state: &AppState, to: SwarmFetch) {
    if let Ok(mut f) = state.swarm_fetch.lock() {
        *f = to;
    }
}

/// The Swarm card. Two read-only questions to a running node
/// (`getmodelnetworkinfo`, and `listmodels` only while the swarm reports) and
/// one small file; nothing is asked of a node that is not running, and
/// nothing at all where the swarm is not offered.
#[tauri::command]
pub async fn swarm_status(state: State<'_, AppState>) -> Result<SwarmCard, String> {
    let datadir = node_datadir();
    let settings = NodeAppSettings::load(&datadir);
    let pin = swarm_engine_pin();
    let mut facts = SwarmFacts {
        linux: cfg!(target_os = "linux"),
        wanted: settings.swarm_enabled,
        signs_here: swarm_signs_here(&state, &settings, &datadir).await,
        fetchable: pin.is_some(),
        engine_installed: swarm_engine_installed().is_some(),
        engine_damaged: swarm_engine_damage().map(|(_, damage)| damage.describe()),
        held_back: swarm_hold(&datadir),
        fetch: swarm_fetch_now(&state),
        download_mb: pin
            .map(|p| p.archive_bytes.div_ceil(1024 * 1024))
            .unwrap_or(0),
        restarting: SWARM_RESTARTS_DUE.load(Ordering::SeqCst) > 0,
    };
    // A repair download that failed, in this run of the app or an earlier
    // one: the record in the node folder says why, and when it is tried again.
    if facts.wanted && !facts.engine_installed && facts.fetch == SwarmFetch::Idle {
        if let Some(why) = swarm_repair_failed_note(&datadir, unix_now_secs()) {
            facts.fetch = SwarmFetch::Failed(why);
        }
    }
    let ask = facts.linux && !facts.signs_here && (facts.wanted || facts.engine_installed);
    // A clone, so the shared handle is not held across the round-trip.
    let rpc = if ask {
        state.rpc.lock().await.clone()
    } else {
        None
    };
    let seen = match rpc {
        Some(rpc) => {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            // The launch marker decides whether the running engine is asked
            // at all: the default engine has no model network.
            Some(btx_core::swarm::read_running(&rpc, &datadir, now_ms).await)
        }
        None => None,
    };
    let mut card = swarm_card(&facts, seen);
    card.repair_note = swarm_repair_note();
    Ok(card)
}

/// Why the switch may not be turned on here, or `None`.
fn swarm_on_refusal(linux: bool, signs_here: bool, fetchable_or_installed: bool) -> Option<String> {
    if !linux {
        Some("The swarm runs on Linux only for now.".to_string())
    } else if signs_here {
        Some(SWARM_SIGNER_REFUSAL.to_string())
    } else if !fetchable_or_installed {
        Some("This version of the app has no swarm engine to fetch yet.".to_string())
    } else {
        None
    }
}

/// Settings: the swarm (`swarm_enabled`). The ONE place the setting is turned
/// on.
///
/// On: refused on anything but Linux, on a node that signs, and in a build
/// with no swarm engine to fetch. Otherwise the choice is saved and the rest
/// runs in the background (`apply_swarm_switch`): fetch and check the swarm
/// engine if it is not installed (a damaged install is not one, so it is
/// fetched again and replaced), then restart the node on it. Either way the
/// switch clears a hold on a swarm engine that failed. Off: saved,
/// and the node restarts on its usual engine. The node keeps running on the
/// engine it has until a restart succeeds.
#[tauri::command]
pub async fn set_swarm(
    app: AppHandle,
    state: State<'_, AppState>,
    on: bool,
) -> Result<String, String> {
    let datadir = node_datadir();
    let settings = NodeAppSettings::load(&datadir);
    let installed = swarm_engine_installed().is_some();
    if on {
        if let Some(refusal) = swarm_on_refusal(
            cfg!(target_os = "linux"),
            swarm_signs_here(&state, &settings, &datadir).await,
            swarm_engine_pin().is_some() || installed,
        ) {
            return Err(refusal);
        }
    }
    // Claimed here, before the task below is spawned: a second request while
    // a download runs is refused, and a request that will download is the
    // download from this line on.
    if !claim_swarm_switch(&state.swarm_fetch, on && !installed) {
        return Err(
            "The swarm engine is downloading. Change the switch when it has finished.".to_string(),
        );
    }
    NodeAppSettings::update(&datadir, |s| s.swarm_enabled = on);
    // The owner's own switch is the one thing that lets a swarm engine that
    // failed be tried again. Off clears the hold too, so "off and on" is the
    // whole of what the card asks for. It gives the app a repair to make
    // again, and the note of the last one goes.
    clear_swarm_hold(&datadir);
    btx_core::repair_bound::clear(&swarm_repair_record(&datadir));
    set_swarm_repair_note(String::new());
    let message = swarm_switch_message(
        on,
        installed,
        swarm_engine_pin()
            .map(|p| p.archive_bytes.div_ceil(1024 * 1024))
            .unwrap_or(0),
        state.rpc.lock().await.is_some() && btx_core::swarm::wanted(&datadir),
    );
    tauri::async_runtime::spawn(apply_swarm_switch(app, on));
    Ok(message)
}

/// What the person reads the moment they flip the switch.
fn swarm_switch_message(
    on: bool,
    installed: bool,
    download_mb: u64,
    running_on_swarm_engine: bool,
) -> String {
    if !on {
        return if running_on_swarm_engine {
            "Off. Your node restarts on its usual engine. Nothing the swarm wrote is deleted."
        } else {
            "Off. Your node is on its usual engine already, so nothing restarts. Nothing the \
             swarm wrote is deleted."
        }
        .to_string();
    }
    let what = "It only observes: your node serves no models, downloads none and earns nothing \
                yet. It listens on port 29447 and looks for peers on your local network.";
    if installed {
        format!("On. Your node restarts on the swarm engine. {what}")
    } else {
        format!(
            "On. Downloading the swarm engine, about {download_mb} MB. Your node keeps running \
             and restarts on it once the download has been checked. {what}"
        )
    }
}

/// The work behind the switch, after the choice is saved.
///
/// A failed or unverified download leaves the node as it is, on the default
/// engine, and the card says why. The node is restarted only when one is
/// running under this app on the other engine than the switch asks for
/// (`swarm_switch_needs_restart`), and a restart that is refused (a start in flight,
/// a node this app does not own) is left for the next start: the launch
/// decides the engine from the setting every time.
async fn apply_swarm_switch(app: AppHandle, on: bool) {
    use tauri::Manager;
    let state = app.state::<AppState>();
    let datadir = node_datadir();
    if on && swarm_engine_installed().is_none() {
        let Some(pin) = swarm_engine_pin() else {
            set_swarm_fetch(&state, SwarmFetch::Idle);
            return;
        };
        let Some(root) = btx_core::swarm_engine::root(&pin) else {
            set_swarm_fetch(
                &state,
                SwarmFetch::Failed("This computer has no home folder to install into.".into()),
            );
            return;
        };
        let Some(key) = update_public_key() else {
            set_swarm_fetch(
                &state,
                SwarmFetch::Failed("This app has no update key to check the download with.".into()),
            );
            return;
        };
        set_swarm_fetch(&state, SwarmFetch::Fetching(0));
        let slot = state.swarm_fetch.clone();
        let progress = move |ratio: f64| {
            if let Ok(mut f) = slot.lock() {
                *f = SwarmFetch::Fetching((ratio * 100.0).floor().clamp(0.0, 100.0) as u8);
            }
        };
        let signature_ok = move |file: &Path, sig: &str| -> Result<(), String> {
            update_signature_ok(&key, file, sig)
        };
        let result =
            btx_core::swarm_engine::fetch_and_install(&pin, &root, &signature_ok, &progress).await;
        match result {
            Ok(()) => {
                set_swarm_fetch(&state, SwarmFetch::Idle);
                // A fresh, checked install is a new engine to try.
                clear_swarm_hold(&datadir);
                setup_log(
                    &datadir,
                    &format!("the swarm engine is installed in {}", root.display()),
                );
            }
            Err(why) => {
                setup_log(
                    &datadir,
                    &format!("the swarm engine was not installed: {why}"),
                );
                set_swarm_fetch(&state, SwarmFetch::Failed(why));
                return;
            }
        }
    }
    // The switch claimed the download before this task began
    // (`claim_swarm_switch`). With nothing to download after all, the claim
    // ends here; a failed download has already said so.
    if matches!(swarm_fetch_now(&state), SwarmFetch::Fetching(_)) {
        set_swarm_fetch(&state, SwarmFetch::Idle);
    }
    // From here to the end the card says "restarting".
    struct Due;
    impl Drop for Due {
        fn drop(&mut self) {
            SWARM_RESTARTS_DUE.fetch_sub(1, Ordering::SeqCst);
        }
    }
    SWARM_RESTARTS_DUE.fetch_add(1, Ordering::SeqCst);
    let _due = Due;
    let not_restarted = |why: &str| {
        let msg = format!(
            "the swarm is switched {} and the node was not restarted ({why}); it applies at the \
             next node start",
            if on { "on" } else { "off" }
        );
        eprintln!("[node-app] {msg}");
        setup_log(&datadir, &msg);
    };
    let began = std::time::Instant::now();
    let mut waited = false;
    // An owner's Stop from here on ends this restart: the node stays stopped,
    // and the next start follows the setting (#242). Read after the download
    // and install, not when the switch was flipped: a Stop and Start pressed
    // during the download left the node on the usual engine with the switch
    // on (#247). `switch_owner_mark` keeps that true while the restart waits.
    let mut owner_mark = owner_stop_mark(&state);
    loop {
        let busy = crate::tools::restart_in_progress()
            || state.start_in_flight.load(Ordering::SeqCst)
            || stop_under_way(&state);
        let rpc_armed = state.rpc.lock().await.is_some();
        owner_mark = switch_owner_mark(&state, owner_mark, busy, rpc_armed);
        let step = swarm_restart_step(
            on,
            NodeAppSettings::load(&datadir).swarm_enabled,
            state.quitting.load(Ordering::SeqCst),
            busy,
            rpc_armed,
            btx_core::swarm::wanted(&datadir),
            swarm_hold(&datadir).is_some(),
            owner_stopped_since(&state, owner_mark),
        );
        match step {
            SwarmRestartStep::Done => return,
            SwarmRestartStep::Wait if began.elapsed() >= SWARM_RESTART_WAIT => {
                not_restarted("another restart or start was still under way");
                return;
            }
            SwarmRestartStep::Wait => {
                if !waited {
                    waited = true;
                    let msg = format!(
                        "the swarm is switched {}; the node restarts onto the {} engine once the \
                         restart or start under way has finished",
                        if on { "on" } else { "off" },
                        if on { "swarm" } else { "usual" }
                    );
                    eprintln!("[node-app] {msg}");
                    setup_log(&datadir, &msg);
                }
                tokio::time::sleep(SWARM_RESTART_POLL).await;
            }
            SwarmRestartStep::Restart => {
                setup_log(
                    &datadir,
                    &format!(
                        "the swarm is switched {}: restarting the node onto the {} engine",
                        if on { "on" } else { "off" },
                        if on { "swarm" } else { "usual" }
                    ),
                );
                match crate::tools::restart_node_for_setting(&app, &state, owner_mark).await {
                    Ok(()) => return,
                    Err(why) if crate::tools::refused_for_now(&why) => {
                        tokio::time::sleep(SWARM_RESTART_POLL).await;
                    }
                    Err(why) => {
                        not_restarted(&why);
                        return;
                    }
                }
            }
        }
    }
}

/// The owner-stop mark the swarm switch's restart decides on. An owner's
/// Stop since `mark` ends the restart, unless the owner has started the node
/// again since: then the node runs on whatever engine that start chose, and
/// the switch still has its restart to make, so the mark moves to now (#247).
/// A stop or start still under way (`busy`) keeps the mark; the next look
/// decides.
fn switch_owner_mark(state: &AppState, mark: u64, busy: bool, rpc_armed: bool) -> u64 {
    // `busy` was read before RPC, across an await: a Stop counted since is
    // under way now, and must not be taken for a Start (review of #248).
    if owner_stopped_since(state, mark) && !busy && !stop_under_way(state) && rpc_armed {
        owner_stop_mark(state)
    } else {
        mark
    }
}

/// How many switch requests have a restart due (`apply_swarm_switch`). A
/// count, not a flag: an off that overtakes an on ends the on's wait while
/// its own goes on.
static SWARM_RESTARTS_DUE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// How long the switch waits for another restart or start (the restart that
/// ends a header bootstrap, a first snapshot load, Fast-forward) before it
/// leaves the change of engine to the next start.
const SWARM_RESTART_WAIT: std::time::Duration = std::time::Duration::from_secs(2 * 3600);

const SWARM_RESTART_POLL: std::time::Duration = std::time::Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SwarmRestartStep {
    Done,
    Wait,
    Restart,
}

/// What the switch's restart does next, asked again every few seconds.
///
/// Done: the owner changed the switch since (that request makes its own
/// restart), the app is quitting, no node runs under this app and none is
/// starting (the next start follows the setting), or the running node is on
/// the engine the switch asks for already (`swarm_switch_needs_restart`; a
/// start made by someone else launched it, since every launch decides the
/// engine from the setting). Wait: another restart or start is under way.
/// Its stop would end the node this restart starts, or the other way round;
/// on 2026-11-26 the swarm switch's restart sat behind the header
/// bootstrap's and then had its start refused "already starting".
#[allow(clippy::too_many_arguments)]
fn swarm_restart_step(
    on: bool,
    setting_now: bool,
    quitting: bool,
    busy: bool,
    rpc_armed: bool,
    running_on_swarm_engine: bool,
    held_back: bool,
    owner_stopped: bool,
) -> SwarmRestartStep {
    // A swarm engine held back since the switch was flipped (the switch
    // clears the hold) failed in a start made meanwhile, which fell back to
    // the usual engine: a restart now would launch that engine again. A
    // node the owner stopped stays stopped; the next start follows the
    // setting (#242).
    if setting_now != on || quitting || (on && held_back) || owner_stopped {
        SwarmRestartStep::Done
    } else if busy {
        SwarmRestartStep::Wait
    } else if !rpc_armed || !swarm_switch_needs_restart(on, running_on_swarm_engine) {
        SwarmRestartStep::Done
    } else {
        SwarmRestartStep::Restart
    }
}

/// Whether the SwapNet switch may be turned on in a Windows build. The one
/// hook that greys it out there: set it to `false` and the switch is shown
/// greyed out with [`SWAPNET_WINDOWS_REFUSAL`], every launch keeps SwapNet
/// off, and nothing else changes. ENABLED: upstream ships SwapNet for Windows
/// (at 6a971bc6 its vault key there is a plain `vault.key` under a DACL for
/// the user and SYSTEM; the DPAPI writer is not called).
pub const SWAPNET_SWITCH_ON_WINDOWS: bool = true;

/// Whether this build lets the SwapNet switch be on, on this OS.
fn swapnet_switch_allowed_here() -> bool {
    swapnet_switch_allowed(cfg!(windows), SWAPNET_SWITCH_ON_WINDOWS)
}

fn swapnet_switch_allowed(windows: bool, allowed_on_windows: bool) -> bool {
    !windows || allowed_on_windows
}

pub const SWAPNET_WINDOWS_REFUSAL: &str =
    "SwapNet is not offered in this version of the app for Windows yet.";

/// The same gate as the swarm (`swarm_signs_in`): a node that signs blocks
/// for mirrors runs nothing beside its signing that has not been measured.
pub const SWAPNET_SIGNER_REFUSAL: &str =
    "This node signs blocks for mirrors, so SwapNet stays off here. A signing node runs \
     nothing beside its signing that has not been measured for what it costs per block.";

/// Why SwapNet stays off while the Wallet is switched off.
pub const SWAPNET_WALLET_OFF: &str = "SwapNet stays off while the Wallet is switched off in \
                                      Settings: SwapNet works with this app's wallet.";

/// Why SwapNet stays off although it is switched on, allowed here, the node
/// does not sign and nothing holds it back: the app's Wallet is switched off
/// (SwapNet works with this app's wallet, and the app keeps that wallet
/// loaded for it), or a conf the engine reads sets a SwapNet option this app
/// does not manage (`btx_core::swapnet::UNMANAGED_OPTIONS`: owner rights for
/// another RPC user, a mode, the directory switch, private services).
fn swapnet_kept_off(datadir: &Path, wallet_enabled: bool) -> Option<String> {
    if !wallet_enabled {
        return Some(SWAPNET_WALLET_OFF.to_string());
    }
    btx_core::swapnet::unmanaged_conf_option(datadir).map(|(conf, line)| {
        format!(
            "SwapNet stays off: {} has the line \"{line}\", a SwapNet setting this app does \
             not manage. Remove that line, then restart the node.",
            conf.display()
        )
    })
}

/// The card's first sentence, said before the switch and while it is on.
pub const SWAPNET_MANDATE: &str = "Nothing spends without your mandate. SwapNet locks wallet \
                                   coins only when it funds a swap you approved.";

/// What a launch does about SwapNet, and the line setup.log gets for it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SwapnetLaunch {
    wanted: Option<btx_core::swapnet::Wanted>,
    log: Option<String>,
}

/// SwapNet at this launch, from the owner's switch: on only when it is
/// switched on in Settings, this build allows it on this OS, the node does
/// not sign (`swarm_signs_in`) and SwapNet is not held back after a failed
/// start. Bound to the app's own wallet when it has one. The mode is decided
/// here, at each start, from the last `pq_signing` this app read from the
/// node (`btx_core::swapnet::mode_for`): a switch-off height that comes into
/// reach while the node runs takes effect at its next start.
fn swapnet_launch_choice(
    datadir: &Path,
    enabled: bool,
    allowed_here: bool,
    signs: bool,
    wallet_enabled: bool,
    wallet: Option<&str>,
) -> SwapnetLaunch {
    let off = |log: Option<String>| SwapnetLaunch { wanted: None, log };
    if !enabled {
        return off(None);
    }
    if !allowed_here {
        return off(Some(
            "SwapNet is switched on, but this version of the app keeps it off on Windows; \
             starting without it"
                .to_string(),
        ));
    }
    if signs {
        return off(Some(
            "SwapNet is switched on, but this node signs blocks for mirrors, so it starts \
             without SwapNet"
                .to_string(),
        ));
    }
    if let Some(why) = btx_core::swapnet::held_back(datadir) {
        return off(Some(format!(
            "SwapNet is held back after it could not start ({why}); starting without it. \
             Switching SwapNet off and on in Settings tries it again"
        )));
    }
    if let Some(why) = swapnet_kept_off(datadir, wallet_enabled) {
        return off(Some(format!(
            "SwapNet is switched on, but it stays off: {why}"
        )));
    }
    let pq = btx_core::swapnet::last_pq_signing(datadir);
    let mode = btx_core::swapnet::mode_for(pq.as_ref());
    let log = match (mode, pq) {
        (btx_core::swapnet::Mode::Recovery, Some(pq)) => Some(swapnet_recovery_sentence(&pq)),
        _ => None,
    };
    SwapnetLaunch {
        wanted: Some(btx_core::swapnet::Wanted {
            mode,
            wallet: wallet
                .filter(|n| btx_core::swapnet::valid_wallet_name(n))
                .map(str::to_string),
        }),
        log,
    }
}

/// Why SwapNet runs in recovery mode, for setup.log and the card.
fn swapnet_recovery_sentence(pq: &btx_core::swapnet::PqSigning) -> String {
    format!(
        "SwapNet starts in recovery mode: this chain stops accepting ML-DSA signatures at height \
         {}, and a swap opened now could still be open by then (tip {}, up to {} blocks of \
         lock, {} blocks of relay window). Swaps already open are kept and finished; no new \
         swap starts.",
        pq.mldsa_disable_height.unwrap_or_default(),
        pq.tip,
        btx_core::swapnet::MAX_BTX_LOCK_BLOCKS,
        pq.mldsa_relay_window_blocks,
    )
}

/// The SwapNet card in Settings.
#[derive(Debug, Clone, Serialize)]
pub struct SwapnetCard {
    /// The saved switch.
    pub wanted: bool,
    /// not_here | signer | off | start_failed | kept_off | starts_next_start |
    /// stops_next_start | restarting | node_stopped | running | not_running |
    /// unreachable
    pub state: &'static str,
    pub why: String,
    /// The mode the next start asks for: default (SwapNet's own choice) or
    /// recovery.
    pub next_mode: &'static str,
    /// Why the next start asks for recovery; empty otherwise.
    pub recovery_reason: String,
    /// What the running node says, while SwapNet runs.
    pub report: Option<btx_core::swapnet::Report>,
    /// The pairs shown (BTX/BTC, BTX/LTC). Display only.
    pub pairs: Vec<&'static str>,
    /// Where SwapNet keeps its journal and vault keys.
    pub folder: String,
    /// Which of its files are there now.
    pub files: Vec<String>,
    /// Windows: the vault key is a plain file under a DACL for the user and
    /// SYSTEM, so a copy of it works anywhere (no DPAPI at 6a971bc6).
    pub windows: bool,
}

#[derive(Debug, Clone)]
struct SwapnetFacts {
    wanted: bool,
    allowed_here: bool,
    signs_here: bool,
    held_back: Option<String>,
    /// Why SwapNet stays off although switched on (`swapnet_kept_off`).
    kept_off: Option<String>,
    restarting: bool,
    node_running: bool,
    /// The running node was launched with SwapNet on (its launch marker).
    running_with_swapnet: bool,
    next_mode: btx_core::swapnet::Mode,
    recovery_reason: String,
    folder: String,
    files: Vec<String>,
    windows: bool,
}

fn swapnet_card(f: &SwapnetFacts, seen: Option<btx_core::swapnet::Seen>) -> SwapnetCard {
    use btx_core::swapnet::Seen;
    let (state, why, report): (&'static str, String, Option<btx_core::swapnet::Report>) =
        if !f.allowed_here {
            ("not_here", SWAPNET_WINDOWS_REFUSAL.to_string(), None)
        } else if f.signs_here {
            ("signer", SWAPNET_SIGNER_REFUSAL.to_string(), None)
        } else if f.restarting {
            ("restarting", String::new(), None)
        } else if !f.wanted {
            if f.node_running && f.running_with_swapnet {
                ("stops_next_start", String::new(), None)
            } else {
                ("off", String::new(), None)
            }
        } else if let Some(why) = &f.held_back {
            ("start_failed", why.clone(), None)
        } else if let Some(why) = &f.kept_off {
            // The Wallet switched off, or a conf line added, while the node
            // runs: the node was launched with SwapNet and still runs it
            // until its next start. Say that, with the reason, rather than
            // "stays off" over a SwapNet that is running.
            if f.node_running && f.running_with_swapnet {
                ("stops_next_start", why.clone(), None)
            } else {
                ("kept_off", why.clone(), None)
            }
        } else if !f.node_running {
            ("node_stopped", String::new(), None)
        } else if !f.running_with_swapnet {
            ("starts_next_start", String::new(), None)
        } else {
            match seen {
                Some(Seen::Running(r)) => ("running", String::new(), Some(r)),
                Some(Seen::Off) => ("not_running", String::new(), None),
                Some(Seen::Unreachable { why }) => ("unreachable", why, None),
                None => ("unreachable", String::new(), None),
            }
        };
    SwapnetCard {
        wanted: f.wanted,
        state,
        why,
        next_mode: f.next_mode.as_str(),
        recovery_reason: f.recovery_reason.clone(),
        report,
        pairs: btx_core::swapnet::PAIRS_SHOWN.to_vec(),
        folder: f.folder.clone(),
        files: f.files.clone(),
        windows: f.windows,
    }
}

/// The SwapNet card: the switch, the mode, and what the running node says
/// (`getswapnetworkinfo`, one read-only call, asked only while SwapNet runs;
/// an engine without it is tolerated).
#[tauri::command]
pub async fn swapnet_status(state: State<'_, AppState>) -> Result<SwapnetCard, String> {
    let datadir = node_datadir();
    let settings = NodeAppSettings::load(&datadir);
    let pq = btx_core::swapnet::last_pq_signing(&datadir);
    let next_mode = btx_core::swapnet::mode_for(pq.as_ref());
    let rpc = state.rpc.lock().await.clone();
    let running_with_swapnet = btx_core::swapnet::wanted(&datadir).is_some();
    let facts = SwapnetFacts {
        wanted: settings.swapnet_enabled,
        allowed_here: swapnet_switch_allowed_here(),
        signs_here: swarm_signs_here(&state, &settings, &datadir).await,
        held_back: btx_core::swapnet::held_back(&datadir),
        kept_off: swapnet_kept_off(&datadir, settings.wallet_enabled),
        restarting: SWAPNET_RESTARTS_DUE.load(Ordering::SeqCst) > 0,
        node_running: rpc.is_some(),
        running_with_swapnet,
        next_mode,
        recovery_reason: match (next_mode, &pq) {
            (btx_core::swapnet::Mode::Recovery, Some(pq)) => swapnet_recovery_sentence(pq),
            _ => String::new(),
        },
        // The network datadir: this app runs mainnet, where btxd's
        // `GetDataDirNet()` is the node folder itself.
        folder: datadir.join("swapnet").display().to_string(),
        files: btx_core::swapnet::state_present(&datadir)
            .iter()
            .map(|p| p.display().to_string())
            .collect(),
        windows: cfg!(windows),
    };
    let seen = match rpc {
        Some(rpc) if facts.wanted && running_with_swapnet => {
            Some(btx_core::swapnet::read_running(&rpc).await)
        }
        _ => None,
    };
    Ok(swapnet_card(&facts, seen))
}

/// Settings: SwapNet (`swapnet_enabled`). The ONE place the setting is turned
/// on. Refused on a node that signs and where this build keeps it off;
/// otherwise saved, any hold after a failed start is cleared (switching off
/// and on is how the owner tries again), and the node is restarted in the
/// background so the change takes effect. Off is never refused. Nothing
/// SwapNet wrote is deleted either way.
#[tauri::command]
pub async fn set_swapnet(
    app: AppHandle,
    state: State<'_, AppState>,
    on: bool,
) -> Result<String, String> {
    let datadir = node_datadir();
    let settings = NodeAppSettings::load(&datadir);
    if on {
        if !swapnet_switch_allowed_here() {
            return Err(SWAPNET_WINDOWS_REFUSAL.to_string());
        }
        if swarm_signs_here(&state, &settings, &datadir).await {
            return Err(SWAPNET_SIGNER_REFUSAL.to_string());
        }
        if let Some(why) = swapnet_kept_off(&datadir, settings.wallet_enabled) {
            return Err(why);
        }
    }
    NodeAppSettings::update(&datadir, |s| s.swapnet_enabled = on);
    if let Err(e) = btx_core::swapnet::clear_hold(&datadir) {
        setup_log(
            &datadir,
            &format!("SwapNet's hold after a failed start could not be cleared: {e}"),
        );
    }
    let running = state.rpc.lock().await.is_some();
    let running_with = btx_core::swapnet::wanted(&datadir).is_some();
    let message = swapnet_switch_message(on, running, running_with);
    tauri::async_runtime::spawn(apply_swapnet_switch(app, on));
    Ok(message)
}

/// What the person reads the moment they flip the switch.
fn swapnet_switch_message(on: bool, node_running: bool, running_with_swapnet: bool) -> String {
    if on {
        if node_running {
            format!("On. Your node restarts with SwapNet. {SWAPNET_MANDATE}")
        } else {
            format!("On. SwapNet starts with your node. {SWAPNET_MANDATE}")
        }
    } else if node_running && running_with_swapnet {
        "Off. Your node restarts without SwapNet. Nothing SwapNet wrote is deleted.".to_string()
    } else {
        "Off. Nothing SwapNet wrote is deleted.".to_string()
    }
}

/// How many SwapNet switch restarts are under way (the card says
/// "restarting" while one is).
static SWAPNET_RESTARTS_DUE: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// The restart behind the switch, after the choice is saved. The same rule
/// as the swarm's (`swarm_restart_step`): wait for a restart or start under
/// way, leave a node the owner stopped stopped, restart only a node running
/// under this app with SwapNet the other way round from the switch. A
/// refused restart is left for the next start, which reads the setting.
async fn apply_swapnet_switch(app: AppHandle, on: bool) {
    use tauri::Manager;
    let state = app.state::<AppState>();
    let datadir = node_datadir();
    struct Due;
    impl Drop for Due {
        fn drop(&mut self) {
            SWAPNET_RESTARTS_DUE.fetch_sub(1, Ordering::SeqCst);
        }
    }
    SWAPNET_RESTARTS_DUE.fetch_add(1, Ordering::SeqCst);
    let _due = Due;
    let word = if on { "on" } else { "off" };
    let not_restarted = |why: &str| {
        let msg = format!(
            "SwapNet is switched {word} and the node was not restarted ({why}); it applies at \
             the next node start"
        );
        eprintln!("[node-app] {msg}");
        setup_log(&datadir, &msg);
    };
    let began = std::time::Instant::now();
    let mut owner_mark = owner_stop_mark(&state);
    loop {
        let busy = crate::tools::restart_in_progress()
            || state.start_in_flight.load(Ordering::SeqCst)
            || stop_under_way(&state);
        let rpc_armed = state.rpc.lock().await.is_some();
        owner_mark = switch_owner_mark(&state, owner_mark, busy, rpc_armed);
        let step = swarm_restart_step(
            on,
            NodeAppSettings::load(&datadir).swapnet_enabled,
            state.quitting.load(Ordering::SeqCst),
            busy,
            rpc_armed,
            btx_core::swapnet::wanted(&datadir).is_some(),
            btx_core::swapnet::held_back(&datadir).is_some()
                || swapnet_kept_off(&datadir, NodeAppSettings::load(&datadir).wallet_enabled)
                    .is_some(),
            owner_stopped_since(&state, owner_mark),
        );
        match step {
            SwarmRestartStep::Done => return,
            SwarmRestartStep::Wait if began.elapsed() >= SWARM_RESTART_WAIT => {
                not_restarted("another restart or start was still under way");
                return;
            }
            SwarmRestartStep::Wait => tokio::time::sleep(SWARM_RESTART_POLL).await,
            SwarmRestartStep::Restart => {
                setup_log(
                    &datadir,
                    &format!("SwapNet is switched {word}: restarting the node"),
                );
                match crate::tools::restart_node_for_setting(&app, &state, owner_mark).await {
                    Ok(()) => return,
                    Err(why) if crate::tools::refused_for_now(&why) => {
                        tokio::time::sleep(SWARM_RESTART_POLL).await;
                    }
                    Err(why) => {
                        not_restarted(&why);
                        return;
                    }
                }
            }
        }
    }
}

/// Settings: be counted in the network's stats (`stats_share_enabled`).
///
/// Turning it off stops these check-ins at the next cycle. What was already
/// added to the totals stays there, and the node's row ages out of the
/// directory within a day; the message says so rather than implying a recall.
#[tauri::command]
pub async fn set_stats_share(state: State<'_, AppState>, on: bool) -> Result<String, String> {
    NodeAppSettings::update(&node_datadir(), |s| s.stats_share_enabled = on);
    if on {
        return Ok(
            "Your node will report its numbers when it next checks in, within fifteen minutes. \
             The first report sets a starting point; what it uploads from then on is counted."
                .to_string(),
        );
    }
    *state.stats_share.lock().await = None;
    Ok(
        "Your node will stop reporting its numbers. What it already reported stays in the \
         totals, and its entry leaves the directory within a day."
            .to_string(),
    )
}

/// Which conf the engine-upgrade path writes: the selected profile's when the
/// disk can take it, otherwise the posture the datadir already has. `None`
/// means there is no safe conf and the engine must not be re-provisioned this
/// start. Pure, so the four corners are tested rather than trusted.
///
/// Selecting keeper is always honoured: pruning frees disk, it never needs
/// any. The only refused change is un-pruning a pruned datadir without the
/// room to hold the chain; and if the engine being installed cannot keep a
/// datadir pruned at all (the keeper gate says no), there is no conf that is
/// both safe and affordable, so nothing is written.
pub fn upgrade_conf_choice(
    selected: &'static str,
    was_pruned: Option<bool>,
    disk_ok: bool,
) -> Option<&'static str> {
    let selected_pruned = selected != btx_core::installer::NODE_FASTSTART_CONF;
    if disk_ok || selected_pruned {
        return Some(selected);
    }
    match was_pruned {
        Some(true) => {
            let keep = btx_core::installer::conf_for_profile("keeper", NODE_RELEASE_TAG);
            if keep == btx_core::installer::NODE_FASTSTART_CONF {
                None
            } else {
                Some(keep)
            }
        }
        Some(false) => Some(btx_core::installer::NODE_FASTSTART_CONF),
        None => None,
    }
}

/// The nickname a persisted setting is allowed to put in the conf, or `None`
/// to leave the key untouched. Pure: this is the whole reason a settings value
/// cannot reach `faststart.conf` without passing the same validator the
/// Settings box uses, on the path that runs unattended on every start.
pub fn conf_nickname(setting: &str) -> Option<String> {
    match btx_core::nickname::validate_nickname(setting) {
        Ok(Some(n)) => Some(n),
        _ => None,
    }
}

/// Set (or clear) the public nickname other nodes see.
///
/// Writes `uacomment` into the conf and persists the choice. It applies at the
/// next node start, like every other conf-level setting: btxd builds its user
/// agent once at init and there is no RPC to change it live.
///
/// Returns the CLEANED value so the settings box can show what was actually
/// stored: outer whitespace trimmed, inner runs collapsed. An invalid nickname
/// is refused with a sentence the UI can print verbatim, and nothing is written,
/// which matters more than usual here, because btxd fails to start on a
/// comment it rejects, so a bad value would turn a cosmetic setting into a node
/// that will not come back up.
#[tauri::command]
pub async fn set_node_nickname(name: String) -> Result<String, String> {
    let cleaned = btx_core::nickname::validate_nickname(&name)
        .map_err(|e| e.message())?
        .unwrap_or_default();

    let datadir = node_datadir();
    NodeAppSettings::update(&datadir, |s| s.node_nickname = cleaned.clone());

    let conf = datadir.join("faststart").join("faststart.conf");
    if conf.exists() {
        // An empty nickname REMOVES the key rather than writing `uacomment=`,
        // which btxd would read as an empty comment and render as `()`.
        btx_core::setup::set_conf_kv(
            &conf,
            "uacomment",
            if cleaned.is_empty() {
                None
            } else {
                Some(cleaned.as_str())
            },
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(cleaned)
}

/// Turn the local service report on or off.
///
/// It writes `service-report.json` into the datadir every ~5 minutes and does
/// NOTHING else: no network call, no upload, no identifier. It is the opt-in
/// seed for a keepers dashboard that would READ it, and "Nothing phones home"
/// stays true with this switched on.
///
/// ⚠ Why this exists at all. `service_report_enabled` has been read on every
/// refresher tick since it was added and written by nothing, so the report
/// could not be turned on: the branch ran, looked complete, and was
/// unreachable. That is worse than either shipping the feature or deleting it,
/// because it reads as done. This is the "expose it" half of that choice.
#[tauri::command]
pub async fn set_service_report(on: bool) -> Result<(), String> {
    NodeAppSettings::update(&node_datadir(), |s| s.service_report_enabled = on);
    Ok(())
}

/// Mark the one-time welcome panel as seen. Idempotent, and there is no way
/// back: the panel is a greeting, not a setting.
#[tauri::command]
pub async fn mark_welcome_shown() -> Result<(), String> {
    NodeAppSettings::update(&node_datadir(), |s| s.welcome_shown = true);
    Ok(())
}

/// Write down how a self-update check ended: one line in
/// `<datadir>/update-check.log` and the last outcome in the settings file,
/// which `get_node_status` carries so the pane's "Last check" line can show it
/// without waiting for the next check. See `update_log` for the eight silent
/// hours behind this.
///
/// `outcome` must be one of `update_log::UPDATE_CHECK_OUTCOMES`; anything else
/// is refused and nothing is written. The front end calls this fire-and-forget
/// at every exit of its `updateCheck()` (the launch check and the button), so
/// an `Err` here reaches the console and never the update flow. The six-hourly
/// recheck runs in `update_timer` and records without this command.
#[tauri::command]
pub async fn record_update_check(outcome: String, detail: String) -> Result<(), String> {
    // The webview's check reports "no update" when update_binding refused the
    // offer, because to the plugin a refusal IS no update. Record the refusal
    // instead, with the check's own "manual:"/"automatic:" label, so the pane
    // and the log say an update was refused and why.
    let (outcome, detail) =
        match refused_record(&outcome, &detail, crate::update_binding::take_refusal()) {
            Some(refused) => refused,
            None => (outcome, detail),
        };
    crate::update_log::record(
        &node_datadir(),
        crate::update_log::now_secs(),
        &outcome,
        &detail,
    )
}

/// Remember a version whose verified download then failed to install, so the
/// automatic checks do not download it again (`update_binding::decide_here`).
/// The front end calls this only after `download()` resolved and `install()`
/// failed; the six-hourly timer calls `update_binding::remember_failed_install`
/// itself. Anything that is not a version is refused unwritten.
#[tauri::command]
pub async fn remember_failed_update(version: String) -> Result<(), String> {
    crate::update_binding::remember_failed_install(&node_datadir(), &version)
}

/// Forget that version before a "Check now", so a press always tries.
#[tauri::command]
pub async fn forget_failed_update() -> Result<(), String> {
    crate::update_binding::forget_failed_install(&node_datadir());
    Ok(())
}

/// Why the last check declined or refused what it was offered, without taking
/// it: the front end shows it, and `record_update_check`, called right after,
/// takes it for the record.
#[tauri::command]
pub async fn peek_update_refusal() -> Result<Option<String>, String> {
    Ok(crate::update_binding::peek_refusal())
}

/// The record for a "no update" that was really a refusal, or `None` to keep
/// the front end's own. Pure half of [`record_update_check`].
fn refused_record(
    outcome: &str,
    detail: &str,
    refusal: Option<String>,
) -> Option<(String, String)> {
    if outcome != "no-update" {
        return None;
    }
    let reason = refusal?;
    let label = detail.split_once(':').map_or("check", |(label, _)| label);
    Some(("check-failed".to_string(), format!("{label}: {reason}")))
}

/// Follow signatures instead of checking blocks on this machine, or go back.
/// Offered on the status screen only when the app has measured this machine
/// adding fewer blocks an hour than the chain makes (catchup-trend.ts), and
/// set only on the owner's click; Settings carries the way back. The launch
/// reads the choice (`btx_core::node::launches_as_mirror`), so a running node
/// restarts to take it up, the way Explorer mode does.
#[tauri::command]
pub async fn set_follow_signatures(
    app: AppHandle,
    state: State<'_, AppState>,
    on: bool,
) -> Result<(), String> {
    apply_follow_signatures_choice(&node_datadir(), on)
        .map_err(|e| format!("could not record the choice: {e}"))?;
    eprintln!(
        "[node-app] the owner chose to {} on this machine",
        if on {
            "follow signatures"
        } else {
            "check blocks"
        }
    );
    if state.rpc.lock().await.is_some() {
        restart_node_projected(&app, &state).await?;
    }
    Ok(())
}

#[tauri::command]
pub async fn set_node_profile(profile: String) -> Result<(), String> {
    if profile != "full" && profile != "keeper" {
        return Err(format!("unknown profile: {profile}"));
    }
    let datadir = node_datadir();
    // Say it NOW, at the moment of choosing, rather than at the next upgrade:
    // going Full on a pruned datadir means holding the whole chain, and a
    // choice the disk cannot honour should be refused where the person can
    // see it, not deferred into a log line months later.
    if profile == "full" {
        let conf_path = datadir.join("faststart").join("faststart.conf");
        let need = btx_core::setup::disk_required_for_conf(
            datadir.join("blocks").exists(),
            btx_core::setup::conf_is_pruned(&conf_path),
            false,
        );
        if let Some(free) = free_disk_bytes(&datadir) {
            if !enough_free_disk(free, need) {
                let gib = 1024 * 1024 * 1024;
                return Err(format!(
                    "A full node needs about {} GiB free to hold the whole chain, and this \
                     volume has {} GiB. Free some space first, or stay a keeper.",
                    need / gib,
                    free / gib
                ));
            }
        }
    }
    NodeAppSettings::update(&datadir, |s| {
        // Keeper implies serving — that is the profile's point. Choosing full
        // again does NOT clear a separately-made serve choice.
        if profile == "keeper" {
            s.attestation_serve_enabled = true;
        }
        s.node_profile = profile.clone();
    });
    // The conf takes effect at the next provisioning/start; the caller's UI
    // explains that (and the engine gate) — no silent node surgery here.
    Ok(())
}

// ── Esplora mode: serve wallets from this node ───────────────────────────────
//
// docs/esplora-mode.md is the design. In one paragraph: the wallet reads all
// chain data over the Esplora REST API and has one working source left, so
// full nodes serving it are the fix, but a WRONG endpoint is worse than a
// missing one, so this is gated (btx_core::esplora, the prune posture),
// judged (btx_core::esplora_freshness, against the chain census, every
// TICK_SECS) and labelled (the Caddy front's X-Btx-Freshness) rather than
// merely switched on.

/// Everything the prune gate wants to know, measured rather than assumed: the
/// conf's own `prune=`, the running node's `pruned`/`pruneheight` when there
/// is one (a datadir's btx_rw.conf outranks the conf, so the node is the
/// authority whenever it answers), the profile, and the free disk.
async fn esplora_facts(state: &AppState, datadir: &Path) -> btx_core::esplora::EsploraFacts {
    let settings = NodeAppSettings::load(datadir);
    let conf = datadir.join("faststart").join("faststart.conf");
    let rpc = state.rpc.lock().await.clone();
    let (node_pruned, prune_height) = match rpc {
        Some(rpc) => btx_core::esplora::node_prune_posture(&rpc).await,
        None => (None, None),
    };
    btx_core::esplora::EsploraFacts {
        conf_prune: btx_core::esplora::conf_prune(&conf),
        node_pruned,
        prune_height,
        profile: Some(settings.node_profile.clone()),
        free_disk_mb: free_disk_bytes(datadir).map(|b| b / (1024 * 1024)),
    }
}

/// What the Settings row can show BEFORE an operator commits: the gate's
/// verdict with its sentence, the disk warning, whether the two binaries
/// exist and where, and the address the front would listen on.
#[derive(Debug, Clone, Serialize)]
pub struct EsploraPreflight {
    pub allowed: bool,
    pub blocker: Option<String>,
    pub warnings: Vec<String>,
    pub electrs_found: Option<String>,
    pub caddy_found: Option<String>,
    pub listen: String,
}

#[tauri::command]
pub async fn esplora_preflight(state: State<'_, AppState>) -> Result<EsploraPreflight, String> {
    let datadir = node_datadir();
    let facts = esplora_facts(&state, &datadir).await;
    let verdict = btx_core::esplora::check(&facts);
    Ok(EsploraPreflight {
        allowed: verdict.is_allowed(),
        blocker: verdict.blocker.as_ref().map(btx_core::esplora::explain),
        warnings: verdict
            .warnings
            .iter()
            .map(btx_core::esplora::explain_warning)
            .collect(),
        electrs_found: find_binary(ELECTRS_BIN).map(|p| p.display().to_string()),
        caddy_found: find_binary(CADDY_BIN).map(|p| p.display().to_string()),
        listen: NodeAppSettings::load(&datadir).esplora_listen,
    })
}

/// Settings: serve wallets. ON runs the prune gate and refuses with its
/// sentence, then checks both binaries exist and names the build script for a
/// missing one; the setting is persisted only when nothing refused, so the
/// switch is never on and inert. With a node running the sidecars start now;
/// otherwise they start with the node. OFF stops them and persists.
#[tauri::command]
pub async fn set_esplora(state: State<'_, AppState>, on: bool) -> Result<String, String> {
    let datadir = node_datadir();
    if !on {
        NodeAppSettings::update(&datadir, |s| s.esplora_enabled = false);
        stop_esplora(&state).await;
        *state.esplora_error.lock().await = None;
        *state.esplora_unavailable.lock().await = None;
        return Ok("Esplora off. Wallets pointed at this node stop getting answers.".to_string());
    }
    let facts = esplora_facts(&state, &datadir).await;
    let verdict = btx_core::esplora::check(&facts);
    if let Some(b) = verdict.blocker.as_ref() {
        return Err(btx_core::esplora::explain(b));
    }
    let electrs = find_binary(ELECTRS_BIN).ok_or_else(|| missing_binary_message(ELECTRS_BIN))?;
    let caddy = find_binary(CADDY_BIN).ok_or_else(|| missing_binary_message(CADDY_BIN))?;
    // NAMED caddy is not the same as CAN READ THIS CONFIG. find_binary returns
    // the first executable called caddy on PATH, /usr/local/bin, /usr/bin,
    // /opt/homebrew/bin, ~/.local/bin, ~/.cargo/bin or ~/go/bin, and a stock
    // Caddy in any of those refuses this Caddyfile on its first directive
    // (`unrecognized directive: rate_limit`). Reported as success before this
    // check: the row showed the listen address while Caddy had already exited,
    // and 30-60s later the guardian killed electrs too and said only "the Caddy
    // front exited". deploy/esplora/test-front.sh has gated on this since it
    // was written; the app had not.
    if !btx_core::esplora_sidecar::caddy_has_required_module(&caddy) {
        return Err(btx_core::esplora_sidecar::wrong_caddy_message(&caddy));
    }
    NodeAppSettings::update(&datadir, |s| s.esplora_enabled = true);
    let running = state.rpc.lock().await.is_some();
    if !running {
        return Ok("Saved. electrs and the front start with the node.".to_string());
    }
    start_esplora(&state, &datadir, &electrs, &caddy).await?;
    Ok(format!(
        "Serving the Esplora API on {}. Run scripts/verify-esplora.sh against it before \
         telling a wallet; the front says X-Btx-Freshness: unverified until the guardian \
         has judged it against the chain census.",
        NodeAppSettings::load(&datadir).esplora_listen
    ))
}

/// Settings: where the front listens. Validated the way the sidecar validates
/// it (a host, never a path or anything a Caddyfile could read as config);
/// applies the next time the front starts.
#[tauri::command]
pub async fn set_esplora_listen(
    state: State<'_, AppState>,
    listen: String,
) -> Result<String, String> {
    let listen = btx_core::esplora_sidecar::validate_listen(&listen)?;
    NodeAppSettings::update(&node_datadir(), |s| s.esplora_listen = listen.clone());
    let running = state.esplora.lock().await.is_some();
    Ok(if running {
        format!(
            "Saved. The front moves to {listen} the next time it starts (stop and start the node)."
        )
    } else {
        format!("Saved: the front will listen on {listen}.")
    })
}

/// Start the sidecars for a running node. The gate runs AGAIN, against the
/// live node: the datadir may have been pruned since the choice was made
/// (btx_rw.conf outranks the conf), and electrs would only find out hours in.
async fn start_esplora(
    state: &AppState,
    datadir: &Path,
    electrs: &Path,
    caddy: &Path,
) -> Result<(), String> {
    let facts = esplora_facts(state, datadir).await;
    let verdict = btx_core::esplora::check(&facts);
    if let Some(b) = verdict.blocker.as_ref() {
        let msg = btx_core::esplora::explain(b);
        *state.esplora_error.lock().await = Some(msg.clone());
        return Err(msg);
    }
    let listen = NodeAppSettings::load(datadir).esplora_listen;
    let sidecars =
        btx_core::esplora_sidecar::EsploraSidecars::start(datadir, electrs, caddy, &listen)
            .await
            .map_err(|e| e.to_string());
    let sidecars = match sidecars {
        Ok(s) => s,
        Err(e) => {
            *state.esplora_error.lock().await = Some(e.clone());
            return Err(e);
        }
    };
    eprintln!(
        "[esplora] electrs and the front started beside the node; listening on {}",
        sidecars.listen
    );
    *state.esplora_error.lock().await = None;
    *state.esplora_verdict.lock().await = None;
    *state.esplora.lock().await = Some(sidecars);
    spawn_esplora_guardian(state, datadir.to_path_buf());
    Ok(())
}

/// Settings' calm line for a machine without electrs and Caddy.
const ESPLORA_NOT_INSTALLED: &str =
    "Not on this computer: it needs electrs and Caddy, which easyNode \
     does not install. It starts by itself once both are here.";
/// Settings' calm line for a node that keeps only the newest blocks.
const ESPLORA_PRUNED: &str = "Not on this node: wallets need the whole chain, and this node keeps \
     only the newest blocks.";

/// Every node start: honour the persisted choice, and record rather than
/// hide why it could not be honoured.
async fn maybe_start_esplora(state: &AppState, datadir: &Path) {
    *state.esplora_unavailable.lock().await = None;
    if !NodeAppSettings::load(datadir).esplora_enabled {
        return;
    }
    // On by default since 2026-10-12, so on nearly every install one of these
    // two holds. Neither is a failure: the programs are not shipped with the
    // app, and a node that keeps only the newest blocks cannot serve history.
    // Said calmly (`esplora_unavailable`), never in amber.
    let (electrs, caddy) = match (find_binary(ELECTRS_BIN), find_binary(CADDY_BIN)) {
        (Some(e), Some(c)) => (e, c),
        _ => {
            eprintln!("[esplora] not starting: electrs or caddy is not installed");
            *state.esplora_error.lock().await = None;
            *state.esplora_unavailable.lock().await = Some(ESPLORA_NOT_INSTALLED.to_string());
            return;
        }
    };
    let facts = esplora_facts(state, datadir).await;
    if let Some(
        btx_core::esplora::EsploraBlocker::ConfIsPruned { .. }
        | btx_core::esplora::EsploraBlocker::DatadirAlreadyPruned { .. }
        | btx_core::esplora::EsploraBlocker::KeeperProfile,
    ) = btx_core::esplora::check(&facts).blocker
    {
        eprintln!("[esplora] not starting: this node does not keep the whole chain");
        *state.esplora_error.lock().await = None;
        *state.esplora_unavailable.lock().await = Some(ESPLORA_PRUNED.to_string());
        return;
    }
    if let Err(e) = start_esplora(state, datadir, &electrs, &caddy).await {
        eprintln!("[esplora] not starting: {e}");
    }
}

async fn stop_esplora(state: &AppState) {
    state.esplora_gen.fetch_add(1, Ordering::SeqCst);
    // Take the sidecars OUT of the slot before stopping them. In an
    // `if let Some(x) = m.lock().await.take()` the guard is a temporary that
    // lives to the end of the block, so the whole status poll — which locks
    // this same slot every tick to report health — blocked for the entire stop
    // grace. A stop is exactly when a UI must stay answering.
    let sidecars = { state.esplora.lock().await.take() };
    if let Some(mut s) = sidecars {
        s.stop().await;
        eprintln!("[esplora] electrs and the front stopped");
    }
    *state.esplora_verdict.lock().await = None;
}

/// The freshness guardian: every `TICK_SECS`, judge the served tip against the
/// chain census and write the marker the front matches on. Ends with the
/// sidecars, and ends them if one of the two dies: half an endpoint is worse
/// than none, because the survivor keeps answering.
fn spawn_esplora_guardian(state: &AppState, datadir: PathBuf) {
    let gen = state.esplora_gen.fetch_add(1, Ordering::SeqCst) + 1;
    let gen_counter = state.esplora_gen.clone();
    let esplora = state.esplora.clone();
    let verdict_slot = state.esplora_verdict.clone();
    let error_slot = state.esplora_error.clone();
    tauri::async_runtime::spawn(async move {
        let client = btx_core::esplora_freshness::client();
        let run = btx_core::esplora_sidecar::run_dir(&datadir);
        loop {
            if gen_counter.load(Ordering::SeqCst) != gen {
                return; // superseded by a later start, or stopped
            }
            {
                let mut guard = esplora.lock().await;
                let Some(s) = guard.as_mut() else {
                    return;
                };
                let h = s.health();
                if !h.all_up() {
                    let which = if !h.electrs {
                        "electrs"
                    } else {
                        "the Caddy front"
                    };
                    *error_slot.lock().await = Some(format!(
                        "{which} exited; the log is in the esplora folder inside your data folder"
                    ));
                    s.stop().await;
                    *guard = None;
                    let _ = btx_core::esplora_freshness::write_marker(
                        &run,
                        btx_core::esplora_freshness::Freshness::Unverified,
                    );
                    *verdict_slot.lock().await = None;
                    return;
                }
            }
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let v = btx_core::esplora_freshness::tick(
                &client,
                btx_core::esplora_sidecar::ELECTRS_HTTP_BASE,
                btx_core::esplora_freshness::CENSUS_URL,
                &run,
                now,
            )
            .await;
            if gen_counter.load(Ordering::SeqCst) == gen {
                *verdict_slot.lock().await = Some(v);
            }
            tokio::time::sleep(std::time::Duration::from_secs(
                btx_core::esplora_freshness::TICK_SECS,
            ))
            .await;
        }
    });
}

// ── The fork witness ─────────────────────────────────────────────────────────
//
// A wallet settles a fork by comparing the block hash at a height two sources
// both hold, which is two read-only routes. Esplora mode answers them too and
// needs electrs, a prune=0 datadir and the whole 124 GiB chain — all of which
// exist for the ADDRESS index, which a witness is never asked about.
//
// Pruning discards block DATA, not the block INDEX, so this runs on any node.
// The server is compiled into this app (btx_core::witness), so turning it on
// installs nothing and downloads nothing: a keeper on 10 GB can settle forks
// as well as an archive can.

/// Start the witness for a running node. Any node qualifies, so the only ways
/// this fails are a bind that is refused and a node that is not up.
async fn start_witness(state: &AppState, datadir: &Path) -> Result<(), String> {
    let listen = NodeAppSettings::load(datadir).witness_listen;
    // A server already in the slot is stopped before we bind, never
    // overwritten. Overwriting leaked a listener that still held its port —
    // so the bind below would fail with "address already in use" while the
    // abandoned server went on answering the network from a stale RPC client.
    if let Some(old) = state.witness.lock().await.take() {
        old.stop();
    }
    let Some(rpc) = state.rpc.lock().await.clone() else {
        let msg = "the node is not running yet".to_string();
        *state.witness_error.lock().await = Some(msg.clone());
        return Err(msg);
    };
    // The five swap routes (and the block index behind them) only when this
    // witness serves other machines: on loopback no swap client can reach
    // them. See `WitnessOptions::for_bind`.
    let opts = btx_core::witness::WitnessOptions::for_bind(&listen);
    match btx_core::witness::WitnessServer::start_with(Arc::new(rpc), &listen, opts).await {
        Ok(server) => {
            eprintln!(
                "[witness] serving block hashes on {}{}",
                server.addr,
                if opts.swap_window.is_some() {
                    ", and the swap routes"
                } else {
                    ""
                }
            );
            *state.witness_error.lock().await = None;
            *state.witness.lock().await = Some(server);
            Ok(())
        }
        Err(e) => {
            let msg = e.to_string();
            *state.witness_error.lock().await = Some(msg.clone());
            Err(msg)
        }
    }
}

async fn maybe_start_witness(state: &AppState, datadir: &Path) {
    if !NodeAppSettings::load(datadir).witness_enabled {
        return;
    }
    if let Err(e) = start_witness(state, datadir).await {
        eprintln!("[witness] not starting: {e}");
    }
}

async fn stop_witness(state: &AppState) {
    // Taken out of the slot before stopping, so the status poll — which locks
    // this same slot every tick — is never blocked by a stop.
    let server = { state.witness.lock().await.take() };
    if let Some(s) = server {
        s.stop();
        eprintln!("[witness] stopped");
    }
}

/// Settings: serve as a fork witness.
#[tauri::command]
pub async fn set_witness(state: State<'_, AppState>, on: bool) -> Result<String, String> {
    let datadir = node_datadir();
    if !on {
        NodeAppSettings::update(&datadir, |s| s.witness_enabled = false);
        stop_witness(&state).await;
        *state.witness_error.lock().await = None;
        return Ok("Off. This node no longer answers block-hash questions.".to_string());
    }
    NodeAppSettings::update(&datadir, |s| s.witness_enabled = true);
    if state.rpc.lock().await.is_none() {
        return Ok("Saved. It starts with the node.".to_string());
    }
    start_witness(&state, &datadir).await?;
    let listen = NodeAppSettings::load(&datadir).witness_listen;
    Ok(witness_started_message(&listen))
}

/// What the user reads the moment they turn on this release's headline switch.
///
/// A function, not two literals inline, because it is the one string in the
/// feature nothing else would ever look at: the first version of it shipped
/// with fourteen-space runs mid-sentence, from source lines wrapped without
/// continuations. It reads as a broken build, and the loopback branch is the
/// default, so it would have been the common case.
fn witness_started_message(listen: &str) -> String {
    if btx_core::witness::is_public_bind(listen) {
        format!(
            "Serving block hashes on {listen}. Other machines can reach it. \
             A wallet only uses a witness whose address is in its own built-in \
             list, so this helps once that name points here."
        )
    } else {
        format!(
            "Serving block hashes on {listen}, this machine only. Change the \
             address to 0.0.0.0 to let other machines ask."
        )
    }
}

/// Settings: where the witness binds. Applies at the next start.
#[tauri::command]
pub async fn set_witness_listen(
    state: State<'_, AppState>,
    listen: String,
) -> Result<String, String> {
    let listen = btx_core::witness::validate_bind(&listen)?;
    NodeAppSettings::update(&node_datadir(), |s| s.witness_listen = listen.clone());
    let running = state.witness.lock().await.is_some();
    let public = btx_core::witness::is_public_bind(&listen);
    Ok(match (running, public) {
        (true, _) => format!("Saved. It moves to {listen} the next time the node starts."),
        (false, true) => format!("Saved: {listen}, which other machines can reach."),
        (false, false) => format!("Saved: {listen}, this machine only."),
    })
}

// ── Snapshot serving ─────────────────────────────────────────────────────────
// btx_core::snapshot_serve is the design. In one paragraph: a node that
// validates and signs exports the UTXO set when its tip is exactly on the
// grid (every multiple of 100 blocks), writing its own diary entry for that
// height first; each export waits on its own until its block is 144 deep,
// because the dump bases on the 0-conf tip and siblings arrive every ~25
// blocks; the producer's checks (btx_core::snapshot_producer: held blocks
// refused, the base still on the chain, the statement against the node's own
// diary, every chainstate validated) then have the last word before the pair
// is offered over P2P; the links to the mirrors are re-made because service
// bits travel only in the handshake; the offered pair goes to easybtx.com
// when the node's key is on the operator list; and the recorded pair is
// re-offered, after the same checks, after every node start because the
// offer lives in the running process only. The keeper below is that loop.
// Every decision in it is a function in the core modules with a test; this
// is orchestration and reporting.

/// Requests that hash or write the whole UTXO set (`gettxoutsetinfo`,
/// `dumptxoutsetattested`) or refuse a long held branch (`invalidateblock`)
/// can outlast the RPC client's 60 s on mainnet. They run off the status
/// refresher's tick and in the keeper's own task, so a longer wait blocks
/// nothing else.
const SNAPSHOT_RPC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

fn set_snapshot_status(
    slot: &Arc<std::sync::Mutex<Option<snap::ServeStatus>>>,
    status: Option<snap::ServeStatus>,
) {
    if let Ok(mut g) = slot.lock() {
        *g = status;
    }
}

async fn snapshot_serve_facts(state: &AppState, datadir: &Path) -> snap::SnapshotFacts {
    let free = Some(btx_core::disk::free_disk_mb(datadir));
    match state.rpc.lock().await.clone() {
        Some(rpc) => snap::read_facts(&rpc, free).await,
        None => snap::SnapshotFacts {
            free_disk_mb: free,
            ..Default::default()
        },
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The keeper's poll: every few seconds while the tip is within two blocks
/// of a grid height, since the export has to happen while the tip is exactly
/// there; every half minute otherwise.
fn keeper_poll(tip: Option<u64>) -> std::time::Duration {
    if tip.is_some_and(|t| snap::blocks_to_grid(t, snap::EXPORT_GRID) <= 2) {
        std::time::Duration::from_secs(3)
    } else {
        std::time::Duration::from_secs(30)
    }
}

/// Status-refresher ticks (three seconds each) between confirmer rounds.
const CONFIRM_EVERY_TICKS: u32 = (btx_core::snapshot_confirmer::CONFIRM_EVERY_SECS / 3) as u32;
/// Where the confirmer's counter starts: near the top, so the first round
/// goes out about two minutes into a run.
const CONFIRM_FIRST_TICK: u32 = CONFIRM_EVERY_TICKS.saturating_sub(40);

/// What the status refresher starts for the snapshot network on one tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SnapshotSteps {
    /// A diary step: the tip is on the grid and no step is running.
    diary: bool,
    /// A confirmer round: the counter is up and no round is running.
    confirm: bool,
    /// The counter for the next tick.
    confirm_tick: u32,
}

/// The refresher's snapshot-network decision for one tick, from the tip,
/// the counter and whether a diary step or a confirmer round is still
/// running. A round that is still running when the counter is up is not
/// skipped: the counter keeps climbing and the next free tick starts it.
/// Whether this node may confirm at all (mode, signer, key on the list) is
/// `confirm_round`'s first question, through `snapshot_confirmer::why_not`.
fn snapshot_steps(
    blocks: u64,
    confirm_tick: u32,
    diary_busy: bool,
    confirm_busy: bool,
) -> SnapshotSteps {
    let tick = confirm_tick.saturating_add(1);
    let confirm = tick >= CONFIRM_EVERY_TICKS && !confirm_busy;
    SnapshotSteps {
        diary: btx_core::diary::on_grid(blocks) && !diary_busy,
        confirm,
        confirm_tick: if confirm { 0 } else { tick },
    }
}

/// What the diary step said, for the log and Copy diagnostics. `None` when
/// it is not news (already written, the tip off the grid).
fn diary_note(outcome: &Result<btx_core::diary::DiaryOutcome, String>) -> Option<String> {
    use btx_core::diary::DiaryOutcome;
    match outcome {
        Ok(DiaryOutcome::Recorded(e)) => Some(format!(
            "wrote {} (block {}, {} coins)",
            e.height,
            e.block_hash.get(..16).unwrap_or(&e.block_hash),
            e.coins
        )),
        Ok(DiaryOutcome::TipMoved) => Some(
            "the tip moved while the chain state was read; the next chance is 100 blocks later"
                .to_string(),
        ),
        Ok(DiaryOutcome::NotValidating) => Some(
            "not kept: this node follows signatures instead of checking blocks itself".to_string(),
        ),
        Ok(DiaryOutcome::Unvalidated) => Some(
            "not kept: this node is still checking older history in the background".to_string(),
        ),
        Ok(DiaryOutcome::AlreadyRecorded(_) | DiaryOutcome::NotOnGrid) => None,
        Err(e) => Some(e.clone()),
    }
}

/// One diary step (btx_core::diary), from the status refresher while the
/// tip is on the grid. Every validating node keeps the diary, producer or
/// not. Logged and reported when the news changes, so a tip that sits on a
/// grid height for a minute says it once.
async fn diary_step(
    rpc: &RpcClient,
    mode: btx_core::role::ValidationMode,
    report: &Arc<tokio::sync::Mutex<btx_core::snapshot_confirmer::NetworkReport>>,
) {
    let dd = node_datadir();
    let outcome = btx_core::diary::record_at_tip(rpc, &dd, mode).await;
    let Some(note) = diary_note(&outcome) else {
        return;
    };
    let mut r = report.lock().await;
    if r.diary.as_deref() != Some(note.as_str()) {
        eprintln!("[snapshot] diary: {note}");
        r.diary = Some(note);
    }
}

/// One confirmer round (btx_core::snapshot_confirmer), from the status
/// refresher every ten minutes. When the node does not confirm, the report
/// says why and nothing is asked of easybtx.com. Only the public key is read
/// here (`signer::read_signer_pubkey` derives it from the key file and
/// returns nothing else); the engine signs with the private key itself.
async fn confirm_round(
    rpc: &RpcClient,
    trusted: Option<btx_core::node_api::MatmulTrustedStatus>,
    genesis: Option<String>,
    report: &Arc<tokio::sync::Mutex<btx_core::snapshot_confirmer::NetworkReport>>,
) {
    use btx_core::snapshot_confirmer as confirmer;
    let dd = node_datadir();
    let env = btx_core::operators::regtest_env();
    let off = |why: String| async move {
        let mut r = report.lock().await;
        if r.confirmer_off.as_deref() != Some(why.as_str()) {
            eprintln!("[snapshot] confirmer off: {why}");
            r.confirmer_off = Some(why);
        }
    };
    let (Some(trusted), Some(genesis)) = (trusted, genesis) else {
        off("the node has not answered yet".into()).await;
        return;
    };
    let key_hex = btx_core::signer::read_signer_pubkey(&dd);
    if let Some(why) = confirmer::why_not(&trusted, key_hex.as_deref(), &genesis, env.as_deref()) {
        off(why.into()).await;
        return;
    }
    // The engine's own gate, before anything else is asked of it: 0.34.16 and
    // newer sign only at their own tip, and would export the whole UTXO set
    // before refusing a statement 144 blocks deep or a dissent.
    if let Some(why) = confirmer::why_not_on_engine(confirmer::engine_version(rpc).await) {
        off(why.into()).await;
        return;
    }
    // why_not read both already; these cannot fail after it.
    let (Some(our_key), Some(chain)) = (
        key_hex.as_deref().and_then(btx_core::operators::parse_key),
        btx_core::operators::Chain::from_genesis_hex(&genesis),
    ) else {
        return;
    };
    let site = btx_core::snapshot_site::Site::from_env();
    let client = btx_core::snapshot_site::client();
    let (site, client) = match (site, client) {
        (Ok(s), Ok(c)) => (s, c),
        (Err(e), _) | (_, Err(e)) => {
            let mut guard = report.lock().await;
            let r = &mut *guard;
            r.confirmer_off = None;
            if let Some(line) = r
                .confirmer
                .stopped(&confirmer::NoRound::Site(e), &mut r.seen)
            {
                eprintln!("[snapshot] {line}");
            }
            return;
        }
    };
    let work = snap::snapshot_dir(&dd).join(confirmer::WORK_DIR);
    let c = confirmer::Confirmer {
        rpc,
        client: &client,
        site: &site,
        state_dir: &dd,
        work_dir: &work,
        our_key,
        holds: btx_core::confirmed_load::Holds::compiled(),
        regtest_env: env.as_deref(),
    };
    let round = c.round(chain).await;
    let mut guard = report.lock().await;
    let r = &mut *guard;
    r.confirmer_off = None;
    let lines = match round {
        Ok(verdicts) => r.confirmer.add(&verdicts, &mut r.seen),
        Err(why) => r.confirmer.stopped(&why, &mut r.seen).into_iter().collect(),
    };
    for line in lines {
        eprintln!("[snapshot] {line}");
    }
}

/// The producer's last step, said in one line for the log and Copy
/// diagnostics. `None` when nothing happened (not due).
fn producer_line(
    outcome: &btx_core::snapshot_producer::SendOutcome,
    height: u64,
) -> Option<String> {
    use btx_core::snapshot_producer::{SendOutcome, SubmissionOutcome};
    Some(match outcome {
        SendOutcome::NotDue => return None,
        SendOutcome::NotListed => format!(
            "offering block {height} on the network; this node's key is not on the operator \
             list, so nothing is sent to easybtx.com"
        ),
        SendOutcome::NotSent(n) if n.retry() => {
            format!("not sending block {height} yet: {n}; trying again in ten minutes")
        }
        SendOutcome::NotSent(n) => format!("not sending block {height}: {n}"),
        SendOutcome::Sent(s) => {
            let short = s.statement_hash.get(..16).unwrap_or(&s.statement_hash);
            match &s.outcome {
                SubmissionOutcome::Sent {
                    file,
                    operators,
                    confirmed,
                    ..
                } => format!(
                    "sent block {height} to easybtx.com (statement {short}, file {file}, signed by \
                     {}{})",
                    if operators.is_empty() {
                        "no listed operator yet".to_string()
                    } else {
                        operators.join(", ")
                    },
                    if *confirmed { ", confirmed" } else { "" }
                ),
                _ => format!("sent block {height} to easybtx.com (statement {short})"),
            }
        }
        SendOutcome::Failed { error } => format!(
            "sending block {height} to easybtx.com failed; trying again in ten minutes: {error}"
        ),
        SendOutcome::GivenUp { reason } => {
            format!("not sending block {height} to easybtx.com: {reason}")
        }
    })
}

/// The keeper: one loop per node start, superseded by the generation counter
/// the moment the node stops or the role is switched off. Each tick: the
/// gate, an export when the tip is exactly on the grid, one round over the
/// exports waiting to be 144 deep, a re-offer of the recorded pair after a
/// node start, and the offered pair to easybtx.com when it is due.
fn spawn_snapshot_keeper(state: &AppState, datadir: PathBuf) {
    let gen = state.snapshot_serve_gen.fetch_add(1, Ordering::SeqCst) + 1;
    let gen_counter = state.snapshot_serve_gen.clone();
    let rpc_slot = state.rpc.clone();
    let status_slot = state.snapshot_serve.clone();
    let report_slot = state.snapshot_network.clone();
    let quitting = state.quitting.clone();
    tauri::async_runtime::spawn(async move {
        let dir = snap::snapshot_dir(&datadir);
        let alive =
            move || gen_counter.load(Ordering::SeqCst) == gen && !quitting.load(Ordering::SeqCst);
        // The producer's checks, the hook every export, offer and re-offer
        // goes through.
        let checks = btx_core::snapshot_producer::ProducerChecks {
            diary_dir: datadir.clone(),
            holds: btx_core::confirmed_load::Holds::compiled(),
            regtest_env: btx_core::operators::regtest_env(),
        };
        // The website and its client, made once per keeper.
        let site = btx_core::snapshot_site::Site::from_env()
            .and_then(|s| btx_core::snapshot_site::client().map(|c| (s, c)));
        // What this keeper has said in the log, so a pair that waits or is
        // refused is said once, not every tick.
        let mut said: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut say = move |line: String| {
            if said.insert(line.clone()) {
                eprintln!("[snapshot] {line}");
            }
        };
        // A node that just came up needs a moment before its first answers
        // mean anything.
        let mut wait = std::time::Duration::from_secs(15);
        loop {
            tokio::time::sleep(wait).await;
            if !alive() {
                return;
            }
            let Some(rpc) = rpc_slot.lock().await.clone() else {
                set_snapshot_status(&status_slot, None);
                return; // the stop path owns the rest
            };
            let slow = rpc.with_timeout(SNAPSHOT_RPC_TIMEOUT);
            let facts = snap::read_facts(&rpc, Some(btx_core::disk::free_disk_mb(&datadir))).await;
            let tip = facts.blocks;

            if let Some(b) = snap::check(&facts).blocker {
                let record = snap::load_record(&dir);
                let mut s = snap::ServeStatus {
                    offering: snap::offer_live(&rpc).await,
                    message: snap::explain(&b),
                    // A machine that follows signatures cannot produce a
                    // snapshot, and since 2026-10-12 the switch is on by
                    // default there too: that is "not on this computer", not
                    // something to fix, so it is not amber.
                    needs_attention: !b.is_transient()
                        && !matches!(b, snap::SnapshotBlocker::NotValidating { .. }),
                    stale_by: tip
                        .zip(record.as_ref().map(|r| r.height))
                        .map(|(t, h)| t.saturating_sub(h)),
                    ..Default::default()
                };
                if let Some(r) = record.as_ref() {
                    s.base_height = Some(r.height);
                    s.base_hash = Some(r.block_hash.clone());
                    s.file_size = Some(r.file_size);
                    s.sha256 = Some(r.sha256.clone());
                }
                set_snapshot_status(&status_slot, Some(s));
                // A permanent blocker needs a person; polling it every half
                // minute changes nothing and fills the log.
                wait = std::time::Duration::from_secs(if b.is_transient() { 30 } else { 300 });
                continue;
            }

            // Phases go to the Settings row as they happen; the end of the
            // tick writes the whole status again.
            let phase_slot = status_slot.clone();
            let offered_before = snap::load_record(&dir);
            let on_phase = move |p: snap::CyclePhase| {
                let mut s = snap::ServeStatus {
                    // The OLD offer stays live while a new base matures.
                    offering: offered_before.as_ref().map(|_| true),
                    message: p.message(),
                    phase: Some(p),
                    ..Default::default()
                };
                if let Some(r) = offered_before.as_ref() {
                    s.base_height = Some(r.height);
                    s.base_hash = Some(r.block_hash.clone());
                }
                set_snapshot_status(&phase_slot, Some(s));
            };

            // ── Export, only with the tip exactly on the grid ───────────────
            let mut export_problem: Option<String> = None;
            let last =
                snap::last_exported(snap::load_record(&dir).as_ref(), &snap::load_waiting(&dir));
            // `alive` is asked again right before each step that acts: the
            // switch can go off while a tick is in flight.
            if alive() && tip.is_some_and(|t| snap::export_due(t, snap::EXPORT_GRID, last)) {
                say(format!(
                    "the tip is at {}, a multiple of {}; exporting a snapshot",
                    tip.unwrap_or(0),
                    snap::EXPORT_GRID
                ));
                match snap::export_on_grid(&slow, &dir, snap::EXPORT_GRID, &checks, &on_phase).await
                {
                    Ok(p) => say(format!(
                        "exported block {} ({}); it is offered once it is {} blocks deep",
                        p.height,
                        p.block_hash,
                        snap::CONFIRMATIONS_REQUIRED
                    )),
                    Err(e) => {
                        say(format!("export: {e}"));
                        export_problem = Some(e);
                    }
                }
            }

            // ── Each waiting export, 144 deep and checked, is offered ───────
            let mut waiting_note: Option<(u64, u64)> = None;
            for ev in snap::mature(
                &slow,
                &dir,
                snap::MATURE_DEADLINE,
                &checks,
                &on_phase,
                &alive,
            )
            .await
            {
                match ev {
                    snap::MatureEvent::Offered(r) => say(format!(
                        "offering base {} ({} bytes, sha256 {}, file_hash {}, {} chunks)",
                        r.height, r.file_size, r.sha256, r.file_hash, r.chunk_count
                    )),
                    snap::MatureEvent::Dropped { base, why } => {
                        say(format!("dropped the export at block {base}: {why}"))
                    }
                    snap::MatureEvent::NotYet { base, why } => {
                        say(format!("the export at block {base} waits: {why}"))
                    }
                    snap::MatureEvent::Waiting {
                        base,
                        confirmations,
                        ..
                    } => waiting_note = Some((base, confirmations)),
                }
            }

            // ── After a node start, the recorded pair again ─────────────────
            if snap::offer_live(&rpc).await != Some(true) {
                match snap::reoffer(
                    &slow,
                    &dir,
                    facts.blocks,
                    facts.headers,
                    facts.initial_block_download,
                    &checks,
                    &alive,
                )
                .await
                {
                    Ok(snap::ReofferOutcome::Reoffered { height }) => {
                        eprintln!("[snapshot] re-offered base {height} after a node start")
                    }
                    Ok(snap::ReofferOutcome::BaseNotCanonical { height }) => say(format!(
                        "base {height} is no longer on the active chain; not re-offering, the \
                         next export replaces it"
                    )),
                    Ok(snap::ReofferOutcome::Refused { height, why }) => {
                        say(format!("not re-offering block {height}: {why}"))
                    }
                    Ok(snap::ReofferOutcome::SwitchedOff { .. }) => return,
                    Ok(_) => {}
                    Err(e) => say(format!("re-offer failed: {e}")),
                }
            }

            // ── The offered pair to easybtx.com (design, section 4) ─────────
            if !alive() {
                return;
            }
            let record = snap::load_record(&dir);
            if let Some(r) = record.as_ref() {
                let line = match &site {
                    Ok((site, client)) => producer_line(
                        &btx_core::snapshot_producer::send_offered(
                            &slow,
                            &checks,
                            client,
                            site,
                            &dir,
                            r,
                            unix_now(),
                        )
                        .await,
                        r.height,
                    ),
                    Err(e) => Some(format!("nothing is sent to the website: {e}")),
                };
                if let Some(line) = line {
                    let mut rep = report_slot.lock().await;
                    if rep.producer.as_deref() != Some(line.as_str()) {
                        eprintln!("[snapshot] {line}");
                        rep.producer = Some(line);
                    }
                }
            }

            // Switched off during the send: the stop path cleared the row.
            if !alive() {
                return;
            }
            let offering = snap::offer_live(&rpc).await;
            let peers_offering = snap::peers_offering(&rpc).await;
            let mut message = match (record.as_ref(), offering) {
                (Some(r), Some(true)) => snap::ServeStatus::serving_message(r, tip, peers_offering),
                (Some(r), _) => format!(
                    "A snapshot at block {} is on disk and not offered yet; the node has to be \
                     at the tip, the block still on the chain, and the checks passed.",
                    r.height
                ),
                (None, _) => format!(
                    "Nothing offered yet. A snapshot is taken at the next multiple of {} blocks \
                     and offered once it is {} blocks deep.",
                    snap::EXPORT_GRID,
                    snap::CONFIRMATIONS_REQUIRED
                ),
            };
            if let Some((base, c)) = waiting_note {
                message.push_str(&format!(
                    " Block {base} is exported and waiting: {c} of {} blocks deep.",
                    snap::CONFIRMATIONS_REQUIRED
                ));
            }
            if let Some(e) = &export_problem {
                message.push_str(&format!(
                    " The last export did not complete ({e}). The next one is taken at the next \
                     multiple of {} blocks.",
                    snap::EXPORT_GRID
                ));
            }
            let mut s = snap::ServeStatus {
                offering,
                peers_offering,
                message,
                stale_by: tip
                    .zip(record.as_ref().map(|r| r.height))
                    .map(|(t, h)| t.saturating_sub(h)),
                ..Default::default()
            };
            if let Some(r) = record.as_ref() {
                s.base_height = Some(r.height);
                s.base_hash = Some(r.block_hash.clone());
                s.file_size = Some(r.file_size);
                s.sha256 = Some(r.sha256.clone());
            }
            set_snapshot_status(&status_slot, Some(s));
            wait = keeper_poll(tip);
        }
    });
}

async fn maybe_start_snapshot_serve(state: &AppState, datadir: &Path) {
    if !NodeAppSettings::load(datadir).snapshot_serve_enabled {
        return;
    }
    spawn_snapshot_keeper(state, datadir.to_path_buf());
}

/// Stop the keeper. With `withdraw`, also take the offer off the wire; without
/// it (the node is stopping) the offer goes with the process.
async fn stop_snapshot_serve(state: &AppState, withdraw: bool) {
    state.snapshot_serve_gen.fetch_add(1, Ordering::SeqCst);
    set_snapshot_status(&state.snapshot_serve, None);
    if withdraw {
        if let Some(rpc) = state.rpc.lock().await.clone() {
            match snap::withdraw(&rpc).await {
                Ok(true) => eprintln!("[snapshot] offer withdrawn"),
                Ok(false) => {}
                Err(e) => eprintln!("[snapshot] withdraw failed: {e}"),
            }
        }
    }
}

/// Settings: produce and serve an attested snapshot of the chain state.
#[tauri::command]
pub async fn set_snapshot_serve(state: State<'_, AppState>, on: bool) -> Result<String, String> {
    let datadir = node_datadir();
    if !on {
        NodeAppSettings::update(&datadir, |s| s.snapshot_serve_enabled = false);
        stop_snapshot_serve(&state, true).await;
        return Ok(
            "Off. Nothing is offered; the snapshot files stay in the data folder.".to_string(),
        );
    }
    // Gated against the live node BEFORE the setting is saved, the Esplora
    // rule: a refusal is shown where the switch is, and the switch is not
    // left on behind it. A transient blocker (the node is behind, or not
    // running yet) is not a refusal; the keeper waits it out.
    let facts = snapshot_serve_facts(&state, &datadir).await;
    if let Some(b) = snap::check(&facts).blocker.filter(|b| !b.is_transient()) {
        return Err(snap::explain(&b));
    }
    NodeAppSettings::update(&datadir, |s| s.snapshot_serve_enabled = true);
    if state.rpc.lock().await.is_none() {
        return Ok("Saved. It starts with the node.".to_string());
    }
    spawn_snapshot_keeper(&state, datadir);
    Ok(
        "On. A snapshot is taken each time the chain reaches a multiple of 100 blocks \
         and offered once it is 144 blocks deep, about three and a half hours later."
            .to_string(),
    )
}

#[tauri::command]
pub async fn set_gpu_recovery_restarts_wsl(on: bool) -> Result<(), String> {
    NodeAppSettings::update(&node_datadir(), |s| s.gpu_recovery_restarts_wsl = on);
    Ok(())
}

#[tauri::command]
pub async fn set_keep_awake(state: State<'_, AppState>, on: bool) -> Result<(), String> {
    let datadir = node_datadir();
    NodeAppSettings::update(&datadir, |s| s.keep_awake = on);
    // Apply live: hold/release the assertion to match, but only hold while a
    // node is actually running.
    let running = state.rpc.lock().await.is_some();
    let mut guard = state.sleep_guard.lock().unwrap_or_else(|e| e.into_inner());
    *guard = if on && running {
        Some(btx_core::power::SleepAssertion::hold(
            "easyBTX Node is supporting the BTX network",
        ))
    } else {
        None
    };
    Ok(())
}

/// Who owns the node on this datadir, from this app's point of view. The one
/// question the destructive commands need answered, and the one that
/// `state.rpc.is_some()` answered WRONG: in attach mode that slot holds the
/// other app's client, so the old check passed precisely when the datadir
/// belonged to somebody else. And `stop_node_inner` is not a no-op there: it
/// gracefully stops and then force-kills the attached node before the delete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeOwnership {
    /// We spawned it. Stop it, then proceed.
    OurChild,
    /// Our previous instance's orphan, adopted after a self-update relaunch.
    /// Ours: the stop path handles it and the delete is ours to make.
    OurAdoptedOrphan,
    /// The miner's, or another window's. Never stopped, never deleted under.
    AnotherApp,
    /// We are attached to a node nobody could classify. Not ours to touch.
    AttachedToUnknown,
    /// Our own child is up but has not answered RPC yet (a long rebuild).
    Warming,
    /// Nothing holds the datadir. Proceed.
    Nobody,
    /// We hold nothing, and a live btxd we did not start does.
    ForeignLive,
    /// We hold nothing, and something we cannot identify holds the pidfile.
    ForeignUnknown,
}

/// The decision, pure so it can be tested for every variant. Refusals say who
/// is in the way and what to do, because the previous wording blamed the miner
/// for this app's own warming node.
pub fn destructive_allowed(owner: NodeOwnership) -> Result<(), String> {
    use NodeOwnership::*;
    match owner {
        OurChild | OurAdoptedOrphan | Nobody => Ok(()),
        Warming => Err(
            "the node is still starting up (this can take a while after an unclean shutdown), \
             give it a moment and try again"
                .to_string(),
        ),
        AnotherApp | ForeignLive => Err(
            "Another app is running the node in this data folder, probably the easyBTX \
             miner or a second copy of this app. Stop it first, then try again."
                .to_string(),
        ),
        AttachedToUnknown | ForeignUnknown => Err(
            "A node this app did not start is using this data folder and could not be \
             identified. Stop it first, then try again."
                .to_string(),
        ),
    }
}

/// Work out [`NodeOwnership`] from what this app knows, probing the datadir
/// only when it holds nothing itself.
pub(crate) async fn node_ownership(state: &AppState, datadir: &Path) -> NodeOwnership {
    if let Some(attached) = *state.attached_to.lock().await {
        return match attached {
            AttachedTo::AnotherApp => NodeOwnership::AnotherApp,
            AttachedTo::OurOrphan => NodeOwnership::OurAdoptedOrphan,
            AttachedTo::Unknown => NodeOwnership::AttachedToUnknown,
        };
    }
    if state.rpc.lock().await.is_some() {
        // Not attached and RPC is up: we spawned it.
        return NodeOwnership::OurChild;
    }
    let child_alive = state
        .node
        .lock()
        .await
        .as_mut()
        .map(|c| c.child_has_exited() == Some(false))
        .unwrap_or(false);
    if child_alive {
        return NodeOwnership::Warming;
    }
    match btx_core::node::datadir_holder(datadir).await {
        DatadirHolder::Free => NodeOwnership::Nobody,
        DatadirHolder::ManagedBtxd { .. } | DatadirHolder::OrphanedBtxd { .. } => {
            NodeOwnership::ForeignLive
        }
        DatadirHolder::Unidentifiable { .. } => NodeOwnership::ForeignUnknown,
    }
}

/// Reclaim disk: bounce the node if needed, strip the unused indexes + the
/// (post-load) snapshot + cap debug.log, then bring the node back. Mirrors the
/// miner's reclaim semantics — deleting LevelDB dirs under a LIVE btxd can
/// crash it, so the node MUST be down during the reclaim.
#[tauri::command]
pub async fn reclaim_disk_now(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<btx_core::disk::ReclaimReport, String> {
    let datadir = node_datadir();
    let conf_path = datadir.join("faststart").join("faststart.conf");
    let owner = node_ownership(&state, &datadir).await;
    destructive_allowed(owner)?;
    let was_running = matches!(
        owner,
        NodeOwnership::OurChild | NodeOwnership::OurAdoptedOrphan
    );

    if was_running {
        stop_node_inner(&state).await;
        set_phase(&app, &state, NodePhase::Stopped).await;
    }

    let snapshot_loaded = NodeAppSettings::load(&datadir).snapshot_loaded;
    let report = {
        let dd = datadir.clone();
        // Never beside a Fast-forward move of the chain data.
        tauri::async_runtime::spawn_blocking(move || {
            crate::fast_forward::with_disk(|| {
                btx_core::disk::reclaim_disk(&dd, &conf_path, snapshot_loaded)
            })
        })
        .await
        .map_err(|e| format!("reclaim task panicked: {e}"))?
    };
    // Invalidate the datadir-size cache so the UI reflects the reclaim now.
    *state
        .datadir_size_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = (0, None);

    if was_running {
        start_node_projected(&app, &state).await?;
    }
    Ok(report)
}

// ── Footprint: what the node costs to run right now ─────────────────────────

/// Live resource cost of the running btxd — the "it's a peaceful product"
/// numbers for the info overlay. `ps`/`tasklist` keep it dependency-free;
/// on any failure the panel just shows dashes.
#[derive(Debug, Clone, Serialize)]
pub struct NodeFootprint {
    pub running: bool,
    /// Percent of ONE core (`ps` semantics — 100 = one full core). `None`
    /// when this platform can't measure it cheaply (Windows).
    pub cpu_pct: Option<f64>,
    pub mem_mb: u64,
    /// Chain size from the cached datadir walk (0 = not measured yet).
    pub chain_mb: u64,
}

/// `ps -o %cpu=,rss= -p <pid>` → (cpu % of one core, resident KB).
#[cfg(unix)]
fn proc_stats(pid: u32) -> Option<(Option<f64>, u64)> {
    let out = std::process::Command::new("ps")
        .args(["-o", "%cpu=,rss=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut it = text.split_whitespace();
    let cpu = it.next()?.parse::<f64>().ok()?;
    let rss_kb = it.next()?.parse::<u64>().ok()?;
    Some((Some(cpu), rss_kb))
}

/// Windows: `tasklist /FI "PID eq <pid>" /FO CSV /NH` → memory from the last
/// quoted "Mem Usage" field (e.g. `"12,345 K"`; separators vary by locale).
/// There is no cheap per-process CPU% without sampling, so cpu is `None` and
/// the panel shows a dash for it.
#[cfg(windows)]
fn proc_stats(pid: u32) -> Option<(Option<f64>, u64)> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let out = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    // `"btxd.exe","1234","Console","1","12,345 K"` — the "INFO: No tasks…"
    // no-match line has no quotes, so the rsplit below yields None for it.
    let line = text.lines().find(|l| !l.trim().is_empty())?.trim();
    let mem_field = line.rsplit('"').nth(1)?;
    let kb: u64 = mem_field
        .trim_end_matches(|c: char| c == 'K' || c.is_whitespace())
        .replace([',', '.', '\u{a0}'], "")
        .parse()
        .ok()?;
    Some((None, kb))
}

#[tauri::command]
pub async fn node_footprint(state: State<'_, AppState>) -> Result<NodeFootprint, String> {
    let datadir = node_datadir();
    let running = state.rpc.lock().await.is_some();
    let stats = std::fs::read_to_string(datadir.join("btxd.pid"))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .and_then(proc_stats);
    let (cpu_pct, mem_mb) = stats.map(|(c, kb)| (c, kb / 1024)).unwrap_or((None, 0));
    let chain_mb = {
        let (cached, _) = *state
            .datadir_size_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cached
    };
    Ok(NodeFootprint {
        running,
        cpu_pct,
        mem_mb,
        chain_mb,
    })
}

#[cfg(test)]
mod stats_share_tests {
    use super::{offer_status, share_status};
    use btx_core::checkin::CheckinOutcome as O;

    /// A node counted in the stats without signing has no key, so its line
    /// must never talk about one; and the two non-failures (stored, or stored
    /// a few minutes ago) must not read as errors, the same rule offer_status
    /// follows for a node checking in every fifteen minutes.
    #[test]
    fn the_stats_line_never_mentions_a_key_and_only_failures_read_as_failures() {
        let outcomes = [
            (O::Accepted, true),
            (O::TooSoon, true),
            (O::Unavailable, false),
            (
                O::Rejected {
                    status: 422,
                    reason: "schema must be one of 2".into(),
                },
                false,
            ),
        ];
        for (outcome, delivered) in outcomes {
            let s = share_status(&outcome, "2026-10-14T00:00:00Z");
            assert_eq!(s.delivered, delivered, "{outcome:?}");
            assert!(!s.detail.to_lowercase().contains("key"), "{}", s.detail);
            assert_eq!(s.at, "2026-10-14T00:00:00Z");
            // Same verdict as the key offer for the same outcome: one POST
            // serves both lines, and they must not disagree about it.
            assert_eq!(offer_status(&outcome, "t").delivered, delivered);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        after_failed_engine_upgrade, attached_node_is_ours_to_stop, encode_powershell,
        ends_header_bootstrap, header_bootstrap_end_message, pre_launch_plan, refused_record,
        snapshot_spec, witness_started_message, AttachedTo, PreLaunchPlan, NODE_RELEASE_COMMIT,
        NODE_RELEASE_TAG,
    };

    /// `-EncodedCommand` is base64 of UTF-16LE. `Write-Output ok` encodes to
    /// this in PowerShell itself:
    /// `[Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes('Write-Output ok'))`.
    #[test]
    fn powershell_scripts_are_encoded_as_utf16le_base64() {
        assert_eq!(encode_powershell("a"), "YQA=");
        assert_eq!(
            encode_powershell("Write-Output ok"),
            "VwByAGkAdABlAC0ATwB1AHQAcAB1AHQAIABvAGsA"
        );
    }

    /// To the plugin a refused update IS no update, so the webview reports
    /// "no-update". The record must say what happened instead.
    #[test]
    fn a_refused_update_is_recorded_as_a_refusal_not_as_current() {
        let refusal = Some("refused v0.9.0: its linux-x86_64 build is signed as X".to_string());
        assert_eq!(
            refused_record("no-update", "manual: v0.6.32 is current", refusal.clone()),
            Some((
                "check-failed".to_string(),
                "manual: refused v0.9.0: its linux-x86_64 build is signed as X".to_string()
            ))
        );
        // Nothing refused: the front end's own record stands.
        assert_eq!(
            refused_record("no-update", "manual: v0.6.32 is current", None),
            None
        );
        // Any other outcome is the front end's to report.
        assert_eq!(
            refused_record("found", "manual: v0.9.0 offered", refusal),
            None
        );
    }

    /// Wrapping a Rust string literal across source lines WITHOUT a trailing
    /// `\\` keeps every space of the indentation. That is how this message
    /// first shipped, and no test, type or lint sees it — only a user does.
    #[test]
    fn the_witness_message_reads_as_one_sentence_not_as_a_broken_build() {
        for listen in ["127.0.0.1:3081", "0.0.0.0:3081"] {
            let m = witness_started_message(listen);
            assert!(!m.contains("  "), "a run of spaces in: {m:?}");
            assert!(!m.contains('\n'), "a newline in: {m:?}");
            assert!(m.contains(listen), "the address is missing from: {m:?}");
        }
        // The public one has to say the limit that stops somebody believing
        // turning this on is by itself enough to help.
        assert!(witness_started_message("0.0.0.0:3081").contains("built-in list"));
        // The loopback one has to say how to change it, since it is the default.
        assert!(witness_started_message("127.0.0.1:3081").contains("0.0.0.0"));
    }

    /// THE MINER'S NODE IS NOT OURS TO STOP.
    ///
    /// `state.launch` is armed before the holder is classified, so the
    /// attached-mode stop path is reachable while attached to another live
    /// app's btxd. Stopping there ran `btx-cli stop` against the miner's node
    /// on the shared datadir and force-killed it after the 90 s grace.
    #[test]
    fn only_another_live_apps_node_is_off_limits_to_the_stop_path() {
        assert!(!attached_node_is_ours_to_stop(Some(AttachedTo::AnotherApp)));
        // Our own previous instance, adopted after a self-update relaunch:
        // this is the case the attached stop path exists for.
        assert!(attached_node_is_ours_to_stop(Some(AttachedTo::OurOrphan)));
        // Unvouched, but claimed by no live app. Refusing here would strand
        // the datadir under something nobody will ever stop.
        assert!(attached_node_is_ours_to_stop(Some(AttachedTo::Unknown)));
        // Never attached at all: we spawned it, so it is ours.
        assert!(attached_node_is_ours_to_stop(None));
    }

    /// The header bootstrap ends with a restart, so it is ended only on a node
    /// this app may restart, and only while the marker says one is under way.
    #[test]
    fn a_header_bootstrap_is_ended_only_on_a_node_this_app_may_restart() {
        // A launch of ours that read the marker.
        assert!(ends_header_bootstrap(true, None));
        // Our own orphan after a self-update relaunch mid-bootstrap: nothing
        // else would ever take it off -connect.
        assert!(ends_header_bootstrap(true, Some(AttachedTo::OurOrphan)));
        assert!(ends_header_bootstrap(true, Some(AttachedTo::Unknown)));
        // The miner's node is never restarted on our account.
        assert!(!ends_header_bootstrap(true, Some(AttachedTo::AnotherApp)));
        // No marker, no bootstrap, whoever the node belongs to.
        for attached in [
            None,
            Some(AttachedTo::OurOrphan),
            Some(AttachedTo::Unknown),
            Some(AttachedTo::AnotherApp),
        ] {
            assert!(!ends_header_bootstrap(false, attached), "{attached:?}");
        }
    }

    /// The setup log is where a user's report of "it restarted by itself" gets
    /// answered, so both endings say what happened and what comes next.
    #[test]
    fn the_header_bootstrap_says_why_it_restarts_the_node() {
        use btx_core::node::HeaderBootstrapVerdict as V;
        let done = header_bootstrap_end_message(V::Reached, 228_106, 219_000);
        assert!(done.contains("228106") && done.contains("219000"), "{done}");
        assert!(done.contains("restarting"), "{done}");
        let gave_up = header_bootstrap_end_message(V::Stalled, 0, 219_000);
        assert!(
            gave_up.contains("gave up") && gave_up.contains("5 min"),
            "{gave_up}"
        );
        assert!(gave_up.contains("restarting"), "{gave_up}");
        for m in [&done, &gave_up] {
            assert!(!m.contains("  ") && !m.contains('\n'), "{m:?}");
        }
    }
    use btx_core::node::DatadirHolder;

    // The four things `<datadir>/btxd.pid` can turn out to mean, named so the
    // tables below read as sentences. That they carry a pid at all is the
    // 2026-09-04 change: a holder is a process, not a boolean.
    const NOTHING: DatadirHolder = DatadirHolder::Free;
    const AN_ORPHAN: DatadirHolder = DatadirHolder::OrphanedBtxd { pid: 717 };
    const ANOTHER_APPS: DatadirHolder = DatadirHolder::ManagedBtxd { pid: 717 };
    const UNNAMEABLE: DatadirHolder = DatadirHolder::Unidentifiable { pid: 717 };
    // The recheck budget, before and after it is spent.
    const FIRST_LOOK: bool = false;
    const BUDGET_SPENT: bool = true;

    // ── The tag-migration + attach decision ─────────────────────────────────
    // Regression tests for the 2026-08-12 0.6.1→0.6.2 self-update failure:
    // see `pre_launch_plan`'s doc comment for the observed sequence.

    /// Flavor A of the regression: a healthy old-binaries node answers RPC
    /// right after a tag migration. Attaching (the old behavior) silently
    /// keeps the fleet on the pre-upgrade consensus code — for 0.6.2 that
    /// meant staying wedged below Epoch-A. The upgrade start must bounce it.
    #[test]
    fn upgrade_start_restarts_a_serving_orphan_instead_of_attaching() {
        assert_eq!(
            pre_launch_plan(true, true, AN_ORPHAN, FIRST_LOOK),
            PreLaunchPlan::RestartForUpgrade
        );
    }

    /// The spec's guard: when the persisted tag already matches, the serving
    /// node runs the binaries we'd launch — plain attach stays correct.
    #[test]
    fn plain_start_attaches_when_the_tag_did_not_move() {
        assert_eq!(
            pre_launch_plan(true, false, AN_ORPHAN, FIRST_LOOK),
            PreLaunchPlan::Attach
        );
        // Managed by a live app (miner solo): also attach.
        assert_eq!(
            pre_launch_plan(true, false, ANOTHER_APPS, FIRST_LOOK),
            PreLaunchPlan::Attach
        );
    }

    /// Never bounce a node another LIVE app supervises, even for an upgrade —
    /// stopping the miner's solo node would fight its recovery supervisor.
    /// The upgrade lands on that node's next natural restart instead.
    #[test]
    fn upgrade_start_leaves_a_live_apps_node_alone() {
        assert_eq!(
            pre_launch_plan(true, true, ANOTHER_APPS, FIRST_LOOK),
            PreLaunchPlan::Attach
        );
        // Same restraint when the holder is merely unnameable: an upgrade is
        // not a reason to bounce a serving node we cannot identify. It lands
        // on that node's next restart.
        assert_eq!(
            pre_launch_plan(true, true, UNNAMEABLE, FIRST_LOOK),
            PreLaunchPlan::Attach
        );
    }

    /// Flavor B of the regression — the observed crash: the probe missed (old
    /// node busy past the RPC timeout / mid-shutdown), an orphaned btxd still
    /// held the datadir, and the old code spawned straight into the held lock.
    /// The new plan stops/waits the orphan out first — upgrade or not, and
    /// without spending the recheck budget: an orphan is proven and actionable
    /// on the first look.
    #[test]
    fn an_unmanaged_holder_without_rpc_is_stopped_and_waited_out_not_raced() {
        assert_eq!(
            pre_launch_plan(false, true, AN_ORPHAN, FIRST_LOOK),
            PreLaunchPlan::ClearStaleHolder
        );
        assert_eq!(
            pre_launch_plan(false, false, AN_ORPHAN, FIRST_LOOK),
            PreLaunchPlan::ClearStaleHolder
        );
    }

    // ── Identifying the holder, and not refusing forever ────────────────────
    // Regression tests for the 2026-09-04 stand-down on the Linux signer rig:
    // see `pre_launch_plan`'s doc comment for the observed sequence.

    /// THE REGRESSION. `btxd.pid` held 717 from a btxd that had died without
    /// cleaning up; after the restart the OS had given 717 to an unrelated
    /// process. There was no btxd on the machine and nothing on 19334, yet the
    /// old code read "a live pid" as another app's node and refused to start —
    /// every time, forever. A recycled pid holds nothing, so the plan is the
    /// only one that ends with the user having a node.
    #[test]
    fn a_recycled_pid_is_not_a_reason_to_refuse_to_start() {
        assert_eq!(
            pre_launch_plan(false, false, NOTHING, FIRST_LOOK),
            PreLaunchPlan::SpawnFresh
        );
        assert_eq!(
            pre_launch_plan(false, true, NOTHING, BUDGET_SPENT),
            PreLaunchPlan::SpawnFresh
        );
    }

    /// A live app's node that isn't answering (still starting, or busy) is not
    /// ours to stop OR to race — but the first look is not the last word. It is
    /// looked at again for the whole budget, and only a holder still proven to
    /// be another app's btxd at the end of it fails the start.
    #[test]
    fn a_live_apps_node_that_is_not_answering_is_waited_on_then_left_alone() {
        assert_eq!(
            pre_launch_plan(false, true, ANOTHER_APPS, FIRST_LOOK),
            PreLaunchPlan::RecheckHolder
        );
        assert_eq!(
            pre_launch_plan(false, false, ANOTHER_APPS, FIRST_LOOK),
            PreLaunchPlan::RecheckHolder
        );
        assert_eq!(
            pre_launch_plan(false, true, ANOTHER_APPS, BUDGET_SPENT),
            PreLaunchPlan::ManagedElsewhereNoRpc
        );
        assert_eq!(
            pre_launch_plan(false, false, ANOTHER_APPS, BUDGET_SPENT),
            PreLaunchPlan::ManagedElsewhereNoRpc
        );
    }

    /// A holder we could not name gets the same bounded benefit of the doubt,
    /// and then we launch. Standing down permanently on a pid we could not even
    /// attach a name to is how a home node stays off the network all day; a
    /// lost lock race, by contrast, announces itself and is retried.
    #[test]
    fn an_unnameable_holder_is_waited_on_then_adopted() {
        assert_eq!(
            pre_launch_plan(false, false, UNNAMEABLE, FIRST_LOOK),
            PreLaunchPlan::RecheckHolder
        );
        assert_eq!(
            pre_launch_plan(false, false, UNNAMEABLE, BUDGET_SPENT),
            PreLaunchPlan::AdoptUnprovenHolder
        );
    }

    /// The budget has to be a real wait and a bounded one. Zero rechecks is the
    /// old refuse-on-first-look behaviour; a budget of minutes turns "the miner
    /// is warming up" into an app that looks hung.
    #[test]
    fn the_holder_recheck_budget_is_bounded_and_not_zero() {
        let total = super::HOLDER_RECHECKS as u64 * super::HOLDER_RECHECK_WAIT.as_secs();
        assert!(
            super::HOLDER_RECHECKS >= 1,
            "zero rechecks restores the permanent refusal this exists to fix"
        );
        assert!(
            (10..=120).contains(&total),
            "the whole recheck budget is {total}s — long enough to be a wait, \
             short enough that a person does not read it as a hang"
        );
    }

    #[test]
    fn nothing_holding_the_datadir_spawns_fresh() {
        assert_eq!(
            pre_launch_plan(false, true, NOTHING, FIRST_LOOK),
            PreLaunchPlan::SpawnFresh
        );
        assert_eq!(
            pre_launch_plan(false, false, NOTHING, FIRST_LOOK),
            PreLaunchPlan::SpawnFresh
        );
    }

    /// A stop that runs past its grace says so, and hands the window back to
    /// whatever it showed before once it ends; a quick one never flashes the
    /// note; and a phase something else set meanwhile is left alone.
    #[tokio::test]
    async fn a_long_stop_says_so_and_then_gives_the_status_back() {
        let ms = std::time::Duration::from_millis;
        let note = super::NodePhase::Warming {
            message: super::STILL_STOPPING.to_string(),
        };
        let state = super::AppState::new();
        *state.phase.lock().await = super::NodePhase::Stopped;

        super::stop_with_note(&state, ms(500), async {}).await;
        assert_eq!(*state.phase.lock().await, super::NodePhase::Stopped);

        let during = std::sync::Mutex::new(None);
        super::stop_with_note(&state, ms(20), async {
            tokio::time::sleep(ms(120)).await;
            *during.lock().unwrap() = Some(state.phase.lock().await.clone());
        })
        .await;
        assert_eq!(during.into_inner().unwrap(), Some(note));
        assert_eq!(*state.phase.lock().await, super::NodePhase::Stopped);

        super::stop_with_note(&state, ms(20), async {
            tokio::time::sleep(ms(120)).await;
            *state.phase.lock().await = super::NodePhase::Welcome;
        })
        .await;
        assert_eq!(*state.phase.lock().await, super::NodePhase::Welcome);
    }

    // ── The catch-up help in the refresher (btx_core::catchup_assist) ──────

    fn concluded() -> btx_core::catchup_assist::CatchUpReport {
        btx_core::catchup_assist::CatchUpReport {
            lines: vec![btx_core::catchup_assist::NO_ARCHIVE_SERVES_OLD_BLOCKS.to_string()],
            no_archive_serves_old_blocks: true,
        }
    }

    /// A stopped node has no catch-up help: what the last run concluded (the
    /// card's old-blocks sentence, the Copy diagnostics lines) goes with it,
    /// as the other refresher slots do.
    #[tokio::test]
    async fn a_stop_forgets_what_the_catch_up_help_concluded() {
        let state = super::AppState::new();
        *state.catch_up_help.lock().await = concluded();
        super::stop_node_inner(&state).await;
        assert_eq!(*state.catch_up_help.lock().await, Default::default());
    }

    /// A tick that was still asking peers when the stop came must not write
    /// its run's report over the stop's reset: the next run, or a stopped
    /// node, would show the old run's old-blocks sentence. And it tells the
    /// refresher it was overtaken, so that refresher goes no further (the
    /// watchdog below it could redial on the new run's node).
    #[tokio::test]
    async fn a_tick_the_stop_overtook_does_not_write_its_report_back() {
        let state = super::AppState::new();
        // The refresher of this run, as spawn_status_refresher numbers it.
        let gen = state
            .refresher_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        assert!(
            super::keep_catch_up_report(
                &state.catch_up_help,
                &state.refresher_gen,
                gen,
                concluded()
            )
            .await,
            "still this run's refresher"
        );
        assert_eq!(*state.catch_up_help.lock().await, concluded());

        super::stop_node_inner(&state).await;
        assert!(
            !super::keep_catch_up_report(
                &state.catch_up_help,
                &state.refresher_gen,
                gen,
                concluded()
            )
            .await,
            "overtaken by the stop"
        );
        assert_eq!(*state.catch_up_help.lock().await, Default::default());
    }

    /// What the phase counts toward, after mainnet 244,000: headers stay near
    /// blocks while a node catches up, and the signed frontier on its own
    /// chain is the gap (btx_core::network_height). Measured on a test
    /// install: the app said 4,888 behind when the real gap was about 5,260.
    #[test]
    fn the_phase_counts_toward_the_network_height_once_blocks_move() {
        use btx_core::node_api::{AttestedTip, BlockchainInfo};
        let catching_up = BlockchainInfo {
            blocks: 240_000,
            headers: 244_888,
            signed_frontier: Some(AttestedTip {
                height: Some(245_260),
                on_active_chain: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(super::phase_target(&catching_up, 240_000), 245_260);
        assert_eq!(
            super::phase_target(&catching_up, 240_000).saturating_sub(240_000),
            5_260
        );
        // Still fetching headers, no block yet: the count that moves on the
        // "Counting the chain" screen is the header count, not the signers'.
        let counting = BlockchainInfo {
            blocks: 0,
            headers: 120_000,
            signed_frontier: Some(AttestedTip {
                height: Some(245_260),
                on_active_chain: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(super::phase_target(&counting, 0), 120_000);
        // A frontier on another branch is no part of this node's gap.
        let elsewhere = BlockchainInfo {
            signed_frontier: Some(AttestedTip {
                height: Some(245_260),
                on_active_chain: Some(false),
                ..Default::default()
            }),
            ..catching_up.clone()
        };
        assert_eq!(super::phase_target(&elsewhere, 240_000), 244_888);
    }

    /// The help ticks on reads that answered, and only then: a failed read
    /// handed on as an empty answer would stop it as if nothing were above
    /// the tip (no tips) or count every peer as gone (no peers), and end its
    /// conclusion without a line in the log. Never during a header bootstrap
    /// launch (plan decision 9), which ends in a restart.
    #[test]
    fn the_catch_up_help_ticks_only_on_reads_that_answered() {
        use btx_core::fork::ChainTip;
        use btx_core::node_api::{AttestedTip, PeerInfo};
        let tips = vec![ChainTip {
            height: 230_000,
            status: "headers-only".into(),
            ..Default::default()
        }];
        let peers = vec![PeerInfo {
            id: 7,
            ..Default::default()
        }];
        let frontier = AttestedTip {
            height: Some(229_990),
            ..Default::default()
        };
        let t = super::catch_up_tick(
            false,
            229_000,
            230_000,
            Some(&tips),
            Some(&peers),
            Some(&frontier),
        )
        .expect("every read answered");
        assert_eq!((t.blocks, t.headers), (229_000, 230_000));
        assert_eq!(t.tips, &tips[..]);
        assert_eq!(t.peers, &peers[..]);
        assert_eq!(t.frontier, Some(&frontier));

        // No signed frontier read yet: the help follows the best header.
        let t = super::catch_up_tick(false, 229_000, 230_000, Some(&tips), Some(&peers), None)
            .expect("a frontier is not needed");
        assert_eq!(t.frontier, None);

        // getchaintips has not answered this run yet.
        assert!(
            super::catch_up_tick(false, 229_000, 230_000, None, Some(&peers), Some(&frontier))
                .is_none()
        );
        // This tick's getpeerinfo failed.
        assert!(
            super::catch_up_tick(false, 229_000, 230_000, Some(&tips), None, Some(&frontier))
                .is_none()
        );
        // A header bootstrap launch, whatever it read.
        assert!(super::catch_up_tick(
            true,
            229_000,
            230_000,
            Some(&tips),
            Some(&peers),
            Some(&frontier)
        )
        .is_none());
    }

    /// What the watchdog is told about the signatures, from the window, the
    /// engine's live pin, the node folder's files and the last update check.
    #[test]
    fn the_signature_evidence_reads_the_pin_the_files_and_the_update_check() {
        use btx_core::node::BTX_TRUSTED_ATTESTATION_PUBKEYS as SHIPPED;
        use btx_core::watchdog::SignatureDeltas;
        let dir = tempfile::tempdir().unwrap();
        let deltas = SignatureDeltas {
            accepted: 0,
            rejected: 5_750,
            duplicates: 0,
            span_secs: 900,
        };
        let all: Vec<String> = SHIPPED.iter().map(|k| k.to_string()).collect();

        // No window yet: no evidence, whatever else holds.
        assert_eq!(
            super::signature_evidence(None, &all, dir.path(), Some("found")),
            None
        );

        let ev = super::signature_evidence(Some(deltas), &all, dir.path(), None).unwrap();
        assert_eq!(
            (ev.accepted_delta, ev.rejected_delta, ev.span_secs),
            (0, 5_750, 900)
        );
        assert_eq!(ev.shipped_keys_missing, 0);
        assert_eq!(ev.missing_explained_by, None);
        assert!(!ev.update_known);

        // An update is known only when the last check found one.
        for (outcome, known) in [
            ("found", true),
            ("install-failed", true),
            ("no-update", false),
            ("check-failed", false),
            ("installed", false),
        ] {
            let ev =
                super::signature_evidence(Some(deltas), &all, dir.path(), Some(outcome)).unwrap();
            assert_eq!(ev.update_known, known, "{outcome}");
        }

        // The engine dropped the key btx_rw.conf pins: that file is named,
        // and read only (its text is left exactly as it was).
        let rw = format!("matmultrustedpubkey={}\n", SHIPPED[3]);
        std::fs::write(dir.path().join("btx_rw.conf"), &rw).unwrap();
        let live: Vec<String> = all.iter().filter(|k| *k != SHIPPED[3]).cloned().collect();
        let ev = super::signature_evidence(Some(deltas), &live, dir.path(), None).unwrap();
        assert_eq!(ev.shipped_keys_missing, 1);
        assert_eq!(ev.missing_explained_by, Some("btx_rw.conf"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("btx_rw.conf")).unwrap(),
            rw
        );
        // In the conf instead.
        std::fs::remove_file(dir.path().join("btx_rw.conf")).unwrap();
        std::fs::create_dir_all(dir.path().join("faststart")).unwrap();
        std::fs::write(dir.path().join("faststart").join("faststart.conf"), &rw).unwrap();
        let ev = super::signature_evidence(Some(deltas), &live, dir.path(), None).unwrap();
        assert_eq!(ev.missing_explained_by, Some("faststart/faststart.conf"));
    }

    /// The archive redial runs for every verdict as before, except the key
    /// verdict, where it runs only with no authority peer at all: there a
    /// redial costs nothing and may bring a peer that relays signatures from
    /// a key this node does pin. With authority peers already connected and
    /// relaying, another dial changes nothing.
    #[test]
    fn the_key_verdict_redials_only_when_no_authority_peer_is_connected() {
        use btx_core::watchdog::{StallClass, StallVerdict};
        let v = |class| StallVerdict {
            class,
            summary: "".into(),
        };
        let keys = v(StallClass::PinsRejectEverySignature);
        assert!(super::watchdog_redials(&keys, Some(0)));
        assert!(!super::watchdog_redials(&keys, Some(3)));
        assert!(!super::watchdog_redials(&keys, None));
        for class in [
            StallClass::BodyMissing,
            StallClass::BlockFetchGated,
            StallClass::AttestationMissing,
            StallClass::NoQualifyingPeer,
            StallClass::MsghandSpin,
        ] {
            for authority in [None, Some(0), Some(3)] {
                assert!(super::watchdog_redials(&v(class), authority), "{class:?}");
            }
        }
    }

    /// The owner's decision 1: while the help concludes that no archive peer
    /// serves old blocks, the card says so on any node, ahead of the
    /// watchdog's own verdict. Otherwise the watchdog's verdict shows as
    /// before. Not while the engine warns that it cannot check blocks (a
    /// chip quarantined mid-run): that is the cause, and the card shows it
    /// (validation.ts puts `stall` first, so the old-blocks sentence would
    /// hide it).
    #[test]
    fn the_card_says_no_archive_peer_serves_old_blocks_while_the_help_concludes_it() {
        use btx_core::watchdog::{old_blocks_refused_verdict, StallClass, StallVerdict};
        let watchdog = Some(StallVerdict {
            class: StallClass::BlockFetchGated,
            summary: "the watchdog's own sentence".into(),
        });
        let refused = Some(old_blocks_refused_verdict());
        assert_eq!(super::shown_stall(true, false, watchdog.clone()), refused);
        assert_eq!(super::shown_stall(true, false, None), refused);
        assert_eq!(super::shown_stall(false, false, watchdog.clone()), watchdog);
        assert_eq!(super::shown_stall(false, false, None), None);
        // The engine cannot check blocks: its warning stands, as before.
        assert_eq!(super::shown_stall(true, true, watchdog.clone()), watchdog);
        assert_eq!(super::shown_stall(true, true, None), None);
        assert_eq!(super::shown_stall(false, true, None), None);
    }

    /// The refresher awaits the tick on its spawned task, so the tick's
    /// future has to be Send: this spawns one (`tokio::spawn` has the same
    /// `Send + 'static` bound as `tauri::async_runtime::spawn`). A node with no
    /// block yet reads nothing from the node, so the address answers nothing.
    #[tokio::test]
    async fn the_catch_up_tick_runs_on_a_spawned_task() {
        let rpc = btx_core::rpc::RpcClient::new("http://127.0.0.1:9", "user", "pass");
        let lines = tokio::spawn(async move {
            let mut catch_up = btx_core::catchup_assist::CatchUp::for_this_app();
            let tick = btx_core::catchup_assist::Tick {
                blocks: 0,
                headers: 230_000,
                tips: &[],
                peers: &[],
                frontier: None,
            };
            btx_core::catchup_assist::tick(&rpc, &mut catch_up, &tick, std::time::Instant::now())
                .await
        })
        .await
        .expect("the tick ran");
        assert!(lines.is_empty(), "{lines:?}");
    }

    /// The two quit budgets are INDEPENDENT literals, and their order is the
    /// invariant: the backstop must outlast the stop's grace, so an ordinary
    /// flush finishes while the app waits and the next start is clean. (Since
    /// 2026-09-26 a backstop that fires no longer kills btxd, it leaves it to
    /// finish; staying above the grace still spares the next start an orphan
    /// to deal with.)
    /// (`ATTACHED_STOP_GRACE` is *derived* from the managed path's grace, so
    /// the two stop paths cannot drift apart at all — that needs no test.)
    #[test]
    fn the_quit_backstop_outlasts_the_flush_it_backstops() {
        assert!(
            super::ATTACHED_STOP_GRACE < super::QUIT_GRACE,
            "stop grace {:?} must fit inside the quit backstop {:?}",
            super::ATTACHED_STOP_GRACE,
            super::QUIT_GRACE
        );
    }

    /// The keeper gate is a DENYLIST, so a pin bump silently changes its answer.
    /// It answered NO for v0.33.3-pr105b, the docs said so in the present tense,
    /// and when the pin moved to v0.34.5 the answer flipped to YES with nothing
    /// recording that anyone decided it. Assert the value this release intends,
    /// so the next bump has to look at this line.
    #[test]
    fn the_upgrade_path_never_unprunes_a_datadir_the_disk_cannot_hold() {
        use super::upgrade_conf_choice;
        use btx_core::installer::{NODE_FASTSTART_CONF, NODE_KEEPER_CONF};
        // Disk fine: the selected profile wins, whatever the datadir was.
        assert_eq!(
            upgrade_conf_choice(NODE_FASTSTART_CONF, Some(true), true),
            Some(NODE_FASTSTART_CONF)
        );
        assert_eq!(
            upgrade_conf_choice(NODE_KEEPER_CONF, Some(false), true),
            Some(NODE_KEEPER_CONF)
        );
        // Selecting keeper never needs disk: honoured even when the disk is full.
        assert_eq!(
            upgrade_conf_choice(NODE_KEEPER_CONF, Some(false), false),
            Some(NODE_KEEPER_CONF)
        );
        // Full selected, pruned datadir, no room: keep it pruned (the shipped
        // engine admits the keeper conf, so there IS a safe conf).
        assert_eq!(
            upgrade_conf_choice(NODE_FASTSTART_CONF, Some(true), false),
            Some(NODE_KEEPER_CONF)
        );
        // Full selected, already un-pruned, no room: nothing changes posture.
        assert_eq!(
            upgrade_conf_choice(NODE_FASTSTART_CONF, Some(false), false),
            Some(NODE_FASTSTART_CONF)
        );
        // Full selected, unknown posture, no room: refuse rather than guess.
        assert_eq!(upgrade_conf_choice(NODE_FASTSTART_CONF, None, false), None);
    }

    #[test]
    fn destructive_ops_are_allowed_only_for_a_node_that_is_ours_or_nobodys() {
        use super::{destructive_allowed, NodeOwnership::*};
        for ok in [OurChild, OurAdoptedOrphan, Nobody] {
            assert!(destructive_allowed(ok).is_ok(), "{ok:?}");
        }
        for refused in [
            AnotherApp,
            AttachedToUnknown,
            Warming,
            ForeignLive,
            ForeignUnknown,
        ] {
            let msg = destructive_allowed(refused).unwrap_err();
            assert!(!msg.is_empty(), "{refused:?}");
        }
        // The refusal for our own warming node must not blame the miner: that
        // wording sent people to quit an app that was not running.
        let warming = destructive_allowed(Warming).unwrap_err();
        assert!(warming.contains("still starting up"), "{warming}");
        assert!(!warming.contains("miner"), "{warming}");
    }

    #[test]
    fn a_saved_nickname_reaches_the_conf_only_through_the_validator() {
        use super::conf_nickname;
        // The Settings box validates; this is the OTHER path, the one that
        // runs on every start from a file anyone can edit.
        assert_eq!(conf_nickname("alice").as_deref(), Some("alice"));
        assert_eq!(conf_nickname("  alice  ").as_deref(), Some("alice"));
        assert_eq!(conf_nickname(""), None);
        // btxd refuses to START on these; they must never reach the conf.
        assert_eq!(conf_nickname("rig/01"), None);
        assert_eq!(conf_nickname("a(b)"), None);
        assert_eq!(conf_nickname("a\nrpcallowip=0.0.0.0/0"), None);
    }

    /// The install key `v0.34.6-3013c2c2` promises that the directory it names
    /// holds the engine at NODE_RELEASE_COMMIT. Nothing in Rust reads that
    /// constant (the guards and engine-pin.sh read the source text), so the two
    /// could drift with no compiler and no test noticing. When the key carries a
    /// qualifier AND a commit is pinned, the qualifier must be that commit's
    /// prefix; a bare key with no commit (a plain upstream tag) and a qualifier
    /// with no commit (the `-pr105b` shape) are both left alone.
    #[test]
    fn the_install_key_names_the_commit_it_installs() {
        assert!(
            NODE_RELEASE_COMMIT.is_empty()
                || (NODE_RELEASE_COMMIT.len() == 40
                    && NODE_RELEASE_COMMIT.chars().all(|c| c.is_ascii_hexdigit())),
            "NODE_RELEASE_COMMIT must be empty or a full 40-hex SHA"
        );
        if let Some((version, qualifier)) = NODE_RELEASE_TAG.split_once('-') {
            assert!(
                version
                    .strip_prefix('v')
                    .is_some_and(|rest| rest.split('.').all(|s| s.parse::<u64>().is_ok())),
                "the version part of {NODE_RELEASE_TAG} must be vMAJOR.MINOR.PATCH[.X]"
            );
            if !NODE_RELEASE_COMMIT.is_empty() {
                assert!(
                    qualifier.len() >= 7 && NODE_RELEASE_COMMIT.starts_with(qualifier),
                    "the key {NODE_RELEASE_TAG} says it holds {qualifier}, but \
                     NODE_RELEASE_COMMIT is {NODE_RELEASE_COMMIT}; move them together"
                );
            }
        }
    }

    /// btxd-windows.yml checks out btxchain/btx, so it cannot read
    /// NODE_RELEASE_COMMIT and spells the commit out twice: the dispatch
    /// default and the `BTXCHAIN_REF` fallback a push build uses. On
    /// 2026-12-20 the default moved to 6a971bc6 and the fallback stayed on
    /// 074dac16, so a push build would have built the old engine (and then
    /// failed its cryptography pin). Both must name the commit the app ships.
    #[test]
    fn the_windows_engine_build_defaults_to_the_shipped_commit() {
        if NODE_RELEASE_COMMIT.is_empty() {
            return;
        }
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../.github/workflows/btxd-windows.yml");
        let yml = std::fs::read_to_string(&path).unwrap();
        let default = yml
            .lines()
            .find(|l| l.trim_start().starts_with("default:") && l.contains('"'))
            .expect("the btxchain_ref dispatch default");
        let fallback = yml
            .lines()
            .find(|l| l.trim_start().starts_with("BTXCHAIN_REF:"))
            .expect("the BTXCHAIN_REF line");
        for (what, line) in [
            ("dispatch default", default),
            ("BTXCHAIN_REF fallback", fallback),
        ] {
            assert!(
                line.contains(NODE_RELEASE_COMMIT),
                "btxd-windows.yml's {what} must be NODE_RELEASE_COMMIT \
                 ({NODE_RELEASE_COMMIT}): {line}"
            );
        }
    }

    /// The pinned engine must start in legacy reorg mode on every host. From
    /// v0.34.12 the engine defaults to `-reorgpolicy=bounded`, which refuses
    /// the `-parkdeepreorg=0` every launch passes, and on a trusted mirror can
    /// spin holding cs_main (upstream PR 211). The launch gates the flag on
    /// the tag in the install path, so this asks the launch itself, with this
    /// build's tag in that path, rather than trusting the gate's arithmetic.
    #[test]
    fn the_pinned_engine_launches_in_legacy_reorg_mode() {
        let btxd = super::nominal_btxd_path();
        for backend in [
            btx_core::backend::Backend::Metal,
            btx_core::backend::Backend::Cuda,
            btx_core::backend::Backend::Cpu,
        ] {
            let (_, args, _) = btx_core::node::build_node_command(
                &btxd,
                std::path::Path::new("/dd"),
                std::path::Path::new("/dd/btx.conf"),
                backend,
            );
            assert!(
                args.iter().any(|a| a == "-reorgpolicy=legacy"),
                "{NODE_RELEASE_TAG} on {backend:?} launches without -reorgpolicy=legacy: {args:?}"
            );
            assert!(
                args.iter().any(|a| a == "-parkdeepreorg=0"),
                "{NODE_RELEASE_TAG} on {backend:?}: {args:?}"
            );
        }
    }

    /// The install key must parse as `vMAJOR.MINOR.PATCH…`, because three
    /// launch rules read the engine version from it and fail SAFE-BUT-SILENT
    /// when it does not: `-autoupdate=0` is dropped (btxd's own updater is ON
    /// by default on mainnet since v0.31.0, so the engine could swap itself
    /// under our pin), `-matmulrcexecution` is dropped (a CPU/CUDA host loses
    /// strict-device), and `engine_follows_network_rules` reads "untrusted".
    /// None of those shows up as an error. So ask the launch itself, with this
    /// build's key in both the nominal path and the real install-dir shape,
    /// whether all three still hold. A key like `0.35.0` (no `v`) still parses;
    /// one like `btx-035` or `rc1-…` does not, and this test is what says so.
    #[test]
    fn the_pinned_engine_launches_with_its_self_updater_off() {
        assert!(
            btx_core::node::engine_follows_network_rules(NODE_RELEASE_TAG),
            "install key {NODE_RELEASE_TAG} does not parse as v0.34.14+; keep it \
             `v<major>.<minor>.<patch>[-qualifier]` or every version-gated launch rule drops"
        );
        let mut paths = vec![super::nominal_btxd_path()];
        if let Some(dir) = btx_core::installer::install_dir(NODE_RELEASE_TAG) {
            paths.push(dir.join("bin").join("btxd"));
        }
        for btxd in &paths {
            for backend in [
                btx_core::backend::Backend::Metal,
                btx_core::backend::Backend::Cuda,
                btx_core::backend::Backend::Cpu,
            ] {
                let (_, args, _) = btx_core::node::build_node_command(
                    btxd,
                    std::path::Path::new("/dd"),
                    std::path::Path::new("/dd/btx.conf"),
                    backend,
                );
                assert!(
                    args.iter().any(|a| a == "-autoupdate=0"),
                    "{NODE_RELEASE_TAG} at {} on {backend:?} launches WITHOUT -autoupdate=0, \
                     so btxd's own mainnet updater stays on: {args:?}",
                    btxd.display()
                );
                if matches!(
                    backend,
                    btx_core::backend::Backend::Cpu | btx_core::backend::Backend::Cuda
                ) {
                    assert!(
                        args.iter().any(|a| a.starts_with("-matmulrcexecution=")),
                        "{NODE_RELEASE_TAG} at {} on {backend:?} lost -matmulrcexecution: {args:?}",
                        btxd.display()
                    );
                }
            }
        }
    }

    /// The pinned engine has SwapNet (0.34.16 and newer), so every launch must
    /// state `-swapnet=0` unless the owner switched SwapNet on (the folder's
    /// launch marker, absent here): the default is 0 at 0.34.16 and 1 at
    /// 0.34.17, and a `swapnet=1` left in a conf or in the datadir's
    /// btx_rw.conf would otherwise start it against the owner's switch.
    /// And no launch may name a model-network option: the release engine is
    /// built with -DWITH_MODELNET=OFF, which leaves `-modelnet` unregistered,
    /// and btxd exits at init on an unknown argument. The flag is gated on the
    /// tag in the install path, so this asks the launch itself, with this
    /// build's key in both the nominal path and the real install-dir shape.
    #[test]
    fn the_pinned_engine_launches_with_swapnet_off_and_the_swarm_off() {
        let mut paths = vec![super::nominal_btxd_path()];
        if let Some(dir) = btx_core::installer::install_dir(NODE_RELEASE_TAG) {
            let installed = dir.join("bin").join("btxd");
            // Asked of the installed engine outright, and not through the
            // launch that uses the same probe: the engine in this folder is
            // the release engine, built without the model network, and the
            // probe must say so. A probe that hit here would pass
            // `-modelnet=0` to an engine that refuses the argument at init,
            // on every node.
            if installed.is_file() {
                assert!(
                    !btx_core::swarm::engine_has_model_network(&installed),
                    "the probe reads {} as an engine with the model network; the \
                     {NODE_RELEASE_TAG} folder holds the release engine, which has none",
                    installed.display()
                );
            }
            paths.push(installed);
        }
        for btxd in &paths {
            for backend in [
                btx_core::backend::Backend::Metal,
                btx_core::backend::Backend::Cuda,
                btx_core::backend::Backend::Cpu,
            ] {
                let (_, args, _) = btx_core::node::build_node_command(
                    btxd,
                    std::path::Path::new("/dd"),
                    std::path::Path::new("/dd/btx.conf"),
                    backend,
                );
                assert_eq!(
                    args.iter()
                        .filter(|a| a.starts_with("-swapnet"))
                        .collect::<Vec<_>>(),
                    vec!["-swapnet=0"],
                    "{NODE_RELEASE_TAG} at {} on {backend:?} must launch with exactly \
                     -swapnet=0: {args:?}",
                    btxd.display()
                );
                // No model-network argument at all, stated and not derived:
                // the release engine does not register them and exits at
                // init on one it does not know.
                assert_eq!(
                    args.iter()
                        .filter(|a| a.starts_with("-model"))
                        .collect::<Vec<_>>(),
                    Vec::<&String>::new(),
                    "{NODE_RELEASE_TAG} at {} on {backend:?} must name no model-network \
                     option: {args:?}",
                    btxd.display()
                );
                for kept in ["-autoupdate=0", "-reorgpolicy=legacy", "-parkdeepreorg=0"] {
                    assert!(
                        args.iter().any(|a| a == kept),
                        "{NODE_RELEASE_TAG} at {} on {backend:?} lost {kept}: {args:?}",
                        btxd.display()
                    );
                }
            }
        }
    }

    #[test]
    fn the_shipped_pin_makes_a_deliberate_keeper_decision() {
        assert!(
            btx_core::installer::engine_supports_keeper_profile(NODE_RELEASE_TAG),
            "pin {NODE_RELEASE_TAG} no longer admits the keeper conf; if that is              intended, update this assertion and say so in the CHANGELOG"
        );
        // And the conf that follows from it, so the two cannot drift apart.
        assert_eq!(
            btx_core::installer::conf_for_profile("keeper", NODE_RELEASE_TAG),
            btx_core::installer::NODE_KEEPER_CONF
        );
        assert_eq!(
            btx_core::installer::conf_for_profile("full", NODE_RELEASE_TAG),
            btx_core::installer::NODE_FASTSTART_CONF
        );
    }

    /// A failed engine upgrade used to launch the installed engine whatever it
    /// was. Past block 244000 that is 0.34.12 on every 0.7.x install, which
    /// lacks the network's rules, so the start must stop and say why.
    #[test]
    fn a_failed_upgrade_never_falls_back_to_an_engine_without_the_rules() {
        let err = "not enough free disk to un-prune it";
        let refused = after_failed_engine_upgrade("v0.34.12", err)
            .expect_err("0.34.12 must not be launched past 244000");
        assert!(refused.contains(err), "the reason is kept: {refused}");
        assert!(refused.contains("v0.34.12"), "{refused}");
        assert!(refused.contains(NODE_RELEASE_TAG), "{refused}");
        assert!(refused.contains("244,000"), "{refused}");
        assert!(refused.contains("Start"), "it says how to retry: {refused}");
        assert!(!refused.contains('\u{2014}'), "{refused}");
        for old in ["v0.34.13", "v0.34.9", "v0.34.6-3013c2c2", ""] {
            assert!(after_failed_engine_upgrade(old, err).is_err(), "{old}");
        }
    }

    /// The fallback is still worth having for an engine that follows the
    /// rules: a node on a good older engine beats no node.
    #[test]
    fn a_failed_upgrade_keeps_an_engine_that_follows_the_rules() {
        for ok in ["v0.34.14", "v0.34.15", "v0.34.16"] {
            assert_eq!(
                after_failed_engine_upgrade(ok, "copy failed"),
                Ok(()),
                "{ok}"
            );
        }
    }

    /// "snapshot_spec() moves WITH this constant" was a comment, and nothing
    /// held anyone to it. Both ways of breaking it are silent. A base the
    /// engine does not compile in makes `loadtxoutset` refuse, and every fast
    /// start becomes a sync from genesis. A base below the newest one it
    /// carries leaves every new node validating blocks it did not need to.
    ///
    /// Each row is read from that tag's `src/kernel/chainparams.cpp`
    /// (mainnet `m_assumeutxo_data`): the newest base it carries that upstream
    /// also publishes a file for, unless the row says why the pin stays lower.
    /// An engine with no row fails on purpose: read its table, add the row,
    /// and move the spec with it.
    #[test]
    fn the_snapshot_pin_is_the_newest_base_the_pinned_engine_carries() {
        let version = NODE_RELEASE_TAG
            .split_once('-')
            .map_or(NODE_RELEASE_TAG, |(version, _)| version);
        let newest_published_base = match version {
            // Both stop at 203000, published as a v0.34.5 and v0.34.6 release asset.
            "v0.34.5" | "v0.34.6" => 203_000,
            // Adds 219000 beside a byte-identical 203000; upstream publishes its
            // file on the `assumeutxo-219000` pre-release only, and we mirror it.
            "v0.34.9" => 219_000,
            // Keeps 219000 byte-identical and adds 228000 (chainparams.cpp:1063,
            // :1286-1295), published on upstream's `assumeutxo-228000`
            // pre-release. The pin stays on 219000 for 0.7.0 on purpose: there
            // is no mirror of the 228000 file yet, and 228000 sits above the
            // refused block at 227313, which
            // the_pinned_compiled_base_is_below_every_refused_block forbids
            // until a compiled load checks for refused blocks after loading.
            "v0.34.12" => 219_000,
            // Adds no base: chainparams.cpp at 476f3f23 changes only the
            // 244000 activation constants, so 219000 and 228000 stand as on
            // 0.34.12, and the pin stays on 219000 for the same reasons.
            "v0.34.15" => 219_000,
            // Adds no base either: chainparams.cpp at 074dac16 differs from
            // 476f3f23 only in `vModelSeeds.clear()` and the `consteval_ctor`
            // spelling of the rows' shielded commitments. The newest base it
            // carries is still 228000, and the pin stays on 219000 for the
            // same reasons as on 0.34.12.
            "v0.34.16" => 219_000,
            // Adds no base: chainparams.cpp at 6a971bc6 is byte-identical to
            // 074dac16 (`git diff 074dac16 6a971bc6 -- src/kernel/` is empty).
            // The newest base is still 228000, and the pin stays on 219000.
            "v0.34.18" => 219_000,
            other => panic!(
                "no record of the assumeutxo bases {other} carries: read `git show \
                 {other}:src/kernel/chainparams.cpp` (m_assumeutxo_data), add its row \
                 here, and move snapshot_spec() with it"
            ),
        };
        assert_eq!(
            snapshot_spec().anchor_height,
            newest_published_base,
            "snapshot_spec() must sit on the newest published base engine \
             {NODE_RELEASE_TAG} compiles in"
        );
    }

    /// `btx_core::snapshot` does not check for refused blocks after a
    /// compiled load the engine answered for, and takes one nobody answered
    /// for with no snapshot chainstate to show as loading nothing. Both are
    /// safe only while the pinned base sits below every block the app
    /// refuses: right after the load the chain reaches none of them. An
    /// engine bump that moves the pin to or past one of them fails here until
    /// the compiled load checks for refused blocks after it, as a signed load
    /// does.
    #[test]
    fn the_pinned_compiled_base_is_below_every_refused_block() {
        use btx_core::known_invalid::{HELD_BRANCHES, KNOWN_INVALID_BLOCKS};
        let refused: Vec<u64> = KNOWN_INVALID_BLOCKS
            .iter()
            .map(|b| b.height)
            .chain(HELD_BRANCHES.iter().map(|h| h.height))
            .collect();
        assert!(
            !refused.is_empty(),
            "no refused blocks: this test checks nothing"
        );
        let anchor = snapshot_spec().anchor_height;
        for height in refused {
            assert!(
                anchor < height,
                "the pinned base {anchor} is not below the refused block at {height}: \
                 check for refused blocks after a compiled load before moving the pin"
            );
        }
    }

    /// First-run setup aborts when the snapshot download fails, so the file the
    /// pin names has to stay where the pin says for as long as a release that
    /// carries the pin is installed. Upstream published 219000 only on a
    /// pre-release it can edit or delete without a new tag, so the app
    /// downloads a byte-identical copy from our own releases repo instead. The
    /// SHA gate makes the host irrelevant to integrity; this test makes it a
    /// decision rather than whatever URL upstream's manifest happened to print.
    #[test]
    fn the_pinned_snapshot_downloads_from_a_host_we_control() {
        let url = snapshot_spec().url;
        assert!(
            url.starts_with("https://github.com/MendeMatthias/EasyBTX-releases/releases/download/"),
            "{url} is not on EasyBTX-releases: mirror the file there (same bytes, same \
             SHA-256) and pin the copy, or change this test on purpose"
        );
    }

    /// The one fact about the pin no offline test can check is that the file
    /// is still there, and first-run setup aborts when this download fails.
    /// The pin names our mirror (the test above says why), which is a
    /// pre-release like upstream's and can be deleted by hand just as easily.
    /// Kept out of CI on purpose, for the reason ci.yml gives for not staging
    /// the engine there. Run it before cutting a release:
    ///
    /// ```text
    /// cargo test --locked the_pinned_snapshot_is_still_published -- --ignored
    /// ```
    ///
    /// Passed on 2026-09-23 against upstream's `assumeutxo-219000` (9151135
    /// bytes), before the pin moved to the mirror.
    #[tokio::test]
    #[ignore]
    async fn the_pinned_snapshot_is_still_published_byte_for_byte() {
        let spec = snapshot_spec();
        let dir = tempfile::tempdir().unwrap();
        btx_core::snapshot::download_snapshot(&spec, dir.path(), &|_| {})
            .await
            .unwrap_or_else(|e| panic!("{}: {e}", spec.url));
        assert!(
            btx_core::snapshot::snapshot_file_matches_spec(&spec, dir.path()),
            "downloaded, but not the pinned size and digest: {}",
            spec.url
        );
    }

    #[test]
    fn proc_stats_reads_our_own_process() {
        let (cpu, rss_kb) = super::proc_stats(std::process::id()).expect("stats for our own pid");
        #[cfg(unix)]
        assert!(cpu.expect("unix measures cpu%") >= 0.0);
        #[cfg(windows)]
        assert!(cpu.is_none(), "windows reports no cheap per-process cpu%");
        assert!(rss_kb > 0, "a live process has resident memory");
    }
}

/// Remove the node's chain data entirely and return the app to the setup
/// screen — the "give me my disk back" lever for a full chain measured at
/// ~124 GiB (see setup.rs::MEASURED_CHAIN_PAYLOAD_GIB).
/// Stops the node gracefully first, deletes the chain dirs (btx-core's
/// remove_node_data: blocks/chainstate/indexes/faststart + debug.log — never
/// wallets or the miner's state) plus the node's sidecar files, and resets
/// setup_complete so the wizard runs a clean re-setup whenever the user wants
/// the node again.
#[tauri::command]
pub async fn remove_node_data_now(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<btx_core::disk::ReclaimReport, String> {
    let datadir = node_datadir();
    // Ownership first, before the stop: in attach mode stop_node_inner is NOT
    // a no-op, it gracefully stops and then force-kills the attached node, so
    // the order here is what keeps another app's btxd out of the delete.
    destructive_allowed(node_ownership(&state, &datadir).await)?;
    // Not while a Fast-forward run is under way or recorded: this removes
    // chain data in place, and the run's record says what is where
    // (controller note 2c). The one exception is a run whose old chain
    // cannot come back (review M6). Asked again below, with the datadir to
    // itself.
    if crate::fast_forward::removal_waits() {
        return Err(crate::fast_forward::REMOVE_WAITS.to_string());
    }
    stop_node_inner(&state).await;

    let removed = {
        let dd = datadir.clone();
        tauri::async_runtime::spawn_blocking(move || {
            crate::fast_forward::with_disk(|| remove_node_files(&dd))
        })
        .await
        .map_err(|e| format!("removal task panicked: {e}"))?
    };
    let report = match removed {
        Ok(report) => report,
        Err(e) => {
            set_phase(&app, &state, NodePhase::Stopped).await;
            return Err(e);
        }
    };

    // Back to factory: the wizard owns the next setup. Explorer mode's
    // txindex flag resets too (its index was just deleted with the chain).
    NodeAppSettings::update(&datadir, |s| {
        s.setup_complete = false;
        s.snapshot_loaded = false;
        s.txindex_enabled = false;
    });
    *state
        .datadir_size_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = (0, None);
    set_phase(&app, &state, NodePhase::Welcome).await;
    Ok(report)
}

/// [`remove_node_data_now`]'s part on disk, with the node stopped and the
/// datadir to itself (`crate::fast_forward::with_disk`). Refused while a
/// Fast-forward run is under way or recorded, except one whose old chain
/// cannot come back, which is given up first
/// (`crate::fast_forward::clear_for_removal`); otherwise the chain data, the
/// node's sidecars, and the old chain data a finished, undone or given-up
/// run left. A read-block recovery is given up with it: its record, outcome
/// and dated folders go (`btx_core::read_block_recovery::give_up`).
fn remove_node_files(dd: &Path) -> Result<btx_core::disk::ReclaimReport, String> {
    crate::fast_forward::clear_for_removal(dd)?;
    let mut report = btx_core::disk::remove_node_data(dd);
    // Node sidecars btx-core's helper leaves behind (it serves the
    // miner's lite-pool too): snapshot-era dirs + p2p/mempool state +
    // this app's node logs. All rebuilt by a fresh setup.
    for name in ["chainstate_snapshot", "shielded_state"] {
        let dir = dd.join(name);
        if dir.is_dir() {
            let bytes = btx_core::disk::dir_size_bytes(&dir);
            if std::fs::remove_dir_all(&dir).is_ok() {
                report.freed_mb += bytes / (1024 * 1024);
                report.items.push(name.to_string());
            }
        }
    }
    for name in [
        "mempool.dat",
        "peers.dat",
        "banlist.json",
        "fee_estimates.dat",
        "easybtx-node.log",
        "easybtx-node.log.prev",
        "btxd.pid",
    ] {
        let f = dd.join(name);
        if let Ok(meta) = std::fs::metadata(&f) {
            let bytes = meta.len();
            if std::fs::remove_file(&f).is_ok() {
                report.freed_mb += bytes / (1024 * 1024);
            }
        }
    }
    // The read-block recovery is given up with the chain it set aside: a
    // record left would let a later failed launch's roll-back move the old
    // chain back over this removal (final review I1).
    let bytes = btx_core::read_block_recovery::give_up(dd);
    if bytes > 0 {
        report.freed_mb += bytes / (1024 * 1024);
        report.items.push(format!(
            "data set aside after a known engine error ({} MB)",
            bytes / (1024 * 1024)
        ));
    }
    // Old chain data a Fast-forward set aside, when no run needs it (a
    // finish or a sweep that was cut off, or a run given up above).
    let bytes = crate::fast_forward::sweep_measured(dd);
    if bytes > 0 {
        report.freed_mb += bytes / (1024 * 1024);
        report.items.push(format!(
            "chain data set aside by Fast-forward ({} MB)",
            bytes / (1024 * 1024)
        ));
    }
    Ok(report)
}

/// Open the network-wide stats page (easybtx.com/stats) in the default
/// browser. Fixed URL on purpose: the webview never chooses what to open,
/// so there is no arbitrary-URL surface.
///
/// It opened btxprice.com/stats until 0.7.11. Measured 2026-10-12 02:30 UTC:
/// btxprice.com resolves (104.248.108.126) and times out on port 443, while
/// easybtx.com/stats answers 200 with the chain height, the node census, the
/// pools and the fork timeline.
#[tauri::command]
pub async fn open_global_stats() -> Result<(), String> {
    const URL: &str = "https://easybtx.com/stats";
    btx_core::platform::open_url(URL).map_err(|e| format!("couldn't open the stats page: {e}"))
}

/// Open the official BTX community Telegram group in the default browser.
/// The BTX core group set it up on 2026-10-26 with entry/anti-spam
/// protection; this is its public entry link, never a private t.me/+ invite.
/// Fixed URL, same rule as `open_global_stats`.
#[tauri::command]
pub async fn open_btx_community() -> Result<(), String> {
    const URL: &str = "https://t.me/BTX_COMMUNITY_ENTRY";
    btx_core::platform::open_url(URL).map_err(|e| format!("couldn't open the community link: {e}"))
}

#[cfg(test)]
mod signed_start_tests {
    use super::{
        abandon_mirror_load, after_load_plan, chain_outgrew_first_load, clear_mirror_marker,
        ends_orphaned_mirror_launch, fails_the_run, first_load_settled, honour_pending_set_aside,
        honour_pending_set_aside_at, key_line_goes_back, mark_first_load_if_fresh,
        mark_set_aside_pending, mirror_launch_available, mirror_launch_failed,
        mirror_load_end_message, mirror_load_step, mirror_load_wanted_here, nominal_btxd_path,
        prepared_within, refused_load_message, run_failure_reason, run_load_missed,
        runs_mirror_load, set_aside_pending, set_aside_refused_snapshot_at, set_aside_waits,
        set_aside_will_move, settle_first_load, signed_load_failed, signed_load_for,
        signer_after_chip_refusal, signer_for_launch, signing_key_the_app_does_not_manage,
        snapshot_base, write_signer_key_line, AfterLoad, AfterRefusal, AttachedTo, MirrorLoadStep,
        MIRROR_LOAD_ENABLED, PREPARE_START_DEADLINE, SET_ASIDE_STUCK,
    };
    use crate::state::NodeAppSettings;
    use btx_core::attested_snapshot::PairKind;
    use btx_core::backend::Backend;
    use btx_core::confirmed_load::LoadError;
    use btx_core::node;
    use btx_core::snapshot::{SignedLoad, SnapshotOutcome};
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn each_launch_makes_the_signed_load_its_node_can_make() {
        assert_eq!(
            signed_load_for(true, false, false, false),
            SignedLoad::SignedOnly
        );
        assert_eq!(
            signed_load_for(true, true, true, false),
            SignedLoad::SignedOnly
        );
        assert_eq!(
            signed_load_for(false, true, false, false),
            SignedLoad::Mirror
        );
        assert_eq!(
            signed_load_for(false, true, true, false),
            SignedLoad::None,
            "a mirror whose signed load failed this run takes the compiled one"
        );
        assert_eq!(
            signed_load_for(false, false, false, false),
            SignedLoad::None
        );
        // Fast-forward: a mirror loads the signed pair or nothing, and the
        // driver rolls back on nothing; a validating node's ordinary launch
        // loads nothing signed (its mirror launch does).
        assert_eq!(
            signed_load_for(false, true, true, true),
            SignedLoad::SignedOnly
        );
        assert_eq!(signed_load_for(false, false, false, true), SignedLoad::None);
    }

    /// Review M5: a run's loads are signed-only for both host kinds. The
    /// ordinary launch of a node that checks blocks, during a run whose
    /// mirror launch was skipped and with nothing loaded, loads nothing (not
    /// the compiled snapshot) and hands the driver the failure at once. The
    /// launch after a mirror launch that loaded, a mirror launch itself, a
    /// node that follows signatures (its signed-only load decides), and any
    /// launch outside a run go on as before.
    #[test]
    fn a_run_whose_mirror_launch_was_skipped_fails_at_once() {
        assert!(run_load_missed(true, false, false, false));
        assert!(
            !run_load_missed(true, false, false, true),
            "after the mirror launch"
        );
        assert!(
            !run_load_missed(true, false, true, false),
            "the mirror launch"
        );
        assert!(
            !run_load_missed(true, true, false, false),
            "follows signatures"
        );
        for (follows, mirror, loaded) in [
            (false, false, false),
            (false, false, true),
            (true, false, false),
            (false, true, false),
        ] {
            assert!(
                !run_load_missed(false, follows, mirror, loaded),
                "no run: {follows} {mirror} {loaded}"
            );
        }
    }

    /// During Fast-forward every load that comes to nothing, or to a
    /// snapshot the app refuses, is the driver's to undo, on any launch;
    /// one a stop or another start got to first is not (the stop ended it,
    /// not the pair). What the window then says is plain: the load's own
    /// text stays in the log.
    #[test]
    fn a_load_that_fails_during_a_run_goes_to_the_driver() {
        let none = SnapshotOutcome::NotLoaded("HTTP 404 from https://x".into());
        for failed in [none.clone(), held(), compiled_held()] {
            assert!(fails_the_run(true, &failed, false), "{failed:?}");
            assert!(
                !fails_the_run(true, &failed, true),
                "superseded: {failed:?}"
            );
            assert!(!fails_the_run(false, &failed, false), "no run: {failed:?}");
            let why = run_failure_reason(&failed);
            assert!(!why.contains("404") && !why.contains("227313"), "{why}");
            assert!(!why.contains('\u{2014}') && !why.ends_with('.'), "{why}");
        }
        for loaded in [
            SnapshotOutcome::SignedLoaded { height: 232_000 },
            SnapshotOutcome::AlreadyLoaded,
            SnapshotOutcome::CompiledLoaded,
        ] {
            assert!(!fails_the_run(true, &loaded, false), "{loaded:?}");
        }
    }

    /// Controller note 2c and review minor 5: Remove node data asks the
    /// datadir it removes from whether a Fast-forward run is recorded there,
    /// and waits while one is; otherwise it also takes the old chain data a
    /// finished run left.
    #[test]
    fn remove_node_data_waits_for_a_recorded_run_in_its_own_datadir() {
        let dir = synced_validating_datadir();
        let d = dir.path();
        btx_core::fast_forward::set_aside(
            d,
            232_000,
            btx_core::fast_forward::Before::default(),
            100,
        )
        .unwrap();
        assert_eq!(
            super::remove_node_files(d).unwrap_err(),
            crate::fast_forward::REMOVE_WAITS
        );
        assert!(
            d.join("fast-forward-100/blocks").exists(),
            "nothing removed"
        );

        let dir = synced_validating_datadir();
        let d = dir.path();
        std::fs::create_dir_all(d.join("fast-forward-7/blocks")).unwrap();
        std::fs::write(d.join("fast-forward-7/blocks/old"), vec![0u8; 4096]).unwrap();
        let report = super::remove_node_files(d).unwrap();
        assert!(!d.join("blocks").exists());
        assert!(!d.join("fast-forward-7").exists());
        assert!(
            report.items.iter().any(|i| i.contains("Fast-forward")),
            "{:?}",
            report.items
        );

        // Review M6: a run whose old chain cannot come back, once given up
        // (`crate::fast_forward::clear_for_removal`), leaves its dated
        // folder to this removal, with the new chain.
        let dir = synced_validating_datadir();
        let d = dir.path();
        let r = btx_core::fast_forward::set_aside(
            d,
            232_000,
            btx_core::fast_forward::Before::default(),
            100,
        )
        .unwrap();
        std::fs::create_dir_all(d.join("blocks")).unwrap();
        std::fs::write(d.join(&r.aside).join("blocks/old"), vec![0u8; 4096]).unwrap();
        std::fs::remove_dir_all(d.join(&r.aside).join("chainstate")).unwrap();
        btx_core::fast_forward::abandon(d).unwrap();
        let report = super::remove_node_files(d).unwrap();
        assert!(!d.join("blocks").exists());
        assert!(!d.join(&r.aside).exists());
        assert!(
            report.items.iter().any(|i| i.contains("Fast-forward")),
            "{:?}",
            report.items
        );
    }

    /// Final review I1: Remove node data with a read-block recovery step
    /// recorded takes its dated folder, record and outcome with the chain,
    /// so a later failed launch's roll-back cannot bring the old chain back.
    #[test]
    fn remove_node_data_gives_the_read_block_recovery_up() {
        let dir = synced_validating_datadir();
        let d = dir.path();
        let r = btx_core::read_block_recovery::begin(
            d,
            btx_core::read_block_recovery::Next::SetAsideChainData { signatures: true },
            btx_core::fast_forward::Before::default(),
            100,
        )
        .unwrap();
        std::fs::write(d.join(&r.aside).join("blocks/old"), vec![0u8; 4096]).ok();
        let report = super::remove_node_files(d).unwrap();
        assert!(!d.join(&r.aside).exists());
        assert!(btx_core::read_block_recovery::read_record(d)
            .unwrap()
            .is_none());
        assert!(
            report
                .items
                .iter()
                .any(|i| i.contains("known engine error")),
            "{:?}",
            report.items
        );
        assert!(btx_core::read_block_recovery::roll_back(d)
            .unwrap()
            .is_none());
    }

    /// Controller note 1 (a): Fast-forward sets `blocks/` aside, and the
    /// start path must not read that as a fresh chain: a run is no first
    /// load. A validating node still gets the one mirror launch that loads
    /// the run's snapshot, once its header bootstrap made `blocks/` again.
    #[test]
    fn a_run_is_no_first_load_but_still_gets_its_mirror_launch() {
        let btxd = nominal_btxd_path();
        let dir = synced_validating_datadir();
        let d = dir.path();
        btx_core::fast_forward::set_aside(
            d,
            232_000,
            btx_core::fast_forward::Before::default(),
            100,
        )
        .unwrap();
        assert!(!d.join("blocks").exists());
        mark_first_load_if_fresh(d);
        assert!(!NodeAppSettings::load(d).first_load_pending);
        std::fs::create_dir_all(d.join("blocks")).unwrap();
        assert!(mirror_load_wanted_here(&btxd, d, Backend::Metal));
        btx_core::fast_forward::restore(d).unwrap();
        assert!(!mirror_load_wanted_here(&btxd, d, Backend::Metal));
    }
    #[test]
    fn the_end_of_a_mirror_launch_says_what_happens_next() {
        let loaded = mirror_load_end_message(&SnapshotOutcome::SignedLoaded { height: 232_000 });
        assert!(
            loaded.contains("232000") && loaded.contains("check new blocks itself"),
            "{loaded}"
        );
        let none = mirror_load_end_message(&SnapshotOutcome::NotLoaded("HTTP 404".into()));
        assert!(
            none.contains("HTTP 404") && none.contains("compiled"),
            "{none}"
        );
        let held = mirror_load_end_message(&SnapshotOutcome::HeldRootOnChain("block x".into()));
        assert!(held.contains("aside"), "{held}");
        for m in [loaded, none, held] {
            assert!(!m.contains('\u{2014}'), "no em-dash: {m}");
        }
    }

    fn held() -> SnapshotOutcome {
        SnapshotOutcome::HeldRootOnChain(
            LoadError::HeldRootOnChain {
                height: 227_313,
                root: "ab".repeat(32),
            }
            .to_string(),
        )
    }

    fn compiled_held() -> SnapshotOutcome {
        SnapshotOutcome::CompiledHeldRootOnChain(
            LoadError::EngineUnanswered("error: Could not connect to the server".into())
                .to_string(),
        )
    }

    /// A datadir that holds a chain: `blocks/` and `chainstate/` exist
    /// (every node has both), no snapshot loaded, and nothing says its first
    /// load is still to come. What a 0.6.x validator looks like.
    fn synced_validating_datadir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("blocks")).unwrap();
        std::fs::create_dir_all(dir.path().join("chainstate")).unwrap();
        dir
    }

    /// A datadir this version set up and has just run the header bootstrap
    /// for: the same folders, and its first load is still to come.
    fn fresh_validating_datadir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        mark_first_load_if_fresh(dir.path());
        std::fs::create_dir_all(dir.path().join("blocks")).unwrap();
        std::fs::create_dir_all(dir.path().join("chainstate")).unwrap();
        dir
    }

    /// Controller note 3: at most one stop, set-aside and restart for a
    /// refused load per app run. A second refused load is logged and the
    /// node keeps running; and after one, no mirror launch begins either, so
    /// no later launch in the run can need another.
    #[test]
    fn a_second_refused_load_in_one_run_does_not_restart_the_node() {
        for refused in [held(), compiled_held()] {
            assert_eq!(
                after_load_plan(false, &refused, false, true),
                AfterLoad::Restart { set_aside: true },
                "{refused:?}"
            );
            assert_eq!(
                after_load_plan(false, &refused, true, true),
                AfterLoad::LeaveRunning,
                "{refused:?}"
            );
            let m = refused_load_message(&refused, AfterRefusal::KeepRunning).unwrap();
            assert!(m.contains("keeps running"), "{m}");
            assert!(!m.contains('\u{2014}'), "no em-dash: {m}");
        }
        assert_eq!(
            refused_load_message(&SnapshotOutcome::CompiledLoaded, AfterRefusal::KeepRunning),
            None
        );
        for fresh_marker in [false, true] {
            assert_eq!(
                mirror_load_step(true, true, false, fresh_marker),
                MirrorLoadStep::Skip
            );
        }
    }

    /// Controller note 2: a compiled load the engine may hold and the app
    /// cannot vouch for is stopped and set aside exactly like a signed one,
    /// but it is not a failed signed load, and the log says which it was.
    #[test]
    fn a_refused_compiled_load_is_set_aside_but_not_called_a_signed_one() {
        assert_eq!(
            after_load_plan(false, &compiled_held(), false, true),
            after_load_plan(false, &held(), false, true)
        );
        assert!(signed_load_failed(false, &held(), false));
        assert!(!signed_load_failed(false, &compiled_held(), false));
        for next in [
            AfterRefusal::RestartNow,
            AfterRefusal::KeepRunning,
            AfterRefusal::AtNextLaunch,
        ] {
            let signed = refused_load_message(&held(), next).unwrap();
            assert!(signed.starts_with("signed snapshot load"), "{signed}");
            let compiled = refused_load_message(&compiled_held(), next).unwrap();
            assert!(compiled.starts_with("compiled snapshot load"), "{compiled}");
            assert!(!compiled.contains("signed"), "{compiled}");
            for m in [signed, compiled] {
                assert!(!m.contains('\u{2014}'), "no em-dash: {m}");
            }
        }
        // A validating node's mirror launch makes only a signed load, and
        // says so.
        let end = mirror_load_end_message(&held());
        assert!(end.contains("signed snapshot aside"), "{end}");
    }

    /// Controller note 1: a check after the load that went unanswered is
    /// treated as a refused block on the chain: same plan, and the chain
    /// data goes aside the same way.
    #[test]
    fn a_post_load_check_unavailable_sets_the_chain_data_aside_like_a_held_root() {
        let unavailable = SnapshotOutcome::HeldRootOnChain(
            LoadError::PostLoadCheckUnavailable {
                height: 227_313,
                root: "ab".repeat(32),
                why: "connection refused".into(),
            }
            .to_string(),
        );
        for mirror_load_launch in [true, false] {
            assert_eq!(
                after_load_plan(mirror_load_launch, &unavailable, false, true),
                after_load_plan(mirror_load_launch, &held(), false, true)
            );
            assert_eq!(
                after_load_plan(mirror_load_launch, &unavailable, false, true),
                AfterLoad::Restart { set_aside: true }
            );
            assert_eq!(
                signed_load_failed(mirror_load_launch, &unavailable, false),
                signed_load_failed(mirror_load_launch, &held(), false)
            );
        }
        let dir = fresh_validating_datadir();
        let snap = dir.path().join("chainstate_snapshot");
        std::fs::create_dir_all(&snap).unwrap();
        std::fs::write(snap.join("attested_assumeutxo"), b"x").unwrap();
        NodeAppSettings::update(dir.path(), |s| s.snapshot_loaded = true);
        node::begin_mirror_load(dir.path(), PairKind::Confirmed, 232_000).unwrap();
        super::finish_load(dir.path(), true).unwrap();
        assert!(!snap.exists(), "the refused chainstate is set aside");
        let aside: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("chainstate_snapshot.refused-")
            })
            .collect();
        assert_eq!(aside.len(), 1);
        assert!(!NodeAppSettings::load(dir.path()).snapshot_loaded);
        assert!(!node::mirror_load_marker_exists(dir.path()));
    }

    /// A validating node never stays a mirror: its one mirror launch ends
    /// in a restart whatever the load came to, and setting aside only what
    /// the app refuses. Anything but a load on that launch is a failed
    /// signed load, so nothing tries again until the app restarts.
    #[test]
    fn a_mirror_launch_always_ends_with_a_validating_restart() {
        let outcomes = [
            (
                SnapshotOutcome::SignedLoaded { height: 232_000 },
                false,
                false,
            ),
            (SnapshotOutcome::AlreadyLoaded, false, false),
            (SnapshotOutcome::NotLoaded("HTTP 404".into()), false, true),
            (held(), true, true),
        ];
        for (outcome, set_aside, failed) in outcomes {
            for restarted_this_run in [false, true] {
                assert_eq!(
                    after_load_plan(true, &outcome, restarted_this_run, true),
                    AfterLoad::Restart { set_aside },
                    "{outcome:?}"
                );
            }
            assert_eq!(
                signed_load_failed(true, &outcome, false),
                failed,
                "{outcome:?}"
            );
        }
        // An ordinary launch acts only on what it must set aside.
        for outcome in [
            SnapshotOutcome::SignedLoaded { height: 232_000 },
            SnapshotOutcome::AlreadyLoaded,
            SnapshotOutcome::CompiledLoaded,
            SnapshotOutcome::NotLoaded("no snapshot.dat".into()),
        ] {
            assert_eq!(
                after_load_plan(false, &outcome, false, true),
                AfterLoad::Nothing
            );
            assert!(!signed_load_failed(false, &outcome, false), "{outcome:?}");
        }
    }

    /// Controller note 4 (e): a fresh marker that cannot be removed stops
    /// the restart with a plain sentence, so the node is never started again
    /// as a mirror by mistake. A stale one (or one nothing can read) makes no
    /// launch a mirror, so it blocks nothing.
    #[test]
    fn a_marker_that_will_not_go_stops_the_restart() {
        let dir = fresh_validating_datadir();
        node::begin_mirror_load(dir.path(), PairKind::Confirmed, 232_000).unwrap();
        super::finish_load(dir.path(), false).unwrap();
        assert!(!node::mirror_load_marker_exists(dir.path()));

        // A directory where the marker should be: removing it as a file
        // fails, and nothing reads it as a pending launch.
        let unreadable = fresh_validating_datadir();
        let marker = unreadable.path().join(".load-snapshot-as-mirror");
        std::fs::create_dir_all(marker.join("held")).unwrap();
        assert!(node::mirror_load_marker_exists(unreadable.path()));
        assert_eq!(clear_mirror_marker(unreadable.path()), Ok(()));
        assert_eq!(super::finish_load(unreadable.path(), false), Ok(()));

        // A stale marker that cannot be removed blocks nothing either.
        let stale = fresh_validating_datadir();
        std::fs::write(
            stale.path().join(".load-snapshot-as-mirror"),
            r#"{"height":232000,"written_at":1000}"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let set = |mode| {
                std::fs::set_permissions(stale.path(), std::fs::Permissions::from_mode(mode))
                    .unwrap()
            };
            set(0o555);
            let result = clear_mirror_marker(stale.path());
            set(0o755);
            assert_eq!(result, Ok(()));

            // A fresh one that cannot be removed: the start stops. (Running
            // as root, the folder's mode does not stop the removal, and there
            // is nothing to check.)
            let stuck = fresh_validating_datadir();
            node::begin_mirror_load(stuck.path(), PairKind::Confirmed, 232_000).unwrap();
            let set = |mode| {
                std::fs::set_permissions(stuck.path(), std::fs::Permissions::from_mode(mode))
                    .unwrap()
            };
            set(0o555);
            let result = super::finish_load(stuck.path(), false);
            let still_there = node::mirror_load_marker_exists(stuck.path());
            set(0o755);
            if still_there {
                let e = result.unwrap_err();
                assert!(e.contains("data folder"), "{e}");
                assert!(!e.contains('\u{2014}'), "no em-dash: {e}");
            }
        }
    }

    /// Controller note 4 (a) and (b): the load launch takes the key out of
    /// the conf (a mirror holding a key dies at init), but the host's
    /// lasting role stays "checks blocks itself", so the window never says
    /// it cannot sign.
    #[test]
    fn the_load_launch_takes_the_key_out_but_keeps_the_role() {
        let dir = fresh_validating_datadir();
        let btxd = nominal_btxd_path();
        let decide = |dir: &std::path::Path| {
            signer_for_launch(
                true,
                node::host_follows_signatures(&btxd, dir, Backend::Metal),
                node::launches_as_mirror(&btxd, dir, Backend::Metal),
            )
        };
        assert_eq!(decide(dir.path()), (true, true), "an ordinary launch");
        node::begin_mirror_load(dir.path(), PairKind::Confirmed, 232_000).unwrap();
        assert_eq!(decide(dir.path()), (true, false), "the load launch");
        // A host that follows signatures: never a key, and the window says so.
        assert_eq!(signer_for_launch(true, true, true), (false, false));
        // The switch off: no key anywhere.
        assert_eq!(signer_for_launch(false, false, false), (true, false));
    }

    /// Controller note 4 (a) and (b), in the code: the marker is decided
    /// before the signer block reads `launches_as_mirror` and writes the key
    /// line, and the lasting-role callers ask `host_follows_signatures`.
    #[test]
    fn the_mirror_launch_is_decided_before_the_signing_key_goes_in_or_out() {
        let src = include_str!("commands.rs");
        let body = src
            .split("pub(crate) async fn start_node_inner(")
            .nth(1)
            .and_then(|s| s.split("\nasync fn spawn_node_with_lock_retry(").next())
            .unwrap();
        let prepare = body.find("prepare_mirror_load(app, state").unwrap();
        let mirror = body.find("node::launches_as_mirror(&paths.btxd").unwrap();
        let key_line = body.find("write_signer_key_line(").unwrap();
        assert!(prepare < mirror && prepare < key_line);
        let role = body
            .find("node::host_follows_signatures(&paths.btxd")
            .unwrap();
        assert!(
            role < body
                .find("*state.signer_applies_here.lock().await =")
                .unwrap()
        );
        let lib = include_str!("lib.rs");
        assert!(lib.contains("node::host_follows_signatures("));
        assert!(!lib.contains("node::launches_as_mirror("));
    }

    /// Controller note 4 (a): a signing key the app does not manage (one in
    /// btx_rw.conf, or a kind the app never writes) would stop the mirror
    /// launch at init, so there is none: the node starts validating.
    #[test]
    fn a_signing_key_the_app_does_not_manage_keeps_the_node_off_the_mirror_launch() {
        let dir = fresh_validating_datadir();
        let rw = dir.path().join("btx_rw.conf");
        let conf = dir.path().join("faststart").join("faststart.conf");
        std::fs::create_dir_all(conf.parent().unwrap()).unwrap();
        assert!(!signing_key_the_app_does_not_manage(dir.path()));
        // The app's own line in its own conf: the start path takes it out.
        std::fs::write(
            &conf,
            "matmulattestationsignerkeyfile=attestation-signer.key\n",
        )
        .unwrap();
        assert!(!signing_key_the_app_does_not_manage(dir.path()));
        for (file, text, found) in [
            (&rw, "matmulattestationsignerkeyfile=k.key\n", true),
            (
                &rw,
                "  main.matmulattestationsignerkey = L1abc # hand-set\n",
                true,
            ),
            (&rw, "matmulattestationsignerpqfile=pq.key\n", true),
            (&rw, "# matmulattestationsignerkeyfile=k.key\n", false),
            (&rw, "matmulattestationsignerkeyfile= # none yet\n", false),
            (&rw, "matmulattestationsignerkeyfile=\n", false),
            (&conf, "matmulattestationsignerpqfile=pq.key\n", true),
            (&conf, "matmulattestationsignerkey=L1abc\n", true),
            // The app's own key, in a spelling its line removal misses: the
            // engine still reads it, and refuses it on a mirror.
            (&conf, "matmulattestationsignerkeyfile = k.key\n", true),
            (&conf, "main.matmulattestationsignerkeyfile=k.key\n", true),
            // In the spellings the removal takes out, it is the app's to manage.
            (&conf, "  matmulattestationsignerkeyfile=k.key\n", false),
            (
                &conf,
                "matmulattestationsignerkeyfile=k.key # mine\n",
                false,
            ),
        ] {
            std::fs::write(file, text).unwrap();
            assert_eq!(
                signing_key_the_app_does_not_manage(dir.path()),
                found,
                "{}: {text:?}",
                file.display()
            );
            std::fs::write(file, "").unwrap();
        }
        // Even a stopped run's launch does not resume.
        assert_eq!(
            mirror_load_step(true, false, true, true),
            MirrorLoadStep::KeyElsewhere
        );
    }

    /// A signing key in a file faststart.conf includes is one the app does
    /// not manage, in any spelling: the start path never edits that file.
    /// One only an included file includes is not read by the engine.
    #[test]
    fn a_signing_key_in_an_included_conf_is_one_the_app_does_not_manage() {
        let dir = fresh_validating_datadir();
        let conf = dir.path().join("faststart").join("faststart.conf");
        std::fs::create_dir_all(conf.parent().unwrap()).unwrap();
        std::fs::write(&conf, "includeconf=more.conf\n").unwrap();
        assert!(!signing_key_the_app_does_not_manage(dir.path()));
        let more = dir.path().join("more.conf");
        std::fs::write(&more, "matmulattestationsignerkeyfile=k.key\n").unwrap();
        assert!(signing_key_the_app_does_not_manage(dir.path()));
        assert!(!mirror_launch_available(dir.path()));
        std::fs::write(&more, "includeconf=deeper.conf\n").unwrap();
        std::fs::write(
            dir.path().join("deeper.conf"),
            "matmulattestationsignerkey=L1abc\n",
        )
        .unwrap();
        assert!(!signing_key_the_app_does_not_manage(dir.path()));
    }

    /// Controller note 3: Task 4's Fast-forward offer asks this before it
    /// shows the button on a validating node, so it must read the same
    /// switches a real start does. `MIRROR_LOAD_ENABLED` and the operator's
    /// `EASYBTX_NODE_TRUSTED_MIRROR` are covered elsewhere (the const is
    /// asserted on above; the env var is never touched by a test, the same
    /// as `mirror_load_wanted_here`'s own read of it); this covers the
    /// signing-key switch, the one that changes with the datadir.
    #[test]
    fn mirror_launch_available_reads_the_signing_key_switch() {
        let dir = fresh_validating_datadir();
        assert!(mirror_launch_available(dir.path()));
        let rw = dir.path().join("btx_rw.conf");
        std::fs::write(&rw, "matmulattestationsignerkeyfile=k.key\n").unwrap();
        assert!(!mirror_launch_available(dir.path()));
        assert_eq!(
            mirror_launch_available(dir.path()),
            !signing_key_the_app_does_not_manage(dir.path())
        );
    }

    /// Controller note 4 (c): wanted only on a host that checks blocks
    /// itself, past its header bootstrap, that never loaded a snapshot and
    /// holds no snapshot chainstate (`chainstate_snapshot/`, not the
    /// `chainstate/` every node has).
    #[test]
    fn the_mirror_launch_is_wanted_only_on_a_fresh_validating_node() {
        let btxd = nominal_btxd_path();
        let dir = fresh_validating_datadir();
        let d = dir.path();
        assert!(mirror_load_wanted_here(&btxd, d, Backend::Metal));
        assert!(
            !mirror_load_wanted_here(&btxd, d, Backend::Cpu),
            "follows signatures"
        );

        std::fs::create_dir_all(d.join("chainstate_snapshot")).unwrap();
        assert!(!mirror_load_wanted_here(&btxd, d, Backend::Metal));
        std::fs::remove_dir_all(d.join("chainstate_snapshot")).unwrap();

        node::begin_header_bootstrap(d);
        assert!(!mirror_load_wanted_here(&btxd, d, Backend::Metal));
        node::end_header_bootstrap(d);

        std::fs::remove_dir_all(d.join("blocks")).unwrap();
        assert!(
            !mirror_load_wanted_here(&btxd, d, Backend::Metal),
            "bootstrap next"
        );
        std::fs::create_dir_all(d.join("blocks")).unwrap();

        NodeAppSettings::update(d, |s| s.snapshot_loaded = true);
        assert!(!mirror_load_wanted_here(&btxd, d, Backend::Metal));
    }

    /// Controller note 4 (d): whenever no mirror launch is wanted, any
    /// marker goes, so none ever sits beside `.header-bootstrap`; and a
    /// fresh one of a stopped run resumes only when one is still wanted.
    #[test]
    fn a_marker_never_waits_beside_a_header_bootstrap() {
        for fresh_marker in [false, true] {
            assert_eq!(
                mirror_load_step(false, false, false, fresh_marker),
                MirrorLoadStep::Skip
            );
            assert_eq!(
                mirror_load_step(true, true, false, fresh_marker),
                MirrorLoadStep::Skip,
                "a signed load failed or a load was set aside this run"
            );
        }
        assert_eq!(
            mirror_load_step(true, false, false, true),
            MirrorLoadStep::Resume
        );
        assert_eq!(
            mirror_load_step(true, false, false, false),
            MirrorLoadStep::Begin
        );

        let dir = tempfile::tempdir().unwrap();
        node::begin_mirror_load(dir.path(), PairKind::Confirmed, 232_000).unwrap();
        assert!(node::mirror_load_pending(dir.path()).is_some());
        // No blocks: the next launch is a header bootstrap.
        assert!(!mirror_load_wanted_here(
            &nominal_btxd_path(),
            dir.path(),
            Backend::Metal
        ));
        assert_eq!(clear_mirror_marker(dir.path()), Ok(()));
        assert!(!node::mirror_load_marker_exists(dir.path()));
    }

    /// Only a node that read the marker runs the mirror load: one this start
    /// launched, or our own that a stopped run launched with it. A node this
    /// start attached to after writing a new marker never read it, and
    /// another app's node is not ours to restart.
    #[test]
    fn only_a_node_that_read_the_marker_runs_the_mirror_load() {
        assert!(runs_mirror_load(true, true, None), "launched by this start");
        assert!(runs_mirror_load(true, false, None));
        assert!(runs_mirror_load(true, false, Some(AttachedTo::OurOrphan)));
        assert!(runs_mirror_load(true, false, Some(AttachedTo::Unknown)));
        assert!(!runs_mirror_load(true, true, Some(AttachedTo::OurOrphan)));
        assert!(!runs_mirror_load(true, false, Some(AttachedTo::AnotherApp)));
        assert!(!runs_mirror_load(false, false, None));
    }

    /// Plan decision (controller, review of Task 9, IMPORTANT 1): only a
    /// fresh chain gets the mirror launch. A synced validator whose loads
    /// were refused (0.6.32 leaves `snapshot_loaded` false on one) has no
    /// first load to come, so it never gets one.
    #[test]
    fn a_chain_that_is_not_fresh_gets_no_mirror_launch() {
        let btxd = nominal_btxd_path();
        let synced = synced_validating_datadir();
        assert!(!NodeAppSettings::load(synced.path()).snapshot_loaded);
        assert!(!mirror_load_wanted_here(
            &btxd,
            synced.path(),
            Backend::Metal
        ));
        let fresh = fresh_validating_datadir();
        assert!(mirror_load_wanted_here(&btxd, fresh.path(), Backend::Metal));
    }

    /// Only a datadir that has never held a block is marked; a start on one
    /// that holds a chain leaves it unmarked.
    #[test]
    fn a_fresh_datadir_is_marked_for_its_first_load() {
        let fresh = tempfile::tempdir().unwrap();
        mark_first_load_if_fresh(fresh.path());
        assert!(NodeAppSettings::load(fresh.path()).first_load_pending);
        let synced = synced_validating_datadir();
        mark_first_load_if_fresh(synced.path());
        assert!(!NodeAppSettings::load(synced.path()).first_load_pending);
    }

    /// The first load is settled by any final outcome: loaded, superseded
    /// (`AlreadyLoaded`), refused, and nothing loaded after the one mirror
    /// launch. Nothing loaded on an ordinary launch leaves it to come.
    #[test]
    fn the_first_load_is_settled_by_its_outcome() {
        let outcomes = [
            SnapshotOutcome::SignedLoaded { height: 232_000 },
            SnapshotOutcome::AlreadyLoaded,
            SnapshotOutcome::CompiledLoaded,
            held(),
            compiled_held(),
        ];
        for outcome in &outcomes {
            assert!(first_load_settled(true, outcome, false), "{outcome:?}");
            assert!(first_load_settled(false, outcome, false), "{outcome:?}");
        }
        let none = SnapshotOutcome::NotLoaded("HTTP 404".into());
        assert!(first_load_settled(true, &none, false));
        assert!(!first_load_settled(false, &none, false));

        let btxd = nominal_btxd_path();
        let dir = fresh_validating_datadir();
        settle_first_load(dir.path(), false, &none, false);
        assert!(mirror_load_wanted_here(&btxd, dir.path(), Backend::Metal));
        settle_first_load(dir.path(), true, &none, false);
        assert!(!NodeAppSettings::load(dir.path()).first_load_pending);
        assert!(!mirror_load_wanted_here(&btxd, dir.path(), Backend::Metal));
    }

    /// IMPORTANT 2: a load the app refuses that cannot be set aside now is
    /// written down for the next launch: after a stop or another restart got
    /// there first, after a second refusal this run (the node keeps
    /// running), and when the set-aside itself fails.
    #[test]
    fn a_set_aside_that_cannot_happen_now_is_written_down() {
        let set_aside = AfterLoad::Restart { set_aside: true };
        let restart = AfterLoad::Restart { set_aside: false };
        assert!(set_aside_waits(AfterLoad::LeaveRunning, false));
        assert!(set_aside_waits(AfterLoad::LeaveRunning, true));
        assert!(set_aside_waits(set_aside, true), "the node was stopped");
        assert!(!set_aside_waits(set_aside, false), "set aside now");
        assert!(!set_aside_waits(restart, true));
        assert!(!set_aside_waits(AfterLoad::Nothing, true));

        // The rename fails: the name it would take is already a folder with
        // something in it.
        let dir = fresh_validating_datadir();
        std::fs::create_dir_all(dir.path().join("chainstate_snapshot")).unwrap();
        let taken = dir.path().join("chainstate_snapshot.refused-1000");
        std::fs::create_dir_all(taken.join("x")).unwrap();
        assert!(!set_aside_pending(dir.path()));
        assert!(!set_aside_refused_snapshot_at(dir.path(), 1000));
        assert!(dir.path().join("chainstate_snapshot").exists());
        assert!(
            set_aside_pending(dir.path()),
            "tried again at the next launch"
        );
    }

    /// The written-down set-aside is done once, before the next spawn, the
    /// way the normal path does it; and only on the spawn path, before the
    /// launch housekeeping reads the loaded flag.
    #[test]
    fn a_pending_set_aside_is_honoured_once_before_a_spawn() {
        let dir = fresh_validating_datadir();
        let snap = dir.path().join("chainstate_snapshot");
        std::fs::create_dir_all(&snap).unwrap();
        NodeAppSettings::update(dir.path(), |s| s.snapshot_loaded = true);
        assert!(
            !honour_pending_set_aside(dir.path()).unwrap(),
            "nothing written down"
        );
        assert!(snap.exists());

        mark_set_aside_pending(dir.path());
        assert!(honour_pending_set_aside(dir.path()).unwrap());
        assert!(!snap.exists());
        assert!(!NodeAppSettings::load(dir.path()).snapshot_loaded);
        assert!(!set_aside_pending(dir.path()));
        std::fs::create_dir_all(&snap).unwrap();
        assert!(!honour_pending_set_aside(dir.path()).unwrap(), "once");
        assert!(snap.exists());

        let src = include_str!("commands.rs");
        let spawn = src
            .split("\nasync fn spawn_node_with_lock_retry(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        let honour = spawn.find("honour_pending_set_aside(datadir)?").unwrap();
        assert!(honour < spawn.find("reclaim_disk(").unwrap());
        let start = src
            .split("pub(crate) async fn start_node_inner(")
            .nth(1)
            .and_then(|s| s.split("\nasync fn spawn_node_with_lock_retry(").next())
            .unwrap();
        assert!(
            !start.contains("honour_pending_set_aside("),
            "never on attach"
        );
    }

    /// Minor 3: a marked launch whose start fails does not come back at
    /// every later start: the marker goes and no signed load is tried again
    /// in this run.
    #[test]
    fn a_marked_launch_that_fails_to_start_is_not_repeated() {
        let dir = fresh_validating_datadir();
        node::begin_mirror_load(dir.path(), PairKind::Confirmed, 232_000).unwrap();
        let failed = AtomicBool::new(false);
        abandon_mirror_load(dir.path(), &failed, true);
        assert!(!node::mirror_load_marker_exists(dir.path()));
        assert!(failed.load(Ordering::SeqCst));
    }

    /// Minor 3 (round 2): only a btxd this start launched for the mirror
    /// launch, whose start then failed, ends signed loads for the run. A
    /// quit, or a start that never launched one (another app's node, a
    /// set-aside that could not happen), only ends the marker.
    #[test]
    fn only_a_launch_that_failed_ends_signed_loads_for_the_run() {
        assert!(mirror_launch_failed(true, false));
        assert!(!mirror_launch_failed(true, true), "a quit");
        assert!(!mirror_launch_failed(false, false), "nothing was launched");
        let dir = fresh_validating_datadir();
        node::begin_mirror_load(dir.path(), PairKind::Confirmed, 232_000).unwrap();
        let failed = AtomicBool::new(false);
        abandon_mirror_load(dir.path(), &failed, false);
        assert!(!node::mirror_load_marker_exists(dir.path()), "always ended");
        assert!(!failed.load(Ordering::SeqCst));
    }

    /// Minor 5: the load launch took the key line out of the shared conf.
    /// When the node serving turns out not to be that launch (this start
    /// attached), the line goes back as an ordinary start writes it.
    #[test]
    fn the_key_line_goes_back_when_this_start_attaches() {
        assert!(key_line_goes_back(true, false, true));
        assert!(
            !key_line_goes_back(true, true, true),
            "the load launch runs"
        );
        assert!(!key_line_goes_back(true, false, false), "signing is off");
        assert!(!key_line_goes_back(false, false, true), "no load launch");

        let dir = fresh_validating_datadir();
        let conf = dir.path().join("faststart").join("faststart.conf");
        std::fs::create_dir_all(conf.parent().unwrap()).unwrap();
        std::fs::write(&conf, "prune=10000\n").unwrap();
        let key = |text: &str| {
            text.lines()
                .any(|l| l == "matmulattestationsignerkeyfile=attestation-signer.key")
        };
        let mut ips = Vec::new();
        assert_eq!(
            write_signer_key_line(dir.path(), &conf, false, &mut ips),
            None
        );
        assert!(!key(&std::fs::read_to_string(&conf).unwrap()));
        assert!(ips.is_empty());
        let pubkey = write_signer_key_line(dir.path(), &conf, true, &mut ips);
        assert!(pubkey.is_some());
        let text = std::fs::read_to_string(&conf).unwrap();
        assert!(key(&text), "{text}");
        assert!(text.contains("prune=10000"), "{text}");
        assert!(!ips.is_empty(), "the mirrors it feeds are whitelisted");
    }

    /// Integration review M6: Full check on a Mac whose chip the engine
    /// refuses. The consensus launch had the key line; once the refusal is
    /// on disk the retry is a mirror, and the engine refuses a key off
    /// consensus mode, so the line comes out and the host no longer counts
    /// as a signer.
    #[test]
    fn a_mac_refused_in_the_start_loop_retries_without_the_signing_key() {
        let dir = fresh_validating_datadir();
        let conf = dir.path().join("faststart").join("faststart.conf");
        std::fs::create_dir_all(conf.parent().unwrap()).unwrap();
        std::fs::write(&conf, "prune=10000\n").unwrap();
        let btxd = nominal_btxd_path();
        assert!(write_signer_key_line(dir.path(), &conf, true, &mut Vec::new()).is_some());
        assert!(node::signs_here(&conf), "the consensus launch had the key");

        node::record_matmul_consensus_refused(dir.path());
        assert_eq!(
            signer_after_chip_refusal(&btxd, dir.path(), &conf, Backend::Metal, true),
            (false, None)
        );
        assert!(!node::signs_here(&conf), "the retry holds no key");
        let text = std::fs::read_to_string(&conf).unwrap();
        assert!(text.contains("prune=10000"), "{text}");
    }

    /// The read-block fatal is read from this attempt's own log (the log is
    /// rotated per run), handed to the ladder with the launch's own
    /// arguments, and a step taken ends this start so the next begins from
    /// the top. It comes before the generic "btxd exited" line.
    #[test]
    fn the_launch_loop_hands_the_read_block_fatal_to_the_ladder() {
        let src = include_str!("commands.rs");
        let spawn_fn = src
            .split("\nasync fn spawn_node_with_lock_retry(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        let args = spawn_fn
            .find("let launch_args = controller.launch_args().to_vec();")
            .unwrap();
        assert!(spawn_fn.find(".start(").unwrap() < args);
        let seen = spawn_fn
            .find("btx_core::node::log_shows_read_block_fatal(&tail)")
            .unwrap();
        let handed = spawn_fn
            .find("crate::read_block_recovery::after_fatal(")
            .unwrap();
        let generic = spawn_fn.find("btxd exited {when}").unwrap();
        assert!(seen < handed && handed < generic);
        assert!(
            spawn_fn[handed..generic].contains("return Err("),
            "a step or a roll-back ends this start"
        );
        // The three other ways a launch fails go through the step-2 check:
        // no RPC in time, an engine file that cannot be loaded, and the
        // attempts running out.
        assert_eq!(
            spawn_fn
                .matches("crate::read_block_recovery::after_failed_launch(")
                .count(),
            3
        );
    }

    /// Q1: a node this app spawned that died on the read-block fatal while
    /// running is started again by the refresher itself, said on screen,
    /// before the "stopped responding" error; any other silence keeps it.
    #[test]
    fn the_refresher_starts_a_node_that_died_on_the_fatal_again() {
        let src = include_str!("commands.rs");
        let refresher = src
            .split("\nfn spawn_status_refresher(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        let asked = refresher
            .find("crate::read_block_recovery::take_auto_start(")
            .unwrap();
        let said = refresher
            .find("crate::read_block_recovery::AUTO_START")
            .unwrap();
        let started = refresher
            .find("start_node_projected(&app, &state)")
            .unwrap();
        let error = refresher.find("The node stopped responding.").unwrap();
        assert!(asked < said && said < started && started < error);
        let facts = refresher
            .find("let ours = attached_slot.lock().await.is_none();")
            .unwrap();
        assert!(facts < asked);
        let arm = &refresher[facts..error];
        assert!(arm.contains("stop_node_inner(&state).await"));
        assert!(arm.contains("slot_child_gone(&node_slot)"));
        assert!(arm.contains("gen_counter.load(Ordering::SeqCst) != gen"));
    }

    /// A step restarts the whole start, at most twice (two rungs), and the
    /// carry-on of an interrupted move runs before any launch.
    #[test]
    fn a_step_starts_again_from_the_top() {
        let src = include_str!("commands.rs");
        let held = src
            .split("pub(crate) async fn start_node_held(")
            .nth(1)
            .and_then(|s| s.split("\nasync fn start_node_once(").next())
            .unwrap();
        let before = held
            .find("crate::read_block_recovery::before_start(&datadir).await?")
            .unwrap();
        let once = held.find("start_node_once(app, state).await").unwrap();
        assert!(before < once);
        assert!(held.contains("crate::read_block_recovery::STEP_TAKEN"));
        assert!(held.contains("crate::read_block_recovery::after_start(app, state)"));
        assert!(held.contains("MAX_LADDER_RESTARTS"));
        assert_eq!(super::MAX_LADDER_RESTARTS, 2);
    }

    /// Integration review M6, in the code: the loop takes the key line out
    /// and tells the window, between recording the refusal and the retry.
    #[test]
    fn the_chip_refusal_retry_takes_the_key_line_out_first() {
        let src = include_str!("commands.rs");
        let spawn_fn = src
            .split("\nasync fn spawn_node_with_lock_retry(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        let refused = spawn_fn
            .find("node::record_matmul_consensus_refused(datadir);")
            .unwrap();
        let retry = refused + spawn_fn[refused..].find("continue;").unwrap();
        let between = &spawn_fn[refused..retry];
        for step in [
            "signer_after_chip_refusal(",
            "*state.signer_applies_here.lock().await = Some(",
            "*state.signer_pubkey.lock().await =",
        ] {
            assert!(between.contains(step), "missing before the retry: {step}");
        }
    }

    /// Integration review M1: a validating node on the engine's compiled
    /// snapshot has no `attested_assumeutxo` file, and its older history is
    /// just as unchecked. The role card follows the history check alone, so
    /// it never says "takes nobody's word for the chain" while the status
    /// screen shows "Checking older history".
    #[test]
    fn the_role_sentence_follows_the_history_check_alone() {
        let src = include_str!("commands.rs");
        let status = src
            .split("\npub async fn get_node_status(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        assert!(
            status.contains(".with_unchecked_history(history.unchecked)"),
            "the role reads the history check"
        );
        assert!(
            !status.contains("on_signed_snapshot("),
            "and not the signed snapshot's file"
        );
    }

    /// Integration review M2, in the code: the refresher reads where the
    /// chain started beside each tick's getchainstates (the record only
    /// when it describes that chain), the status carries it while the node
    /// runs, and a stop or a start forgets it like the history check.
    #[test]
    fn the_start_point_rides_the_tick_to_the_status() {
        let src = include_str!("commands.rs");
        let refresher = src
            .split("\nfn spawn_status_refresher(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        let history = refresher.find("refresh_history_check(").unwrap();
        let start = refresher
            .find("snapshot_start::started_from_current(&dd, cs)")
            .expect("the refresher reads the start record");
        assert!(history < start);
        assert!(refresher.contains("*started_from_slot.lock().await ="));

        let status = src
            .split("\npub async fn get_node_status(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        assert!(status.contains("state.started_from.lock().await.clone()"));
        assert!(status.contains("        started_from,\n"));
        // Built here, so this test's own text is not counted.
        let cleared = ["*state.started_from", ".lock().await = None;"].concat();
        assert_eq!(
            src.matches(&cleared).count(),
            2,
            "cleared on start and on stop"
        );
    }

    /// Minor 7: after a stop or another restart got there first, the log
    /// does not say the node keeps running, and says when the set-aside
    /// happens.
    #[test]
    fn a_node_already_stopped_is_not_said_to_keep_running() {
        for refused in [held(), compiled_held()] {
            let m = refused_load_message(&refused, AfterRefusal::AtNextLaunch).unwrap();
            assert!(!m.contains("keeps running"), "{m}");
            assert!(m.contains("next launch"), "{m}");
            assert!(!m.contains('\u{2014}'), "no em-dash: {m}");
        }
    }

    /// Round 2, IMPORTANT: a load the app refuses on a node another app
    /// runs (the miner on the shared data folder) is not this app's to stop:
    /// moving its chainstate would pull it out from under a running btxd.
    /// The set-aside is written down for when this app starts the node
    /// itself, and nothing is stopped, moved or restarted.
    #[test]
    fn a_refused_load_on_another_apps_node_is_left_to_that_app() {
        for refused in [held(), compiled_held()] {
            for restarted_this_run in [false, true] {
                assert_eq!(
                    after_load_plan(false, &refused, restarted_this_run, false),
                    AfterLoad::NotOurs,
                    "{refused:?}"
                );
            }
            let m = refused_load_message(&refused, AfterRefusal::NotOurs).unwrap();
            assert!(m.contains("another app"), "{m}");
            assert!(!m.contains('\u{2014}'), "no em-dash: {m}");
        }
        assert!(set_aside_waits(AfterLoad::NotOurs, false));
        assert!(set_aside_waits(AfterLoad::NotOurs, true));
        for outcome in [
            SnapshotOutcome::CompiledLoaded,
            SnapshotOutcome::NotLoaded("no snapshot.dat".into()),
        ] {
            assert_eq!(
                after_load_plan(false, &outcome, false, false),
                AfterLoad::Nothing
            );
        }
    }

    /// Round 2, minor 1: a stop or a quit during the first load does not
    /// lose the signed start for good. Only a load settles it then; a
    /// refused or unanswered one leaves it to come, since the note sets the
    /// refused chain aside and the chain is fresh again, which the wanted
    /// check counts.
    #[test]
    fn a_stop_during_the_first_load_keeps_it_to_come() {
        for loaded in [
            SnapshotOutcome::SignedLoaded { height: 232_000 },
            SnapshotOutcome::AlreadyLoaded,
            SnapshotOutcome::CompiledLoaded,
        ] {
            assert!(first_load_settled(true, &loaded, true), "{loaded:?}");
            assert!(first_load_settled(false, &loaded, true), "{loaded:?}");
        }
        for unsettled in [
            held(),
            compiled_held(),
            SnapshotOutcome::NotLoaded("the load task ended".into()),
        ] {
            assert!(!first_load_settled(true, &unsettled, true), "{unsettled:?}");
            assert!(
                !first_load_settled(false, &unsettled, true),
                "{unsettled:?}"
            );
        }
        let btxd = nominal_btxd_path();
        let dir = fresh_validating_datadir();
        std::fs::create_dir_all(dir.path().join("chainstate_snapshot")).unwrap();
        settle_first_load(dir.path(), true, &held(), true);
        assert!(NodeAppSettings::load(dir.path()).first_load_pending);
        assert!(!mirror_load_wanted_here(&btxd, dir.path(), Backend::Metal));
        mark_set_aside_pending(dir.path());
        assert!(
            mirror_load_wanted_here(&btxd, dir.path(), Backend::Metal),
            "the chainstate goes aside before the launch"
        );
    }

    /// Round 2, minor 4: a written-down set-aside that still cannot happen
    /// stops the start with one plain sentence, and the node is not started
    /// on the refused chainstate.
    #[test]
    fn a_set_aside_that_still_cannot_happen_stops_the_start() {
        let dir = fresh_validating_datadir();
        let snap = dir.path().join("chainstate_snapshot");
        std::fs::create_dir_all(&snap).unwrap();
        mark_set_aside_pending(dir.path());
        std::fs::create_dir_all(dir.path().join("chainstate_snapshot.refused-1000/x")).unwrap();
        let e = honour_pending_set_aside_at(dir.path(), 1000).unwrap_err();
        assert_eq!(e, SET_ASIDE_STUCK);
        assert!(e.contains("data folder"), "{e}");
        assert!(!e.contains('\u{2014}'), "no em-dash: {e}");
        assert!(snap.exists());
        assert!(
            set_aside_pending(dir.path()),
            "tried again at the next start"
        );
    }

    /// Round 2, minor 6: the note names the base of the snapshot chainstate
    /// it is about, and only that one is moved: a different one found at the
    /// next launch stays, and the note goes.
    #[test]
    fn only_the_refused_snapshot_chainstate_is_set_aside() {
        let base = |dir: &std::path::Path, first: u8| {
            let snap = dir.join("chainstate_snapshot");
            std::fs::create_dir_all(&snap).unwrap();
            let mut raw = [0u8; 32];
            raw[0] = first;
            std::fs::write(snap.join("base_blockhash"), raw).unwrap();
        };
        let dir = fresh_validating_datadir();
        assert_eq!(snapshot_base(dir.path()), None);
        base(dir.path(), 0xab);
        // Display order: the engine writes the hash's bytes reversed.
        assert_eq!(
            snapshot_base(dir.path()).unwrap(),
            format!("{}ab", "00".repeat(31))
        );
        mark_set_aside_pending(dir.path());
        let note = std::fs::read_to_string(dir.path().join(".set-aside-snapshot")).unwrap();
        assert!(note.contains(&format!("{}ab", "00".repeat(31))), "{note}");

        // Another chainstate since: left where it is, and the note goes.
        base(dir.path(), 0xcd);
        assert_eq!(honour_pending_set_aside_at(dir.path(), 1000), Ok(false));
        assert!(dir.path().join("chainstate_snapshot").exists());
        assert!(!set_aside_pending(dir.path()));

        // The same one: moved.
        mark_set_aside_pending(dir.path());
        assert_eq!(honour_pending_set_aside_at(dir.path(), 1000), Ok(true));
        assert!(!dir.path().join("chainstate_snapshot").exists());
        assert!(!set_aside_pending(dir.path()));

        // A note written with no snapshot chainstate to name: the refused
        // load may have finished after it, so whatever is there goes.
        let none = fresh_validating_datadir();
        mark_set_aside_pending(none.path());
        base(none.path(), 0x01);
        assert_eq!(honour_pending_set_aside_at(none.path(), 1000), Ok(true));
        assert!(!none.path().join("chainstate_snapshot").exists());
    }

    /// Round 2, minor 5: the wiring, in the code. The abort guard is armed
    /// once the launch is marked, before the key line, and disarmed only
    /// once the node serves; `after_snapshot_load` settles the first load
    /// and writes the set-aside down, and asks whose node it is, before it
    /// stops anything.
    #[test]
    fn the_start_path_wiring_is_where_it_must_be() {
        let src = include_str!("commands.rs");
        let start = src
            .split("pub(crate) async fn start_node_inner(")
            .nth(1)
            .and_then(|s| s.split("\nasync fn spawn_node_with_lock_retry(").next())
            .unwrap();
        let marked = start.find("let mirror_load_marked =").unwrap();
        let armed = start
            .find("let mut abort_mirror_load = MirrorLoadAbort {")
            .unwrap();
        let key_line = start.find("write_signer_key_line(").unwrap();
        assert!(marked < armed && armed < key_line);
        let spawn = start.find("spawn_node_with_lock_retry(").unwrap();
        let serving = start
            .find("*state.rpc.lock().await = Some(rpc.clone());")
            .unwrap();
        let disarmed = start.find("abort_mirror_load.armed = false;").unwrap();
        assert!(spawn < serving && serving < disarmed);
        assert_eq!(start.matches("abort_mirror_load.armed = false;").count(), 1);
        // `launched` is set only where btxd is started, after the note is
        // honoured, so neither a quit nor a set-aside that could not happen
        // counts as a failed launch.
        let spawn_fn = src
            .split("\nasync fn spawn_node_with_lock_retry(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        let launched = spawn_fn
            .find("launched.store(true, Ordering::SeqCst);")
            .unwrap();
        assert!(spawn_fn.find("honour_pending_set_aside(datadir)?").unwrap() < launched);
        assert!(launched < spawn_fn.find(".start(").unwrap());
        assert!(!start.contains("launched.store("));

        let after = src
            .split("\nasync fn after_snapshot_load(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        let stop = after.find("stop_node_inner(state)").unwrap();
        for call in [
            "settle_first_load(&datadir",
            "chain_outgrew_first_load(",
            "set_aside_waits(plan, superseded)",
            "attached_node_is_ours_to_stop(",
        ] {
            assert!(after.find(call).unwrap() < stop, "{call}");
        }
    }

    /// Final review M13: the design's rollback for a validating node's
    /// mirror launch is one constant, shipped on and read where the launch
    /// is decided, so a release can switch it off without touching the rest.
    #[test]
    fn the_mirror_launch_sits_behind_one_constant() {
        assert!(MIRROR_LOAD_ENABLED, "shipped on");
        let src = include_str!("commands.rs");
        let wanted = src
            .split("\nfn mirror_load_wanted_here(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        assert!(wanted.contains("MIRROR_LOAD_ENABLED\n"), "{wanted}");
    }

    /// Final review M5: the first validating start waits for its signed
    /// pair before btxd is launched, so a slow or dripping host must not hold
    /// the node unstarted: past a few minutes the start goes on as if no
    /// pair were ready.
    #[tokio::test]
    async fn a_pair_that_takes_too_long_counts_as_none() {
        assert!(PREPARE_START_DEADLINE >= std::time::Duration::from_secs(120));
        assert!(PREPARE_START_DEADLINE <= std::time::Duration::from_secs(600));
        let short = std::time::Duration::from_millis(20);
        let slow = async {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            Some(1)
        };
        assert_eq!(prepared_within(short, slow).await, None);
        assert_eq!(prepared_within(short, async { Some(2) }).await, Some(2));
        assert_eq!(prepared_within(short, async { None::<u8> }).await, None);
        let src = include_str!("commands.rs");
        let prepare = src
            .split("\nasync fn prepare_mirror_load(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        assert!(
            prepare.contains("prepared_within(\n        PREPARE_START_DEADLINE,"),
            "{prepare}"
        );
    }

    /// Final review M9: a load task from a stopped run (a Stop and a Start
    /// inside its header wait) that loaded nothing does not end signed loads
    /// for the run: the stop ended it, not the pair. A refused signed load
    /// still does, stopped or not.
    #[test]
    fn a_stopped_runs_empty_load_does_not_end_signed_loads() {
        let none = SnapshotOutcome::NotLoaded("the run that began this load has stopped".into());
        assert!(signed_load_failed(true, &none, false));
        assert!(!signed_load_failed(true, &none, true));
        assert!(signed_load_failed(true, &held(), true));
        assert!(signed_load_failed(false, &held(), true));
        assert!(!signed_load_failed(false, &none, false));
    }

    /// Final review M2: a fresh chain whose ordinary launches loaded
    /// nothing (no pair reachable, headers stalled) and that then synced on
    /// its own settles its first load once its chain reaches the highest
    /// start a load could give it: a mirror launch then would load nothing
    /// the chain lacks, and only run a synced validator as a mirror.
    #[test]
    fn a_chain_that_reaches_the_fallback_start_settles_its_first_load() {
        let anchor = super::snapshot_spec().anchor_height;
        let fallback = btx_core::attested_snapshot::fallback_start(anchor);
        assert_eq!(fallback, 245_300);
        assert!(!chain_outgrew_first_load(None, anchor), "no answer");
        assert!(!chain_outgrew_first_load(Some(0), anchor));
        assert!(!chain_outgrew_first_load(Some(fallback - 1), anchor));
        assert!(chain_outgrew_first_load(Some(fallback), anchor));
        assert!(chain_outgrew_first_load(Some(fallback + 5_000), anchor));
        // An engine that compiles a higher base moves the bar with it.
        assert!(!chain_outgrew_first_load(Some(249_999), 250_000));
        assert!(chain_outgrew_first_load(Some(250_000), 250_000));
    }

    /// Final review I1, the review's probe turned around: a relaunch (a
    /// self-update, a crash, a force-quit) during a validating node's one
    /// mirror launch, once the engine began the load, leaves btxd running as
    /// a trusted mirror. The new run finds a snapshot chainstate, so it
    /// neither resumes the launch nor keeps the marker, and attaches to its
    /// own orphan. The engine's own answer (`getmatmultrustedstatus`) then
    /// says the node is a mirror on a host that checks blocks itself: this
    /// launch ends as a mirror launch does, with the signed-only path and a
    /// restart as a validating node, once per run.
    #[test]
    fn a_relaunch_mid_load_restarts_the_orphan_validating() {
        let btxd = nominal_btxd_path();
        let dir = fresh_validating_datadir();
        let d = dir.path();
        assert!(mirror_load_wanted_here(&btxd, d, Backend::Metal));
        node::begin_mirror_load(d, PairKind::Confirmed, 232_000).unwrap();
        assert!(node::launches_as_mirror(&btxd, d, Backend::Metal));
        std::fs::create_dir_all(d.join("chainstate_snapshot")).unwrap();
        let wanted = mirror_load_wanted_here(&btxd, d, Backend::Metal);
        let step = mirror_load_step(wanted, false, false, node::mirror_load_pending(d).is_some());
        assert_eq!(step, MirrorLoadStep::Skip);
        clear_mirror_marker(d).unwrap();
        let launches_mirror = node::launches_as_mirror(&btxd, d, Backend::Metal);
        let (applies, _) = signer_for_launch(
            true,
            node::host_follows_signatures(&btxd, d, Backend::Metal),
            launches_mirror,
        );
        let marked = launches_mirror && applies;
        let attached = Some(AttachedTo::OurOrphan);
        assert!(!runs_mirror_load(marked, false, attached));
        let runs = ends_orphaned_mirror_launch(attached, applies, Some(true), false);
        assert!(runs);
        assert_eq!(
            signed_load_for(runs, !applies, false, false),
            SignedLoad::SignedOnly
        );
        assert_eq!(
            after_load_plan(runs, &SnapshotOutcome::AlreadyLoaded, false, true),
            AfterLoad::Restart { set_aside: false }
        );

        // Our node of unknown origin counts as ours, as everywhere else.
        assert!(ends_orphaned_mirror_launch(
            Some(AttachedTo::Unknown),
            true,
            Some(true),
            false
        ));
        for (attached, host_validates, engine_says_mirror, ended_one) in [
            (attached, true, Some(false), false),
            (attached, true, None, false),
            (attached, false, Some(true), false),
            (attached, true, Some(true), true),
            (Some(AttachedTo::AnotherApp), true, Some(true), false),
            (None, true, Some(true), false),
        ] {
            assert!(
                !ends_orphaned_mirror_launch(
                    attached,
                    host_validates,
                    engine_says_mirror,
                    ended_one
                ),
                "{attached:?} {host_validates} {engine_says_mirror:?} {ended_one}"
            );
        }
    }

    /// Final review I1, in the code: the start asks the engine only once it
    /// knows it attached, and before it decides which load to make.
    #[test]
    fn the_start_asks_the_engine_about_an_orphaned_mirror_before_the_load() {
        let src = include_str!("commands.rs");
        let start = src
            .split("pub(crate) async fn start_node_inner(")
            .nth(1)
            .and_then(|s| s.split("\nasync fn spawn_node_with_lock_retry(").next())
            .unwrap();
        let asked = start.find("get_matmul_trusted_status(&rpc)").unwrap();
        let ends = start.find("ends_orphaned_mirror_launch(").unwrap();
        let load = start.find("let signed = signed_load_for(").unwrap();
        let key = start.find("if key_line_goes_back(").unwrap();
        assert!(
            start
                .find("*state.attached_to.lock().await = Some(")
                .unwrap()
                < asked
        );
        assert!(asked < ends && ends < key && key < load);
    }

    /// Final review M1, the review's probe turned around: a set-aside note
    /// about another chainstate than the one there now moves nothing (the
    /// note goes), so that chainstate does not count as gone and no mirror
    /// launch begins over it. The wanted check and the set-aside ask the one
    /// predicate.
    #[test]
    fn a_note_about_another_chainstate_begins_no_mirror_launch() {
        let btxd = nominal_btxd_path();
        let dir = fresh_validating_datadir();
        let d = dir.path();
        let snap = d.join("chainstate_snapshot");
        std::fs::create_dir_all(&snap).unwrap();
        std::fs::write(snap.join("base_blockhash"), [0xabu8; 32]).unwrap();
        assert!(!set_aside_will_move(d), "no note");
        mark_set_aside_pending(d);
        assert!(set_aside_will_move(d));
        assert!(mirror_load_wanted_here(&btxd, d, Backend::Metal));
        std::fs::write(snap.join("base_blockhash"), [0xcdu8; 32]).unwrap();
        assert!(!set_aside_will_move(d));
        assert!(!mirror_load_wanted_here(&btxd, d, Backend::Metal));
        assert_eq!(honour_pending_set_aside_at(d, 1000), Ok(false));
        assert!(snap.exists());

        // A note that names no base, and one nothing can parse: whatever is
        // there goes, and the wanted check counts it as gone.
        for note in [r#"{"base_blockhash":null,"note":"x"}"#, "not json"] {
            std::fs::write(d.join(".set-aside-snapshot"), note).unwrap();
            assert!(set_aside_will_move(d), "{note}");
            assert!(mirror_load_wanted_here(&btxd, d, Backend::Metal), "{note}");
        }
        // A note that cannot be read moves nothing.
        std::fs::remove_file(d.join(".set-aside-snapshot")).unwrap();
        std::fs::create_dir_all(d.join(".set-aside-snapshot")).unwrap();
        assert!(!set_aside_will_move(d));
        assert!(!mirror_load_wanted_here(&btxd, d, Backend::Metal));
        assert_eq!(honour_pending_set_aside_at(d, 1000), Ok(false));
        assert!(snap.exists());
    }
}

#[cfg(test)]
mod launch_wait_tests {
    use super::{
        after_driver_wait, after_no_rpc_timeout, after_rpc_wait, apply_follow_signatures_choice,
        driver_release_warming, exit_when, extends_for_gpu_check, gpu_check_warming,
        gpu_holds_node_error, gpu_hung_on_last_attempt, holder_is_gpu_held, mirror_attempt_left,
        rpc_timeout_error, stop_needs_no_rpc, stopped_since, AfterNoRpcTimeout, AfterRpcWait,
    };
    use btx_core::node::NoRpcStop;
    use btx_core::setup::RpcWait;
    use std::path::Path;

    fn exited() -> RpcWait {
        RpcWait::Exited {
            last: "the node's RPC never became reachable (no .cookie yet)".into(),
            warming: false,
        }
    }

    fn timed_out(warming: bool) -> RpcWait {
        RpcWait::TimedOut {
            last: "the node's RPC never became reachable (no .cookie yet)".into(),
            warming,
        }
    }

    /// ZAN'S NODES, 2026-10-01. A btxd that died during the RPC wait is
    /// handled exactly like one that died inside the 5 s watch: read its log,
    /// take the chip-refusal fallback if it applies, try again.
    #[test]
    fn an_exit_during_the_rpc_wait_goes_back_round_the_launch_loop() {
        assert_eq!(after_rpc_wait(&exited(), false), AfterRpcWait::Exited);
    }

    /// A stop or a quit that took the node while it was starting is not an
    /// exit to retry, whichever way the wait ended.
    #[test]
    fn a_node_taken_by_a_stop_during_the_wait_is_not_retried() {
        assert_eq!(
            after_rpc_wait(&exited(), true),
            AfterRpcWait::StoppedMeanwhile
        );
        assert_eq!(
            after_rpc_wait(&timed_out(false), true),
            AfterRpcWait::StoppedMeanwhile
        );
    }

    /// Still alive at the end: it is stopped, never left running behind the
    /// error. One that never answered has no RPC, so it gets SIGTERM and a
    /// kill; one that answered warmup has RPC, so it gets the graceful stop.
    #[test]
    fn a_live_node_at_the_timeout_is_stopped_the_way_it_can_be() {
        assert_eq!(
            after_rpc_wait(&timed_out(false), false),
            AfterRpcWait::StopAlive { graceful: false }
        );
        assert_eq!(
            after_rpc_wait(&timed_out(true), false),
            AfterRpcWait::StopAlive { graceful: true }
        );
    }

    /// The timeout error says what the engine was last doing, in one short
    /// sentence, or that it had printed nothing yet (the engine buffers its
    /// log until StartLogging, init.cpp:2924 at v0.34.12).
    #[test]
    fn the_timeout_error_says_what_the_engine_was_last_doing() {
        let dir = Path::new("/home/zan/.easybtx");
        let last = "the node's RPC never became reachable (no .cookie yet)";
        let with = rpc_timeout_error(
            last,
            Some("MatMul RC production canary: begin"),
            Some(NoRpcStop::Killed),
            dir,
        );
        assert!(with.starts_with("the node didn't become ready: "), "{with}");
        assert!(
            with.contains("\"MatMul RC production canary: begin\""),
            "{with}"
        );
        assert!(with.contains("stopped it"), "{with}");
        assert!(
            with.contains("easybtx-node.log in /home/zan/.easybtx"),
            "{with}"
        );

        let without = rpc_timeout_error(last, None, Some(NoRpcStop::OnSigterm), dir);
        assert!(
            without.contains("had not written anything to its log yet"),
            "{without}"
        );
        // One the kill did not end is not called stopped (Task A review I2).
        let held = rpc_timeout_error(last, None, Some(NoRpcStop::StillRunning), dir);
        assert!(!held.contains("stopped it"), "{held}");
        assert!(held.contains("could not stop it"), "{held}");
        assert!(held.contains("restarting the computer"), "{held}");
        for s in [&with, &without, &held] {
            assert!(!s.contains('\u{2014}'), "em-dash in: {s}");
        }
    }

    /// The wiring, in the code: the launch loop waits with the watching form,
    /// records debug.log's length before the spawn, and stops a live node
    /// before it returns the timeout.
    #[test]
    fn the_launch_loop_watches_the_child_and_stops_a_live_one() {
        let src = include_str!("commands.rs");
        let spawn_fn = src
            .split("\nasync fn spawn_node_with_lock_retry(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        assert!(spawn_fn.contains("wait_for_node_rpc_watching("));
        assert!(!spawn_fn.contains("wait_for_node_rpc("));
        let offset = spawn_fn.find("debug_log_len(datadir)").unwrap();
        assert!(offset < spawn_fn.find(".start(").unwrap());
        // `stop_without_rpc_outcome` since 0.7.1 Task B: the GPU-hang retry
        // needs to know whether the kill freed the lock.
        let stop = spawn_fn.find(".stop_without_rpc_outcome(").unwrap();
        let timeout = spawn_fn.find("rpc_timeout_error(").unwrap();
        assert!(stop < timeout, "stop first, then report");
        // Task A review I1: the launch's log is read BEFORE the stop, or the
        // "last log line" is the engine's own shutdown ("Shutdown: done").
        let since = spawn_fn
            .find("debug_log_since(datadir, log_offset)")
            .unwrap();
        assert!(since < stop, "read what it was doing, then stop it");
        // Task A review M2: stopped while the slot is held, so a Quit in the
        // meantime waits for it instead of finding an empty slot and leaving.
        assert!(!spawn_fn.contains("let taken = state.node.lock().await.take();"));
        assert!(spawn_fn.contains("let mut slot = state.node.lock().await;"));
        // Task A review M4: with no hint and no error line, the exit status.
        assert!(spawn_fn.contains("launch_failure_cause_or_exit(&tail, last_exit.as_deref())"));
        assert!(spawn_fn.contains(".exit_status()"));
    }

    // ── Task A review M6: the wording of an exit and of a timeout ─────────

    #[test]
    fn an_exit_is_described_by_when_it_happened() {
        assert_eq!(exit_when(false, false), "within 5s of spawning");
        assert_eq!(exit_when(true, false), "before its RPC came up");
        assert_eq!(exit_when(true, true), "while it was warming up");
    }

    /// The wait's own sentence may already end in a full stop or an ellipsis
    /// (btxd's "Verifying blocks…"); the error does not add a second one.
    #[test]
    fn the_timeout_error_never_doubles_a_full_stop() {
        let dir = Path::new("/dd");
        for last in [
            "node is warming up: Verifying blocks…",
            "the RPC said no.",
            "the node's RPC never became reachable (no .cookie yet)",
        ] {
            let e = rpc_timeout_error(last, None, Some(NoRpcStop::Killed), dir);
            assert!(!e.contains("…."), "{e}");
            assert!(!e.contains(".."), "{e}");
            assert!(e.contains(last), "{e}");
        }
    }

    // ── Task A review M1: Stop and Quit on a start hung before RPC ────────

    /// A node whose RPC never answered cannot be reached by btx-cli stop, so
    /// the stop signals it instead, with the short no-RPC grace. One whose
    /// RPC is armed or answers (warmup included) gets the graceful stop.
    #[test]
    fn a_stop_before_rpc_signals_the_node_instead_of_asking_it() {
        assert!(stop_needs_no_rpc(false, false));
        assert!(!stop_needs_no_rpc(false, true), "it answers: ask it");
        assert!(!stop_needs_no_rpc(true, false), "armed: ask it");
        assert!(!stop_needs_no_rpc(true, true));
    }

    #[test]
    fn stop_node_inner_uses_the_no_rpc_stop_where_it_applies() {
        let src = include_str!("commands.rs");
        let stop_fn = src
            .split("pub async fn stop_node_inner(state: &AppState) {")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        // Read before the node slot is locked, so the two locks are never
        // taken in the other order.
        let armed = stop_fn.find("state.rpc.lock().await.is_some()").unwrap();
        let slot = stop_fn.find("state.node.lock().await").unwrap();
        assert!(armed < slot);
        let decide = stop_fn.find("stop_needs_no_rpc(").unwrap();
        let no_rpc = stop_fn
            .find(".stop_without_rpc_outcome(NO_RPC_STOP_GRACE)")
            .unwrap();
        assert!(decide < no_rpc);
    }

    // ── Task A review M3: slow in the GPU check is not stuck in it ────────

    /// A node only SLOW in the engine's GPU check (a Mac's canary runs one
    /// full episode: 102 to 218 s on an M2 Pro) gets a bounded extension of
    /// the no-answer budget, and only then is it stopped or moved.
    #[test]
    fn a_start_inside_the_gpu_check_gets_a_bounded_extension() {
        use btx_core::node::PreRpcStage;
        assert!(extends_for_gpu_check(
            true,
            &timed_out(false),
            false,
            PreRpcStage::GpuCheck
        ));
        // Not before StartLogging (the archive or earlier), not after the
        // GPU step, not for a node whose RPC was up, not for an exit or a
        // stop.
        assert!(!extends_for_gpu_check(
            true,
            &timed_out(false),
            false,
            PreRpcStage::BeforeLogging
        ));
        assert!(!extends_for_gpu_check(
            true,
            &timed_out(false),
            false,
            PreRpcStage::PastGpuCheck
        ));
        assert!(!extends_for_gpu_check(
            true,
            &timed_out(true),
            false,
            PreRpcStage::GpuCheck
        ));
        assert!(!extends_for_gpu_check(
            true,
            &exited(),
            false,
            PreRpcStage::GpuCheck
        ));
        assert!(!extends_for_gpu_check(
            true,
            &timed_out(false),
            true,
            PreRpcStage::GpuCheck
        ));
        // Only a launch that runs the GPU check (final review M6): a mirror
        // or a host with no graphics card has nothing to wait out there.
        assert!(!extends_for_gpu_check(
            false,
            &timed_out(false),
            false,
            PreRpcStage::GpuCheck
        ));

        // Bounded: ten minutes in all, past twice the slowest measured
        // episode, and never open-ended.
        let total_secs = (super::RPC_WAIT_POLLS + super::GPU_CHECK_EXTRA_POLLS) as u64
            * super::RPC_WAIT_POLL_MS
            / 1000;
        assert_eq!(total_secs, 600);
        assert!(total_secs >= 2 * 218);
    }

    /// The wiring: the extension is one more watched wait, before the
    /// outcome is decided, so the GPU fallback runs only once it is used up.
    #[test]
    fn the_extension_runs_before_the_outcome_is_decided() {
        let src = include_str!("commands.rs");
        let spawn_fn = src
            .split("\nasync fn spawn_node_with_lock_retry(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        let ext = spawn_fn.find("extends_for_gpu_check(").unwrap();
        let extra = spawn_fn.find("GPU_CHECK_EXTRA_POLLS,").unwrap();
        let decide = spawn_fn.find("after_rpc_wait(&wait, slot_empty)").unwrap();
        assert!(ext < extra && extra < decide);
    }

    // ── 0.7.1 Task B: a validating start stuck in the engine's GPU check ──

    /// ZAN'S NODES, 2026-10-01, the leading reading: the card hung during
    /// catch-up and now hangs every consensus start inside the engine's GPU
    /// check. With the evidence, the stopped btxd is followed by a mirror
    /// attempt, which does no GPU work before RPC.
    #[test]
    fn a_start_stuck_in_the_gpu_check_retries_as_a_mirror() {
        for stop in [NoRpcStop::OnSigterm, NoRpcStop::Killed] {
            assert_eq!(
                after_no_rpc_timeout(true, Some(stop), None),
                AfterNoRpcTimeout::RetryAsMirror,
                "{stop:?}"
            );
        }
        // EASYBTX_NODE_TRUSTED_MIRROR=1 already asks for a mirror.
        assert_eq!(
            after_no_rpc_timeout(true, Some(NoRpcStop::Killed), Some(true)),
            AfterNoRpcTimeout::RetryAsMirror
        );
    }

    /// A btxd stuck in the graphics driver outlives even the kill and still
    /// holds the datadir lock: a mirror spawned beside it would only be
    /// refused the lock. So nothing is spawned, and the person is told the
    /// one thing that frees it.
    #[test]
    fn a_card_that_holds_the_node_asks_for_a_restart_and_spawns_nothing() {
        assert_eq!(
            after_no_rpc_timeout(true, Some(NoRpcStop::StillRunning), None),
            AfterNoRpcTimeout::RestartComputer
        );
        let msg = gpu_holds_node_error("graphics card");
        assert!(msg.contains("graphics card"), "{msg}");
        assert!(msg.contains("restart the computer"), "{msg}");
        assert!(msg.contains("press Start"), "{msg}");
        assert_eq!(msg.matches(". ").count(), 0, "one sentence: {msg}");
        assert!(!msg.contains('\u{2014}'), "em-dash in: {msg}");
    }

    /// A Mac's GPU is its "graphics chip" in the app's other sentences, so
    /// these say chip there and card on an NVIDIA machine (final review M7).
    #[test]
    fn the_gpu_sentences_name_the_hardware_as_the_app_does() {
        for word in ["graphics chip", "graphics card"] {
            for s in [
                gpu_holds_node_error(word),
                gpu_check_warming(word),
                driver_release_warming(word),
            ] {
                assert!(s.contains(word), "{s}");
                assert!(!s.contains('\u{2014}'), "em-dash in: {s}");
            }
        }
        assert!(!gpu_check_warming("graphics chip").contains("card"));
    }

    /// A btxd on a wedged NVIDIA card can take well over the kill's 5 s to
    /// go while the driver tears its context down. It is waited for, up to
    /// DRIVER_RELEASE_WAIT, before a restart of the computer is asked for;
    /// one that goes meanwhile is followed by the mirror attempt (final
    /// review I1).
    #[test]
    fn a_card_slow_to_let_go_is_waited_for_before_a_restart_is_asked() {
        assert_eq!(
            after_driver_wait(false, false),
            AfterNoRpcTimeout::RetryAsMirror
        );
        assert_eq!(
            after_driver_wait(true, false),
            AfterNoRpcTimeout::RetryAsMirror
        );
        assert_eq!(
            after_driver_wait(true, true),
            AfterNoRpcTimeout::RestartComputer
        );
        assert_eq!(super::DRIVER_RELEASE_WAIT.as_secs(), 60);

        let src = include_str!("commands.rs");
        let spawn_fn = src
            .split("\nasync fn spawn_node_with_lock_retry(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        let kill = spawn_fn.find(".stop_without_rpc_outcome(").unwrap();
        let wait = spawn_fn
            .find(".wait_after_kill(DRIVER_RELEASE_WAIT)")
            .unwrap();
        let decide = spawn_fn.find("after_driver_wait(").unwrap();
        let held = spawn_fn.find("return Err(gpu_holds_node_error(").unwrap();
        assert!(kill < wait && wait < decide && decide < held);
    }

    /// A Stop pressed while the launch loop stops a stuck btxd waits for the
    /// slot, finds it empty, and leaves; the loop must not then spawn a
    /// mirror behind its back (final review M1). stop_node_inner moves
    /// refresher_gen first, so a moved generation is a Stop.
    #[test]
    fn a_stop_during_the_no_rpc_stop_is_not_followed_by_a_retry() {
        assert!(!stopped_since(7, 7));
        assert!(stopped_since(7, 8));

        let src = include_str!("commands.rs");
        let spawn_fn = src
            .split("\nasync fn spawn_node_with_lock_retry(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        let snap = spawn_fn
            .find("let start_gen = state.refresher_gen.load(Ordering::SeqCst);")
            .unwrap();
        assert!(snap < spawn_fn.find("for attempt in 1..=LAUNCH_ATTEMPTS").unwrap());
        // Both retries that follow a stop the loop made itself look first:
        // the GPU-hang one and the Mac's chip refusal.
        for marker in [
            "AfterNoRpcTimeout::RetryAsMirror => {",
            "btx_core::node::record_matmul_consensus_refused(datadir);",
        ] {
            let at = spawn_fn.find(marker).unwrap();
            let rest = &spawn_fn[at..];
            let check = rest.find("stopped_since(start_gen,").unwrap();
            let retry = rest.find("continue;").unwrap();
            assert!(check < retry, "{marker}");
        }
    }

    /// A retry inside the spawn (GPU hang, Mac chip refusal) re-decides the
    /// signer; what start_node_inner does after the spawn reads that, not the
    /// value it had before (final review M3).
    #[test]
    fn the_start_rereads_the_signer_decision_after_the_spawn() {
        let src = include_str!("commands.rs");
        let start_fn = src
            .split("pub(crate) async fn start_node_inner(")
            .nth(1)
            .and_then(|s| s.split("\nasync fn spawn_node_with_lock_retry(").next())
            .unwrap();
        let spawn = start_fn
            .find("spawn_node_with_lock_retry(app, state")
            .unwrap();
        let reread = start_fn.find("let signer_applies_here = state\n").unwrap();
        let first_use = start_fn.find("ends_orphaned_mirror_launch(").unwrap();
        assert!(spawn < reread && reread < first_use);
    }

    /// After the restart-the-computer error, a Start without a reboot finds
    /// the stuck btxd still holding the folder. That is the graphics driver,
    /// not "another easyBTX app", so the same error is said again (final
    /// review M8).
    #[test]
    fn a_start_beside_the_held_btxd_repeats_the_restart_error() {
        use btx_core::node::DatadirHolder;
        let held = Some(4242);
        assert!(holder_is_gpu_held(
            true,
            DatadirHolder::ManagedBtxd { pid: 4242 },
            held
        ));
        assert!(holder_is_gpu_held(
            true,
            DatadirHolder::OrphanedBtxd { pid: 4242 },
            held
        ));
        // Another process, no record, or no held pid: the ordinary path.
        assert!(!holder_is_gpu_held(
            true,
            DatadirHolder::ManagedBtxd { pid: 7 },
            held
        ));
        assert!(!holder_is_gpu_held(
            false,
            DatadirHolder::ManagedBtxd { pid: 4242 },
            held
        ));
        assert!(!holder_is_gpu_held(
            true,
            DatadirHolder::ManagedBtxd { pid: 4242 },
            None
        ));
        assert!(!holder_is_gpu_held(true, DatadirHolder::Free, held));

        let src = include_str!("commands.rs");
        let start_fn = src
            .split("pub(crate) async fn start_node_inner(")
            .nth(1)
            .and_then(|s| s.split("\nasync fn spawn_node_with_lock_retry(").next())
            .unwrap();
        let holder = start_fn
            .find("let holder = btx_core::node::datadir_holder(&datadir).await;")
            .unwrap();
        let check = start_fn.find("holder_is_gpu_held(").unwrap();
        let plan = start_fn.find("let plan = pre_launch_plan(").unwrap();
        assert!(
            holder < check && check < plan,
            "before the 30 s of rechecks"
        );
        let spawn_fn = src
            .split("\nasync fn spawn_node_with_lock_retry(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        let store = spawn_fn.find("GPU_HELD_PID.store(").unwrap();
        let error = spawn_fn.find("return Err(gpu_holds_node_error(").unwrap();
        assert!(store < error);
        // ...and the launch record is disarmed before that error, so a Stop
        // or Quit after it does not wait out a stop grace on the held btxd.
        let disarm = spawn_fn[..error]
            .rfind("*state.launch.lock().await = None;")
            .expect("the held-btxd error disarms the launch record");
        assert!(store < disarm && disarm < error);
    }

    /// A GPU hang on the last attempt has no attempt left for the mirror, and
    /// "kept exiting right after launch" would be wrong: it says the node
    /// follows signatures from the next Start (final review M9).
    #[test]
    fn a_gpu_hang_on_the_last_attempt_says_what_the_next_start_does() {
        assert!(mirror_attempt_left(1));
        assert!(mirror_attempt_left(super::LAUNCH_ATTEMPTS - 1));
        assert!(!mirror_attempt_left(super::LAUNCH_ATTEMPTS));
        let msg = gpu_hung_on_last_attempt("graphics card");
        assert!(msg.contains("graphics card"), "{msg}");
        assert!(msg.contains("follows signatures"), "{msg}");
        assert!(msg.contains("press Start"), "{msg}");
        assert!(!msg.contains("kept exiting"), "{msg}");
        assert!(!msg.contains('\u{2014}'), "em-dash in: {msg}");

        let src = include_str!("commands.rs");
        let spawn_fn = src
            .split("\nasync fn spawn_node_with_lock_retry(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        let arm = spawn_fn
            .find("AfterNoRpcTimeout::RetryAsMirror => {")
            .unwrap();
        let rest = &spawn_fn[arm..];
        let check = rest.find("mirror_attempt_left(attempt)").unwrap();
        assert!(check < rest.find("continue;").unwrap());
    }

    /// No evidence, no change of role: a timeout that is not the GPU check
    /// (nothing in debug.log yet, the policy line already there, a mirror
    /// launch, or a node whose RPC was up) is only reported, as in Task A.
    #[test]
    fn without_the_gpu_evidence_a_timeout_is_only_reported() {
        for stop in [
            None,
            Some(NoRpcStop::OnSigterm),
            Some(NoRpcStop::Killed),
            Some(NoRpcStop::StillRunning),
        ] {
            assert_eq!(
                after_no_rpc_timeout(false, stop, None),
                AfterNoRpcTimeout::Fail,
                "{stop:?}"
            );
        }
    }

    /// The operator's EASYBTX_NODE_TRUSTED_MIRROR=0 means never a mirror, and
    /// the record yields to it, so a retry would hang the same way.
    #[test]
    fn the_operators_zero_keeps_the_plain_timeout() {
        assert_eq!(
            after_no_rpc_timeout(true, Some(NoRpcStop::Killed), Some(false)),
            AfterNoRpcTimeout::Fail
        );
    }

    /// "Check blocks" in Settings is the way back, in one click: it clears
    /// the owner's choice and the GPU-hang record together.
    #[test]
    fn check_blocks_in_settings_clears_the_hung_record_too() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        btx_core::node::record_gpu_start_hung(dir, btx_core::backend::Backend::Cuda);
        apply_follow_signatures_choice(dir, false).unwrap();
        assert!(!btx_core::node::gpu_start_hung(dir));
        assert!(!btx_core::node::follows_signatures_by_choice(dir));

        // Choosing to follow signatures leaves the record alone and adds the
        // choice.
        btx_core::node::record_gpu_start_hung(dir, btx_core::backend::Backend::Cuda);
        apply_follow_signatures_choice(dir, true).unwrap();
        assert!(btx_core::node::gpu_start_hung(dir));
        assert!(btx_core::node::follows_signatures_by_choice(dir));
    }

    /// The wiring, in the code: the launch reads its own arguments after the
    /// spawn, and on the evidence records the hang, takes the key line out
    /// for the mirror and goes round the loop. An engine upgrade clears the
    /// record next to the Mac's refusal marker, and Settings' switch goes
    /// through the one helper.
    #[test]
    fn the_launch_loop_follows_signatures_after_a_gpu_hang() {
        let src = include_str!("commands.rs");
        let spawn_fn = src
            .split("\nasync fn spawn_node_with_lock_retry(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        let start = spawn_fn.find(".start(").unwrap();
        let args = spawn_fn
            .find("launch_runs_gpu_check(node_backend(), controller.launch_args())")
            .unwrap();
        assert!(start < args, "the arguments exist once the launch ran");
        let stuck = spawn_fn
            .find("stuck_in_gpu_check(gpu_check_launch, &since)")
            .unwrap();
        let record = spawn_fn
            .find("record_gpu_start_hung(datadir, node_backend())")
            .unwrap();
        assert!(stuck < record);
        let signer = spawn_fn[record..]
            .find("signer_after_chip_refusal(")
            .unwrap();
        let retry = spawn_fn[record..].find("continue;").unwrap();
        assert!(
            signer < retry,
            "the key line leaves before the mirror attempt"
        );
        assert!(spawn_fn.contains("gpu_holds_node_error("));

        let start_fn = src
            .split("pub(crate) async fn start_node_inner(")
            .nth(1)
            .and_then(|s| s.split("\nasync fn spawn_node_with_lock_retry(").next())
            .unwrap();
        let refused = start_fn
            .find("clear_matmul_consensus_refused(&datadir);")
            .unwrap();
        let hung = start_fn.find("clear_gpu_start_hung(&datadir);").unwrap();
        assert!(
            hung > refused && hung - refused < 400,
            "cleared on upgrade, beside the refusal marker"
        );

        let settings_fn = src
            .split("pub async fn set_follow_signatures(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        assert!(settings_fn.contains("apply_follow_signatures_choice(&node_datadir(), on)"));
    }
}

/// The probe the RPC wait asks once per poll (Task A review, TESTS): a child
/// that exits is gone, an empty slot is gone, and a slot someone else holds
/// at that instant reads as still there, the safe direction.
#[cfg(all(test, unix))]
mod slot_probe_tests {
    use super::slot_child_gone;
    use btx_core::backend::Backend;
    use btx_core::node::NodeController;
    use tokio::sync::Mutex;

    /// A shell script standing in for btxd. Retries the ETXTBSY race a
    /// freshly written executable can lose (errno 26 on Linux and macOS),
    /// as btx-core's own shim does.
    async fn start_shim(dir: &std::path::Path, body: &str) -> NodeController {
        use std::os::unix::fs::PermissionsExt;
        let shim = dir.join("btxd");
        std::fs::write(&shim, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let conf = dir.join("faststart.conf");
        std::fs::write(&conf, "").unwrap();
        for attempt in 1..=20 {
            let mut controller = NodeController::new();
            match controller
                .start(&shim, dir, &conf, Backend::Cpu, &shim)
                .await
            {
                Ok(()) => return controller,
                Err(e) if attempt < 20 && e.to_string().contains("os error 26") => {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                Err(e) => panic!("shim spawn: {e}"),
            }
        }
        unreachable!()
    }

    #[tokio::test]
    async fn a_child_that_exits_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let slot = Mutex::new(Some(start_shim(tmp.path(), "sleep 0.3; exit 3").await));
        assert!(!slot_child_gone(&slot), "alive at first");
        let started = std::time::Instant::now();
        while !slot_child_gone(&slot) {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(10),
                "the exit was never seen"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    #[test]
    fn an_empty_slot_is_gone() {
        assert!(slot_child_gone(&Mutex::new(None)));
    }

    #[tokio::test]
    async fn a_held_slot_reads_as_still_there() {
        let slot: Mutex<Option<NodeController>> = Mutex::new(None);
        let _held = slot.lock().await;
        assert!(!slot_child_gone(&slot));
    }

    // ── The engine's scheduling policy on the slow tick (0.7.2) ────────────
    use super::{retune_adopted_engine, retune_spawned_engine, SpawnedRetune};
    use btx_core::engine_priority::{EnginePriority, FAR_BEHIND_BLOCKS};

    #[test]
    fn an_empty_slot_has_no_child_to_retune() {
        assert_eq!(
            retune_spawned_engine(&Mutex::new(None), 0),
            SpawnedRetune::NoChild
        );
    }

    #[tokio::test]
    async fn a_held_slot_is_looked_at_again_later() {
        let slot: Mutex<Option<NodeController>> = Mutex::new(None);
        let _held = slot.lock().await;
        assert_eq!(
            retune_spawned_engine(&slot, FAR_BEHIND_BLOCKS + 1),
            SpawnedRetune::Busy
        );
    }

    /// The spawned child: under the spawn policy after `start`, lifted far
    /// behind, kept between the lines, back at the tip; a hold is left alone.
    /// Off macOS it stays Normal throughout.
    #[tokio::test]
    async fn the_spawned_engine_follows_the_gap() {
        use EnginePriority::{Background, Normal};
        let tmp = tempfile::tempdir().unwrap();
        let slot = Mutex::new(Some(start_shim(tmp.path(), "sleep 30").await));
        let mut seen = Vec::new();
        for behind in [0, FAR_BEHIND_BLOCKS + 1, 200, 0] {
            assert_eq!(retune_spawned_engine(&slot, behind), SpawnedRetune::Handled);
            seen.push(slot.lock().await.as_ref().unwrap().engine_priority());
        }
        slot.lock()
            .await
            .as_mut()
            .unwrap()
            .hold_normal_priority()
            .ok();
        retune_spawned_engine(&slot, 0);
        let held = slot.lock().await.as_ref().unwrap().engine_priority();
        if let Some(c) = slot.lock().await.as_mut() {
            c.stop_without_rpc(std::time::Duration::from_secs(2)).await;
        }
        if cfg!(target_os = "macos") {
            assert_eq!(seen, vec![Background, Normal, Normal, Background]);
            assert_eq!(held, Normal, "a hold is not retuned away");
        } else {
            assert_eq!(seen, vec![Normal; 4]);
        }
    }

    #[test]
    fn no_adopted_pid_forgets_the_last_one() {
        let mut policy = Some((42, EnginePriority::Background));
        retune_adopted_engine(None, &mut policy, 0);
        assert_eq!(policy, None);
    }

    /// The adopted node: its first policy is applied, not assumed, so a node
    /// the previous app left in the background is lifted when far behind,
    /// and the result is remembered for that pid.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_adopted_engine_gets_the_policy_applied_not_assumed() {
        use btx_core::engine_priority::{apply_engine_priority, is_background};
        use EnginePriority::{Background, Normal};
        let mut node = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = node.id();
        apply_engine_priority(pid, Background).unwrap();
        let mut policy = None;
        retune_adopted_engine(Some(pid), &mut policy, FAR_BEHIND_BLOCKS + 1);
        let far = (policy, is_background(pid));
        retune_adopted_engine(Some(pid), &mut policy, 0);
        let tip = (policy, is_background(pid));
        let _ = node.kill();
        let _ = node.wait();
        assert_eq!(far, (Some((pid, Normal)), Some(false)));
        assert_eq!(tip, (Some((pid, Background)), Some(true)));
    }

    /// A hold lifts the spawned child to normal priority, the retune leaves
    /// it there, and its release puts it back under the spawn policy.
    #[tokio::test]
    async fn a_hold_lifts_the_engine_until_it_is_released() {
        use super::{hold_engine_normal, release_engine_hold};
        use btx_core::engine_priority::engine_priority_at_spawn;
        let tmp = tempfile::tempdir().unwrap();
        let slot = Mutex::new(Some(start_shim(tmp.path(), "sleep 30").await));
        let read = |c: &NodeController| (c.engine_priority(), c.priority_held());
        hold_engine_normal(&slot, "a test").await;
        let held = read(slot.lock().await.as_ref().unwrap());
        retune_spawned_engine(&slot, 0);
        let after_retune = read(slot.lock().await.as_ref().unwrap());
        release_engine_hold(&slot).await;
        let released = read(slot.lock().await.as_ref().unwrap());
        if let Some(c) = slot.lock().await.as_mut() {
            c.stop_without_rpc(std::time::Duration::from_secs(2)).await;
        }
        assert_eq!(held, (EnginePriority::Normal, true));
        assert_eq!(after_retune, (EnginePriority::Normal, true));
        assert_eq!(released, (engine_priority_at_spawn(), false));
        // Without a child there is nothing to hold.
        hold_engine_normal(&Mutex::new(None), "a test").await;
    }

    /// The GPU-check extension takes the hold before its wait and RPC up
    /// releases it; a snapshot load takes it before the load task and its
    /// watch releases it for the same run only.
    #[test]
    fn the_gpu_check_extension_and_the_snapshot_load_run_at_normal_priority() {
        let src = include_str!("commands.rs");
        let launch = src
            .split("async fn spawn_node_with_lock_retry(")
            .nth(1)
            .unwrap();
        let ext = launch.split("if extends_for_gpu_check(").nth(1).unwrap();
        let hold = ext.find("hold_engine_normal(&state.node").unwrap();
        let wait = ext.find("GPU_CHECK_EXTRA_POLLS,").unwrap();
        assert!(hold < wait, "the hold comes before the extension's wait");
        let ready = ext
            .split("(AfterRpcWait::Ready, RpcWait::Ready(client)) => {")
            .nth(1)
            .unwrap();
        assert!(
            ready.find("release_engine_hold(&state.node)").unwrap()
                < ready.find("return Ok(client)").unwrap()
        );
        let start = src
            .split("pub(crate) async fn start_node_inner(")
            .nth(1)
            .unwrap();
        assert!(
            start
                .find("hold_engine_normal(&state.node, \"the snapshot loads\")")
                .unwrap()
                < start.find("ensure_snapshot_loaded_with(").unwrap()
        );
        let watch = src.split("fn spawn_load_watch(").nth(1).unwrap();
        let gen_check = watch
            .find("refresher_gen.load(Ordering::SeqCst) == gen")
            .unwrap();
        let release = watch.find("release_engine_hold(&state.node)").unwrap();
        let after = watch.find("after_snapshot_load(").unwrap();
        assert!(gen_check < release && release < after);
    }

    /// "Same chain as other sources" shows only while the node runs and once
    /// a comparison exists; an old one is the core's grey NOT RUN row, never
    /// the last green.
    #[test]
    fn the_chain_agreement_row_needs_a_running_node_and_a_comparison() {
        use btx_core::chain_agreement::{decide, Own, Read};
        let a = |h: &str| "a".repeat(64).replace('a', h);
        let reads = [
            Read {
                id: "btxscan".into(),
                tip: Some(240_010),
                tip_at: 1_000,
                hash: Some(a("1")),
                error: None,
            },
            Read {
                id: "byronbay".into(),
                tip: Some(240_010),
                tip_at: 1_000,
                hash: Some(a("1")),
                error: None,
            },
        ];
        let own = Own {
            tip: 240_010,
            hash: Some(a("1")),
        };
        let agreement = decide(240_000, &own, &reads, 1_000);
        assert_eq!(
            super::chain_agreement_row(false, Some(&agreement), 1_000),
            None
        );
        assert_eq!(super::chain_agreement_row(true, None, 1_000), None);
        let row = super::chain_agreement_row(true, Some(&agreement), 1_060).unwrap();
        assert_eq!(row.word, "AGREE");
        assert_eq!(row.status, "ok");
        let old = super::chain_agreement_row(true, Some(&agreement), 1_000 + 31 * 60).unwrap();
        assert_eq!(old.status, "unknown");
    }

    /// The comparison runs beside the refresher: it ends with the run (the
    /// same generation), does nothing without a node, and asks no more often
    /// than every CHECK_EVERY_SECS.
    #[test]
    fn the_chain_agreement_checker_ends_with_the_run_and_waits_between_checks() {
        let src = include_str!("commands.rs");
        let body = src
            .split("\nfn spawn_chain_agreement_checker(")
            .nth(1)
            .expect("the checker exists")
            .split("\n}\n")
            .next()
            .unwrap();
        assert!(body.contains("gen_counter.load(Ordering::SeqCst) != gen"));
        assert!(body.contains("rpc_slot.lock().await.clone() else"));
        assert!(body.contains("chain_agreement::CHECK_EVERY_SECS"));
        let refresher = src.split("\nfn spawn_status_refresher(").nth(1).unwrap();
        assert!(refresher
            .split("\n}\n")
            .next()
            .unwrap()
            .contains("spawn_chain_agreement_checker(state, gen)"));
    }

    /// The refresher asks for the adopted node only when the slot has no
    /// child AND the app is attached to its own orphan, and reads the pid
    /// through the name-checked helper.
    #[test]
    fn the_refresher_retunes_an_adopted_node_only_when_it_is_ours() {
        let src = include_str!("commands.rs");
        let tick = src.split("fn spawn_status_refresher(").nth(1).unwrap();
        let call = tick
            .split("retune_spawned_engine(&node_slot, behind) == SpawnedRetune::NoChild")
            .nth(1)
            .expect("the spawned retune comes first");
        let guard = call.find("Some(AttachedTo::OurOrphan)").unwrap();
        let read = call.find("verified_btxd_pidfile_pid(").unwrap();
        let adopted = call.find("retune_adopted_engine(pid").unwrap();
        assert!(guard < read && read < adopted);
    }
}

/// The snapshot network in the app: the keeper's poll near the grid, what the
/// diary step and the producer say, the refresher's wiring, and the words
/// beside the switch.
#[cfg(test)]
mod snapshot_network_tests {
    use super::{
        diary_note, keeper_poll, producer_line, snapshot_steps, CONFIRM_EVERY_TICKS,
        CONFIRM_FIRST_TICK,
    };
    use btx_core::diary::{DiaryEntry, DiaryOutcome};
    use btx_core::snapshot_producer::{SendOutcome, Submission, SubmissionOutcome};
    use std::time::Duration;

    #[test]
    fn the_keeper_looks_every_few_seconds_only_right_before_a_grid_height() {
        assert_eq!(keeper_poll(Some(233_398)), Duration::from_secs(3));
        assert_eq!(keeper_poll(Some(233_399)), Duration::from_secs(3));
        assert_eq!(keeper_poll(Some(233_397)), Duration::from_secs(30));
        // On the grid the export happens in that very tick.
        assert_eq!(keeper_poll(Some(233_400)), Duration::from_secs(30));
        assert_eq!(keeper_poll(None), Duration::from_secs(30));
    }

    #[test]
    fn the_diary_step_says_what_it_wrote_and_stays_quiet_otherwise() {
        let e = DiaryEntry {
            height: 233_400,
            block_hash: "11bd18812b6afcd1aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            hash_serialized: "ab".repeat(32),
            coins: 140_936,
            chain_tx: 250_000,
            recorded_at: 0,
        };
        assert_eq!(
            diary_note(&Ok(DiaryOutcome::Recorded(e))).as_deref(),
            Some("wrote 233400 (block 11bd18812b6afcd1, 140936 coins)")
        );
        assert_eq!(
            diary_note(&Ok(DiaryOutcome::AlreadyRecorded(233_400))),
            None
        );
        assert_eq!(diary_note(&Ok(DiaryOutcome::NotOnGrid)), None);
        for o in [DiaryOutcome::NotValidating, DiaryOutcome::Unvalidated] {
            assert!(diary_note(&Ok(o)).unwrap().starts_with("not kept: "));
        }
        assert!(diary_note(&Ok(DiaryOutcome::TipMoved))
            .unwrap()
            .contains("100 blocks later"));
        assert_eq!(
            diary_note(&Err("gettxoutsetinfo: timed out".into())).as_deref(),
            Some("gettxoutsetinfo: timed out")
        );
    }

    #[test]
    fn the_producer_says_one_line_per_outcome_and_nothing_when_not_due() {
        assert_eq!(producer_line(&SendOutcome::NotDue, 233_400), None);
        assert!(producer_line(&SendOutcome::NotListed, 233_400)
            .unwrap()
            .contains("not on the operator list, so nothing is sent to easybtx.com"));
        let failed = SendOutcome::Failed {
            error: "HTTP 503".into(),
        };
        assert_eq!(
            producer_line(&failed, 233_400).as_deref(),
            Some(
                "sending block 233400 to easybtx.com failed; trying again in ten minutes: HTTP 503"
            )
        );
        let sent = SendOutcome::Sent(Submission {
            height: 233_400,
            block_hash: "11".repeat(32),
            statement_hash: "d3ee9312".repeat(8),
            attempts: 1,
            first_tried_at: 0,
            last_tried_at: 0,
            outcome: SubmissionOutcome::Sent {
                at: 0,
                file: "stored".into(),
                operators: vec!["Mende".into()],
                signers: vec![],
                confirmed: false,
            },
        });
        assert_eq!(
            producer_line(&sent, 233_400).as_deref(),
            Some(
                "sent block 233400 to easybtx.com (statement d3ee9312d3ee9312, file stored, \
                 signed by Mende)"
            )
        );
    }

    /// Every validating node keeps the diary from the refresher, off the
    /// tick, and the confirmer's first round goes out about two minutes in,
    /// then every ten.
    #[test]
    fn the_refresher_keeps_the_diary_and_runs_the_confirmer_off_the_tick() {
        assert_eq!(
            btx_core::snapshot_confirmer::CONFIRM_EVERY_SECS,
            600,
            "ten minutes"
        );
        // Off the grid, nothing busy: the counter climbs, no diary step.
        let off_grid = 226_150;
        let mut tick = CONFIRM_FIRST_TICK;
        let mut rounds_at = Vec::new();
        for n in 1..=440u32 {
            let s = snapshot_steps(off_grid, tick, false, false);
            assert!(!s.diary);
            if s.confirm {
                rounds_at.push(n);
            }
            tick = s.confirm_tick;
        }
        // The first round two minutes in (40 ticks of 3 s), then every ten
        // minutes (200 ticks).
        assert_eq!(rounds_at, vec![40, 240, 440]);

        // A round still running when the counter is up: none starts, the
        // counter is not reset, and the first free tick starts one.
        let up = CONFIRM_EVERY_TICKS - 1;
        let busy = snapshot_steps(off_grid, up, false, true);
        assert!(!busy.confirm);
        assert_eq!(busy.confirm_tick, CONFIRM_EVERY_TICKS);
        let busy = snapshot_steps(off_grid, busy.confirm_tick, false, true);
        assert!(!busy.confirm);
        let free = snapshot_steps(off_grid, busy.confirm_tick, false, false);
        assert!(free.confirm);
        assert_eq!(free.confirm_tick, 0);

        // The diary on the grid only, never two at once, and on its own:
        // a running confirmer round does not hold it back.
        assert!(snapshot_steps(226_200, 0, false, true).diary);
        assert!(!snapshot_steps(226_200, 0, true, false).diary);
        assert!(!snapshot_steps(226_201, 0, false, false).diary);

        // And the refresher acts on this decision, with the slow handle.
        let src = include_str!("commands.rs");
        let refresher = src
            .split("\nfn spawn_status_refresher(")
            .nth(1)
            .and_then(|s| s.split("\nfn ").next())
            .unwrap();
        for part in [
            "let steps = snapshot_steps(",
            "if steps.diary {",
            "if steps.confirm {",
            "diary_step(&rpc, mode, &report)",
            "confirm_round(&rpc, trusted, genesis, &report)",
            "rpc.with_timeout(SNAPSHOT_RPC_TIMEOUT)",
        ] {
            assert!(refresher.contains(part), "the refresher lost {part}");
        }
    }

    /// The 5-minute chain-state write (btx_core::state_flush) is asked from
    /// the refresher's answered-tick arm, on its own long handle, off the
    /// tick, and its waiting flag is cleared when the request ends.
    #[test]
    fn the_refresher_asks_for_the_chain_state_write_off_the_tick() {
        let src = include_str!("commands.rs");
        let refresher = src
            .split("\nfn spawn_status_refresher(")
            .nth(1)
            .and_then(|s| s.split("\nfn ").next())
            .unwrap();
        let answered_arm_ends = refresher
            .find("Err(AppError::Rpc { code: -28, .. })")
            .expect("the warming-up arm");
        let gate = refresher
            .find("btx_core::state_flush::flush_due(")
            .expect("the refresher lost the chain-state write");
        assert!(
            gate < answered_arm_ends,
            "only on a tick whose read answered"
        );
        let step = &refresher[gate..answered_arm_ends];
        let spawn = step
            .find("tauri::async_runtime::spawn(")
            .expect("off the tick");
        for (part, after_spawn) in [
            ("chain.initial_block_download,", false),
            ("flush_in_flight.load(Ordering::SeqCst),", false),
            ("flush_asked = std::time::Instant::now();", false),
            ("flush_in_flight.store(true, Ordering::SeqCst);", false),
            (
                "rpc.with_timeout(btx_core::state_flush::FLUSH_TIMEOUT)",
                false,
            ),
            ("btx_core::state_flush::flush(&rpc)", true),
            (
                "btx_core::state_flush::outcome_line(previous, &result)",
                true,
            ),
            ("in_flight.store(false, Ordering::SeqCst);", true),
        ] {
            let at = step
                .find(part)
                .unwrap_or_else(|| panic!("the write step lost {part}"));
            assert_eq!(
                at > spawn,
                after_spawn,
                "{part} on the wrong side of the spawn"
            );
        }
    }

    /// The words beside the switch and its answer name the grid and the
    /// depth the keeper uses, and none of the old timings.
    #[test]
    fn the_switch_says_every_100_blocks_and_144_deep() {
        let html = include_str!("../../index.html");
        let ts = include_str!("../../src/main.ts");
        let rs = include_str!("commands.rs");
        let copy = "About 9 MB, taken every 100 blocks and offered once it is 144 blocks deep, \
                    about three and a half hours later";
        assert!(html.contains(copy) && ts.contains(copy));
        let answer = rs
            .split("pub async fn set_snapshot_serve(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        assert!(answer.contains("a multiple of 100 blocks"));
        assert!(answer.contains("144 blocks deep, about three and a half hours later"));
        for text in [html, ts, answer] {
            for old in ["every 500 blocks", "refreshed every"] {
                assert!(!text.contains(old), "{old} is still there");
            }
        }
        for text in [copy, answer] {
            assert!(!text.contains('\u{2014}') && !text.contains("ten confirmations"));
        }
        assert_eq!(btx_core::snapshot_serve::EXPORT_GRID, 100);
        assert_eq!(btx_core::snapshot_serve::CONFIRMATIONS_REQUIRED, 144);
    }
}

#[cfg(test)]
mod twin_freeze_removal {
    /// btx_core::twin_freeze works around btxchain/btx#280 and #285, which
    /// 0.35 fixes. On the bump that pins 0.35 this fails: delete the module,
    /// its refresher step and status line, and this test
    /// (docs/btx-update-protocol.md, Part B).
    #[test]
    fn engine_pin_still_needs_twin_freeze() {
        assert!(
            btx_core::twin_freeze::engine_needs_it(super::NODE_RELEASE_TAG),
            "{} is pinned: remove btx_core::twin_freeze and its wiring",
            super::NODE_RELEASE_TAG
        );
    }
}

#[cfg(test)]
mod swarm_tests {
    use super::{
        claim_swarm_repair, note_swarm_repair, swarm_not_now, swarm_refetch_wanted,
        swarm_repair_after_failure, swarm_repair_failed_note, swarm_repair_spent, SwarmNotNow,
        SwarmRepair, SWARM_ENGINE_REPAIRED,
    };
    use super::{
        claim_swarm_switch, clear_swarm_hold, engine_did_not_come_up, falls_back_from_swarm_engine,
        header_bootstrap_restart_due, hold_swarm_engine_back, swarm_card, swarm_crash_step,
        swarm_damage_line, swarm_engine_for_launch, swarm_engine_pin, swarm_hold, swarm_on_refusal,
        swarm_restart_step, swarm_signs_in, swarm_switch_message, swarm_switch_needs_restart,
        update_public_key, update_signature_ok, AfterPass, EngineFailure, StartPasses, SwarmCrash,
        SwarmCrashStep, SwarmFacts, ALREADY_STARTING, NODE_RELEASE_TAG, SWARM_ENGINE_FELL_BACK,
        SWARM_ENGINE_KEY_SUFFIX, SWARM_SIGNER_REFUSAL,
    };
    use crate::state::SwarmFetch;
    use btx_core::swarm::{Guard, Report, Seen};
    use btx_core::swarm_engine::Health;
    use std::path::PathBuf;

    /// The tests that touch this run's hold flag (`SWARM_ENGINE_HELD_THIS_RUN`, one
    /// per process) take this first: run in parallel, one cleared the flag
    /// while another was asserting it, and the hold test failed about half the
    /// time (measured 2026-11-25 at 55d9819).
    static HOLD_FLAG: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn report() -> Report {
        Report {
            models_held: 0,
            peers_seen: 0,
            shared_families: vec![],
            lan_discovery: true,
            lan_error: String::new(),
            guard: Guard::Ready,
            observing_only: true,
        }
    }

    /// A Linux node that does not sign, with the engine installed and the
    /// switch on: the case in which the swarm runs.
    fn facts() -> SwarmFacts {
        SwarmFacts {
            linux: true,
            wanted: true,
            signs_here: false,
            fetchable: true,
            engine_installed: true,
            engine_damaged: None,
            held_back: None,
            fetch: SwarmFetch::Idle,
            download_mb: 470,
            restarting: false,
        }
    }

    /// The swarm engine launches only when all four hold; every other case is
    /// the default engine.
    #[test]
    fn the_swarm_engine_launches_only_on_linux_switched_on_not_signing_and_installed() {
        let root = || {
            Some(PathBuf::from(
                "/h/.local/btx/v0.34.16-modelnet/linux-x86_64",
            ))
        };
        assert_eq!(
            swarm_engine_for_launch(true, true, false, false, root()),
            root()
        );
        for (linux, wanted, signs, held, installed) in [
            (false, true, false, false, root()), // Windows, macOS
            (true, false, false, false, root()), // switched off: back to the default engine
            (true, true, true, false, root()),   // a signer
            (true, true, false, true, root()),   // it failed and is held back
            (true, true, false, false, None),    // download failed, damaged or never made
        ] {
            assert_eq!(
                swarm_engine_for_launch(linux, wanted, signs, held, installed.clone()),
                None,
                "linux={linux} wanted={wanted} signs={signs} held={held} installed={installed:?}"
            );
        }
    }

    /// Only a launch of the swarm engine that wrote down that the engine
    /// itself did not come up falls back. The sentence is never read.
    #[test]
    fn a_swarm_engine_that_did_not_come_up_falls_back_and_nothing_else_does() {
        for kind in [
            EngineFailure::CouldNotRun,
            EngineFailure::ExitedBeforeAnswering,
            EngineFailure::NeverAnswered,
            EngineFailure::FileNotLoaded,
        ] {
            assert!(falls_back_from_swarm_engine(true, Some(kind), false, false));
            // The default engine was the one launched: its error stands.
            assert!(!falls_back_from_swarm_engine(
                false,
                Some(kind),
                false,
                false
            ));
            // The app is quitting: no second start.
            assert!(!falls_back_from_swarm_engine(true, Some(kind), true, false));
            // A btxd the graphics driver holds: nothing can start beside it.
            assert!(!falls_back_from_swarm_engine(true, Some(kind), false, true));
        }
        // Nothing written down: a Quit, a Stop, a snapshot that could not be
        // set aside, a full disk, the graphics check, a recovery step or
        // roll-back. None of them is the engine's.
        assert!(!falls_back_from_swarm_engine(true, None, false, false));
    }

    /// The kind is written down only while the launch's own sentence is the
    /// one that ends the start; a roll-back by the read-block recovery puts
    /// another sentence there, and then nothing is written.
    #[test]
    fn a_rolled_back_recovery_start_is_not_written_down_as_the_engines() {
        let slot = std::sync::Mutex::new(None);
        engine_did_not_come_up(
            &slot,
            EngineFailure::ExitedBeforeAnswering,
            "the node kept exiting right after launch: x",
            "Everything was put back. It said: the node kept exiting right after launch: x",
        );
        assert_eq!(*slot.lock().unwrap(), None);
        engine_did_not_come_up(
            &slot,
            EngineFailure::ExitedBeforeAnswering,
            "the node kept exiting right after launch: x",
            "the node kept exiting right after launch: x",
        );
        assert_eq!(
            *slot.lock().unwrap(),
            Some(EngineFailure::ExitedBeforeAnswering)
        );
    }

    /// Every `Err` the launch can return, and whether it writes a kind down.
    /// This is the list the fallback is decided from; a new way to fail has
    /// to be put on it.
    #[test]
    fn each_way_the_launch_fails_is_classed_at_the_place_it_is_made() {
        let src = include_str!("commands.rs");
        let production = src.split("\nmod swarm_tests {").next().unwrap();
        let spawn_fn = production
            .split(concat!("\nasync fn spawn_node_with", "_lock_retry("))
            .nth(1)
            .and_then(|s| s.split("\nfn spawn_warmup_watcher(").next())
            .unwrap();
        // The engine's: four places, one kind each.
        for (kind, times) in [
            ("EngineFailure::CouldNotRun", 1),
            ("EngineFailure::NeverAnswered", 1),
            ("EngineFailure::FileNotLoaded", 1),
            ("EngineFailure::ExitedBeforeAnswering", 1),
        ] {
            assert_eq!(spawn_fn.matches(kind).count(), times, "{kind}");
        }
        assert_eq!(spawn_fn.matches("engine_did_not_come_up(").count(), 3);
        assert_eq!(spawn_fn.matches("note_engine_failure(").count(), 1);
        // A full disk is not "could not be run", and warming through the
        // whole wait is not "never answered".
        let could_not = spawn_fn.find("EngineFailure::CouldNotRun").unwrap();
        assert!(spawn_fn[..could_not].ends_with(
            "if !matches!(e, AppError::Disk(_)) {\n                    note_engine_failure(engine_failure, "
        ));
        let never = spawn_fn.find("EngineFailure::NeverAnswered").unwrap();
        assert!(spawn_fn[..never]
            .contains("if !graceful {\n                        engine_did_not_come_up("));
        // Not the engine's: every other `Err` this function makes. Counted,
        // so that one added later is looked at.
        for (text, times) in [
            ("\"the app is quitting, so the node is not starting\"", 1),
            ("honour_pending_set_aside(datadir)?", 1),
            ("\"the node was stopped while it was starting\"", 8),
            ("return Err(gpu_hung_on_last_attempt(gpu_word));", 1),
            ("return Err(gpu_holds_node_error(gpu_word));", 1),
            ("return Err(said);", 1), // the read-block recovery's answer
            // SwapNet failed to start and could not be held back.
            ("return Err(format!(\"{said} {msg}\"));", 1),
        ] {
            assert_eq!(spawn_fn.matches(text).count(), times, "{text}");
        }
        // Together: 13 returns that write nothing and 3 ends in `ended`
        // (two returns and the function's last line), one `?` on the
        // set-aside and one on the spawn.
        assert_eq!(spawn_fn.matches("return Err(").count(), 15);
        assert_eq!(spawn_fn.matches("Err(ended)").count(), 3);
        assert_eq!(spawn_fn.matches("?;").count(), 2);
    }

    /// The fallback sits at the one call that runs an engine and holds the
    /// engine back before the start begins again.
    #[test]
    fn the_fallback_is_at_the_launch() {
        let src = include_str!("commands.rs");
        let production = src.split("\nmod swarm_tests {").next().unwrap();
        let once = production
            .split("\nasync fn start_node_once(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        let launch = once.find("spawn_node_with_lock_retry(app, state").unwrap();
        let decided = once.find("falls_back_from_swarm_engine(").unwrap();
        let held = once.find("hold_swarm_engine_back(&datadir, &e);").unwrap();
        let again = once
            .find("return Err(SWARM_ENGINE_FELL_BACK.to_string());")
            .unwrap();
        assert!(launch < decided && decided < held && held < again);
        assert!(once[decided..held].contains("swarm_root.is_some()"));
        assert!(once[decided..held].contains("state.quitting.load(Ordering::SeqCst)"));
        assert_eq!(
            production.matches("falls_back_from_swarm_engine(").count(),
            2,
            "its definition and the launch"
        );
        // The engine decision reads the hold and the folder's signing keys.
        assert!(once.contains("swarm_held.is_some(),"));
        assert!(
            once.contains("swarm_signs_in(&datadir, settings.signer_enabled, signer_applies_here)")
        );
        // And the start loop is the counted one.
        let loop_fn = production
            .split("pub(crate) async fn start_node_held(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        assert!(loop_fn.contains("passes.after(start_node_once(app, state).await)"));
        assert!(loop_fn.contains("withdraw_swarm_hold(&datadir, &error);"));
    }

    /// One start, run pass by pass the way `start_node_held` runs it, with
    /// the real launch rule and the real hold file deciding each pass's
    /// engine. `outcome(engine_is_swarm)` is what a launch on that engine
    /// does. Returns the engine of each pass and how the start ended.
    fn run_start(
        dir: &std::path::Path,
        mut outcome: impl FnMut(bool) -> Result<(), (Option<EngineFailure>, String)>,
    ) -> (Vec<&'static str>, AfterPass) {
        let root = Some(PathBuf::from("/h/.local/btx/x-modelnet/linux-x86_64"));
        let mut passes = StartPasses::default();
        let mut engines = Vec::new();
        loop {
            let held = btx_core::swarm::engine_held_back(dir).is_some();
            let swarm = swarm_engine_for_launch(true, true, false, held, root.clone()).is_some();
            engines.push(if swarm { "swarm" } else { "default" });
            let result = match outcome(swarm) {
                Ok(()) => Ok(()),
                Err((failure, error)) => {
                    if falls_back_from_swarm_engine(swarm, failure, false, false) {
                        btx_core::swarm::hold_engine_back(dir, "0.8.1", &error).unwrap();
                        Err(SWARM_ENGINE_FELL_BACK.to_string())
                    } else {
                        Err(error)
                    }
                }
            };
            match passes.after(result) {
                AfterPass::Again => assert!(engines.len() < 10, "a start that goes round"),
                AfterPass::Failed {
                    error,
                    withdraw_hold,
                } => {
                    if withdraw_hold {
                        btx_core::swarm::clear_engine_hold(dir).unwrap();
                    }
                    return (
                        engines,
                        AfterPass::Failed {
                            error,
                            withdraw_hold,
                        },
                    );
                }
                done => return (engines, done),
            }
        }
    }

    fn exited() -> (Option<EngineFailure>, String) {
        (
            Some(EngineFailure::ExitedBeforeAnswering),
            "the node kept exiting right after launch: x".to_string(),
        )
    }

    #[test]
    fn a_start_on_a_broken_swarm_engine_ends_on_the_default_engine_and_stays_there() {
        let _flag = HOLD_FLAG.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let swarm_is_broken = |swarm: bool| if swarm { Err(exited()) } else { Ok(()) };
        // This start: the swarm engine, then the default engine, started.
        assert_eq!(
            run_start(dir.path(), swarm_is_broken),
            (vec!["swarm", "default"], AfterPass::Started)
        );
        let held = btx_core::swarm::engine_held_back(dir.path()).unwrap();
        assert_eq!(held.why, "the node kept exiting right after launch: x");
        // Every later start, a new run of the app included (the file is all
        // that is read): the default engine, one pass. No going back and forth.
        for _ in 0..3 {
            assert_eq!(
                run_start(dir.path(), swarm_is_broken),
                (vec!["default"], AfterPass::Started)
            );
        }
        // The owner asks again: the swarm engine is tried once more.
        clear_swarm_hold(dir.path());
        assert_eq!(
            run_start(dir.path(), |_| Ok(())),
            (vec!["swarm"], AfterPass::Started)
        );
        assert_eq!(btx_core::swarm::engine_held_back(dir.path()), None);
    }

    #[test]
    fn what_stops_both_engines_is_not_held_against_the_swarm_engine() {
        let dir = tempfile::tempdir().unwrap();
        // Both exit: the default engine's error is the one shown, and the
        // hold made for the swarm engine is taken back.
        let (engines, ended) = run_start(dir.path(), |swarm| {
            if swarm {
                Err(exited())
            } else {
                Err((
                    Some(EngineFailure::ExitedBeforeAnswering),
                    "the node kept exiting right after launch: the datadir is pruned".into(),
                ))
            }
        });
        assert_eq!(engines, vec!["swarm", "default"]);
        assert_eq!(
            ended,
            AfterPass::Failed {
                error: "the node kept exiting right after launch: the datadir is pruned".into(),
                withdraw_hold: true,
            }
        );
        assert_eq!(btx_core::swarm::engine_held_back(dir.path()), None);
        // So the next start tries the swarm engine again, and never more
        // than two passes.
        assert_eq!(
            run_start(dir.path(), |_| Ok(())),
            (vec!["swarm"], AfterPass::Started)
        );
    }

    #[test]
    fn a_failure_that_is_not_the_engines_ends_the_start_on_the_engine_it_ran() {
        for error in [
            "the app is quitting, so the node is not starting",
            "the node was stopped while it was starting",
            "easyNode could not move a snapshot it did not accept out of the way",
            "this machine's graphics card did not finish the node engine's start-up check",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (engines, ended) = run_start(dir.path(), |_| Err((None, error.to_string())));
            assert_eq!(engines, vec!["swarm"], "{error}");
            assert_eq!(
                ended,
                AfterPass::Failed {
                    error: error.to_string(),
                    withdraw_hold: false,
                }
            );
            assert_eq!(btx_core::swarm::engine_held_back(dir.path()), None);
        }
    }

    #[test]
    fn the_start_loop_counts_recovery_steps_and_takes_the_fallback_once() {
        let step = || Err(crate::read_block_recovery::STEP_TAKEN.to_string());
        let fell = || Err(SWARM_ENGINE_FELL_BACK.to_string());
        // Two rungs, then started.
        let mut p = StartPasses::default();
        assert_eq!(p.after(step()), AfterPass::Again);
        assert_eq!(p.after(step()), AfterPass::Again);
        assert_eq!(p.after(Ok(())), AfterPass::Started);
        // A third rung ends the start.
        let mut p = StartPasses::default();
        assert_eq!(p.after(step()), AfterPass::Again);
        assert_eq!(p.after(step()), AfterPass::Again);
        let AfterPass::Failed {
            error,
            withdraw_hold,
        } = p.after(step())
        else {
            panic!("a third step goes on");
        };
        assert!(error.contains("kept stopping on a known engine error"));
        assert!(!withdraw_hold);
        // The fallback and the rungs are counted apart: a step on the swarm
        // engine, the fallback, a step on the default engine, started.
        let mut p = StartPasses::default();
        assert_eq!(p.after(step()), AfterPass::Again);
        assert_eq!(p.after(fell()), AfterPass::Again);
        assert_eq!(p.after(step()), AfterPass::Again);
        assert_eq!(p.after(Ok(())), AfterPass::Started);
        // A second fallback in one start cannot go round: it ends the start
        // in a sentence, and the hold stays.
        let mut p = StartPasses::default();
        assert_eq!(p.after(fell()), AfterPass::Again);
        let AfterPass::Failed {
            error,
            withdraw_hold,
        } = p.after(fell())
        else {
            panic!("a second fallback goes on");
        };
        assert_ne!(error, SWARM_ENGINE_FELL_BACK);
        assert!(error.contains("swarm engine did not start"));
        assert!(!error.contains("  "), "{error:?}");
        assert!(!withdraw_hold);
        // The word is not one a launch can fail with.
        assert_ne!(
            SWARM_ENGINE_FELL_BACK,
            crate::read_block_recovery::STEP_TAKEN
        );
    }

    /// One start with the repair in it, pass by pass as `start_node_held`
    /// runs it: the real launch rule, the real hold file, the real repair
    /// rule, the real pass counter, and the repair record in the node folder
    /// `dir`, read at every failure as the app reads it (so a call is a new
    /// run of the app as far as the bound is concerned). `runnable` is
    /// whether the swarm engine's btxd has its execute bit; `fixes` is
    /// whether giving it back is what the engine needed.
    fn run_start_with_repair(
        dir: &std::path::Path,
        now: u64,
        runnable: &mut bool,
        fixes: bool,
    ) -> (Vec<&'static str>, AfterPass) {
        let root = Some(PathBuf::from("/h/.local/btx/x-modelnet/linux-x86_64"));
        let mut passes = StartPasses::default();
        let mut engines = Vec::new();
        loop {
            let held = btx_core::swarm::engine_held_back(dir).is_some();
            let swarm = swarm_engine_for_launch(true, true, false, held, root.clone()).is_some();
            engines.push(if swarm { "swarm" } else { "default" });
            let comes_up = !swarm || (*runnable && fixes);
            let result = if comes_up {
                Ok(())
            } else {
                let failure = Some(EngineFailure::CouldNotRun);
                let error =
                    "couldn't start the node: process error: Permission denied (os error 13)";
                assert!(falls_back_from_swarm_engine(swarm, failure, false, false));
                let health = if *runnable {
                    Health::Whole
                } else {
                    Health::NotRunnable(vec!["bin/btxd".into()])
                };
                match swarm_repair_after_failure(swarm_repair_spent(dir, now), health) {
                    SwarmRepair::MakeRunnable(files) => {
                        assert_eq!(files, vec!["bin/btxd".to_string()]);
                        note_swarm_repair(dir, now, None);
                        *runnable = true;
                        Err(SWARM_ENGINE_REPAIRED.to_string())
                    }
                    SwarmRepair::FetchAgain(_) => unreachable!("sizes are intact"),
                    SwarmRepair::None => {
                        btx_core::swarm::hold_engine_back(dir, "0.9.0", error).unwrap();
                        Err(SWARM_ENGINE_FELL_BACK.to_string())
                    }
                }
            };
            match passes.after(result) {
                AfterPass::Again => assert!(engines.len() < 10, "a start that goes round"),
                done => return (engines, done),
            }
        }
    }

    /// `chmod a-x bin/btxd` on the installed swarm engine (the 2026-11-26
    /// click run): the launch fails with "Permission denied", the check
    /// finds the lost execute bit, gives it back, and the second pass runs
    /// the swarm engine. The same damage an hour later, in another run of
    /// the app: the record in the node folder says a repair was made today,
    /// so the engine is held back instead. The next day it is repaired again.
    #[test]
    fn a_swarm_engine_that_lost_its_execute_bit_is_repaired_once_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let now = 1_795_720_000;
        let mut runnable = false;
        assert_eq!(
            run_start_with_repair(dir.path(), now, &mut runnable, true),
            (vec!["swarm", "swarm"], AfterPass::Started)
        );
        assert!(runnable);
        assert_eq!(btx_core::swarm::engine_held_back(dir.path()), None);
        assert!(dir.path().join("easynode-swarm-repair").is_file());

        runnable = false;
        assert_eq!(
            run_start_with_repair(dir.path(), now + 3_600, &mut runnable, true),
            (vec!["swarm", "default"], AfterPass::Started)
        );
        assert!(!runnable, "not repaired again within the day");
        assert!(btx_core::swarm::engine_held_back(dir.path()).is_some());

        // The next day (the owner has not acted; the hold is the owner's to
        // clear, so it is cleared here as the switch would).
        btx_core::swarm::clear_engine_hold(dir.path()).unwrap();
        assert_eq!(
            run_start_with_repair(
                dir.path(),
                now + btx_core::repair_bound::WINDOW_SECS,
                &mut runnable,
                true
            ),
            (vec!["swarm", "swarm"], AfterPass::Started)
        );
    }

    /// A repair that does not help is made once: the second failure holds
    /// the engine back and the node starts on its usual engine. It never
    /// loops, in this start or the next. Intact files are held back at once.
    #[test]
    fn a_repair_that_does_not_help_is_made_once_then_the_engine_is_held_back() {
        let dir = tempfile::tempdir().unwrap();
        let now = 1_795_720_000;
        let mut runnable = false;
        let (engines, ended) = run_start_with_repair(dir.path(), now, &mut runnable, false);
        assert_eq!(engines, vec!["swarm", "swarm", "default"]);
        assert_eq!(ended, AfterPass::Started);
        let held = btx_core::swarm::engine_held_back(dir.path()).unwrap();
        assert!(held.why.contains("Permission denied"), "{}", held.why);
        assert_eq!(
            run_start_with_repair(dir.path(), now + 60, &mut runnable, false),
            (vec!["default"], AfterPass::Started)
        );
        let dir = tempfile::tempdir().unwrap();
        let mut runnable = true;
        assert_eq!(
            run_start_with_repair(dir.path(), now, &mut runnable, false),
            (vec!["swarm", "default"], AfterPass::Started)
        );
        assert!(btx_core::swarm::engine_held_back(dir.path()).is_some());
    }

    /// A repair download that fails (a 404, a bad signature) is written down
    /// with its reason. Across two restarts of the app (each reads only the
    /// file) no second download starts, and the row says why and when it is
    /// tried again; a day later, or after the owner's switch, it may.
    #[test]
    fn a_failed_repair_download_is_bounded_across_restarts_and_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let now = 1_795_720_000;
        let cut = Health::NeedsFetch("1 file (bin/btx-modeld) missing or the wrong size".into());
        let wanted = |at: u64, in_use: bool| {
            swarm_refetch_wanted(
                true,
                true,
                false,
                false,
                swarm_repair_spent(dir.path(), at),
                false,
                in_use,
                &cut,
            )
        };
        assert!(wanted(now, false).is_some());
        assert_eq!(swarm_repair_failed_note(dir.path(), now), None);
        // The launch starts the download, and it fails.
        note_swarm_repair(dir.path(), now, None);
        note_swarm_repair(
            dir.path(),
            now + 30,
            Some("The swarm engine download failed (HTTP 404)."),
        );
        for restart in [now + 120, now + 7_200] {
            assert_eq!(wanted(restart, false), None, "no second download");
            let row = swarm_repair_failed_note(dir.path(), restart).unwrap();
            assert!(row.contains("HTTP 404"), "{row}");
            assert!(row.contains("It is tried again by itself after"), "{row}");
            assert!(!row.contains(".."), "{row}");
        }
        let day = now + 30 + btx_core::repair_bound::WINDOW_SECS;
        assert!(wanted(day, false).is_some());
        assert_eq!(swarm_repair_failed_note(dir.path(), day), None);
        // Never while a node runs from it.
        assert_eq!(wanted(day, true), None);
        // The owner's switch clears the record.
        btx_core::repair_bound::clear(&dir.path().join("easynode-swarm-repair"));
        assert!(wanted(now + 200, false).is_some());
    }

    /// #249: why a damaged swarm engine is not downloaded is said only where
    /// it would otherwise be: a signer or a held-back engine says nothing at
    /// every start.
    #[test]
    fn the_not_now_line_is_only_for_an_engine_that_would_be_downloaded() {
        assert_eq!(
            swarm_not_now(false, false, true, false),
            Some(SwarmNotNow::Spent)
        );
        assert_eq!(
            swarm_not_now(false, false, false, true),
            Some(SwarmNotNow::InUse)
        );
        assert_eq!(swarm_not_now(false, false, false, false), None);
        for (signs, held) in [(true, false), (false, true), (true, true)] {
            for (spent, in_use) in [(true, false), (false, true), (true, true)] {
                assert_eq!(swarm_not_now(signs, held, spent, in_use), None);
            }
        }
    }

    #[test]
    fn the_repair_rule_follows_the_check_and_the_budget() {
        let lost = || Health::NotRunnable(vec!["bin/btxd".into()]);
        let cut = || Health::NeedsFetch("1 file (bin/btx-modeld) missing or the wrong size".into());
        assert_eq!(
            swarm_repair_after_failure(false, lost()),
            SwarmRepair::MakeRunnable(vec!["bin/btxd".into()])
        );
        assert_eq!(
            swarm_repair_after_failure(false, cut()),
            SwarmRepair::FetchAgain("1 file (bin/btx-modeld) missing or the wrong size".into())
        );
        assert_eq!(
            swarm_repair_after_failure(false, Health::Whole),
            SwarmRepair::None
        );
        for h in [lost(), cut(), Health::Whole] {
            assert_eq!(swarm_repair_after_failure(true, h), SwarmRepair::None);
        }
        let want = |flags: [bool; 7], h: &Health| {
            let [linux, wanted, signs, held, spent, busy, in_use] = flags;
            swarm_refetch_wanted(linux, wanted, signs, held, spent, busy, in_use, h)
        };
        let go = [true, true, false, false, false, false, false];
        assert!(want(go, &cut()).is_some());
        for i in 0..7 {
            let mut f = go;
            f[i] = !f[i];
            assert_eq!(want(f, &cut()), None, "flag {i}");
        }
        assert_eq!(want(go, &lost()), None);
        assert_eq!(want(go, &Health::Whole), None);
    }

    /// One download at a time: a repair takes the slot only when no download
    /// runs, and the switch refuses while a repair runs.
    #[test]
    fn a_repair_download_and_the_switch_never_run_at_once() {
        let slot = std::sync::Mutex::new(SwarmFetch::Idle);
        assert!(claim_swarm_repair(&slot));
        assert_eq!(*slot.lock().unwrap(), SwarmFetch::Repairing(0));
        assert!(!claim_swarm_repair(&slot));
        assert!(!claim_swarm_switch(&slot, true));
        assert!(!claim_swarm_switch(&slot, false));
        *slot.lock().unwrap() = SwarmFetch::Fetching(10);
        assert!(!claim_swarm_repair(&slot));
        *slot.lock().unwrap() = SwarmFetch::Failed("no".into());
        assert!(claim_swarm_repair(&slot));
    }

    /// The pass counter takes a repair once per start.
    #[test]
    fn the_start_loop_takes_a_repair_once() {
        let repaired = || Err(SWARM_ENGINE_REPAIRED.to_string());
        let mut p = StartPasses::default();
        assert_eq!(p.after(repaired()), AfterPass::Again);
        let AfterPass::Failed { error, .. } = p.after(repaired()) else {
            panic!("a second repair goes on");
        };
        assert!(
            error.contains("repaired and still did not start"),
            "{error}"
        );
        assert!(!error.contains("  "), "{error:?}");
        assert_ne!(SWARM_ENGINE_REPAIRED, SWARM_ENGINE_FELL_BACK);
        assert_ne!(
            SWARM_ENGINE_REPAIRED,
            crate::read_block_recovery::STEP_TAKEN
        );
    }

    /// The card: a repair download is its own state, with the percent.
    #[test]
    fn a_repair_download_shows_in_the_row() {
        let facts = SwarmFacts {
            linux: true,
            wanted: true,
            signs_here: false,
            fetchable: true,
            engine_installed: false,
            engine_damaged: Some("1 file (bin/btx-modeld)".into()),
            held_back: None,
            fetch: SwarmFetch::Repairing(42),
            download_mb: 500,
            restarting: false,
        };
        let card = swarm_card(&facts, None);
        assert_eq!(card.state, "repairing");
        assert_eq!(card.percent, 42);
        assert_eq!(card.repair_note, "");
        // A failed repair download, as the row shows it after a restart.
        let failed = SwarmFacts {
            fetch: SwarmFetch::Failed("It was damaged and downloading it again failed".into()),
            ..facts
        };
        assert_eq!(swarm_card(&failed, None).state, "fetch_failed");
    }

    /// The signer rule reads the node folder: a key the operator put in a
    /// conf signs with the app's own switch off, and every gate refuses.
    #[test]
    fn a_signing_key_the_app_does_not_manage_keeps_the_swarm_off() {
        let dir = tempfile::tempdir().unwrap();
        let root = || Some(PathBuf::from("/h/.local/btx/x-modelnet/linux-x86_64"));
        // The app's switch, on a host that checks blocks.
        assert!(swarm_signs_in(dir.path(), true, true));
        assert!(!swarm_signs_in(dir.path(), true, false));
        assert!(!swarm_signs_in(dir.path(), false, true));
        assert_eq!(
            swarm_engine_for_launch(
                true,
                true,
                swarm_signs_in(dir.path(), false, true),
                false,
                root()
            ),
            root()
        );
        let conf = dir.path().join("faststart").join("faststart.conf");
        std::fs::create_dir_all(conf.parent().unwrap()).unwrap();
        for (file, text) in [
            (
                dir.path().join("btx_rw.conf"),
                "matmulattestationsignerkeyfile=operator.key\n",
            ),
            (
                dir.path().join("btx_rw.conf"),
                "main.matmulattestationsignerkey = L1abc\n",
            ),
            (conf.clone(), "matmulattestationsignerpqfile=pq.key\n"),
            (conf.clone(), "matmulattestationsignerkey=L1abc\n"),
        ] {
            std::fs::write(&file, text).unwrap();
            // The signer switch is off, on a host that checks blocks and on
            // one whose role is not decided yet: it signs all the same.
            for applies_here in [true, false] {
                let signs = swarm_signs_in(dir.path(), false, applies_here);
                assert!(signs, "{text}");
                // The launch: the default engine.
                assert_eq!(
                    swarm_engine_for_launch(true, true, signs, false, root()),
                    None,
                    "{text}"
                );
                // The switch: refused, with the signer's reason.
                assert_eq!(
                    swarm_on_refusal(true, signs, true).as_deref(),
                    Some(SWARM_SIGNER_REFUSAL),
                    "{text}"
                );
                // The card: the signer's state.
                let mut f = facts();
                f.signs_here = signs;
                assert_eq!(swarm_card(&f, None).state, "signer", "{text}");
            }
            std::fs::remove_file(&file).unwrap();
            assert!(!swarm_signs_in(dir.path(), false, true));
        }
        // The app's own key line, which the start path manages, is the
        // switch's business and not this rule's.
        std::fs::write(
            &conf,
            "matmulattestationsignerkeyfile=attestation-signer.key\n",
        )
        .unwrap();
        assert!(!swarm_signs_in(dir.path(), false, true));

        // The three gates ask this one function.
        let src = include_str!("commands.rs");
        let production = src.split("\nmod swarm_tests {").next().unwrap();
        assert_eq!(
            production.matches("swarm_signs_in(").count(),
            3,
            "its definition, the launch, and swarm_signs_here"
        );
        assert_eq!(
            production
                .matches("swarm_signs_here(&state, &settings, &datadir).await")
                .count(),
            4,
            "the card and the switch, the swarm's and SwapNet's"
        );
    }

    /// The hold is a file in the node folder, logged, read back with its
    /// reason, and cleared only by `clear_swarm_hold`. The one test that
    /// touches this run's flag.
    #[test]
    fn a_failed_swarm_engine_is_held_back_in_the_node_folder_until_the_owner_asks_again() {
        let _flag = HOLD_FLAG.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(swarm_hold(dir.path()), None);
        hold_swarm_engine_back(dir.path(), "it exited with code 1");
        assert_eq!(
            swarm_hold(dir.path()).as_deref(),
            Some("it exited with code 1")
        );
        let held = btx_core::swarm::engine_held_back(dir.path()).unwrap();
        assert_eq!(held.app_version, env!("CARGO_PKG_VERSION"));
        let log = std::fs::read_to_string(dir.path().join("setup.log")).unwrap();
        assert!(log.contains("the swarm engine failed (it exited with code 1)"));
        assert!(log.contains("starts on its usual engine"));
        assert!(!log.contains("  "), "{log:?}");
        // While held, the launch is the default engine's.
        let root = Some(PathBuf::from("/h/.local/btx/x-modelnet/linux-x86_64"));
        assert_eq!(
            swarm_engine_for_launch(
                true,
                true,
                false,
                swarm_hold(dir.path()).is_some(),
                root.clone()
            ),
            None
        );
        // A folder that lost the file is still held for this run of the app.
        btx_core::swarm::clear_engine_hold(dir.path()).unwrap();
        assert_eq!(swarm_hold(dir.path()).as_deref(), Some(""));
        clear_swarm_hold(dir.path());
        assert_eq!(swarm_hold(dir.path()), None);
        assert_eq!(
            swarm_engine_for_launch(
                true,
                true,
                false,
                swarm_hold(dir.path()).is_some(),
                root.clone()
            ),
            root
        );
    }

    /// The owner's switch and a fresh install are the only callers that
    /// clear the hold.
    #[test]
    fn only_the_switch_and_a_fresh_install_clear_the_hold() {
        let src = include_str!("commands.rs");
        let production = src.split("\nmod swarm_tests {").next().unwrap();
        assert_eq!(production.matches("clear_swarm_hold(&datadir);").count(), 2);
        assert_eq!(production.matches("clear_swarm_hold(").count(), 3);
        let switch = production
            .split("\npub async fn set_swarm(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        assert!(switch.contains("clear_swarm_hold(&datadir);"));
        let apply = production
            .split("\nasync fn apply_swarm_switch(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        let installed = apply.find("Ok(()) => {").unwrap();
        let cleared = apply.find("clear_swarm_hold(&datadir);").unwrap();
        let failed = apply.find("Err(why) => {").unwrap();
        assert!(installed < cleared && cleared < failed);
    }

    fn crash(dir: &std::path::Path, ran_secs: u64, now: u64) -> SwarmCrash {
        SwarmCrash {
            swarm_engine_run: true,
            ended_badly: true,
            ours: true,
            stopped: false,
            judged: false,
            ran_secs,
            earlier_bad_end: btx_core::swarm::last_bad_end(dir),
            now,
        }
    }

    /// One bad end of a swarm-engine run is written down and the node is
    /// left as the default engine's would be; the second inside a day holds
    /// the engine back and starts the node on the default engine. Run tick
    /// by tick, with the real record.
    #[test]
    fn one_bad_end_is_left_alone_and_the_second_inside_a_day_holds_the_swarm_engine_back() {
        let dir = tempfile::tempdir().unwrap();
        let t0 = 1_800_000_000;
        // Run 1 dies two minutes in. First tick: write it down.
        let first = crash(dir.path(), 120, t0);
        assert_eq!(swarm_crash_step(&first), SwarmCrashStep::NoteIt);
        btx_core::swarm::note_bad_end(dir.path(), t0).unwrap();
        // The next ticks of the same silence do nothing more: no hold from
        // one death counted twice.
        let next_tick = SwarmCrash {
            judged: true,
            ..crash(dir.path(), 123, t0 + 3)
        };
        assert_eq!(swarm_crash_step(&next_tick), SwarmCrashStep::Nothing);
        assert_eq!(btx_core::swarm::engine_held_back(dir.path()), None);
        // The next start is the swarm engine's again (nothing is held).
        let root = Some(PathBuf::from("/h/.local/btx/x-modelnet/linux-x86_64"));
        assert_eq!(
            swarm_engine_for_launch(true, true, false, false, root.clone()),
            root
        );
        // Run 2 dies ten minutes later, five minutes in: the engine's.
        let second = crash(dir.path(), 300, t0 + 600);
        assert_eq!(swarm_crash_step(&second), SwarmCrashStep::HoldAndStartAgain);
        // Held: the start that follows is the default engine's, whose marker
        // is off, so the arm is not taken again however that run ends.
        let after_hold = SwarmCrash {
            swarm_engine_run: false,
            ..crash(dir.path(), 60, t0 + 700)
        };
        assert_eq!(swarm_crash_step(&after_hold), SwarmCrashStep::Nothing);
    }

    #[test]
    fn a_bad_end_is_counted_only_when_it_is_evidence_against_the_swarm_engine() {
        let _flag = HOLD_FLAG.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let t0 = 1_800_000_000;
        btx_core::swarm::note_bad_end(dir.path(), t0).unwrap();
        let second = crash(dir.path(), 300, t0 + 600);
        assert_eq!(swarm_crash_step(&second), SwarmCrashStep::HoldAndStartAgain);
        for (name, c) in [
            (
                "the default engine",
                SwarmCrash {
                    swarm_engine_run: false,
                    ..second.clone()
                },
            ),
            (
                "still running, or a clean exit",
                SwarmCrash {
                    ended_badly: false,
                    ..second.clone()
                },
            ),
            (
                "another app's node",
                SwarmCrash {
                    ours: false,
                    ..second.clone()
                },
            ),
            (
                "a Stop or Quit",
                SwarmCrash {
                    stopped: true,
                    ..second.clone()
                },
            ),
            (
                "a run that lasted",
                SwarmCrash {
                    ran_secs: btx_core::swarm::BAD_END_EARLY_SECS,
                    ..second.clone()
                },
            ),
        ] {
            assert_eq!(swarm_crash_step(&c), SwarmCrashStep::Nothing, "{name}");
        }
        // The earlier one is more than a day old: a first again.
        let later = crash(
            dir.path(),
            300,
            t0 + btx_core::swarm::BAD_END_WINDOW_SECS + 1,
        );
        assert_eq!(swarm_crash_step(&later), SwarmCrashStep::NoteIt);
        // The owner's switch starts the count again.
        clear_swarm_hold(dir.path());
        assert_eq!(btx_core::swarm::last_bad_end(dir.path()), None);
    }

    /// Where the refresher asks: after the read-block arm, before the
    /// "stopped responding" error, and only the hold starts the node.
    #[test]
    fn the_refresher_asks_the_crash_rule_before_it_says_stopped_responding() {
        let src = include_str!("commands.rs");
        let refresher = src
            .split("\nfn spawn_status_refresher(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        let asked = refresher.find("swarm_crash_step(&SwarmCrash {").unwrap();
        let noted = refresher.find("note_swarm_bad_end(&dd, &how);").unwrap();
        let held = refresher.find("hold_swarm_engine_back(").unwrap();
        let started = refresher[held..]
            .find("start_node_projected(&app, &state)")
            .unwrap();
        let error = refresher.find("The node stopped responding.").unwrap();
        assert!(asked < noted && noted < held && held + started < error);
        assert!(refresher[asked..noted].contains("judged: swarm_bad_end_judged,"));
        assert!(refresher[noted - 80..noted].contains("swarm_bad_end_judged = true;"));
        // The first bad end starts nothing.
        assert!(!refresher[noted..held].contains("start_node_projected("));
    }

    /// A request while a download runs is refused, and a request that will
    /// download is the download from the moment it is accepted.
    #[test]
    fn the_switch_is_claimed_before_its_work_begins() {
        let slot = std::sync::Mutex::new(SwarmFetch::Idle);
        // On, nothing installed: accepted, and downloading at once.
        assert!(claim_swarm_switch(&slot, true));
        assert_eq!(*slot.lock().unwrap(), SwarmFetch::Fetching(0));
        // Off and on again while it runs: both refused, nothing changed.
        assert!(!claim_swarm_switch(&slot, false));
        assert!(!claim_swarm_switch(&slot, true));
        assert_eq!(*slot.lock().unwrap(), SwarmFetch::Fetching(0));
        *slot.lock().unwrap() = SwarmFetch::Fetching(40);
        assert!(!claim_swarm_switch(&slot, true));
        assert_eq!(*slot.lock().unwrap(), SwarmFetch::Fetching(40));
        // After a failure the switch is free, and a request without a
        // download clears the failure.
        *slot.lock().unwrap() = SwarmFetch::Failed("no".into());
        assert!(claim_swarm_switch(&slot, false));
        assert_eq!(*slot.lock().unwrap(), SwarmFetch::Idle);
        // In set_swarm the claim comes before the setting is saved and
        // before the task is spawned.
        let src = include_str!("commands.rs");
        let switch = src
            .split("\npub async fn set_swarm(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        let claim = switch
            .find("claim_swarm_switch(&state.swarm_fetch, on && !installed)")
            .unwrap();
        let saved = switch.find("s.swarm_enabled = on").unwrap();
        let spawned = switch.find("apply_swarm_switch(app, on)").unwrap();
        assert!(claim < saved && saved < spawned);
    }

    /// The switch restarts a running node only when it changes the engine.
    #[test]
    fn the_switch_restarts_the_node_only_to_change_its_engine() {
        assert!(swarm_switch_needs_restart(true, false)); // on, from the usual engine
        assert!(swarm_switch_needs_restart(false, true)); // off, from the swarm engine
        assert!(!swarm_switch_needs_restart(false, false)); // off, already on the usual one
        assert!(!swarm_switch_needs_restart(true, true)); // on, already on the swarm engine
        let src = include_str!("commands.rs");
        let apply = src
            .split("\nasync fn apply_swarm_switch(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        let rule = apply.find("let step = swarm_restart_step(").unwrap();
        let marker = apply.find("btx_core::swarm::wanted(&datadir),").unwrap();
        let restart = apply.find("restart_node_for_setting(").unwrap();
        assert!(rule < marker && marker < restart);
        let already = swarm_switch_message(false, true, 470, false);
        assert!(
            already.contains("nothing restarts") && !already.contains("  "),
            "{already:?}"
        );
    }

    /// The switch's restart, step by step: it waits behind another restart or
    /// start instead of giving up or interleaving with it, ends when the
    /// running node is on the asked engine already (whoever started it), and
    /// ends when the owner changed the switch since or the app quits.
    #[test]
    fn the_switch_restart_waits_for_another_restart_and_ends_on_the_asked_engine() {
        use super::SwarmRestartStep::{Done, Restart, Wait};
        // (on, setting now, quitting, busy, rpc armed, launched on swarm,
        //  held back) -> step
        let cases = [
            // On, the node on its usual engine, nothing else under way.
            ((true, true, false, false, true, false, false), Restart),
            // The header bootstrap's restart (or a first start) is under way:
            // wait, even across the gap with no RPC between its stop and start.
            ((true, true, false, true, true, false, false), Wait),
            ((true, true, false, true, false, false, false), Wait),
            // That restart's start launched the swarm engine: nothing to do.
            ((true, true, false, false, true, true, false), Done),
            // That start launched the swarm engine, it failed and the start
            // fell back: no second restart onto the usual engine.
            ((true, true, false, false, true, false, true), Done),
            ((true, true, false, true, true, false, true), Done),
            // No node and nothing starting one: the next start follows.
            ((true, true, false, false, false, false, false), Done),
            // The owner switched it off meanwhile; the app quits.
            ((true, false, false, true, true, false, false), Done),
            ((true, true, true, true, true, false, false), Done),
            // Off from the swarm engine, and off on the usual one; a hold
            // does not keep an off from leaving the swarm engine.
            ((false, false, false, false, true, true, false), Restart),
            ((false, false, false, false, true, true, true), Restart),
            ((false, false, false, false, true, false, false), Done),
        ];
        for ((on, now, quit, busy, rpc, marker, held), want) in cases {
            assert_eq!(
                swarm_restart_step(on, now, quit, busy, rpc, marker, held, false),
                want,
                "{:?}",
                (on, now, quit, busy, rpc, marker, held)
            );
            // A node the owner stopped is never restarted by the switch,
            // whatever else holds, RPC still armed included (#242).
            assert_eq!(
                swarm_restart_step(on, now, quit, busy, rpc, marker, held, true),
                Done,
                "{:?}",
                (on, now, quit, busy, rpc, marker, held)
            );
        }
        // The loop asks the same hold the launch reads.
        let src = include_str!("commands.rs");
        let production = src.split("\nmod swarm_tests {").next().unwrap();
        let apply = production
            .split("\nasync fn apply_swarm_switch(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        assert!(apply.contains("swarm_hold(&datadir).is_some(),"));
        // A refusal for now is asked again; one for good ends the wait.
        assert!(crate::tools::refused_for_now(
            crate::tools::ALREADY_RESTARTING
        ));
        assert!(crate::tools::refused_for_now(crate::tools::STILL_STARTING));
        assert!(crate::tools::refused_for_now(ALREADY_STARTING));
        assert!(!crate::tools::refused_for_now(
            "This node belongs to another app."
        ));
    }

    /// The restart that ends a header bootstrap holds the restart claim from
    /// before its stop to after its start, so the swarm switch's restart
    /// (and Tools') cannot stop the node it is starting.
    #[test]
    fn the_header_bootstrap_restart_holds_the_restart_claim_through_stop_and_start() {
        let src = include_str!("commands.rs");
        let production = src.split("\nmod swarm_tests {").next().unwrap();
        let end = production
            .split("\nasync fn end_header_bootstrap_with_restart(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        let claim = end
            .find("let _restarting = crate::tools::restart_claim_when_free().await;")
            .unwrap();
        let stop = end.find("stop_node_inner(state).await;").unwrap();
        let start = end.find("start_node_projected(app, state).await").unwrap();
        assert!(claim < stop && stop < start);
        // The marker is asked again after the claim, before the stop.
        let asked = end
            .find("btx_core::node::header_bootstrap_pending(&node_datadir()),")
            .unwrap();
        assert!(claim < asked && asked < stop);
    }

    /// Issue #242: `stop_node_inner` counts as a stop under way for its whole
    /// run, the wait for the node slot (where the flush happens) included,
    /// and stops counting when it returns. The swarm switch, Tools' Restart
    /// and the header bootstrap's restart wait while it counts.
    #[tokio::test]
    async fn a_stop_is_under_way_for_its_whole_run() {
        let state = std::sync::Arc::new(super::AppState::new());
        assert!(!super::stop_under_way(&state));
        let slot = state.node.clone();
        let held = slot.lock().await;
        let s = state.clone();
        let stop = tokio::spawn(async move { super::stop_node_inner(&s).await });
        let began = std::time::Instant::now();
        while !super::stop_under_way(&state) {
            assert!(
                began.elapsed() < std::time::Duration::from_secs(10),
                "a running stop was not counted"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        // Still counted while it waits on the node slot.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(super::stop_under_way(&state));
        drop(held);
        stop.await.unwrap();
        assert!(!super::stop_under_way(&state));
        let src = include_str!("commands.rs");
        let production = src.split("\nmod swarm_tests {").next().unwrap();
        let apply = production
            .split("\nasync fn apply_swarm_switch(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        assert!(apply.contains("|| stop_under_way(&state);"));
        assert!(apply.contains("owner_stopped_since(&state, owner_mark),"));
        assert!(apply.contains("restart_node_for_setting(&app, &state, owner_mark)"));
    }

    /// A start that records it ran, for the restart tests below.
    fn counting_start(
        starts: &std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> impl Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>
    {
        let starts = starts.clone();
        move || {
            starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
    }

    /// Run `stop_node_inner`-holding work with the node slot held, press the
    /// owner's Stop while it waits there, then let both finish.
    async fn with_owner_stop_during<T: Send + 'static>(
        state: &std::sync::Arc<super::AppState>,
        work: impl std::future::Future<Output = T> + Send + 'static,
    ) -> T {
        let slot = state.node.clone();
        let held = slot.lock().await;
        let work = tokio::spawn(work);
        // The work's stop is under way (waiting on the slot) before the
        // owner presses Stop.
        let began = std::time::Instant::now();
        while !super::stop_under_way(state) {
            assert!(began.elapsed() < std::time::Duration::from_secs(10));
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let s = state.clone();
        let owner = tokio::spawn(async move { super::stop_node_by_owner(&s).await });
        while super::owner_stop_mark(state) == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        drop(held);
        owner.await.unwrap();
        work.await.unwrap()
    }

    /// Review of #244, finding 1: an owner's Stop, then a restart the owner
    /// asks for (Tools' Restart, Explorer mode, Follow signatures: all go
    /// through `restart_node_projected`, which reads the mark when it runs)
    /// starts the node. With the old flag it stopped and never started.
    #[tokio::test]
    async fn an_owners_stop_then_a_restart_they_ask_for_starts_the_node() {
        let state = super::AppState::new();
        super::stop_node_by_owner(&state).await;
        let starts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let start = counting_start(&starts);
        super::restart_unless_owner_stopped(
            &state,
            super::owner_stop_mark(&state),
            async {},
            start,
        )
        .await
        .unwrap();
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 1);
        // And again: an old Stop never holds a later restart down.
        let start = counting_start(&starts);
        super::restart_unless_owner_stopped(
            &state,
            super::owner_stop_mark(&state),
            async {},
            start,
        )
        .await
        .unwrap();
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// #242 item 2: an owner's Stop that lands while a restart's own stop
    /// runs leaves the node stopped.
    #[tokio::test]
    async fn an_owners_stop_during_a_restarts_stop_leaves_the_node_stopped() {
        let state = std::sync::Arc::new(super::AppState::new());
        let starts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (s, start) = (state.clone(), counting_start(&starts));
        let mark = super::owner_stop_mark(&state);
        with_owner_stop_during(&state, async move {
            super::restart_unless_owner_stopped(&s, mark, async {}, start).await
        })
        .await
        .unwrap();
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!super::stop_under_way(&state));
    }

    /// Review of #244, finding 2: the WSL recovery does not start a node the
    /// owner stopped during its own stop, neither when the hand-off to
    /// Windows fails nor from the safety net after the wait; and without a
    /// Stop it starts the node again in both cases, as before. Finding 3:
    /// the claim is let go for the wait and taken again after it.
    #[tokio::test]
    async fn the_wsl_recovery_never_undoes_an_owners_stop() {
        let grace = std::time::Duration::from_millis(50);
        for handed_off in [false, true] {
            // The owner's Stop lands during the recovery's stop.
            let state = std::sync::Arc::new(super::AppState::new());
            let starts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let (s, start) = (state.clone(), counting_start(&starts));
            let mark = super::owner_stop_mark(&state);
            with_owner_stop_during(&state, async move {
                super::wsl_recovery_after_prepare(
                    &s,
                    mark,
                    (),
                    async {},
                    move || {
                        if handed_off {
                            Ok(())
                        } else {
                            Err("refused".to_string())
                        }
                    },
                    grace,
                    async {},
                    start,
                    &|_| {},
                )
                .await
            })
            .await;
            assert_eq!(
                starts.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "{handed_off}"
            );
            // No Stop: the node comes back.
            let state = super::AppState::new();
            let starts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            struct Claim(std::sync::Arc<std::sync::atomic::AtomicBool>);
            impl Drop for Claim {
                fn drop(&mut self) {
                    self.0.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
            let r = released.clone();
            let reclaimed = async move {
                // Taken again only after the first claim was let go.
                assert!(r.load(std::sync::atomic::Ordering::SeqCst));
            };
            super::wsl_recovery_after_prepare(
                &state,
                super::owner_stop_mark(&state),
                Claim(released.clone()),
                async {},
                move || {
                    if handed_off {
                        Ok(())
                    } else {
                        Err("refused".to_string())
                    }
                },
                grace,
                reclaimed,
                counting_start(&starts),
                &|_| {},
            )
            .await;
            assert_eq!(
                starts.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "{handed_off}"
            );
        }
        // A Stop during the wait (WSL was handed the restart and did not
        // take the app down) also holds the safety net back.
        let state = std::sync::Arc::new(super::AppState::new());
        let starts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (s, start) = (state.clone(), counting_start(&starts));
        let mark = super::owner_stop_mark(&state);
        let recovery = tokio::spawn(async move {
            super::wsl_recovery_after_prepare(
                &s,
                mark,
                (),
                async {},
                || Ok(()),
                std::time::Duration::from_millis(300),
                async {},
                start,
                &|_| {},
            )
            .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        super::stop_node_by_owner(&state).await;
        recovery.await.unwrap();
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// Issue #247, case 1: the owner presses Stop and then Start while the
    /// swarm engine downloads. Their Start runs the usual engine; when the
    /// install finishes, the switch still restarts the node onto the swarm
    /// engine. Before the fix it read its mark at the flip, saw the Stop and
    /// gave up, leaving the switch on and the node on the usual engine.
    #[tokio::test]
    async fn a_stop_and_start_during_the_swarm_install_still_ends_on_the_swarm_engine() {
        use super::SwarmRestartStep::{Done, Restart, Wait};
        let state = super::AppState::new();
        // The switch is flipped on; the download begins.
        let mark = super::owner_stop_mark(&state);
        // Stop, then Start, during the download: the node runs again, on the
        // usual engine (the swarm engine is not installed yet).
        super::stop_node_by_owner(&state).await;
        *state.rpc.lock().await = Some(btx_core::rpc::RpcClient::new(
            "http://127.0.0.1:9",
            "u",
            "p",
        ));
        // The install finishes and the restart decides.
        let step = |mark: u64, busy: bool, rpc: bool| {
            let mark = super::switch_owner_mark(&state, mark, busy, rpc);
            (
                mark,
                swarm_restart_step(
                    true,
                    true,
                    false,
                    busy,
                    rpc,
                    false,
                    false,
                    super::owner_stopped_since(&state, mark),
                ),
            )
        };
        let (mark, decided) = step(mark, false, true);
        assert_eq!(decided, Restart, "the node is left on the usual engine");
        // A Stop after the install, still flushing (RPC armed, busy), ends
        // the restart rather than being taken for a Start: the mark stays,
        // the node stays stopped, and the owner's next start launches the
        // swarm engine, which is installed by now.
        state
            .owner_stops
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (kept, decided) = step(mark, true, true);
        assert_eq!(kept, mark);
        assert_eq!(decided, Done);
        // Likewise once that Stop is over and nothing started the node.
        *state.rpc.lock().await = None;
        assert_eq!(step(mark, false, false).1, Done);
        // Another restart under way with no Stop is waited for.
        let now = super::owner_stop_mark(&state);
        assert_eq!(step(now, true, true).1, Wait);
        // The loop decides with this mark, read after the install.
        let src = include_str!("commands.rs");
        let production = src.split("\nmod swarm_tests {").next().unwrap();
        let apply = production
            .split("\nasync fn apply_swarm_switch(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap();
        let fetch = apply.find("fetch_and_install(").unwrap();
        let read = apply
            .find("let mut owner_mark = owner_stop_mark(&state);")
            .unwrap();
        let moved = apply
            .find("owner_mark = switch_owner_mark(&state, owner_mark, busy, rpc_armed);")
            .unwrap();
        assert!(fetch < read && read < moved);
    }

    /// Issue #247, case 2: two WSL recoveries in a row, the second handed to
    /// Windows while the first one waits for WSL to take the app down. The
    /// node is started exactly once, by the second one's safety net.
    #[tokio::test]
    async fn two_wsl_recoveries_in_a_row_start_the_node_once() {
        let state = std::sync::Arc::new(super::AppState::new());
        let starts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mark = super::owner_stop_mark(&state);
        let (s, start) = (state.clone(), counting_start(&starts));
        let earlier = tokio::spawn(async move {
            super::wsl_recovery_after_prepare(
                &s,
                mark,
                (),
                async {},
                || Ok(()),
                std::time::Duration::from_millis(400),
                async {},
                start,
                &|_| {},
            )
            .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        super::wsl_recovery_after_prepare(
            &state,
            mark,
            (),
            async {},
            || Ok(()),
            std::time::Duration::from_millis(400),
            async {},
            counting_start(&starts),
            &|_| {},
        )
        .await;
        earlier.await.unwrap();
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Review of #248: a second recovery that fails before its hand-off, and
    /// whose own start fails too, does not hold back the first one's safety
    /// net: the node is started, once. And when that second recovery's start
    /// works, the first's safety net finds the node running and does nothing.
    #[tokio::test]
    async fn a_second_recovery_that_fails_before_its_hand_off_leaves_the_start_to_the_first() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        for second_start_works in [false, true] {
            let state = std::sync::Arc::new(super::AppState::new());
            let mark = super::owner_stop_mark(&state);
            let first_starts = std::sync::Arc::new(AtomicUsize::new(0));
            let (s, f) = (state.clone(), first_starts.clone());
            let earlier = tokio::spawn(async move {
                let s2 = s.clone();
                super::wsl_recovery_after_prepare(
                    &s,
                    mark,
                    (),
                    async {},
                    || Ok(()),
                    std::time::Duration::from_millis(400),
                    async {},
                    move || {
                        f.fetch_add(1, SeqCst);
                        let s3 = s2.clone();
                        Box::pin(async move {
                            *s3.rpc.lock().await = Some(btx_core::rpc::RpcClient::new(
                                "http://127.0.0.1:9",
                                "u",
                                "p",
                            ));
                            Ok(())
                        })
                            as std::pin::Pin<
                                Box<dyn std::future::Future<Output = Result<(), String>> + Send>,
                            >
                    },
                    &|_| {},
                )
                .await
            });
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            // The second: WSL refuses the hand-off; it starts the node itself.
            let second_starts = std::sync::Arc::new(AtomicUsize::new(0));
            let (g, s4) = (second_starts.clone(), state.clone());
            super::wsl_recovery_after_prepare(
                &state,
                mark,
                (),
                async {},
                || Err("refused".to_string()),
                std::time::Duration::from_millis(400),
                async {},
                move || {
                    g.fetch_add(1, SeqCst);
                    let s5 = s4.clone();
                    Box::pin(async move {
                        if second_start_works {
                            *s5.rpc.lock().await = Some(btx_core::rpc::RpcClient::new(
                                "http://127.0.0.1:9",
                                "u",
                                "p",
                            ));
                            Ok(())
                        } else {
                            Err("could not start".to_string())
                        }
                    })
                        as std::pin::Pin<
                            Box<dyn std::future::Future<Output = Result<(), String>> + Send>,
                        >
                },
                &|_| {},
            )
            .await;
            earlier.await.unwrap();
            assert_eq!(second_starts.load(SeqCst), 1);
            let want_first = if second_start_works { 0 } else { 1 };
            assert_eq!(
                first_starts.load(SeqCst),
                want_first,
                "{second_start_works}"
            );
            assert!(state.rpc.lock().await.is_some(), "the node was left down");
        }
    }

    /// Review of #248, point 3: the header-bootstrap restart's mark is read
    /// only once no stop is under way, so a Stop that is landing when it is
    /// read is waited out and counted, and the restart then sees what that
    /// Stop left (no RPC: not due).
    #[tokio::test]
    async fn the_bootstrap_mark_waits_out_a_stop_that_lands_while_it_is_read() {
        let state = std::sync::Arc::new(super::AppState::new());
        let slot = state.node.clone();
        let held = slot.lock().await;
        let s = state.clone();
        let owner = tokio::spawn(async move { super::stop_node_by_owner(&s).await });
        // The owner's Stop is counted, and its flush is still to come.
        while super::owner_stop_mark(&state) == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(super::stop_under_way(&state), "counted before under way");
        let s = state.clone();
        let read = tokio::spawn(async move { super::settled_owner_mark(&s).await });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!read.is_finished(), "the mark was read during the Stop");
        drop(held);
        owner.await.unwrap();
        let mark = read.await.unwrap();
        assert_eq!(mark, 1);
        assert!(!super::header_bootstrap_restart_due(
            state.rpc.lock().await.is_some(),
            false,
            true,
            super::owner_stopped_since(&state, mark),
        ));
    }

    /// Two restarts that end one header bootstrap (one waited for the claim
    /// while the other ran) restart the node once: the second finds the
    /// marker gone. Read from a real node folder's marker.
    #[test]
    fn a_header_bootstrap_ended_while_its_restart_waited_is_not_restarted_again() {
        let dir = tempfile::tempdir().unwrap();
        btx_core::node::begin_header_bootstrap(dir.path());
        let pending = || btx_core::node::header_bootstrap_pending(dir.path());
        // The first task takes the claim: still due.
        assert!(header_bootstrap_restart_due(true, false, pending(), false));
        // It restarts the node and ends the bootstrap.
        btx_core::node::end_header_bootstrap(dir.path());
        // The second, which waited, takes the claim: nothing left to do.
        assert!(!header_bootstrap_restart_due(true, false, pending(), false));
        // And the old reasons still hold.
        btx_core::node::begin_header_bootstrap(dir.path());
        assert!(!header_bootstrap_restart_due(
            false,
            false,
            pending(),
            false
        ));
        assert!(!header_bootstrap_restart_due(true, true, pending(), false));
        // A node the owner stopped is not restarted (#242).
        assert!(!header_bootstrap_restart_due(true, false, pending(), true));
    }

    /// While the switch's restart is due the card says so, in both
    /// directions and between the stop and the start; a node that is
    /// loading says "starting"; neither is ever "did not answer".
    #[test]
    fn the_card_says_restarting_while_the_switch_restart_is_due() {
        let due = |wanted: bool| SwarmFacts {
            wanted,
            restarting: true,
            ..facts()
        };
        for seen in [
            None,
            Some(Seen::NoModelNetwork),
            Some(Seen::Off),
            Some(Seen::Unreachable { why: "t".into() }),
        ] {
            assert_eq!(
                swarm_card(&due(true), seen.clone()).state,
                "restarting",
                "{seen:?}"
            );
        }
        // Already reporting: the restart is over, whatever the count says.
        assert_eq!(
            swarm_card(&due(true), Some(Seen::Observing(report()))).state,
            "observing"
        );
        for seen in [
            None,
            Some(Seen::Observing(report())),
            Some(Seen::Starting),
            Some(Seen::Unreachable { why: "t".into() }),
        ] {
            assert_eq!(
                swarm_card(&due(false), seen.clone()).state,
                "restarting",
                "{seen:?}"
            );
        }
        assert_eq!(
            swarm_card(&due(false), Some(Seen::NoModelNetwork)).state,
            "off"
        );
        assert_eq!(swarm_card(&facts(), Some(Seen::Starting)).state, "starting");
        // A failed swarm engine that fell back says so, not "restarting".
        let held = SwarmFacts {
            held_back: Some("it exited with code 1".into()),
            ..due(true)
        };
        assert_eq!(
            swarm_card(&held, Some(Seen::NoModelNetwork)).state,
            "engine_start_failed"
        );
    }

    #[test]
    fn the_cards_say_a_damaged_engine_and_an_engine_that_failed() {
        let with = |change: &dyn Fn(&mut SwarmFacts)| {
            let mut f = facts();
            change(&mut f);
            f
        };
        let damaged = |f: &mut SwarmFacts| {
            f.engine_installed = false;
            f.engine_damaged = Some("2 files (bin/btx-modeld, bin/btxd)".into());
        };
        // Damaged: its own state, with the files, whatever the node says.
        for seen in [None, Some(Seen::NoModelNetwork)] {
            let card = swarm_card(&with(&damaged), seen);
            assert_eq!(
                (card.state, card.why.as_str()),
                ("engine_damaged", "2 files (bin/btx-modeld, bin/btxd)")
            );
        }
        // Held back: the node runs the default engine, which has no model
        // network, and the card must not read that as "on at the next start".
        let held = |f: &mut SwarmFacts| f.held_back = Some("it exited with code 1".into());
        for seen in [None, Some(Seen::NoModelNetwork), Some(Seen::Off)] {
            let card = swarm_card(&with(&held), seen);
            assert_eq!(
                (card.state, card.why.as_str()),
                ("engine_start_failed", "it exited with code 1")
            );
            assert!(card.wanted);
        }
        // Held back with no reason on record still says so.
        let card = swarm_card(&with(&|f| f.held_back = Some(String::new())), None);
        assert_eq!((card.state, card.why.as_str()), ("engine_start_failed", ""));
        // Both: what is on the disk now comes first.
        let both = swarm_card(
            &with(&|f| {
                damaged(f);
                held(f);
            }),
            None,
        );
        assert_eq!(both.state, "engine_damaged");
        // Held back and the folder gone altogether: still the failure.
        let gone = swarm_card(
            &with(&|f| {
                held(f);
                f.engine_installed = false;
            }),
            None,
        );
        assert_eq!(gone.state, "engine_start_failed");
        // What outranks them: the platform, a signer, a download, the switch off.
        for (change, state) in [
            (
                &(|f: &mut SwarmFacts| f.linux = false) as &dyn Fn(&mut SwarmFacts),
                "not_here",
            ),
            (&|f: &mut SwarmFacts| f.signs_here = true, "signer"),
            (
                &|f: &mut SwarmFacts| f.fetch = SwarmFetch::Fetching(5),
                "fetching",
            ),
            (
                &|f: &mut SwarmFacts| f.fetch = SwarmFetch::Failed("no".into()),
                "fetch_failed",
            ),
            (&|f: &mut SwarmFacts| f.wanted = false, "off"),
        ] {
            let card = swarm_card(
                &with(&|f| {
                    damaged(f);
                    held(f);
                    change(f);
                }),
                None,
            );
            assert_eq!(card.state, state);
        }
    }

    #[test]
    fn the_log_line_for_a_damaged_engine_names_the_files_and_the_way_back() {
        let damage = btx_core::engine_files::Damage {
            missing: vec!["bin/btx-modeld".into()],
            wrong_size: vec!["bin/btxd".into(), "bin/lib/os.py".into()],
        };
        let line = swarm_damage_line(
            std::path::Path::new("/h/.local/btx/v0.34.16-modelnet/linux-x86_64"),
            &damage,
        );
        assert!(line.contains("/h/.local/btx/v0.34.16-modelnet/linux-x86_64 is damaged"));
        assert!(line
            .contains("3 files (bin/btx-modeld, bin/btxd and 1 more) missing or the wrong size"));
        assert!(line.contains("Starting on the usual engine"));
        assert!(line.contains("off and on in Settings fetches the swarm engine again"));
        assert!(!line.contains("  "), "{line:?}");
    }

    #[test]
    fn the_switch_is_refused_off_linux_on_a_signer_and_without_an_engine_to_fetch() {
        assert_eq!(swarm_on_refusal(true, false, true), None);
        assert!(swarm_on_refusal(false, false, true)
            .unwrap()
            .contains("Linux only"));
        let signer = swarm_on_refusal(true, true, true).unwrap();
        assert_eq!(signer, SWARM_SIGNER_REFUSAL);
        assert!(signer.contains("signs blocks for mirrors"));
        assert!(signer.contains("once what it costs a signing node per block has been measured"));
        assert!(!signer.contains("  "), "{signer:?}");
        assert!(swarm_on_refusal(true, false, false)
            .unwrap()
            .contains("no swarm engine to fetch yet"));
    }

    #[test]
    fn the_card_states_follow_the_platform_the_signer_the_download_and_the_node() {
        let down = || Seen::HelperDown { why: "gone".into() };
        let with = |change: &dyn Fn(&mut SwarmFacts)| {
            let mut f = facts();
            change(&mut f);
            f
        };
        let cases: Vec<(SwarmFacts, Option<Seen>, &str)> = vec![
            // Not offered: nothing else is looked at.
            (
                with(&|f| f.linux = false),
                Some(Seen::Observing(report())),
                "not_here",
            ),
            (
                with(&|f| f.signs_here = true),
                Some(Seen::Observing(report())),
                "signer",
            ),
            // The download.
            (
                with(&|f| f.fetch = SwarmFetch::Fetching(37)),
                None,
                "fetching",
            ),
            (
                with(&|f| {
                    f.engine_installed = false;
                    f.fetch = SwarmFetch::Failed("no".into());
                }),
                Some(Seen::NoModelNetwork),
                "fetch_failed",
            ),
            (
                with(&|f| f.engine_installed = false),
                Some(Seen::NoModelNetwork),
                "engine_missing",
            ),
            // Switched off.
            (
                with(&|f| f.wanted = false),
                Some(Seen::NoModelNetwork),
                "off",
            ),
            (with(&|f| f.wanted = false), None, "off"),
            (
                with(&|f| f.wanted = false),
                Some(Seen::Observing(report())),
                "stops_next_start",
            ),
            (
                with(&|f| f.wanted = false),
                Some(down()),
                "stops_next_start",
            ),
            (
                with(&|f| {
                    f.wanted = false;
                    f.fetchable = false;
                    f.engine_installed = false;
                }),
                Some(Seen::NoModelNetwork),
                "not_available",
            ),
            // Switched on, engine installed.
            (facts(), None, "node_stopped"),
            (facts(), Some(Seen::NoModelNetwork), "starts_next_start"),
            (facts(), Some(Seen::Off), "starts_next_start"),
            (facts(), Some(Seen::Observing(report())), "observing"),
            (facts(), Some(down()), "helper_down"),
            (
                facts(),
                Some(Seen::Unreadable { why: "v2".into() }),
                "unreadable",
            ),
            (
                facts(),
                Some(Seen::Unreachable { why: "t".into() }),
                "unreachable",
            ),
        ];
        for (f, seen, state) in cases {
            let card = swarm_card(&f, seen.clone());
            assert_eq!(card.state, state, "{f:?} {seen:?}");
            assert_eq!(card.report.is_some(), state == "observing", "{seen:?}");
            assert_eq!(card.download_mb, 470);
        }
        let fetching = swarm_card(&with(&|f| f.fetch = SwarmFetch::Fetching(37)), None);
        assert_eq!(fetching.percent, 37);
        let failed = swarm_card(
            &with(&|f| f.fetch = SwarmFetch::Failed("not signed".into())),
            None,
        );
        assert_eq!(
            (failed.state, failed.why.as_str()),
            ("fetch_failed", "not signed")
        );
        assert_eq!(swarm_card(&facts(), Some(down())).why, "gone");
    }

    /// The shape the window reads (`src/swarm-card.ts`).
    #[test]
    fn the_card_serializes_in_the_shape_the_window_reads() {
        let mut r = report();
        r.guard = Guard::NotReady {
            why: "BACKOFF".into(),
        };
        let v = serde_json::to_value(swarm_card(&facts(), Some(Seen::Observing(r)))).unwrap();
        assert_eq!(v["wanted"], true);
        assert_eq!(v["state"], "observing");
        assert_eq!(v["percent"], 0);
        assert_eq!(v["download_mb"], 470);
        assert_eq!(v["report"]["models_held"], 0);
        assert_eq!(v["report"]["observing_only"], true);
        assert_eq!(v["report"]["guard"]["state"], "not_ready");
        assert_eq!(v["report"]["guard"]["why"], "BACKOFF");
        assert_eq!(
            serde_json::to_value(Guard::Ready).unwrap()["state"],
            "ready"
        );
    }

    #[test]
    fn the_switch_says_what_on_means_and_what_happens_next() {
        let fetch = swarm_switch_message(true, false, 470, false);
        assert!(fetch.contains("about 470 MB"));
        assert!(fetch.contains("keeps running"));
        let on = swarm_switch_message(true, true, 470, false);
        assert!(on.contains("restarts on the swarm engine") && !on.contains("Downloading"));
        for m in [&fetch, &on] {
            assert!(m.contains("only observes") && m.contains("earns nothing yet"));
            assert!(m.contains("29447"), "the open port is not a surprise: {m}");
            assert!(
                !m.contains("  "),
                "no runs of spaces from wrapped lines: {m:?}"
            );
        }
        assert!(
            swarm_switch_message(false, true, 470, true).contains("restarts on its usual engine")
        );
    }

    /// The swarm engine has a folder of its own, and this build's pin, once a
    /// release fills it in, can only name that folder.
    #[test]
    fn the_swarm_engine_never_shares_the_default_engines_folder() {
        assert!(!SWARM_ENGINE_KEY_SUFFIX.is_empty());
        if let Some(pin) = swarm_engine_pin() {
            assert_ne!(pin.key, NODE_RELEASE_TAG);
            assert!(pin.key.starts_with(NODE_RELEASE_TAG));
            assert_eq!(pin.version, NODE_RELEASE_TAG);
            assert!(pin.url.starts_with("https://"));
            assert_eq!(pin.sha256.len(), 64);
            assert_ne!(
                btx_core::swarm_engine::root(&pin),
                btx_core::installer::install_dir(NODE_RELEASE_TAG)
            );
        }
    }

    /// The real key from tauri.conf.json reads, and a signature made the way
    /// `tauri signer sign` makes one is accepted for its own file only.
    #[test]
    fn a_download_is_accepted_only_with_a_signature_by_the_update_key() {
        use base64::Engine;
        let b64 = |s: String| base64::engine::general_purpose::STANDARD.encode(s);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("engine.tar.gz");
        std::fs::write(&file, vec![7u8; 3 << 20]).unwrap();

        let pair = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
        let key = b64(pair.pk.to_box().unwrap().to_string());
        let sign = |sk: &minisign::SecretKey, path: &std::path::Path| {
            let data = std::fs::File::open(path).unwrap();
            b64(
                minisign::sign(None, sk, data, Some("file:engine.tar.gz"), None)
                    .unwrap()
                    .into_string(),
            )
        };
        let sig = sign(&pair.sk, &file);
        update_signature_ok(&key, &file, &sig).expect("its own signature");
        // With a line break at the end, as a signature file has.
        update_signature_ok(&key, &file, &format!("{sig}\n")).expect("trailing newline");

        // Another file under the same signature.
        let other = dir.path().join("other.tar.gz");
        std::fs::write(&other, vec![8u8; 3 << 20]).unwrap();
        assert!(update_signature_ok(&key, &other, &sig).is_err());
        // The same file signed by another key.
        let stranger = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
        assert!(update_signature_ok(&key, &file, &sign(&stranger.sk, &file)).is_err());
        // Not a signature at all.
        assert!(update_signature_ok(&key, &file, "not a signature").is_err());
        assert!(update_signature_ok(&key, &file, "").is_err());

        // The app's own key is there and is a key; nobody here can sign with
        // it, so the test file is refused under it.
        let real = update_public_key().expect("tauri.conf.json carries the update key");
        let err = update_signature_ok(&real, &file, &sig).unwrap_err();
        assert!(!err.contains("update key"), "the key itself reads: {err}");
    }

    /// The setting is turned on in exactly one place, the Settings switch, and
    /// the start path decides the engine and the marker together.
    #[test]
    fn only_the_switch_turns_the_swarm_on() {
        let src = include_str!("commands.rs");
        let production = src.split("\nmod swarm_tests {").next().unwrap();
        assert_eq!(
            production.matches("s.swarm_enabled = ").count(),
            1,
            "one assignment, in set_swarm"
        );
        assert!(production.contains("NodeAppSettings::update(&datadir, |s| s.swarm_enabled = on);"));
        // The marker says "on" exactly when the swarm engine is the one launched.
        assert!(production.contains("btx_core::swarm::set_wanted(&datadir, swarm_root.is_some())"));
    }
}

#[cfg(test)]
mod swarm_pin_tests {
    use super::{
        swarm_engine_pin, swarm_engine_pin_from, update_public_key, update_signature_ok,
        NODE_RELEASE_TAG, SWARM_ENGINE_PIN, SWARM_ENGINE_RELEASE,
    };

    /// The archive this build fetches: run 50551487372's, for release
    /// `engine-modelnet-v0.34.18` (2026-12-20; the 0.34.16 one was release id
    /// 458120480). The release is published with the app, by the owner. If the
    /// pin file moves, this moves with it, on purpose: a second place that has
    /// to be changed by hand is what makes a pin change a decision.
    #[test]
    fn this_build_fetches_the_published_swarm_engine() {
        let pin = swarm_engine_pin().expect("the pin file reads");
        assert_eq!(pin.version, NODE_RELEASE_TAG);
        assert_eq!(pin.key, format!("{NODE_RELEASE_TAG}-modelnet"));
        assert_eq!(
            pin.url,
            "https://github.com/MendeMatthias/EasyBTX-releases/releases/download/\
             engine-modelnet-v0.34.18/easynode-engine-linux-x86_64-modelnet-v0.34.18-6a971bc6.tar.gz"
        );
        assert_eq!(
            pin.sha256,
            "9d170aa21afb9e0c55dcb4151a900178332f81ce50f4ae335f0de12fd4bfe08c"
        );
        assert_eq!(pin.archive_bytes, 490_809_277);
        assert_eq!(pin.unpacked_bytes, 832_151_282);
        assert_eq!(pin.files, 793);
        // The release names the version the pin is for.
        assert!(SWARM_ENGINE_RELEASE.ends_with(&format!("engine-modelnet-{NODE_RELEASE_TAG}")));
    }

    #[test]
    fn a_pin_that_does_not_read_or_is_for_another_version_fetches_nothing() {
        let good = SWARM_ENGINE_PIN;
        assert!(swarm_engine_pin_from(good, SWARM_ENGINE_RELEASE, NODE_RELEASE_TAG).is_some());
        assert!(swarm_engine_pin_from(good, SWARM_ENGINE_RELEASE, "v0.34.17").is_none());
        for key in [
            "MODELNET_ENGINE_VERSION",
            "MODELNET_ENGINE_ARCHIVE",
            "MODELNET_ENGINE_ARCHIVE_SHA256",
            "MODELNET_ENGINE_ARCHIVE_SIZE",
            "MODELNET_ENGINE_UNPACKED_SIZE",
            "MODELNET_ENGINE_FILE_COUNT",
        ] {
            let without: String = good
                .lines()
                .filter(|l| !l.trim_start().starts_with(&format!("{key}=")))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                swarm_engine_pin_from(&without, SWARM_ENGINE_RELEASE, NODE_RELEASE_TAG).is_none(),
                "{key}"
            );
        }
        let bad = [
            (
                "MODELNET_ENGINE_ARCHIVE_SHA256=\"9d170aa2",
                "MODELNET_ENGINE_ARCHIVE_SHA256=\"zzzzc1b9",
            ),
            (
                "MODELNET_ENGINE_ARCHIVE=\"easynode",
                "MODELNET_ENGINE_ARCHIVE=\"../easynode",
            ),
            (
                "MODELNET_ENGINE_ARCHIVE_SIZE=\"490809277\"",
                "MODELNET_ENGINE_ARCHIVE_SIZE=\"0\"",
            ),
            (
                "MODELNET_ENGINE_FILE_COUNT=\"793\"",
                "MODELNET_ENGINE_FILE_COUNT=\"many\"",
            ),
        ];
        for (from, to) in bad {
            assert!(good.contains(from), "{from}");
            let changed = good.replace(from, to);
            assert!(
                swarm_engine_pin_from(&changed, SWARM_ENGINE_RELEASE, NODE_RELEASE_TAG).is_none(),
                "{to}"
            );
        }
        // A comment that mentions a key is not the key.
        assert!(good.lines().any(|l| l.starts_with('#')));
    }

    fn real_archive() -> Option<std::path::PathBuf> {
        std::env::var_os("EASYNODE_TEST_SWARM_ARCHIVE").map(Into::into)
    }

    /// End to end against the internet: the app's own download from the
    /// published address, the sha256 and the signature checked with the key
    /// compiled into this app, the install. Into a scratch folder.
    #[tokio::test]
    #[ignore = "downloads about 490 MB from the published release"]
    async fn the_published_swarm_engine_downloads_verifies_and_installs() {
        let pin = swarm_engine_pin().unwrap();
        let key = update_public_key().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("btx").join(&pin.key).join("linux-x86_64");
        let started = std::time::Instant::now();
        let check = move |file: &std::path::Path, sig: &str| update_signature_ok(&key, file, sig);
        btx_core::swarm_engine::fetch_and_install(&pin, &root, &check, &|_| {})
            .await
            .unwrap();
        println!(
            "downloaded, verified and installed in {:?}",
            started.elapsed()
        );
        assert!(btx_core::swarm_engine::installed(&pin, &root));
        let btxd = btx_core::swarm_engine::btxd_in(&root);
        assert!(btx_core::swarm::engine_has_model_network(&btxd));
        if let Some(keep) = std::env::var_os("EASYNODE_TEST_SWARM_KEEP") {
            let keep = std::path::PathBuf::from(keep);
            let _ = std::fs::remove_dir_all(&keep);
            std::fs::create_dir_all(keep.parent().unwrap()).unwrap();
            std::fs::rename(&root, &keep).unwrap();
            println!("kept the install in {}", keep.display());
        }
    }

    /// The same path against a local server that serves the REAL archive with
    /// a doctored signature, and a doctored archive with a pin made to match
    /// it and the REAL signature. Both must install nothing.
    #[tokio::test]
    #[ignore = "needs the real archive and its signature: EASYNODE_TEST_SWARM_ARCHIVE"]
    async fn a_doctored_signature_or_archive_is_refused_with_the_real_key() {
        use sha2::{Digest, Sha256};
        let Some(archive) = real_archive() else {
            return;
        };
        let bytes = std::fs::read(&archive).unwrap();
        let sig = std::fs::read_to_string(format!("{}.sig", archive.display())).unwrap();
        let key = update_public_key().unwrap();
        let real_pin = swarm_engine_pin().unwrap();

        // The real signature is good for the real bytes: the control.
        update_signature_ok(&key, &archive, &sig).expect("the published signature is good");

        // 1. The real archive, a signature with one character changed.
        let mut doctored_sig = sig.trim().to_string();
        let i = doctored_sig.len() / 2;
        let c = doctored_sig.as_bytes()[i];
        doctored_sig.replace_range(i..i + 1, if c == b'A' { "B" } else { "A" });
        // 2. One byte of the archive changed, and a pin that names it.
        let mut doctored = bytes.clone();
        let at = doctored.len() / 2;
        doctored[at] ^= 0x01;
        let doctored_sha: String = Sha256::digest(&doctored)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();

        for (name, body, signature, sha) in [
            (
                "doctored signature",
                &bytes,
                doctored_sig.clone(),
                real_pin.sha256.clone(),
            ),
            (
                "doctored archive with its own pin",
                &doctored,
                sig.clone(),
                doctored_sha,
            ),
        ] {
            let mut server = mockito::Server::new_async().await;
            server
                .mock("GET", "/e.tar.gz")
                .with_body(body.clone())
                .create_async()
                .await;
            server
                .mock("GET", "/e.tar.gz.sig")
                .with_body(signature)
                .create_async()
                .await;
            let mut pin = real_pin.clone();
            pin.url = format!("{}/e.tar.gz", server.url());
            pin.sha256 = sha;
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("btx").join(&pin.key).join("linux-x86_64");
            let key = key.clone();
            let check = move |file: &std::path::Path, s: &str| update_signature_ok(&key, file, s);
            let err = btx_core::swarm_engine::fetch_and_install(&pin, &root, &check, &|_| {})
                .await
                .expect_err(name);
            println!("{name}: {err}");
            assert!(
                err.contains("not signed by this app's update key"),
                "{name}: {err}"
            );
            assert!(!root.exists(), "{name}");
            let left: Vec<_> = std::fs::read_dir(root.parent().unwrap())
                .map(|d| d.flatten().map(|e| e.file_name()).collect())
                .unwrap_or_default();
            assert!(left.is_empty(), "{name}: {left:?}");
        }
    }
}

#[cfg(test)]
mod swapnet_tests {
    use super::*;
    use std::path::Path;

    /// Switched on in Settings, the pinned engine launches with SwapNet on,
    /// bound to the app's wallet, naming no mode (SwapNet's default: taker
    /// when unset, a saved owner choice kept), and with no published URL,
    /// endpoint or directory option.
    /// Recovery near an ML-DSA switch-off height asks for recovery, or keeps
    /// SwapNet off on an engine that has no modes. `-autoupdate=0` stays.
    #[test]
    fn the_pinned_engine_launches_swapnet_on_and_in_recovery_as_switched() {
        let dd = tempfile::tempdir().unwrap();
        let btxd = super::nominal_btxd_path();
        let has_mode = btx_core::node::node_has_swapnet_mode(&btxd);
        assert!(
            btx_core::node::node_has_swapnet(&btxd),
            "{NODE_RELEASE_TAG}"
        );
        let launch = |dd: &Path| {
            btx_core::node::build_node_command(
                &btxd,
                dd,
                &dd.join("btx.conf"),
                btx_core::backend::Backend::Cpu,
            )
            .1
        };
        let swapnet = |args: &[String]| {
            args.iter()
                .filter(|a| a.starts_with("-swapnet"))
                .cloned()
                .collect::<Vec<_>>()
        };

        let choice = swapnet_launch_choice(dd.path(), true, true, false, true, Some("btxnode"));
        btx_core::swapnet::set_wanted(dd.path(), choice.wanted.as_ref()).unwrap();
        let args = launch(dd.path());
        // The URL and endpoint go empty: the command line outranks a conf
        // that names a contact, so this node never publishes one.
        let publish = btx_core::node::node_has_swapnet_publish(&btxd);
        assert!(publish, "{NODE_RELEASE_TAG}");
        let on = vec![
            "-swapnet=1".to_string(),
            "-swapnetwallet=btxnode".to_string(),
            "-swapneturl=".to_string(),
            "-swapnetendpoint=".to_string(),
        ];
        assert_eq!(swapnet(&args), on, "{NODE_RELEASE_TAG}: {args:?}");
        assert!(args.iter().any(|a| a == "-autoupdate=0"), "{args:?}");
        for never in ["-swapnetdirectory", "-swapnetowner", "-swapnetprivate"] {
            assert!(
                !args.iter().any(|a| a.starts_with(never)),
                "{never}: {args:?}"
            );
        }

        // A switch-off height in reach: recovery, said in setup.log's words.
        let pq = btx_core::swapnet::PqSigning {
            tip: 400_000,
            mldsa_disable_height: Some(401_000),
            mldsa_relay_window_blocks: 960,
        };
        btx_core::swapnet::note_pq_signing(dd.path(), &pq).unwrap();
        let choice = swapnet_launch_choice(dd.path(), true, true, false, true, Some("btxnode"));
        assert!(choice.log.as_deref().unwrap().contains("recovery mode"));
        btx_core::swapnet::set_wanted(dd.path(), choice.wanted.as_ref()).unwrap();
        let args = launch(dd.path());
        let expected = if has_mode {
            vec![
                "-swapnet=1".to_string(),
                "-swapnetwallet=btxnode".to_string(),
                "-swapnetmode=recovery".to_string(),
                "-swapneturl=".to_string(),
                "-swapnetendpoint=".to_string(),
            ]
        } else {
            vec!["-swapnet=0".to_string()]
        };
        assert_eq!(swapnet(&args), expected, "{NODE_RELEASE_TAG}: {args:?}");
        assert!(args.iter().any(|a| a == "-autoupdate=0"), "{args:?}");

        // Switched off again: exactly -swapnet=0.
        let choice = swapnet_launch_choice(dd.path(), false, true, false, true, Some("btxnode"));
        btx_core::swapnet::set_wanted(dd.path(), choice.wanted.as_ref()).unwrap();
        assert_eq!(swapnet(&launch(dd.path())), vec!["-swapnet=0".to_string()]);
    }

    /// Off unless switched on, allowed here, not signing and not held back;
    /// every refusal is said in setup.log, and an off switch says nothing.
    #[test]
    fn swapnet_starts_only_when_switched_on_allowed_not_signing_and_not_held() {
        let dd = tempfile::tempdir().unwrap();
        let d = dd.path();
        assert_eq!(
            swapnet_launch_choice(d, false, true, false, true, Some("btxnode")),
            SwapnetLaunch {
                wanted: None,
                log: None
            }
        );
        let c = swapnet_launch_choice(d, true, false, false, true, Some("btxnode"));
        assert!(c.wanted.is_none() && c.log.unwrap().contains("Windows"));
        let c = swapnet_launch_choice(d, true, true, true, true, Some("btxnode"));
        assert!(c.wanted.is_none() && c.log.unwrap().contains("signs blocks"));
        btx_core::swapnet::hold_back(d, "VAULT_PERMISSIONS").unwrap();
        let c = swapnet_launch_choice(d, true, true, false, true, Some("btxnode"));
        assert!(c.wanted.is_none());
        assert!(c.log.unwrap().contains("(VAULT_PERMISSIONS)"));
        btx_core::swapnet::clear_hold(d).unwrap();
        let c = swapnet_launch_choice(d, true, true, false, true, Some("btxnode-2"));
        assert_eq!(
            c.wanted,
            Some(btx_core::swapnet::Wanted {
                mode: btx_core::swapnet::Mode::Default,
                wallet: Some("btxnode-2".into())
            })
        );
        assert_eq!(c.log, None);
        // No wallet of the app's: SwapNet follows its own rule.
        let c = swapnet_launch_choice(d, true, true, false, true, None);
        assert_eq!(c.wanted.unwrap().wallet, None);
    }

    /// Switched on, but the Wallet is off or a conf sets a SwapNet option the
    /// app does not manage: SwapNet stays off, said in setup.log and on the
    /// card, and it starts again once that is gone.
    #[test]
    fn swapnet_stays_off_with_the_wallet_off_or_an_unmanaged_conf_option() {
        let dd = tempfile::tempdir().unwrap();
        let d = dd.path();
        let c = swapnet_launch_choice(d, true, true, false, false, Some("btxnode"));
        assert!(c.wanted.is_none());
        assert!(c.log.unwrap().contains("Wallet is switched off"));
        std::fs::create_dir_all(d.join("faststart")).unwrap();
        let fast = d.join("faststart").join("faststart.conf");
        std::fs::write(&fast, "server=1\nswapnetmode=maker\n").unwrap();
        let c = swapnet_launch_choice(d, true, true, false, true, Some("btxnode"));
        assert!(c.wanted.is_none());
        let log = c.log.unwrap();
        assert!(
            log.contains("swapnetmode=maker") && log.contains("faststart.conf"),
            "{log}"
        );
        std::fs::write(&fast, "server=1\n").unwrap();
        std::fs::write(d.join("btx_rw.conf"), "main.swapnetowner=alice\n").unwrap();
        let c = swapnet_launch_choice(d, true, true, false, true, Some("btxnode"));
        assert!(c.wanted.is_none());
        std::fs::remove_file(d.join("btx_rw.conf")).unwrap();
        let c = swapnet_launch_choice(d, true, true, false, true, Some("btxnode"));
        assert!(c.wanted.is_some());
        // Off by the switch says nothing, whatever the wallet.
        assert_eq!(
            swapnet_launch_choice(d, false, true, false, false, Some("btxnode")),
            SwapnetLaunch {
                wanted: None,
                log: None
            }
        );
        let card = swapnet_card(
            &SwapnetFacts {
                kept_off: Some(SWAPNET_WALLET_OFF.into()),
                running_with_swapnet: false,
                ..swapnet_facts()
            },
            None,
        );
        assert_eq!(card.state, "kept_off");
        assert_eq!(card.why, SWAPNET_WALLET_OFF);
        // Kept off while the running node was launched with SwapNet: it still
        // runs until the next start, and the card says so, with the reason.
        let card = swapnet_card(
            &SwapnetFacts {
                kept_off: Some(SWAPNET_WALLET_OFF.into()),
                ..swapnet_facts()
            },
            None,
        );
        assert_eq!(card.state, "stops_next_start");
        assert_eq!(card.why, SWAPNET_WALLET_OFF);
    }

    /// The one hook for Windows, and it is enabled.
    #[test]
    fn the_windows_hook_keeps_the_switch_enabled_unless_it_is_set() {
        assert!(SWAPNET_SWITCH_ON_WINDOWS);
        assert!(swapnet_switch_allowed(true, true));
        assert!(!swapnet_switch_allowed(true, false));
        assert!(swapnet_switch_allowed(false, false));
    }

    fn swapnet_facts() -> SwapnetFacts {
        SwapnetFacts {
            wanted: true,
            allowed_here: true,
            signs_here: false,
            held_back: None,
            kept_off: None,
            restarting: false,
            node_running: true,
            running_with_swapnet: true,
            next_mode: btx_core::swapnet::Mode::Default,
            recovery_reason: String::new(),
            folder: "/dd/swapnet".into(),
            files: vec![],
            windows: false,
        }
    }

    #[test]
    fn the_swapnet_card_says_each_state() {
        use btx_core::swapnet::{Report, Seen};
        let f = swapnet_facts();
        let report = Report {
            peers: 2,
            mode: "taker".into(),
            new_trades_enabled: true,
            wallet_loaded: Some(true),
            wallet_warning: String::new(),
            automatic_spend_atoms: "0".into(),
        };
        let c = swapnet_card(&f, Some(Seen::Running(report.clone())));
        assert_eq!((c.state, c.report), ("running", Some(report)));
        assert_eq!(c.pairs, vec!["BTX/BTC", "BTX/LTC"]);
        assert_eq!(c.next_mode, "default");
        assert_eq!(swapnet_card(&f, Some(Seen::Off)).state, "not_running");
        let c = swapnet_card(
            &f,
            Some(Seen::Unreachable {
                why: "timeout".into(),
            }),
        );
        assert_eq!((c.state, c.why.as_str()), ("unreachable", "timeout"));
        let held = SwapnetFacts {
            held_back: Some("VAULT_PERMISSIONS".into()),
            running_with_swapnet: false,
            ..swapnet_facts()
        };
        let c = swapnet_card(&held, None);
        assert_eq!(
            (c.state, c.why.as_str()),
            ("start_failed", "VAULT_PERMISSIONS")
        );
        let signer = SwapnetFacts {
            signs_here: true,
            ..swapnet_facts()
        };
        assert_eq!(swapnet_card(&signer, None).why, SWAPNET_SIGNER_REFUSAL);
        let windows = SwapnetFacts {
            allowed_here: false,
            ..swapnet_facts()
        };
        assert_eq!(swapnet_card(&windows, None).state, "not_here");
        let off = SwapnetFacts {
            wanted: false,
            running_with_swapnet: false,
            ..swapnet_facts()
        };
        assert_eq!(swapnet_card(&off, None).state, "off");
        let stopping = SwapnetFacts {
            wanted: false,
            ..swapnet_facts()
        };
        assert_eq!(swapnet_card(&stopping, None).state, "stops_next_start");
        let starting = SwapnetFacts {
            running_with_swapnet: false,
            ..swapnet_facts()
        };
        assert_eq!(swapnet_card(&starting, None).state, "starts_next_start");
        let stopped = SwapnetFacts {
            node_running: false,
            ..swapnet_facts()
        };
        assert_eq!(swapnet_card(&stopped, None).state, "node_stopped");
    }

    /// A SwapNet start that fails is caught in the launch loop: held back
    /// (the setting is never flipped), the marker cleared so the next attempt
    /// launches with -swapnet=0, said in this app's words, and the loop goes
    /// on. The switch is the only thing that clears the hold, and on is
    /// refused on a signer.
    #[test]
    fn a_failed_swapnet_start_holds_it_back_and_the_node_starts_without_it() {
        let src = include_str!("commands.rs");
        // Everything before this module: the swapnet code is all above it.
        let production = &src[..src.find(concat!("mod swapnet", "_tests {")).unwrap()];
        let at = production
            .find("btx_core::swapnet::start_failure(&tail)")
            .expect("the launch loop reads the start's own log for SwapNet");
        let block = &production[at..at + 1500];
        assert!(block.contains("btx_core::swapnet::start_failure(&since)"));
        assert!(block.contains("btx_core::swapnet::start_failure_sentence(&why)"));
        assert!(block.contains("btx_core::swapnet::hold_back(datadir, &why)"));
        assert!(block.contains("btx_core::swapnet::set_wanted(datadir, None)"));
        assert!(block.contains("continue;"));
        assert!(
            !block.contains("swapnet_enabled"),
            "the setting is never flipped"
        );
        // Before the read-block fatal check, after the matmul refusal.
        assert!(
            at < production
                .find("if btx_core::node::log_shows_read_block_fatal(&tail)")
                .unwrap()
        );
        assert!(
            at > production
                .find("record_matmul_consensus_refused(datadir);")
                .unwrap()
        );
        // The only `swapnet_enabled = true` is the switch.
        assert_eq!(production.matches("s.swapnet_enabled = on").count(), 1);
        assert!(!production.contains(concat!("swapnet_enabled", " = true")));
        let set = &production[production.find("pub async fn set_swapnet(").unwrap()..];
        let set = &set[..set.find("\n}\n").unwrap()];
        assert!(
            set.find("SWAPNET_SIGNER_REFUSAL").unwrap()
                < set.find("s.swapnet_enabled = on").unwrap()
        );
        assert!(set.contains("btx_core::swapnet::clear_hold(&datadir)"));
        // The launch decides from the setting, the signer gate and the hold.
        assert!(production
            .contains("btx_core::swapnet::set_wanted(&datadir, swapnet_choice.wanted.as_ref())"));
        // And the last pq_signing is read while the node runs.
        assert!(production.contains("btx_core::swapnet::note_from_node("));
    }

    #[test]
    fn the_swapnet_switch_message_names_the_mandate_and_deletes_nothing() {
        assert!(swapnet_switch_message(true, true, false).contains(SWAPNET_MANDATE));
        assert!(swapnet_switch_message(true, false, false).contains(SWAPNET_MANDATE));
        assert!(swapnet_switch_message(false, true, true).contains("restarts without SwapNet"));
        for (r, w) in [(true, true), (false, false)] {
            assert!(
                swapnet_switch_message(false, r, w).contains("Nothing SwapNet wrote is deleted")
            );
        }
        assert_eq!(
            SWAPNET_MANDATE,
            "Nothing spends without your mandate. SwapNet locks wallet coins only when it funds \
             a swap you approved."
        );
    }
}
