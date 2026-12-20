//! SwapNet (BTX's cross-chain swap network), as this app runs it: off unless
//! the owner switches it on, SwapNet's own mode choice when on, and never
//! anything that spends without the owner's mandate.
//!
//! WHAT SWAPNET IS, read from upstream at 6a971bc6 (v0.34.18):
//!
//! * An embedded Python runtime inside btxd (`src/swapnet/node.cpp`), on by
//!   default upstream (`-swapnet`, default 1 from 0.34.17; 0.34.16 registers
//!   it with default 0). A start that fails stops btxd with an InitError:
//!   "SwapNet could not start (...). No funds were authorized by startup. See
//!   debug.log, or start with -swapnet=0 ..." (init.cpp:4671).
//! * `-swapnetmode=<observe|taker|maker|recovery>` (from 0.34.17). taker can
//!   request quotes; maker publishes markets; recovery keeps existing
//!   obligations and starts no new trades. "Maker and taker still require an
//!   owner mandate" and "Spending requires an explicit mandate" (node.cpp:241).
//! * `-swapnetwallet=<name>` binds it to one loaded wallet; otherwise it needs
//!   exactly one loaded wallet. A missing wallet is a warning in
//!   `getswapnetworkinfo`, not a start failure (contrib/swapnet/swapnet/
//!   embedded.py:129-132).
//! * It keeps its state under the NETWORK datadir (`GetDataDirNet()`):
//!   `swapnet/state.sqlite` (journal), `swapnet/vault.key` (on Windows too at
//!   6a971bc6: a plain file under a DACL for the user and SYSTEM;
//!   `vault_protection.load_master`, which would write `vault.key.dpapi`, is
//!   never called, measured on this PC 2026-12-20; the app still keeps that
//!   name safe), `swapnet/foreign-vault.json`, and the shared
//!   control plane in `shared-p2p/` (embedded.py:45-53,
//!   vault_protection.py:37, node.cpp:324). On mainnet that is the datadir
//!   itself; on regtest it is `<datadir>/regtest`.
//!
//! WHAT THIS APP PASSES, and why on the command line: btxd reads `swapnet=1`
//! from a conf or from the folder's `btx_rw.conf`, and the command line
//! outranks both. So the owner's switch is the only thing that turns SwapNet on
//! under this app:
//!
//! * off: `-swapnet=0`, exactly as every launch since 0.34.16.
//! * on: `-swapnet=1` and `-swapnetwallet=<the app's wallet>` when the app has
//!   one. No `-swapnetmode` in the ordinary case: upstream's default is "taker
//!   when unset, and a saved owner choice is kept" (node.cpp:242), so a new
//!   journal runs as taker and an owner's saved choice stands. Only the ML-DSA
//!   window (see [`mode_for`]) adds `-swapnetmode=recovery`, on an engine that
//!   knows the option (0.34.17+). Nothing for `-swapneturl` / `-swapnetendpoint`, so
//!   this node publishes no contact in the signed directory; nothing for
//!   `-swapnetdirectory`, whose default (1) is what the network expects.
//!
//! The launch reads the folder only (like the swarm): the app writes
//! [`WANTED_MARKER`] from its setting before every launch ([`set_wanted`]).

use crate::rpc::Rpc;
use serde::Serialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// The file in the node folder that says "the owner switched SwapNet on", and
/// in which mode and for which wallet. Written or removed by the app before
/// every launch; read by the launch ([`launch_args`]).
pub const WANTED_MARKER: &str = "easynode-swapnet-on";

/// The record of a SwapNet start that failed: while it is there, the launch
/// runs with SwapNet off and the card says why. Only the owner's switch clears
/// it ([`clear_hold`]).
pub const HELD_BACK_MARKER: &str = "easynode-swapnet-held-back";

/// The last `pq_signing` this app read from the node, for the next launch's
/// mode ([`mode_for`]).
pub const PQ_SIGNING_FILE: &str = "easynode-swapnet-pq.json";

/// What SwapNet keeps, relative to the network datadir. None of it is chain
/// data: "Remove node data", Fast-forward and every repair must leave it
/// alone (tests in `disk.rs`, `fast_forward.rs`, `read_block_recovery.rs`).
pub const STATE_FILES: &[&str] = &[
    "swapnet/state.sqlite",
    "swapnet/vault.key",
    "swapnet/vault.key.dpapi",
    "swapnet/foreign-vault.json",
];

/// The folders SwapNet writes, relative to the network datadir.
pub const STATE_DIRS: &[&str] = &["swapnet", "shared-p2p"];

/// The pairs the card shows. BTX/ETH and BTX/BNB are left out while
/// btxchain/btx#1064 is open: the pinned SwapNetHTLC contract has no code on
/// Ethereum mainnet or BNB Smart Chain, so no trade there can start. Display
/// only: the owner's asset policy in SwapNet is not changed.
pub const PAIRS_SHOWN: &[&str] = &["BTX/BTC", "BTX/LTC"];

/// The longest a SwapNet BTX lock can stay open, in blocks, with upstream's
/// default policy at 6a971bc6. Derived, not measured:
///
/// * `Coordinator._deadlines` (coordinator.py:80-92): the short leg's target is
///   `max(21600, reveal_margin_seconds*4)` = 21,600 s (reveal margin 3,600,
///   policy.py:59). The long leg is the short leg's worst case plus
///   `settlement_margin_seconds + planning_headroom_seconds` = 7,200 + 600.
/// * Chain clocks (drivers.py:109-110): target spacing BTX 90 s, BTC 600 s,
///   LTC 150 s; "fastest" is half the target, "slowest" twice it.
/// * BTX as the LONG leg against BTC: short = ceil(21600/300) = 72 BTC blocks,
///   worst 72 x 1200 = 86,400 s; long = ceil((86400 + 7800)/45) = 2,094 BTX
///   blocks. Against LTC: ceil(21600/75) = 288 blocks, worst 288 x 300 =
///   86,400 s, the same 2,094. Against an EVM chain (timestamp lock): 21,600 +
///   7,800 = 29,400 s, 654 blocks.
/// * BTX as the SHORT leg: ceil(21600/45) = 480 blocks.
///
/// So 2,094 blocks is the most a lock opened now can need before its refund
/// height. An owner who widens SwapNet's policy widens this too; the card says
/// the rule is based on the default policy.
pub const MAX_BTX_LOCK_BLOCKS: u64 = 2_094;

/// The participation mode the app asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// No `-swapnetmode` on the command line: SwapNet's own choice, which is
    /// taker on a new journal and the owner's saved choice otherwise. Nothing
    /// spends without a mandate either way.
    Default,
    /// Keeps existing obligations, starts no new trades.
    Recovery,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Default => "default",
            Mode::Recovery => "recovery",
        }
    }
}

/// What the owner's switch asks for at this launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
    pub mode: Mode,
    /// The wallet SwapNet binds to: the app's own wallet, when it has one.
    pub wallet: Option<String>,
}

fn marker_path(datadir: &Path) -> PathBuf {
    datadir.join(WANTED_MARKER)
}

/// A wallet name this app will put on a command line: the names btxd and this
/// app make (`btxnode`, `btxnode-2`, ...), never anything with a space, an `=`
/// or a path in it. Anything else is left out, and SwapNet then follows its own
/// rule (exactly one loaded wallet, or the one it bound before).
pub fn valid_wallet_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        && !name.starts_with('.')
        && !name.starts_with('-')
}

fn marker_text(w: &Wanted) -> String {
    let mut s = String::from(
        "# The owner switched SwapNet on in easyNode's settings. While this file is\n\
         # here, easyNode starts btxd with SwapNet on, in the mode below. Nothing\n\
         # spends without the owner's mandate. easyNode writes and removes this file\n\
         # from its own setting at every start; deleting it by hand lasts one start.\n",
    );
    s.push_str(&format!("mode={}\n", w.mode.as_str()));
    if let Some(name) = w.wallet.as_deref().filter(|n| valid_wallet_name(n)) {
        s.push_str(&format!("wallet={name}\n"));
    }
    s
}

fn parse_marker(text: &str) -> Option<Wanted> {
    let mut mode = None;
    let mut wallet = None;
    for line in text.lines().map(str::trim) {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let (k, v) = line.split_once('=')?;
        match (k.trim(), v.trim()) {
            ("mode", "default") => mode = Some(Mode::Default),
            ("mode", "recovery") => mode = Some(Mode::Recovery),
            ("wallet", name) if valid_wallet_name(name) => wallet = Some(name.to_string()),
            // A line this app does not write: the file is not ours as written,
            // and a launch does not act on it.
            _ => return None,
        }
    }
    Some(Wanted {
        mode: mode?,
        wallet,
    })
}

/// What the owner's switch asked for at the last launch decision, or `None`
/// (off). A file this app did not write the way it writes it is read as off:
/// SwapNet stays off unless the app itself said on.
pub fn wanted(datadir: &Path) -> Option<Wanted> {
    let text = std::fs::read_to_string(marker_path(datadir)).ok()?;
    parse_marker(&text)
}

/// Bring the marker in line with what this launch should do. `None` removes it.
/// A marker that cannot be removed is an error: the next launch would start a
/// SwapNet the owner switched off.
pub fn set_wanted(datadir: &Path, w: Option<&Wanted>) -> std::io::Result<()> {
    let path = marker_path(datadir);
    match w {
        Some(w) => std::fs::write(&path, marker_text(w)),
        None if path.exists() => std::fs::remove_file(&path),
        None => Ok(()),
    }
}

/// After [`set_wanted`]: whether the marker on disk would start a SwapNet this
/// launch did not ask for. The spawn reads the file ([`launch_args`]), not the
/// app's choice, so a marker that could not be removed or rewritten (a handle
/// another program holds open on Windows, a read-only file) would otherwise
/// launch SwapNet past the switch, the signer gate and a hold. A marker that
/// is missing where one was wanted only leaves SwapNet off, which is safe.
pub fn marker_overreaches(datadir: &Path, w: Option<&Wanted>) -> bool {
    match wanted(datadir) {
        Some(on_disk) => w != Some(&on_disk),
        None => false,
    }
}

/// What the owner reads when [`marker_overreaches`] stops a start.
pub fn stuck_marker_sentence(datadir: &Path) -> String {
    format!(
        "The node was not started: SwapNet's launch file {} could not be changed, and it \
         would have started SwapNet when your settings say otherwise. Delete that file, \
         then start the node again.",
        marker_path(datadir).display()
    )
}

/// The SwapNet part of a launch.
///
/// * `has_swapnet`: the engine registers `-swapnet` (0.34.16+). Without it,
///   nothing: an older engine refuses an unknown argument at init.
/// * `has_mode`: the engine registers `-swapnetmode` (0.34.17+). 0.34.16 has no
///   modes, so it cannot be held to recovery: a launch that asks for recovery
///   there keeps SwapNet off.
pub fn launch_args(has_swapnet: bool, has_mode: bool, datadir: &Path) -> Vec<String> {
    args_for(has_swapnet, has_mode, wanted(datadir).as_ref())
}

pub fn args_for(has_swapnet: bool, has_mode: bool, wanted: Option<&Wanted>) -> Vec<String> {
    if !has_swapnet {
        return Vec::new();
    }
    let Some(w) = wanted else {
        return vec!["-swapnet=0".to_string()];
    };
    if !has_mode && w.mode == Mode::Recovery {
        return vec!["-swapnet=0".to_string()];
    }
    let mut args = vec!["-swapnet=1".to_string()];
    if let Some(name) = w.wallet.as_deref().filter(|n| valid_wallet_name(n)) {
        args.push(format!("-swapnetwallet={name}"));
    }
    // Only recovery is ever named: otherwise SwapNet keeps its own choice.
    if has_mode && w.mode == Mode::Recovery {
        args.push(format!("-swapnetmode={}", w.mode.as_str()));
    }
    args
}

/// The post-quantum signing facts from `getblockchaininfo`, as this app keeps
/// them for the next launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct PqSigning {
    /// The node's tip height when this was read.
    pub tip: u64,
    /// `pq_signing.mldsa_disable_height`: the first height that rejects ML-DSA
    /// signatures. btxd leaves the field out when none is set, which is the
    /// case on every network at 6a971bc6 (chainparams: INT32_MAX).
    pub mldsa_disable_height: Option<u64>,
    /// `pq_signing.mldsa_relay_window_blocks`: how many blocks before that
    /// height the mempool already refuses ML-DSA spends.
    pub mldsa_relay_window_blocks: u64,
}

impl PqSigning {
    /// From a `getblockchaininfo` answer. `None` from an engine without
    /// `pq_signing` (0.34.18 is the first engine with it; 0.34.16 and 0.34.17
    /// have none) or a malformed answer.
    pub fn from_blockchaininfo(v: &Value) -> Option<PqSigning> {
        let pq = v.get("pq_signing")?;
        let tip = v.get("blocks")?.as_u64()?;
        let window = pq.get("mldsa_relay_window_blocks")?.as_u64()?;
        let disable = match pq.get("mldsa_disable_height") {
            None | Some(Value::Null) => None,
            Some(h) => Some(h.as_u64()?),
        };
        Some(PqSigning {
            tip,
            mldsa_disable_height: disable,
            mldsa_relay_window_blocks: window,
        })
    }
}

/// The mode a new launch asks for. Recovery when a lock opened now could still
/// be open inside the window before a set ML-DSA disable height: its claim or
/// refund would then be refused by the mempool and, past the height, by
/// consensus (upstream btxchain/btx#1042: the lock stays ML-DSA-44).
/// [`Mode::Default`] (no `-swapnetmode`) otherwise, including when no height is set and when nothing is known yet.
///
/// Evaluated at each launch from the last `pq_signing` this app read
/// ([`note_pq_signing`]); a window that opens while the node runs takes effect
/// at its next start. At a 90 s block target the 2,094-block lock span alone is
/// over two days of warning.
pub fn mode_for(pq: Option<&PqSigning>) -> Mode {
    match pq {
        Some(PqSigning {
            tip,
            mldsa_disable_height: Some(disable),
            mldsa_relay_window_blocks: window,
        }) if tip
            .saturating_add(MAX_BTX_LOCK_BLOCKS)
            .saturating_add(*window)
            >= *disable =>
        {
            Mode::Recovery
        }
        _ => Mode::Default,
    }
}

/// Keep what the node said, for the next launch. Written only when it changes
/// what the launch would decide or the disable height is set (then the tip
/// matters); a node with no height set writes the file once.
pub fn note_pq_signing(datadir: &Path, pq: &PqSigning) -> std::io::Result<()> {
    let path = datadir.join(PQ_SIGNING_FILE);
    let old = last_pq_signing(datadir);
    let same = match (&old, pq.mldsa_disable_height) {
        (Some(o), None) => {
            o.mldsa_disable_height.is_none()
                && o.mldsa_relay_window_blocks == pq.mldsa_relay_window_blocks
        }
        (Some(o), Some(_)) => o == pq,
        (None, _) => false,
    };
    if same {
        return Ok(());
    }
    let text = serde_json::to_string(pq).map_err(std::io::Error::other)?;
    let tmp = datadir.join(format!("{PQ_SIGNING_FILE}.tmp"));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &path)
}

/// Ask the running node for `getblockchaininfo` and keep its `pq_signing`
/// for the next launch. One read-only call; an engine without `pq_signing`
/// or a failed call leaves the record as it was.
pub async fn note_from_node(rpc: &dyn Rpc, datadir: &Path) -> Option<PqSigning> {
    let v = rpc.call("getblockchaininfo", json!([])).await.ok()?;
    let pq = PqSigning::from_blockchaininfo(&v)?;
    if let Err(e) = note_pq_signing(datadir, &pq) {
        eprintln!("[node-app] SwapNet: the last pq_signing could not be kept: {e}");
    }
    Some(pq)
}

/// Load the wallet this launch bound SwapNet to, when the node has it on
/// disk but not loaded. btxd does not reload a wallet made with plain
/// `createwallet` after a restart, and SwapNet then runs unbound: upstream's
/// own warning is "Bound wallet is not loaded. loadwallet is required after a
/// restart". Measured on the 0.34.18 AppImage, 2026-12-20: `listwallets` was
/// `[]` 105 s after every restart until the Wallet screen was opened.
///
/// Asks only while the launch marker names a wallet (switched on, not held
/// back): one `listwallets`, and `loadwallet` only when the name is missing.
/// Returns the name it loaded.
pub async fn keep_wallet_loaded(rpc: &dyn Rpc, datadir: &Path) -> Option<String> {
    let name = wanted(datadir)?.wallet?;
    let loaded = rpc.call("listwallets", json!([])).await.ok()?;
    if loaded
        .as_array()?
        .iter()
        .any(|w| w.as_str() == Some(name.as_str()))
    {
        return None;
    }
    match rpc.call("loadwallet", json!([name])).await {
        Ok(_) => Some(name),
        Err(e) => {
            eprintln!("[node-app] SwapNet: its wallet {name} could not be loaded: {e}");
            None
        }
    }
}

/// The last `pq_signing` this app kept, if any.
pub fn last_pq_signing(datadir: &Path) -> Option<PqSigning> {
    let raw = std::fs::read_to_string(datadir.join(PQ_SIGNING_FILE)).ok()?;
    serde_json::from_str(&raw).ok()
}

/// The InitError btxd 0.34.17+ prints when SwapNet does not start
/// (init.cpp:4672), and the debug.log line every engine with SwapNet writes
/// (swapnet/node.cpp:255/309/356/361/366, also at 0.34.16).
pub const START_FAILED_MARKERS: &[&str] = &["SwapNet could not start", "SwapNet: startup failed"];

/// Whether a log text shows SwapNet failing to start, and why in SwapNet's own
/// words (the part in brackets, at most 200 characters; empty when it gave
/// none). The last such line wins.
pub fn start_failure(text: &str) -> Option<String> {
    let line = text
        .lines()
        .rfind(|l| START_FAILED_MARKERS.iter().any(|m| l.contains(m)))?;
    let marker = START_FAILED_MARKERS
        .iter()
        .find(|m| line.contains(*m))
        .expect("the line was found by a marker");
    let after = &line[line.find(marker).expect("contains") + marker.len()..];
    let why = after
        .trim_start()
        .strip_prefix('(')
        .map(|rest| {
            // The reason may itself hold brackets; it ends at the bracket
            // before ". No funds were authorized".
            let end = rest
                .find("). No funds")
                .or_else(|| rest.rfind(')'))
                .unwrap_or(rest.len());
            rest[..end].trim().to_string()
        })
        .unwrap_or_default();
    Some(why.chars().take(200).collect())
}

/// The sentence this app shows for a SwapNet start that failed. btxd's own
/// advice ("start with -swapnet=0") is for a command line an easyNode owner
/// does not have.
pub fn start_failure_sentence(why: &str) -> String {
    let why = why.trim().trim_end_matches('.');
    if why.is_empty() {
        "SwapNet could not start, so your node now starts without it. Switch SwapNet off and on \
         in Settings to try again."
            .to_string()
    } else {
        format!(
            "SwapNet could not start ({why}), so your node now starts without it. Switch SwapNet \
             off and on in Settings to try again."
        )
    }
}

/// Hold SwapNet back after a failed start: from now on every launch runs with
/// SwapNet off until the owner's switch clears it.
pub fn hold_back(datadir: &Path, why: &str) -> std::io::Result<()> {
    let why: String = why.chars().take(600).collect();
    std::fs::write(datadir.join(HELD_BACK_MARKER), why)
}

/// Why SwapNet is held back in this folder, or `None`.
pub fn held_back(datadir: &Path) -> Option<String> {
    std::fs::read_to_string(datadir.join(HELD_BACK_MARKER))
        .ok()
        .map(|s| s.trim().to_string())
}

pub fn clear_hold(datadir: &Path) -> std::io::Result<()> {
    let path = datadir.join(HELD_BACK_MARKER);
    if path.exists() {
        std::fs::remove_file(path)
    } else {
        Ok(())
    }
}

/// SwapNet's files that are in this folder now, for the card's backup note.
pub fn state_present(datadir: &Path) -> Vec<PathBuf> {
    STATE_FILES
        .iter()
        .map(|f| datadir.join(f))
        .filter(|p| p.exists())
        .collect()
}

/// What `getswapnetworkinfo` says, the parts the card shows.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Report {
    pub peers: u64,
    /// `participation.mode`: observe, taker, maker or recovery.
    pub mode: String,
    pub new_trades_enabled: bool,
    pub wallet_loaded: Option<bool>,
    pub wallet_warning: String,
    /// The engine's own word that nothing spends by itself: `"0"`.
    pub automatic_spend_atoms: String,
}

/// What the running node says about SwapNet.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Seen {
    Running(Report),
    /// btxd answered, and SwapNet is not running (off, or an engine without it).
    Off,
    Unreachable {
        why: String,
    },
}

fn report_from(v: &Value) -> Option<Report> {
    let p = v.get("participation");
    Some(Report {
        peers: v.get("peers")?.as_u64()?,
        mode: p
            .and_then(|p| p.get("mode"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        new_trades_enabled: p
            .and_then(|p| p.get("new_trades_enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        wallet_loaded: v.get("wallet_loaded").and_then(Value::as_bool),
        wallet_warning: v
            .get("wallet_warning")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        automatic_spend_atoms: v
            .get("automatic_spend_atoms")
            .and_then(|a| {
                a.as_str()
                    .map(str::to_string)
                    .or_else(|| Some(a.to_string()))
            })
            .unwrap_or_default(),
    })
}

/// Ask the running node. One read-only call; an engine or a launch without
/// SwapNet answers with an error, which is `Off`.
pub async fn read_running(rpc: &dyn Rpc) -> Seen {
    match rpc.call("getswapnetworkinfo", json!([])).await {
        Ok(v) => match report_from(&v) {
            Some(r) => Seen::Running(r),
            None => Seen::Unreachable {
                why: "its answer could not be read".to_string(),
            },
        },
        Err(e) => {
            let text = e.to_string();
            let lower = text.to_lowercase();
            if lower.contains("method not found")
                || lower.contains("swapnet")
                || lower.contains("not running")
                || lower.contains("disabled")
            {
                Seen::Off
            } else {
                Seen::Unreachable { why: text }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A node that lists `loaded` and records every call.
    struct Wallets {
        loaded: Vec<&'static str>,
        calls: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl Rpc for Wallets {
        async fn call(&self, method: &str, params: Value) -> crate::error::AppResult<Value> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("{method} {params}"));
            match method {
                "listwallets" => Ok(json!(self.loaded)),
                "loadwallet" => Ok(json!({"name": params[0]})),
                other => panic!("unexpected {other}"),
            }
        }
    }

    fn wallets(loaded: &[&'static str]) -> Wallets {
        Wallets {
            loaded: loaded.to_vec(),
            calls: Default::default(),
        }
    }

    #[test]
    fn a_marker_that_asks_for_more_than_the_launch_stops_it() {
        let dir = tempfile::tempdir().unwrap();
        let on = |wallet: &str| Wanted {
            mode: Mode::Default,
            wallet: Some(wallet.to_string()),
        };
        // No marker: never more than the launch asked for.
        assert!(!marker_overreaches(dir.path(), None));
        assert!(!marker_overreaches(dir.path(), Some(&on("btxnode"))));
        // A marker left on while the launch wants SwapNet off (the switch, the
        // signer gate or a hold said no, and the file would not go).
        set_wanted(dir.path(), Some(&on("btxnode"))).unwrap();
        assert!(marker_overreaches(dir.path(), None));
        // The same wish: fine. Another wallet or mode: not what was asked.
        assert!(!marker_overreaches(dir.path(), Some(&on("btxnode"))));
        assert!(marker_overreaches(dir.path(), Some(&on("other"))));
        let recovery = Wanted {
            mode: Mode::Recovery,
            wallet: Some("btxnode".to_string()),
        };
        assert!(marker_overreaches(dir.path(), Some(&recovery)));
        assert!(stuck_marker_sentence(dir.path()).contains(WANTED_MARKER));
    }

    #[tokio::test]
    async fn the_bound_wallet_is_loaded_after_a_restart_and_only_then() {
        let dd = tempfile::tempdir().unwrap();
        // Switched on with a wallet, which the restarted node has not loaded.
        set_wanted(dd.path(), Some(&default_mode(Some("btxnode")))).unwrap();
        let node = wallets(&[]);
        assert_eq!(
            keep_wallet_loaded(&node, dd.path()).await.as_deref(),
            Some("btxnode")
        );
        assert_eq!(
            *node.calls.lock().unwrap(),
            vec!["listwallets []", "loadwallet [\"btxnode\"]"]
        );
        // Already loaded: one read, nothing loaded.
        let node = wallets(&["btxnode"]);
        assert_eq!(keep_wallet_loaded(&node, dd.path()).await, None);
        assert_eq!(*node.calls.lock().unwrap(), vec!["listwallets []"]);
        // Switched on without a wallet, and switched off (or held back): the
        // node is not asked at all.
        set_wanted(dd.path(), Some(&default_mode(None))).unwrap();
        let node = wallets(&[]);
        assert_eq!(keep_wallet_loaded(&node, dd.path()).await, None);
        set_wanted(dd.path(), None).unwrap();
        assert_eq!(keep_wallet_loaded(&node, dd.path()).await, None);
        assert!(node.calls.lock().unwrap().is_empty());
    }

    fn default_mode(wallet: Option<&str>) -> Wanted {
        Wanted {
            mode: Mode::Default,
            wallet: wallet.map(str::to_string),
        }
    }

    #[test]
    fn off_is_swapnet_zero_and_an_engine_without_it_gets_nothing() {
        assert_eq!(args_for(true, true, None), vec!["-swapnet=0"]);
        assert_eq!(args_for(true, false, None), vec!["-swapnet=0"]);
        assert!(args_for(false, false, None).is_empty());
        assert!(args_for(false, false, Some(&default_mode(Some("btxnode")))).is_empty());
    }

    #[test]
    fn on_is_bound_to_the_apps_wallet_names_no_mode_and_publishes_nothing() {
        let args = args_for(true, true, Some(&default_mode(Some("btxnode"))));
        assert_eq!(args, vec!["-swapnet=1", "-swapnetwallet=btxnode"]);
        // No mode: SwapNet's own default (taker when unset, a saved owner
        // choice kept) decides.
        assert!(
            !args.iter().any(|a| a.starts_with("-swapnetmode")),
            "{args:?}"
        );
        for a in &args {
            assert!(!a.starts_with("-swapneturl"), "{a}");
            assert!(!a.starts_with("-swapnetendpoint"), "{a}");
            assert!(!a.starts_with("-swapnetdirectory"), "{a}");
            assert!(!a.starts_with("-swapnetowner"), "{a}");
            assert!(!a.starts_with("-swapnetprivate"), "{a}");
        }
        // No app wallet: SwapNet follows its own rule.
        assert_eq!(
            args_for(true, true, Some(&default_mode(None))),
            vec!["-swapnet=1"]
        );
        // 0.34.16 has no modes: the same.
        assert_eq!(
            args_for(true, false, Some(&default_mode(Some("btxnode-2")))),
            vec!["-swapnet=1", "-swapnetwallet=btxnode-2"]
        );
    }

    #[test]
    fn recovery_is_asked_for_only_where_the_engine_knows_it() {
        let rec = Wanted {
            mode: Mode::Recovery,
            wallet: Some("btxnode".into()),
        };
        assert_eq!(
            args_for(true, true, Some(&rec)),
            vec![
                "-swapnet=1",
                "-swapnetwallet=btxnode",
                "-swapnetmode=recovery"
            ]
        );
        // 0.34.16 cannot be held to recovery, so SwapNet stays off there.
        assert_eq!(args_for(true, false, Some(&rec)), vec!["-swapnet=0"]);
    }

    #[test]
    fn a_wallet_name_never_carries_anything_but_a_name() {
        for ok in ["btxnode", "btxnode-2", "my_wallet.1"] {
            assert!(valid_wallet_name(ok), "{ok}");
        }
        for bad in [
            "",
            "-swapnet=0",
            "a b",
            "a=b",
            "../x",
            "a/b",
            ".hidden",
            "x\ny",
            &"a".repeat(65),
        ] {
            assert!(!valid_wallet_name(bad), "{bad:?}");
        }
        assert_eq!(
            args_for(true, true, Some(&default_mode(Some("a b -swapnet=0")))),
            vec!["-swapnet=1"]
        );
    }

    #[test]
    fn the_marker_round_trips_and_a_foreign_file_reads_as_off() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        assert_eq!(wanted(d), None);
        let w = default_mode(Some("btxnode"));
        set_wanted(d, Some(&w)).unwrap();
        assert_eq!(wanted(d), Some(w));
        let rec = Wanted {
            mode: Mode::Recovery,
            wallet: None,
        };
        set_wanted(d, Some(&rec)).unwrap();
        assert_eq!(wanted(d), Some(rec));
        set_wanted(d, None).unwrap();
        assert_eq!(wanted(d), None);
        set_wanted(d, None).unwrap();
        // Not what this app writes: off.
        for foreign in [
            "",
            "on\n",
            "mode=maker\n",
            "mode=default\nurl=x\n",
            "mode=taker\n",
            "wallet=btxnode\n",
        ] {
            std::fs::write(d.join(WANTED_MARKER), foreign).unwrap();
            assert_eq!(wanted(d), None, "{foreign:?}");
            assert_eq!(
                launch_args(true, true, d),
                vec!["-swapnet=0"],
                "{foreign:?}"
            );
        }
    }

    fn info(tip: u64, disable: Option<u64>) -> Value {
        let mut pq = json!({"mldsa_relay_window_blocks": 960});
        if let Some(h) = disable {
            pq["mldsa_disable_height"] = json!(h);
        }
        json!({"blocks": tip, "pq_signing": pq})
    }

    #[test]
    fn no_disable_height_is_the_default_and_a_near_one_is_recovery() {
        // Today, on every network: the field is left out.
        let today = PqSigning::from_blockchaininfo(&info(312_000, None)).unwrap();
        assert_eq!(today.mldsa_disable_height, None);
        assert_eq!(mode_for(Some(&today)), Mode::Default);
        // Nothing known yet: the default.
        assert_eq!(mode_for(None), Mode::Default);
        // A null is the same as missing.
        let null = json!({"blocks": 5, "pq_signing": {"mldsa_disable_height": null, "mldsa_relay_window_blocks": 960}});
        assert_eq!(
            PqSigning::from_blockchaininfo(&null)
                .unwrap()
                .mldsa_disable_height,
            None
        );
        // A height far ahead: the default. The boundary is tip + span + window.
        let far = 312_000 + MAX_BTX_LOCK_BLOCKS + 960 + 1;
        let pq = PqSigning::from_blockchaininfo(&info(312_000, Some(far))).unwrap();
        assert_eq!(mode_for(Some(&pq)), Mode::Default);
        let edge = 312_000 + MAX_BTX_LOCK_BLOCKS + 960;
        let pq = PqSigning::from_blockchaininfo(&info(312_000, Some(edge))).unwrap();
        assert_eq!(mode_for(Some(&pq)), Mode::Recovery);
        // Already past it: recovery.
        let pq = PqSigning::from_blockchaininfo(&info(312_000, Some(100))).unwrap();
        assert_eq!(mode_for(Some(&pq)), Mode::Recovery);
        // An engine without pq_signing: nothing to read.
        assert_eq!(PqSigning::from_blockchaininfo(&json!({"blocks": 1})), None);
    }

    #[test]
    fn the_pq_record_is_kept_and_not_rewritten_every_block_when_no_height_is_set() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let a = PqSigning {
            tip: 100,
            mldsa_disable_height: None,
            mldsa_relay_window_blocks: 960,
        };
        note_pq_signing(d, &a).unwrap();
        assert_eq!(last_pq_signing(d), Some(a));
        let b = PqSigning { tip: 101, ..a };
        note_pq_signing(d, &b).unwrap();
        assert_eq!(
            last_pq_signing(d),
            Some(a),
            "no height set: the tip alone is no change"
        );
        let c = PqSigning {
            tip: 102,
            mldsa_disable_height: Some(10_000),
            ..a
        };
        note_pq_signing(d, &c).unwrap();
        assert_eq!(last_pq_signing(d), Some(c));
        let e = PqSigning { tip: 103, ..c };
        note_pq_signing(d, &e).unwrap();
        assert_eq!(last_pq_signing(d), Some(e), "a height set: the tip matters");
    }

    #[test]
    fn a_failed_start_is_read_in_upstreams_words() {
        // 0.34.17+ prints the InitError on stderr (easybtx-node.log).
        let init = "Error: SwapNet could not start (VAULT_PERMISSIONS: Private storage belongs to another account). No funds were authorized by startup. See debug.log, or start with -swapnet=0 to run the node without SwapNet (existing swaps then have no recovery worker).";
        assert_eq!(
            start_failure(init).as_deref(),
            Some("VAULT_PERMISSIONS: Private storage belongs to another account")
        );
        // debug.log's line, on every engine with SwapNet.
        let log = "2026-12-20T10:00:00Z SwapNet: startup failed (SwapNet Python initialization failed). No funds were authorized by startup.";
        assert_eq!(
            start_failure(log).as_deref(),
            Some("SwapNet Python initialization failed")
        );
        let bare = "2026-12-20T10:00:00Z SwapNet: startup failed; inspect local dependency/wallet/state configuration. No funds were authorized by startup.";
        assert_eq!(start_failure(bare).as_deref(), Some(""));
        assert_eq!(
            start_failure("SwapNet: embedded runtime started; discovery enabled"),
            None
        );
        assert_eq!(start_failure(""), None);
        let s = start_failure_sentence("VAULT_PERMISSIONS: x.");
        assert!(s.contains("(VAULT_PERMISSIONS: x)"), "{s}");
        assert!(s.contains("Switch SwapNet off and on in Settings"), "{s}");
        assert!(!s.contains("-swapnet=0"), "{s}");
        assert!(!start_failure_sentence("").contains("()"));
    }

    #[test]
    fn the_hold_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        assert_eq!(held_back(d), None);
        hold_back(d, "VAULT_PERMISSIONS").unwrap();
        assert_eq!(held_back(d).as_deref(), Some("VAULT_PERMISSIONS"));
        clear_hold(d).unwrap();
        assert_eq!(held_back(d), None);
        clear_hold(d).unwrap();
    }

    #[test]
    fn the_report_reads_upstreams_answer() {
        let v = json!({
            "version": 2, "peers": 3, "automatic_spend_atoms": "0",
            "wallet_loaded": true, "wallet_warning": null,
            "participation": {"mode": "taker", "new_trades_enabled": true, "automatic_spend_atoms": "0"}
        });
        let r = report_from(&v).unwrap();
        assert_eq!(r.peers, 3);
        assert_eq!(r.mode, "taker");
        assert!(r.new_trades_enabled);
        assert_eq!(r.wallet_loaded, Some(true));
        assert_eq!(r.wallet_warning, "");
        assert_eq!(r.automatic_spend_atoms, "0");
        assert_eq!(report_from(&json!({})), None);
    }

    #[test]
    fn only_pairs_that_can_trade_are_shown() {
        assert_eq!(PAIRS_SHOWN, &["BTX/BTC", "BTX/LTC"]);
        assert!(!PAIRS_SHOWN
            .iter()
            .any(|p| p.contains("ETH") || p.contains("BNB")));
    }

    #[test]
    fn swapnet_state_is_under_its_two_folders() {
        for f in STATE_FILES {
            assert!(f.starts_with("swapnet/"), "{f}");
        }
        assert_eq!(STATE_DIRS, &["swapnet", "shared-p2p"]);
    }
}
