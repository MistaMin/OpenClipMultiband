# Scope ledger: OpenClip Multiband 1.0.2 release

Project: OpenClip Multiband   Code: branch `release-1.0.2`, `817d6b1` (version 1.0.2) on `d48e7bb`   Date: 2026-11-29
Build: Release, macOS universal (arm64 + x86_64, macOS 11.0), OpenPluginSDK `247999b` (latest `main`).

Sources of scope:
- Owner, 2026-11-29: "let's just update everything to 1.0.2", publish to GitHub, "Use the github runs to make the windows
  and linux versions". The 1.0.1 release stays as it is.
- The one change since the first 1.0.1: OpenPluginSDK `247999b` (the macOS editor's hover clears when the pointer
  leaves), QA'd in `qa/2026-11-28-sdk-247999b`. 1.0.2 is that source with a new version number.

Autogain and Delta: already in the plugin. Standalone: none.

| ID | Item | Test | Evidence | Status |
|---|---|---|---|---|
| V1 | Version 1.0.2 in `Cargo.toml`, bundles, installer names, documents | Info.plist, file names, grep | all five bundles 1.0.2 | verified |
| V2 | Universal build of five formats, macOS 11.0 | `lipo`, `otool` | `build.log`; all `x86_64 arm64`, minos 11.0 | verified |
| V3 | Developer ID signatures; AAX PACE-signed | codesign, wraptool | `installer.log`, `aax-sign.log` | verified |
| V4 | Installer signed, notarized, stapled; six component packages | notarytool, stapler, spctl, `pkgutil --expand` | `installer.log`: Accepted, "Notarized Developer ID" | verified |
| V5 | Validators on the signed build | auval, pluginval strictness 10 (VST3, AU), clap-validator, AAX Validator | `summary.txt`, `validators/`: auval SUCCEEDED; pluginval SUCCESS twice; clap-validator 33 passed, 1 failed (`process-varying-sample-rates`, accepted by the owner 2026-11-27); AAX Validator 6 of 6 (`aax/`, local) | verified, one accepted exception |
| V6 | Sound and state equal to 1.0.0 Beta in REAPER (VST3, CLAP, AU) | `crossbuild.py run R`, `compare R`, one host at a time, load 9 to 12 | `crossbuild.txt`: every render bit-identical; the 1.0.0 Beta project reopens (AU: the four curve points show whole percents, the 1.0.1 change); RESULT PASS | verified |
| V7 | Full test list | `run_tests.py --tier full` | `full-tier.txt`: 6 passed, 0 failed (408 s) | verified |
| V8 | Editor drawing unchanged | six screenshots against `docs/images` | `screenshots.txt`: pixel-identical | verified |
| V9 | Windows and Linux builds and tests | GitHub Actions run 46201786372 on `817d6b1` | both jobs success; `publish.txt` | verified |

## Exceptions

| Check | Exception | Reason | Decided by |
|---|---|---|---|
| clap-validator `process-varying-sample-rates` | accepted failure | the plug-in refuses rates under 8 kHz | owner, 2026-11-27 |

## Not done

| Item | Why |
|---|---|
| REAPER suites, delay compensation check, OpenGrid9, Pro Tools on 1.0.2 | run on 1.0.1 (`qa/2026-11-27-release-1.0.1`); the owner chose to skip host checks for this SDK step (2026-11-29). The REAPER comparison V6 was run |
| The hover fix seen on screen | not looked at in a host window |
| Windows and Linux in a DAW | built and unit-tested by GitHub Actions only |
| Logic Pro | not installed |
| Listening | the owner |
