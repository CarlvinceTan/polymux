# Coverage matrix and slices

The matrix is the plan; a cell is **evidence only when a run ends on it**. Expand it with
`python3 tear/matrix.py --csv` (`--slice 04` for one slice). Today it expands to 133 E2E-script rows
(Mac examples), 2,700 assigned cells and 6,000 cells blocked on the iOS simulator (below). 16 native
Hub flows are parked and belong to no slice.

## Axes

| Axis | Mac | iPhone | iPad |
| --- | --- | --- | --- |
| Device / window size | min 780×720; default 1060×760; wide 1440×900; tall 820×1200; each layout threshold ±1 pt (780, 904, 1224, 1304, chat floor 424); fullscreen | compact (iPhone 17 class) | full; 2/3; 1/2; 1/3 (compact) as simulated container widths |
| Orientation | n/a | portrait, landscape | portrait, landscape |
| Appearance | light, dark (in-app Appearance setting) | light, dark | light, dark |
| Accessibility / motion | default; Reduce Motion; Increase Contrast (DEBUG overrides) | + Dynamic Type default and XXXL | same as iPhone |
| Scenario | real flows (live Rust server, fake LLM stand-in) and fixture flows; interruptions, streaming, navigation, scroll/focus, concurrent changes, failures, rapid actions, relaunch/crash | same | same |

Every race starts on every combination (not a pairwise sample), as in `slices.md`. Slice sizes below
keep a slice's job count to what one wave can run.

## Slices

Models live in `tear/models/NN-<name>.tear.ts`, each driving the app through `tear/lib/channel.ts`
and asserting both server state and the frame rules (`frames/series.ts`). **Port from** names the old
sweep branch whose driver and bug notes (`bugs/*.md`) the slice worker starts with; read with
`git show experimental/tear-NN:tear/<file>`. Those drivers target the old cua-driven Mac channel and
the old Go-era server, so they are source material, not working models.

Cost columns are **estimates, not measurements** (the Mac app copy is 86 MB, a server binary 94 MB on
this machine; the rest is a guess to be replaced by the first run). cvmini has 12 cores and 16 GB.
"Job" = one `tear test` plus its app, isolated server and fake LLM.

| # | Slice | Platform | Model files | Port from | Command (from `tear/`) | Seeds × runs × steps | Disk / CPU / RAM per job |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 01 | Launch and navigation | Mac, iOS | `01-launch` | tear-01 `f84fe5c3` | `tear test models/01-launch.tear.ts --seeds 1..8 --runs 25 --max-steps 12` | 8×25×12 | 0.3 GB / 2 / 1.2 GB |
| 02 | Sidebar and search | Mac, iOS | `02-sidebar` | tear-02 `71f7f38d` | same, `02-sidebar` | 8×25×12 | 0.3 / 2 / 1.2 |
| 03 | Bots and groups | Mac, iOS | `03-bots` | tear-03 `66f73841` | same, `03-bots` | 8×25×12 | 0.3 / 2 / 1.2 |
| 04 | Composer and outbox | Mac, iOS | `04-composer` | tear-04 `49a4743a` | same, `04-composer` | 8×25×12 | 0.3 / 2 / 1.2 |
| 05 | Transcript and media | Mac, iOS | `05-transcript` | tear-05 `291a6123` | same, `05-transcript` | 8×25×12 | 0.3 / 2 / 1.2 |
| 06 | Turns and tasks | Mac, iOS | `06-turns` (fake LLM, `services: ["llm"]`) | tear-06 `952064e6` | same, `06-turns` | 8×25×12 | 0.3 / 2.5 / 1.2 |
| 07 | Approvals and private data | Mac, iOS | `07-approvals` | tear-07 `ba9a19f3` | same, `07-approvals` | 8×25×12 | 0.3 / 2 / 1.2 |
| 08 | Profile and capabilities | Mac, iOS | `08-profile` | tear-08 `bc3c2c17` | same, `08-profile` | 8×25×12 | 0.3 / 2 / 1.2 |
| 09 | Providers and routing | Mac, iOS | `09-providers` | tear-09 `d1c494d1` | same, `09-providers` | 8×25×12 | 0.3 / 2 / 1.2 |
| 10 | Models and voice | Mac, iOS | `10-models` | tear-10 `845167c6` | same, `10-models` | 8×25×12 | 0.3 / 2 / 1.2 |
| 11 | Settings and panels | Mac, iOS | `11-settings` | tear-11 `c998f55c` | same, `11-settings` | 8×25×12 | 0.3 / 2 / 1.2 |
| 12 | Networks and transfer | Mac, iOS | `12-networks` (two linked servers) | tear-12 `59e0ec72` | same, `12-networks` | 8×15×12 | 0.5 / 3 / 1.8 |
| 13 | Devices and plugins | Mac, iOS | `13-devices` | tear-13 `ba0b6d1d` | same, `13-devices` | 8×25×12 | 0.3 / 2 / 1.2 |
| 14 | Cards and embedded content | Mac, iOS | `14-cards` | tear-14 `78758d3d` | same, `14-cards` | 8×25×12 | 0.3 / 2 / 1.2 |
| 15 | Mac geometry and motion | Mac | `15-mac-frames` | new; assertions in `frames/` | `tear test models/15-mac-frames.tear.ts --seeds 1..4 --runs 10 --max-steps 8` | 4×10×8 | 0.3 / 3 (sampler at 60 Hz) / 1.5 |
| 16 | Touch geometry and motion | iPhone, iPad | `16-touch-frames` | new | `tear test models/16-touch-frames.tear.ts --seeds 1..4 --runs 10 --max-steps 8` | 4×10×8 | 0.5 / 4 (Simulator) / 3 |

`tear/server/` (Rust chat races: single acceptance, replay idempotence, sidebar membership) is not a
slice: run it once per revision with `tear/run.sh --seeds 1..16 --runs 50 --max-steps 8`, cost
≈ 0.2 GB / 1 core, plus `--plant-bug` as the standing proof that it can fail.

Parked (no slice): `fixture-hub*` (16 flows). Hub plugin and native Hub UI: see `inventory.md`.

### Which slices share a platform pass

Slices 01–14 each run their model on Mac first, then iPhone and iPad once the touch transport works;
the model file is the same, only the Channel client and size axes differ (`TEAR_PLATFORM=mac|iphone|ipad`).
Slices 15 and 16 are the geometry sweep: 15 on Mac (frame-by-frame resize at ±1 pt around each
threshold, fullscreen, sidebar and panel motion, Reduce Motion/Contrast overrides), 16 on the
simulator (rotation, simulated iPad widths, keyboard, Dynamic Type).

### Waves (two heavy jobs at once)

Pair a light job with a heavy one so peak CPU stays under 12 cores and RAM under about 12 GB.
Suggested waves, Mac first: `01+02`, `03+04`, `05+06`, `07+08`, `09+10`, `11+12`, `13+14`, `15` with the
Rust chat races. Touch waves pair one simulator job (a model on iPhone, 4 cores) with one Mac job. Run
slice 16 alone: it boots the one shared simulator device and should not overlap another
simulator job. Disk per wave is under 1 GB beyond the shared builds, so the 25 GB reserve is
checked once before each wave (`df -k /` × 1024).

### Shared builds (once per revision)

| Build | Command | Estimated |
| --- | --- | --- |
| Rust server + chat-race host | `tear/run.sh build` | uses the warm `.build/rust` cache; ≈ 1–2 GB growth |
| Octet worker | `POLYMUX_RUNTIME_BIN=<copy of an existing worker>`; else `apps/rust/runtime/build.sh` (clones and compiles Octet) | copy ≈ 0.1 GB; rebuild is large: avoid |
| macOS app (DEBUG, with lane 3's channel) | `scripts/check.sh macos <out.app>` into `.build/xcode-test` | ≈ 0.4 GB growth from the moved cache |
| iOS simulator app | `scripts/check.sh ios <out.app>` | ≈ 1 GB; **blocked** (below) |

All slices reuse these: `POLYMUX_E2E_PREBUILT=1 POLYMUX_E2E_APP=<shared app>` and one server binary
copy per instance (`scripts/run.sh` does the copy). No slice builds.

## What cannot be covered, and why

| Gap | Why |
| --- | --- |
| iPhone and iPad runs | `simctl` hangs: CoreSimulator service 1174.21 is older than the 1215.3 that Xcode 27.3 requires. Fixing it installs Apple software (`xcodebuild -runFirstLaunch`, admin), which is outside this task. Cells are marked Blocked in `matrix.py`. |
| Real Split View, Slide Over, Stage Manager | not scriptable headless; simulated as container widths with a `horizontalSizeClass` override, so OS-level multitasking transitions (the scene resize animation itself) are not exercised |
| System Reduce Motion / Increase Contrast / Dynamic Type on Mac | changing them needs a permission or foreground focus; a DEBUG override is injected instead, so the system plumbing (`NSWorkspace` notification) is not exercised, only the app's reaction to the value |
| Hardware keyboard, Stage Manager, external display, real notch devices | physical-device behaviour; the simulator reports the iPhone 17's safe-area insets only |
| Pinch and other synthetic gestures | `AGENTS.local.md`: never post raw input events |
| Real provider replies | no claude-agent bridge on this branch; the fake LLM stands in |
| Native Hub UI | parked, undecided |
