/**
 * The SwapNet row and card in Settings (Rust: `btx_core::swapnet`, and
 * `commands::swapnet_card` for the state). Pure, so what it says in each
 * state is tested.
 *
 * What it must always say: nothing spends without the owner's mandate. What
 * it must never do: offer a pair that cannot trade (BTX/ETH and BTX/BNB stay
 * hidden while btxchain/btx#1064 is open), or flip the switch by itself.
 */

export type SwapnetReport = {
  peers: number;
  /** observe | taker | maker | recovery, in SwapNet's own word. */
  mode: string;
  new_trades_enabled: boolean;
  wallet_loaded: boolean | null;
  wallet_warning: string;
  automatic_spend_atoms: string;
};

export type SwapnetCard = {
  /** The saved switch. */
  wanted: boolean;
  state:
    | "not_here"
    | "signer"
    | "off"
    | "start_failed"
    | "kept_off"
    | "starts_next_start"
    | "stops_next_start"
    | "restarting"
    | "node_stopped"
    | "running"
    | "not_running"
    | "unreachable";
  why: string;
  /** "default": no -swapnetmode, SwapNet's own choice; "recovery" near an ML-DSA switch-off height. */
  next_mode: "default" | "recovery";
  recovery_reason: string;
  report: SwapnetReport | null;
  pairs: string[];
  folder: string;
  files: string[];
  windows: boolean;
};

export type SwapnetView = {
  checked: boolean;
  disabled: boolean;
  desc: string;
  /** The card under the row; empty hides it. */
  lines: string[];
  attention: boolean;
};

export const SWAPNET_MANDATE =
  "Nothing spends without your mandate. SwapNet locks wallet coins only when it funds a swap you approved.";

/** What the row says while it is off: the mandate first, then what on does. */
export function swapnetCopy(pairs: string[]): string {
  return (
    `${SWAPNET_MANDATE} ` +
    `Switching it on lets your node find swap offers for ${pairs.join(" and ")} and restarts your node. ` +
    "Off unless you switch it on."
  );
}

/** Where SwapNet keeps its keys, and what a backup must hold. */
export function backupLine(c: SwapnetCard): string {
  const base =
    `SwapNet keeps its swap journal and vault keys in ${c.folder} and its network state in the shared-p2p folder beside it. ` +
    "Back both up with your wallet: a swap in progress needs them to finish or refund. Removing node data never touches them.";
  return c.windows
    ? `${base} On Windows the vault key (vault.key) is a plain file that only your Windows account can read on this computer, but a copy of it works anywhere: keep that backup as private as your wallet.`
    : base;
}

function modeLine(mode: string): string {
  switch (mode) {
    case "taker":
      return "Mode: taker (can ask for quotes; trades only with your approval)";
    case "recovery":
      return "Mode: recovery (finishes swaps already open; starts no new ones)";
    case "observe":
      return "Mode: observing only";
    case "maker":
      return "Mode: maker (set outside this app)";
    default:
      return mode ? `Mode: ${mode}` : "Mode: not reported";
  }
}

function reportLines(c: SwapnetCard, r: SwapnetReport): string[] {
  const lines = [
    modeLine(r.mode),
    r.peers === 0 ? "Peers: none yet" : `Peers: ${r.peers}`,
    `Pairs: ${c.pairs.join(", ")}`,
  ];
  if (r.wallet_loaded === false || r.wallet_warning) {
    lines.push(`Wallet: ${r.wallet_warning || "not loaded yet"}`);
  }
  return lines;
}

export function swapnetView(c: SwapnetCard): SwapnetView {
  const base = { checked: c.wanted, disabled: false, lines: [] as string[], attention: false };
  // A switch that cannot be turned on is greyed out with the reason. It stays
  // usable when it is saved as on, so it can always be switched off.
  const closed = { ...base, disabled: !c.wanted };
  const recovery =
    c.next_mode === "recovery" && c.recovery_reason ? [c.recovery_reason] : [];
  const onLines = (extra: string[]) => [...recovery, ...extra, backupLine(c)];
  switch (c.state) {
    case "not_here":
      return { ...closed, desc: c.why };
    case "signer":
      return { ...closed, desc: c.why };
    case "off":
      return { ...base, desc: swapnetCopy(c.pairs), lines: c.files.length > 0 ? [backupLine(c)] : [] };
    case "start_failed": {
      const why = c.why.trim().replace(/[.\s]+$/, "");
      return {
        ...base,
        attention: true,
        desc: `SwapNet could not start${why ? ` (${why})` : ""}, so your node runs without it. Turn SwapNet off and on in Settings to try again.`,
        lines: [backupLine(c)],
      };
    }
    case "kept_off":
      // Switched on, but the Wallet is off or a conf sets a SwapNet option
      // this app does not manage: the reason, in the backend's words.
      return { ...base, attention: true, desc: c.why, lines: [backupLine(c)] };
    case "starts_next_start":
      return { ...base, desc: `On at the next node start. ${SWAPNET_MANDATE}`, lines: onLines([]) };
    case "stops_next_start":
      // `why` is set when SwapNet is kept off (Wallet off, or a conf line)
      // while the node still runs it; empty when the switch was turned off.
      return {
        ...base,
        attention: c.why !== "",
        desc: `${c.why ? `${c.why} ` : ""}Off at the next node start. Until then SwapNet is still running. Nothing it wrote is deleted.`,
      };
    case "restarting":
      return {
        ...base,
        desc: c.wanted ? "On. Restarting your node with SwapNet." : "Off. Restarting your node without SwapNet. Nothing it wrote is deleted.",
      };
    case "node_stopped":
      return { ...base, desc: `On. SwapNet starts with your node. ${SWAPNET_MANDATE}`, lines: onLines([]) };
    case "not_running":
      return {
        ...base,
        attention: true,
        desc: "On, but the node says SwapNet is not running. Its debug.log has the reason.",
        lines: onLines([]),
      };
    case "unreachable":
      return { ...base, desc: `On. The node did not answer the question about SwapNet just now. ${SWAPNET_MANDATE}` };
    case "running": {
      const r = c.report;
      return {
        ...base,
        desc: `On. ${SWAPNET_MANDATE}`,
        lines: onLines(r ? reportLines(c, r) : [`Pairs: ${c.pairs.join(", ")}`]),
        attention: !!r && r.automatic_spend_atoms !== "" && r.automatic_spend_atoms !== "0",
      };
    }
  }
}
