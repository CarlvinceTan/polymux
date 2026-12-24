# Tear on Polymux

Model tests that drive the real app through its DEBUG channel and the real Rust server, with
frame-level assertions so motion and layout are checked while they happen, not only once settled.
The server is Rust only; nothing here adds Go.

| Read | For |
| --- | --- |
| [inventory.md](inventory.md) | targets, screens, size and motion rules, what each rule comes from |
| [channel.md](channel.md) | transport per platform, channel commands, frame sampler, assertions, what is blocked |
| [coverage.md](coverage.md) | the coverage matrix, the 16 slices, commands, seeds, costs |
| [slices.md](slices.md) | per-slice races and flow ownership (`python3 tear/matrix.py` checks it) |

## Layout

| Path | What |
| --- | --- |
| `frames/series.ts` | the frame assertions (pure functions; `bun test frames`) |
| `frames/synthetic.*` | a stand-in layout engine and a model over it, to prove the pipeline |
| `server/` | Rust Tear host: isolated-server chat races (needs `tear/run.sh build`) |
| `run.sh`, `bugs/` | build and run the Rust host; the planted-bug patch for it |
| `window.py`, `window.tear.ts` | the earlier Mac handshake spike (needs lane 3's channel; see below) |
| `models/`, `lib/` | per-slice models and the Channel client and instance helper |
| `sim.sh` | a throwaway simulator for the touch model: create, install, delete |

## Run

Tear is pinned to 0.4.0 (`node_modules/.bin/tear`). Bun and Node are needed.

```sh
cd tear && npm ci                     # @anomaly/tear 0.4.0, ignore scripts
export PATH="$PWD/node_modules/.bin:$PATH"
bun test frames                       # 11 unit tests of the frame rules
tear test frames/synthetic.tear.ts --seed 7 --runs 30                      # passes
tear test frames/synthetic.tear.ts --seed 7 --runs 30 --bug-name teleport  # fails, prints a token
tear test frames/synthetic.tear.ts --test frames-synthetic --bug-name teleport --replay <token> --twice
```

### Pass-1 result over the synthetic app (what was actually run)

- `bun test frames`: 11 pass, 0 fail.
- Correct app: `PASS test frames-synthetic … 30/30 passed (300 steps)`.
- Planted layout snap (48 pt at the 780 pt minimum): fails in a few steps, shrunk to two
  (`resize to 781`, `resize to 780`), caught by `no-overshoot` ("chat … (368,0)-(828,760) outside
  window 780x760"); the unshrunk run is also caught by `no-jump` ("moved 48.0 pt in one frame").
  Token `tpbt1_VFBCVAEByf-69XcRWbACAAAGAAAAAAABBgAAAABh-HCn`.
- `--replay <token> --twice` with the bug planted: `reproduced the failure (2 steps)`.
- Same token with the bug reverted: `passed (2 steps)`.

This proves the assertions, the shrinking and the replay token over a synthetic app. The Mac and iPhone
models run against the real app (`channel.md`); iPad is blocked (`channel.md`, Blocked).

## The Rust chat races and the Mac spike (ported, not re-verified)

`run.sh`, `server/`, `bugs/` and `window.*` are the earlier harness (`experimental/tear-setup`
`e38ddc32`). `run.sh` is updated to this branch's build (`apps/rust/server`, the
`polymux-server-fixture` binary, `.build/rust` cache); the host crate has **not been built or run
against the current server** yet, and the spike's app side (`E2EChannel`) isn't on this branch until
lane 3 lands. Treat both as unverified. `server/` pins `tear-host` to the 0.3.1 release commit.

## Dispatch

One slice per worker, each in its own worktree at the same revision. Start with one seed, then widen
the range. Report slice, platform and size profile, revision, test id, seed, steps, invariant, replay
token, `--twice` result and elapsed time; keep blocked, impossible, failed, divergent and passed cells
distinct. Never put a fixture server in a Tear model: fixtures are for the existing E2E flows. Use
synthetic data only, keep traces out of git, check disk before each wave (reserve 25 GB), and never use
the user's Keychain, home or the installed app.
