import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { type SwapnetCard, type SwapnetReport, SWAPNET_MANDATE, backupLine, swapnetCopy, swapnetView } from "./swapnet-card";

const card = (over: Partial<SwapnetCard>): SwapnetCard => ({
  wanted: false,
  state: "off",
  why: "",
  next_mode: "default",
  recovery_reason: "",
  report: null,
  pairs: ["BTX/BTC", "BTX/LTC"],
  folder: "/home/me/.btx/swapnet",
  files: [],
  windows: false,
  ...over,
});

const report = (over: Partial<SwapnetReport> = {}): SwapnetReport => ({
  peers: 3,
  mode: "taker",
  new_trades_enabled: true,
  wallet_loaded: true,
  wallet_warning: "",
  automatic_spend_atoms: "0",
  ...over,
});

describe("the SwapNet row", () => {
  it("says the mandate before the switch, and only the two pairs that can trade", () => {
    const v = swapnetView(card({}));
    expect(v).toMatchObject({ checked: false, disabled: false, attention: false, lines: [] });
    expect(v.desc).toBe(swapnetCopy(["BTX/BTC", "BTX/LTC"]));
    expect(v.desc.startsWith(SWAPNET_MANDATE)).toBe(true);
    expect(SWAPNET_MANDATE).toBe(
      "Nothing spends without your mandate. SwapNet locks wallet coins only when it funds a swap you approved.",
    );
    expect(v.desc).not.toMatch(/ETH|BNB/);
  });

  it("shows mode, peers and pairs from SwapNet's own answer while it runs", () => {
    const v = swapnetView(card({ wanted: true, state: "running", report: report() }));
    expect(v.checked).toBe(true);
    expect(v.desc).toContain(SWAPNET_MANDATE);
    expect(v.lines).toContain("Mode: taker (can ask for quotes; trades only with your approval)");
    expect(v.lines).toContain("Peers: 3");
    expect(v.lines).toContain("Pairs: BTX/BTC, BTX/LTC");
    expect(v.attention).toBe(false);
    // A wallet SwapNet cannot see is said, in its own words.
    const w = swapnetView(card({ wanted: true, state: "running", report: report({ wallet_loaded: false, wallet_warning: "Bound SwapNet wallet is not loaded" }) }));
    expect(w.lines).toContain("Wallet: Bound SwapNet wallet is not loaded");
    // An engine that reports automatic spending: amber.
    expect(swapnetView(card({ wanted: true, state: "running", report: report({ automatic_spend_atoms: "5" }) })).attention).toBe(true);
  });

  it("says why it starts in recovery mode", () => {
    const why = "SwapNet starts in recovery mode: this chain stops accepting ML-DSA signatures at height 9.";
    const v = swapnetView(card({ wanted: true, state: "running", next_mode: "recovery", recovery_reason: why, report: report({ mode: "recovery" }) }));
    expect(v.lines[0]).toBe(why);
    expect(v.lines).toContain("Mode: recovery (finishes swaps already open; starts no new ones)");
  });

  it("says a failed start in this app's words, with SwapNet's reason, and never flips the switch", () => {
    const v = swapnetView(card({ wanted: true, state: "start_failed", why: "VAULT_PERMISSIONS: x." }));
    expect(v.checked).toBe(true);
    expect(v.attention).toBe(true);
    expect(v.desc).toBe(
      "SwapNet could not start (VAULT_PERMISSIONS: x), so your node runs without it. Turn SwapNet off and on in Settings to try again.",
    );
    expect(v.desc).not.toContain("-swapnet=0");
  });

  it("says why SwapNet stays off when the Wallet is off or a conf sets what this app does not manage", () => {
    const why = "SwapNet stays off while the Wallet is switched off in Settings: SwapNet works with this app's wallet.";
    const v = swapnetView(card({ wanted: true, state: "kept_off", why }));
    expect(v).toMatchObject({ checked: true, disabled: false, attention: true, desc: why });
  });

  it("says SwapNet still runs until the next start when it is kept off under a running node", () => {
    const why = "SwapNet stays off while the Wallet is switched off in Settings: SwapNet works with this app's wallet.";
    const v = swapnetView(card({ wanted: true, state: "stops_next_start", why }));
    expect(v.desc.startsWith(why)).toBe(true);
    expect(v.desc).toContain("Until then SwapNet is still running.");
    expect(v.attention).toBe(true);
    const plain = swapnetView(card({ wanted: false, state: "stops_next_start" }));
    expect(plain.desc).toBe("Off at the next node start. Until then SwapNet is still running. Nothing it wrote is deleted.");
    expect(plain.attention).toBe(false);
  });

  it("is greyed out with the reason on a signer and where this build keeps it off, but can always be switched off", () => {
    const s = swapnetView(card({ state: "signer", why: "This node signs blocks for mirrors, so SwapNet stays off here." }));
    expect(s).toMatchObject({ checked: false, disabled: true });
    expect(s.desc).toContain("signs blocks");
    expect(swapnetView(card({ state: "signer", wanted: true, why: "x" })).disabled).toBe(false);
    expect(swapnetView(card({ state: "not_here", why: "not on Windows" })).disabled).toBe(true);
  });

  it("tells the owner where the swap keys are, and the Windows DPAPI limit", () => {
    expect(backupLine(card({}))).toContain("/home/me/.btx/swapnet");
    expect(backupLine(card({}))).toContain("shared-p2p");
    expect(backupLine(card({}))).not.toContain("DPAPI");
    expect(backupLine(card({ windows: true }))).toContain("a copy of it works anywhere: keep that backup as private as your wallet");
    // Shown with the switch off once SwapNet has files.
    expect(swapnetView(card({ files: ["/x/swapnet/vault.key"] })).lines).toEqual([backupLine(card({}))]);
    expect(swapnetView(card({ wanted: true, state: "node_stopped" })).lines).toContain(backupLine(card({})));
  });

  it("has a sentence for every state", () => {
    const states: SwapnetCard["state"][] = [
      "not_here",
      "signer",
      "off",
      "start_failed",
      "kept_off",
      "starts_next_start",
      "stops_next_start",
      "restarting",
      "node_stopped",
      "running",
      "not_running",
      "unreachable",
    ];
    for (const state of states) {
      for (const wanted of [true, false]) {
        expect(swapnetView(card({ state, wanted, why: "w" })).desc.length, state).toBeGreaterThan(0);
      }
    }
  });
});

describe("the SwapNet row in the page", () => {
  const INDEX = readFileSync(new URL("../index.html", import.meta.url), "utf8");
  const MAIN = readFileSync(new URL("./main.ts", import.meta.url), "utf8");
  it("has its switch, card and result, and main.ts asks the backend for them", () => {
    for (const id of ["swapnet-toggle", "swapnet-desc", "swapnet-card", "swapnet-result"]) {
      expect(INDEX).toContain(`id="${id}"`);
    }
    expect(MAIN).toContain('invoke<SwapnetCard>("swapnet_status")');
    expect(MAIN).toContain('invoke<string>("set_swapnet", { on })');
  });
});
