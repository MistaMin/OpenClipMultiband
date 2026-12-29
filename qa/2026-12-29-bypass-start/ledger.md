# Scope ledger: main after #7 to #12, and the bypass start fix

Project: OpenClip Multiband   Code: `38bb5e1` on `dcb3721` (version 1.0.2, unreleased changes)   Date: 2026-12-29
Build: Release, macOS universal (arm64 + x86_64, macOS 11.0), OpenPluginSDK `25de1de`, ad hoc signed, not installed.

Sources of scope: #7 to #12 were merged without a DAW run or the format validators on the new SDK. This run does both, and
fixes the one fault it found.

| ID | Item | Test | Evidence | Status |
|---|---|---|---|---|
| B1 | A band bypassed at a start (load, reset, prepare, Zero Latency switch) follows Dry from the first sample | unit test `bypassed_band_matches_dry_from_the_first_sample`; REAPER, one band, Adaptive, 1x | the test fails on `dcb3721` (6.4e-2 off Dry) and passes; REAPER, first 20 ms against Dry: VST3 -10.4 dB before, -138.5 dB after; CLAP -15.9 dB before, -138.5 dB after | verified |
| B2 | The fix changes nothing else | the same REAPER renders of `dcb3721` and `38bb5e1` | six renders per format without a bypassed band (defaults, Auto Gain, 4x, Zero Latency on and off, dry) bit-identical; the two with one differ in the first 10 ms only | verified |
| B3 | Delay compensation follows Oversampling, Anti-Alias and Zero Latency (#11) | REAPER, delay left between render and source | 0.000 samples in six settings, +0.507 with Zero Latency (Adaptive's half sample, as in 1.0.0); VST3 and CLAP | verified |
| B4 | Exports repeat, also with Auto Gain; settings and sound survive save and reopen; the editor opens and closes five times | REAPER, VST3 and CLAP | all pass; a CLAP project differs by one 24-bit step (-138.5 dB) after the first reopen and by nothing after the second | verified |
| B5 | Every parameter changes the sound | REAPER sweep with the contexts of `2026-11-25-initial` | VST3 83 of 83, CLAP 82 of 82; Bands Open is excused (opens a panel) | verified |
| B6 | Validators | clap-validator, pluginval strictness 10, AAX Validator here; auval and pluginval for the AU on a GitHub macOS runner | auval SUCCEEDED (arm64, arm64 strict, x86_64); pluginval SUCCESS (VST3, AU); AAX Validator 6 of 6; clap-validator 33 passed, 1 failed (`process-varying-sample-rates`) | verified, one accepted exception |
| B7 | The silence step stays inaudible with the bypass twin (#7 with #12) | 40 random sessions, step on against off, 1.7 million blocks, 341 thousand skipped | bit-identical | verified |
| B8 | Full test list | `cargo clippy -D warnings`, `cargo test --release --workspace` | clean; 130 passed, 0 failed, 9 ignored | verified |
| B9 | CPU of #8 to #12 | bench on a Mac mini, default settings, four rates and block sizes | 0.3 to 3.5 % more for sound, the same in silence | verified |

## Exceptions

| Check | Exception | Reason | Decided by |
|---|---|---|---|
| clap-validator `process-varying-sample-rates` | accepted failure | the plug-in refuses rates under 8 kHz | owner, 2026-11-27 |

## Not done

| Item | Why |
|---|---|
| Pro Tools | needs a PACE-signed build |
| AU in a DAW | needs an installed build; the validators ran on a GitHub runner |
| Windows and Linux in a DAW | built and tested by GitHub Actions only |
| Each parameter seen in the editor | the editor did not change since #7, whose check covered it |
| Listening | the owner |
