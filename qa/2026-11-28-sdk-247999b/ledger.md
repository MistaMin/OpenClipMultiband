# Scope ledger: OpenClip Multiband on OpenPluginSDK 247999b

Project: OpenClip Multiband   Code: branch `sdk-247999b` on `b14def1` (1.0.1)   Date: 2026-11-28
Request (owner, 2026-11-28): "port this project onto the new main 247999b".

SDK changes from `1777483` to `247999b` (pull request #65): the macOS editor is told when the pointer leaves its view,
so hover state clears (`openplugin-dri`, `cocoa.rs`); an Audio Unit effect with a sidechain starts with its second
input element (no effect here: the plug-in has no sidechain). No plug-in source change was needed.

| ID | Item | Test | Evidence | Status |
|---|---|---|---|---|
| P1 | Pin moved in `scripts/build.sh`, `.github/workflows/build.yml`, `Cargo.toml` | build | `build.log`: five formats, universal, exit 0 | verified |
| P2 | Full test list | `run_tests.py --tier full` | `full-tier.txt`: 6 passed, 0 failed (1121 s) | verified |
| P3 | Audio Unit and VST3 validators on the new build | auval, pluginval strictness 10 | `auval.log` SUCCEEDED; `pluginval-vst3.log`, `pluginval-au.log` SUCCESS | verified |
| P4 | Editor drawing unchanged | six screenshots against `docs/images` | `screenshots.txt`: pixel-identical | verified |
| P5 | Windows and Linux build on the new pin | GitHub Actions | run 46197633820 on `b7f675d`: both jobs success | verified |
| P6 | Signed build: universal, macOS 11.0, version 1.0.1, Developer ID, AAX PACE-signed | lipo, otool, codesign, wraptool | `aax-sign.log`; all five formats `x86_64 arm64`, minos 11.0 | verified |
| P7 | Installer signed, notarized, stapled, six component packages | notarytool, stapler, spctl, `pkgutil --expand` | `installer.log`: Accepted, "Notarized Developer ID" | verified |
| P8 | Validators on the signed build | auval, pluginval strictness 10 (VST3, AU), clap-validator, AAX Validator | auval SUCCEEDED; pluginval SUCCESS twice; clap-validator 33 passed, 1 failed (`process-varying-sample-rates`, accepted by the owner 2026-11-27); AAX Validator 6 of 6 (`aax/`, local) | verified, one accepted exception |

## Release (owner, 2026-11-29)

"Replace 1.0.1", "Publish when green", "Skip host checks": this build replaces the files of the 1.0.1 release and the
tag `v1.0.1` moves to its commit. File hashes: `publish.txt`.

## Not done

| Item | Why |
|---|---|
| REAPER and OpenGrid9 suites, render comparison with 1.0.1 in a host | skipped by the owner's decision (2026-11-29, "Skip host checks"); at the port the machine load was 210 to 225. The DSP and shell processing code are untouched by this SDK step |
| The hover fix seen on screen | not looked at in a host window |
| clap-validator, AAX Validator, Pro Tools | no change in those shells |
| Manual check of the rest of the release documents | only the lines about the SDK, the hover fix and the checks were changed |
