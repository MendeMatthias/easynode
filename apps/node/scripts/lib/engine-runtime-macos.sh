#!/usr/bin/env bash
# Start a packaged macOS engine with an empty environment, and prove which
# Python it runs on. The macOS twin of engine-runtime-linux.sh's clean start.
#
#   engine-runtime-macos.sh clean-start <package root> <plain|swapnet0|swapnet1|masked>
#
# <package root> holds bin/btxd, bin/btx-cli and, for an engine that embeds
# Python (0.34.16 on), lib/Python.framework/Versions/3.X as upstream's
# scripts/release/bundle_macos_python_runtime.py lays it out.
#
#   plain     an engine without SwapNet (up to 0.34.15): no -swapnet option
#   swapnet0  starts with -swapnet=0
#   swapnet1  starts with -swapnet=1, getswaphealth must answer, and
#             every Python file the process has mapped must be inside the package
#   masked    the control. The same start with the bundled standard library
#             hidden MUST fail, and must say SwapNet is why. If it started,
#             swapnet1 passing would not show the bundled runtime is in use.
#
# Regtest only, its own datadir, ports (P2P on loopback, so the macOS firewall
# has nothing to ask) and TMPDIR. It stops the node it started
# by that node's own datadir and never looks for other btxd processes.
set -euo pipefail

ENGINE_RPC_PORT="${ENGINE_RPC_PORT:-28554}"
ENGINE_P2P_PORT="${ENGINE_P2P_PORT:-28555}"

say() { printf '%s\n' "$*"; }

engine_python_framework() {
  # Prints the package's lib/Python.framework/Versions/3.X, or nothing.
  local root="$1" d
  for d in "$root"/lib/Python.framework/Versions/3.*; do
    [ -f "$d/Python" ] && { printf '%s\n' "$d"; return 0; }
  done
  return 0
}

engine_clean_start() {
  local root mode work pkg data flag fw started pid out
  root="$(cd "$1" && pwd -P)"
  mode="$2"
  [ -x "$root/bin/btxd" ] || { say "no bin/btxd under $root"; return 2; }
  # A short path: the unix sockets btxd creates in its datadir have a 104 byte limit.
  work="$(mktemp -d /tmp/engcs.XXXXXX)"
  work="$(cd "$work" && pwd -P)"
  pkg="$root"
  data="$work/data"
  mkdir -p "$data" "$work/home" "$work/tmp"

  case "$mode" in
    plain) flag="" ;;
    swapnet0) flag="-swapnet=0" ;;
    swapnet1 | masked) flag="-swapnet=1" ;;
    *) say "unknown mode: $mode"; return 2 ;;
  esac

  if [ "$mode" = masked ]; then
    # A private copy, so the package under test is never altered.
    cp -R "$root" "$work/pkg"
    pkg="$work/pkg"
    fw="$(engine_python_framework "$pkg")"
    [ -n "$fw" ] || { say "masked needs a bundled Python.framework; none under $root/lib"; return 2; }
    local stdlib="$fw/lib/python${fw##*/}"
    [ -f "$stdlib/os.py" ] || { say "no standard library at $stdlib"; return 2; }
    mv "$stdlib" "$stdlib.masked"
  fi

  cli() {
    env -i HOME="$work/home" TMPDIR="$work/tmp" PATH=/usr/bin:/bin \
      "$pkg/bin/btx-cli" -regtest -datadir="$data" -rpcport="$ENGINE_RPC_PORT" "$@"
  }
  swaplines() { grep -i 'swapnet' "$data/regtest/debug.log" 2>/dev/null | tail -8 | sed 's/^/  debug.log: /' || true; }

  say "starting ($mode): env -i btxd -regtest $flag"
  started=1
  # $flag is empty or one plain word.
  # shellcheck disable=SC2086
  env -i HOME="$work/home" TMPDIR="$work/tmp" PATH=/usr/bin:/bin \
    "$pkg/bin/btxd" -regtest -datadir="$data" -rpcport="$ENGINE_RPC_PORT" \
    -bind="127.0.0.1:$ENGINE_P2P_PORT" -fallbackfee=0.0001 -daemonwait $flag \
    > "$work/start.out" 2>&1 || started=0

  if [ "$mode" = masked ]; then
    if [ "$started" = 1 ]; then
      cli stop > /dev/null 2>&1 || true
      say "NEGATIVE CONTROL FAILED: btxd -swapnet=1 started although the Python standard"
      say "library was hidden. This test cannot tell a working runtime from a missing one."
      swaplines
      return 42
    fi
    sed 's/^/  start: /' "$work/start.out"
    swaplines
    # The start has reported its failure, but that btxd may still be writing
    # its shutdown files (peers.dat, fee_estimates.dat). Wait for the one
    # process on this datadir to end, so nothing of it is left running and
    # the folder under it can be removed.
    local i
    for i in $(seq 1 60); do pgrep -f -- "-datadir=$data " > /dev/null || break; sleep 1; done
    # It must refuse FOR THIS REASON. A start that failed on a port or the
    # datadir would pass a looser control and prove nothing.
    # btxd logs its own arguments ("Command-line arg: swapnet=..."), so the
    # bare word proves nothing: look for a SwapNet line that reports a failure.
    if ! grep -hi 'swapnet' "$work/start.out" "$data/regtest/debug.log" 2> /dev/null \
      | grep -v -i 'Command-line arg\|Config file arg' | grep -qi 'fail\|could not\|error'; then
      say "NEGATIVE CONTROL INCONCLUSIVE: the start failed, but nothing names SwapNet as the reason"
      say "  (kept for a look: $work)"
      return 43
    fi
    say "CLEAN START OK (masked): without the standard library btxd -swapnet=1 refuses to start, and says why"
    rm -rf "$work" || say "  (left $work behind: it was still being written)"
    return 0
  fi

  if [ "$started" != 1 ]; then
    say "START FAILED ($mode): btxd -regtest $flag did not come up with an empty environment"
    sed 's/^/  start: /' "$work/start.out"
    tail -20 "$data/regtest/debug.log" 2> /dev/null | sed 's/^/  debug.log: /' || true
    return 44
  fi
  # shellcheck disable=SC2064
  trap "env -i HOME='$work/home' PATH=/usr/bin:/bin '$pkg/bin/btx-cli' -regtest -datadir='$data' -rpcport='$ENGINE_RPC_PORT' stop > /dev/null 2>&1 || true" EXIT

  [ "$(cli getblockchaininfo | sed -n 's/.*"chain": *"\([a-z]*\)".*/\1/p')" = regtest ] \
    || { say "the node answered, but not as regtest"; return 45; }

  if [ "$mode" = swapnet1 ]; then
    local rpc
    # getswaphealth is in every engine that has SwapNet and must answer. The
    # other two arrived with 0.34.17: on 0.34.16 "Method not found" is the
    # right answer, and anything else is a failure.
    for rpc in getswaphealth getswapreadiness getswapmode; do
      if out="$(cli "$rpc" 2>&1)"; then
        say "  $rpc: $(printf '%s' "$out" | tr -d '\n' | cut -c1-200)"
      elif [ "$rpc" != getswaphealth ] && printf '%s' "$out" | grep -q 'Method not found'; then
        say "  $rpc: not in this engine (Method not found)"
      else
        say "SwapNet RPC $rpc failed: $out"; swaplines; return 46
      fi
    done
    # Which Python did the loader really pick? Every mapped file that looks
    # like Python must be the package's own.
    pid="$(cat "$data/regtest/btxd.pid")"
    # -Fn prints each whole path on its own line, also one with a space in it.
    out="$(lsof -p "$pid" -Fn 2> /dev/null | sed -n 's/^n//p' | grep -E 'Python\.framework|libpython|lib-dynload|site-packages' | sort -u || true)"
    [ -n "$out" ] || { say "btxd -swapnet=1 has no Python file mapped; this check cannot see the runtime"; return 47; }
    if printf '%s\n' "$out" | grep -v -F "$pkg/" | grep -q .; then
      say "btxd loaded Python files from OUTSIDE the package:"
      printf '%s\n' "$out" | grep -v -F "$pkg/" | sed 's/^/  /'
      return 48
    fi
    say "  $(printf '%s\n' "$out" | wc -l | tr -d ' ') Python files mapped, all inside the package"
  fi

  cli stop > /dev/null
  local i
  for i in $(seq 1 60); do [ -f "$data/regtest/btxd.pid" ] || break; sleep 1; done
  trap - EXIT
  [ ! -f "$data/regtest/btxd.pid" ] || { say "btxd did not stop within 60 s"; return 49; }
  say "CLEAN START OK ($mode)"
  rm -rf "$work"
}

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
  case "${1:-}" in
    clean-start) shift; engine_clean_start "$@" ;;
    *) say "usage: $0 clean-start <package root> <plain|swapnet0|swapnet1|masked>"; exit 2 ;;
  esac
fi
