# Contributing

Thanks for your interest in TeamDeck.

## Prerequisites

Build and test on **Windows** — the Stream Deck CLI talks to the Windows Stream Deck app. You will
need:

- [mise](https://mise.jdx.dev), which installs the pinned Node.js, Rust, Rustfmt, Clippy, and cargo-machete versions from `mise.toml`
- [Visual Studio Build Tools](https://visualstudio.microsoft.com/downloads/) with the **Desktop development with C++** workload
- The Elgato Stream Deck app

Run `mise install` after cloning.  Contributors who do not use mise need Node.js 24, Rust 1.98 with
Rustfmt and Clippy, cargo-machete 0.9.2, and the x64 MSVC toolchain.

## Build and run

```powershell
npm install
npm run build         # bundle the plugin
npm run build:helper  # build the native helper into the plugin's bin/
npm run proof         # complete Windows release-candidate proof
streamdeck link io.github.teh-hippo.teamdeck.sdPlugin
streamdeck restart io.github.teh-hippo.teamdeck
```

Use targeted Node or Rust tests while implementing.  Run `npm run proof` for the release candidate;
it typechecks, lints, builds, validates, tests, audits, bundles, and smoke-tests the plugin and native
helper.  `npm run pack` produces a distributable `.streamDeckPlugin`.

Device proof requires at least 30 confirmed commands per control with zero failures, duplicates, or
final state disagreements.  Mute and camera must remain at or below 500 ms p95, hand at or below
one second p95 with up to two state-driven retries when Teams silently ignores a hand action, reactions
at or below 1.5 seconds p95, and helper recovery at or below two seconds.

A pre-commit hook runs a secret scan with Node, so keep Node on your PATH when committing.

## Windows snapshot diagnostic build (22 December 2026)

The local installation pairs the unchanged `0.6.62.0` plugin with a diagnostic `0.6.63` x64
release-mode helper built with Rust 1.98.1, not a packaged release.
Only `bin\teamdeck-helper.exe` was replaced.
Command handling and watchdog thresholds are unchanged.

In Windows PowerShell, follow the current plugin log (older rotations use `.1.log`, etc.):

```powershell
$plugin = Join-Path $env:APPDATA 'Elgato\StreamDeck\Plugins\io.github.teh-hippo.teamdeck.sdPlugin'
Get-Content "$plugin\logs\io.github.teh-hippo.teamdeck.0.log" -Tail 50 -Wait
```

Look for `snapshot completed` (stage took at least 500 ms) and `snapshot pending` (stage
still running after at least one second, sampled on each heartbeat).
Compare `stage` and `elapsedMs` with the next snapshot timeout and `recoveryMs`.

### Roll back the helper

Quit Stream Deck from the system tray, then run the following in Windows PowerShell.
The SHA-256 checks prevent overwriting a later installation or restoring an unexpected backup.

```powershell
$plugin = Join-Path $env:APPDATA 'Elgato\StreamDeck\Plugins\io.github.teh-hippo.teamdeck.sdPlugin'
$helper = "$plugin\bin\teamdeck-helper.exe"
$backup = "$helper.pre-diag-20261222"
$diagnostic = 'd13e10ca200439a71e726487e6e161527ac0b6d2f950668019e2290186c93028'
$original = '8d710d26baedff46db028bff2fe836a418d2ff2d3d3922ae9c7313e5e5e39adb'
if ((Get-FileHash $helper).Hash -ne $diagnostic) { throw 'Installed helper has changed' }
if ((Get-FileHash $backup).Hash -ne $original) { throw 'Backup does not match' }
Copy-Item $backup $helper -Force -ErrorAction Stop
if ((Get-FileHash $helper).Hash -ne $original) { throw 'Restore verification failed' }
```

Reopen Stream Deck and confirm a new `Teams UIA helper started.` entry in the current log.

## Commit messages

Commits follow [Conventional Commits](https://www.conventionalcommits.org) (`feat:`, `fix:`,
`docs:`, `chore:`, ...); the type drives the automated release. See [AGENTS.md](AGENTS.md) for the
release and versioning detail.
