# The signed Mac release

Up to 0.10.1 the Mac app was not signed with an Apple certificate. A copy
downloaded with a browser was refused as "damaged" until its owner ran an
`xattr` command in Terminal. `apps/node/scripts/release-macos.sh` builds the
release that needs none of that: Developer ID signed, with the hardened
runtime, notarized by Apple and stapled.

> **Status, 2026-12-22.** Tested with ad-hoc signatures and the hardened runtime
> on (below). The first run with the real certificate, and Apple's first
> verdict, are still to come. Update this line when they are in.

## Making it

Stage the engine as for every Mac release
([node-release-recipe.md](node-release-recipe.md), step 4), then:

```bash
EASYNODE_SIGNING_ENV=<signing settings file> apps/node/scripts/release-macos.sh
```

| Mode | What it does |
|---|---|
| (none) | signs, notarizes, staples: the release |
| `--sign-only` | signs with the certificate, sends nothing to Apple |
| `--adhoc` | no certificate: a local test of everything else |
| `--app <built app>` | signs an app built before instead of building again |

The settings file, the certificate and the notary key are the maintainer's and
are never in a repository. The script reads them after the build, so no npm
package or build script sees them. Sending a file to Apple's notary uploads it
to Apple; it does not publish it.

What comes out is a dmg for the download page and
`BTX-Node_<version>_aarch64.app.tar.gz` for the updater. The updater signature
is a separate thing and has not changed: `build-node-feed.sh --mac` makes it
over that file name, with the same key as always.

## Why Tauri does not do the signing

Tauri signs the app and treats `Contents/Resources` as data. The engine lives
there, with a whole Python for SwapNet: 67 of the app's 68 program files.
Apple refuses an app with one unsigned program file in it. So the script
builds unsigned, checks that the engine is the staged one, and signs from the
inside out: the libraries, Python's own programs, the Python framework,
`btx-cli`, `btxd`, the app. It then fails unless every program file has the
team, the hardened runtime and a timestamp.

## Python, and why there are no entitlements

btxd loads Python into its own process. Under the hardened runtime macOS lets
a program load a library only from Apple or from the same team
("library validation").

| btxd | Python | Result |
|---|---|---|
| hardened, ad hoc | ad hoc | refused: "mapping process and mapped file (non-platform) have different Team IDs" |
| hardened, ad hoc, `disable-library-validation` | ad hoc | loads; SwapNet, Metal and all 59 modules work |
| hardened, team X | team X | allowed by the rule; to be confirmed by the first signed build |

So a release needs **no entitlement**: one team signs both.
`com.apple.security.cs.disable-library-validation` would let btxd load
anybody's library, which is what the hardened runtime is there to stop. Only
`--adhoc` uses it, because an ad-hoc signature has no team.

The script does not take this on trust. After signing it runs btxd and loads
every Python module from a copy of the signed engine, and stops if one is
refused. If that ever happens, look for a file with another signature before
reaching for the entitlement.

## The app keeps the signature

The app copies the engine out of its bundle before it runs it, and up to 0.10.1
signed `btxd` and `btx-cli` again, ad hoc, at every install and every start.
That would have taken Apple's signature off. `node::ensure_signed` now leaves a
good signature alone and signs ad hoc only a file that has none, a broken one,
or only the linker's own (a self-built engine).

An app update that keeps the engine version keeps the installed engine, so
after the first signed release existing Macs go on with their ad-hoc signed
engine until the engine version moves. That is fine: it runs as it does today.

## What was tested without the certificate

On an M5 Pro, macOS 27.2, 2026-12-22, engine v0.34.18, in empty home folders:

- Setup, and the installed `btxd` is byte for byte the signed one, before and
  after three starts.
- SwapNet on: Python starts, no error. SwapNet off: clean start. Clean stops.
  The Metal check passes, shaders compiled at runtime.
- 0.10.1 as published (linker signature only) updates itself to the new build
  from a local feed with a throwaway key. The running node is not interrupted,
  the installed app is identical to the signed one, and the node starts again.
- The same with an engine change: the new engine is installed with its
  signature kept, and SwapNet starts.

**What that proves:** nothing in the app or the engine needs an exception from
the hardened runtime, except for the team question above; and the app no longer
destroys a signature. **What it does not prove:** that one team is enough
without the entitlement, that Apple accepts the build, and that a downloaded
copy opens without a warning. Those need the certificate.

## Before publishing the first signed release

1. Run the script. It prints `source=Notarized Developer ID` for the app and
   for the dmg.
2. Download the dmg with a browser, or set the mark by hand
   (`xattr -w com.apple.quarantine "0081;00000000;Safari;" <dmg>`), open it on a
   Mac, drag the app out and start it. No `xattr -d` anywhere.
3. Run setup, switch SwapNet on, and look for `SwapNet: embedded runtime
   started` in `debug.log`.
4. Repeat the update test from 0.10.1 with the notarized build.
5. Never replace the files of a published version: installed apps and the feed
   name them. A signed build gets a new version number.

## A release for the Mac alone

The first signed release, 0.10.2, is a new download for the Mac and nothing
else. The update feed stays at 0.10.1 on every platform, because it has one
version for all of them: at 0.10.2 it would offer older Windows and Linux
copies nothing, and without its Mac entry it would offer older Macs nothing.

A Mac on 0.10.1 is not told about 0.10.2 and loses nothing: the signature only
matters for a fresh download. A 0.10.2 app sees 0.10.1 in the feed as no update
(`update_binding.rs`, `decide`). Every platform moves on together with the next
full release, which must be 0.10.3 or higher.
