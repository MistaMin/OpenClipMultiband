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
| P5 | Windows and Linux build on the new pin | GitHub Actions | run started on `main` after the push | see the run |

## Not done

| Item | Why |
|---|---|
| REAPER and OpenGrid9 suites, render comparison with 1.0.1 in a host | machine load 210 to 225 from other work; the test REAPER feeds silence under load (release ledger H1). The DSP and shell processing code are untouched by this SDK step |
| The hover fix seen on screen | not looked at in a host window |
| clap-validator, AAX Validator, Pro Tools | no change in those shells |
| A release | none: 1.0.1 stays as published, built on `1777483` |
