# Benchmarks

Status: runs in [`apps/rust/bench`](../apps/rust/bench/) with two suites. Solo has 16 tier 1 scenarios and 24 tier 2 and 3 errands on a persona's inbox, calendar, bank and six simulated websites. Group has 6 scenarios for a team of specialist bots. Systems: Polymux, a Polymux team, opencode and `null`, which does nothing. The rest of this page is the target design; [the catalogue](../apps/rust/bench/catalog.md) tracks what is planned.

The benchmark is an indicator, not a target. It runs real assistant work against a simulated world so a change to Polymux, or another harness, can be checked for regressions in quality, speed and cost. It complements the server's tests, which check behaviour deterministically; the benchmark uses a real, pinned model. What it watches is [Bot quality](architecture.md#bot-quality).

## Reading it

A score that becomes a goal stops measuring what it was meant to, and some of these scores can mislead outright, so read them with care.

- **Trust it where the outcome is checkable**: did the booking happen, were the tasks done, was nothing done unasked, how long until the first reply. These are what the checks read from the world's state.
- **Treat it as a weak hint for the rest.** Tone, the value of proactivity, ideas and creativity don't reduce to a pass or a count: counting assistant tells doesn't show a bot sounds human, and model judges of ideas are near chance. Those are judged by reading transcripts and traces and by the user's reactions ([Proactivity](proactivity.md#judging-it-observe-dont-benchmark)).
- **Use it as a regression guard**: a change should not make an indicator worse beyond noise. Don't tune prompts or behaviour to raise a score.
- **Every number has a spread.** Run at least three reps, show the spread, and don't read a gap inside it as a difference. Two reps once showed a responsiveness drop that disappeared at four.
- **Read what users saw.** Every comparison comes with a sample of transcripts from `run.json`; numbers alone have hidden overclaims before.

### History recall

The 21 November 2026 replay indexed the text and photo captions from the ten public [LoCoMo](https://github.com/snap-research/locomo) chats into an isolated Polymux store. It compared the actual `recall_history` tool on the same first eight questions per answerable category per chat, with labelled evidence. These are retrieval counts, not answer accuracy.

| Comparison | Found a labelled message | Returned the complete text of at least one labelled message |
| --- | --- | --- |
| Recency first → BM25, all ten chats | 6 → 182 of 308 | 6 → 177 of 308 |
| BM25 → BM25 + local EmbeddingGemma 2, five chats outside the original lab | 90 → 108 of 156 | 87 → 104 of 156 |

The hybrid query took about 11 ms at p95 versus 2 ms for BM25 on the pre-indexed corpus on one Mac, with one query at a time. It stays opt-in. An exact-word gate on non-profile facts reduced the same-chat memory block by about 12% on the five cached lab chats but lost four of 85 questions with a fact from an evidence session. It also dropped “Use three concise paragraphs” for “How should I format it?” The automatic memory policy stays unchanged. The earlier fact-keyed benchmark did not test linked wiki pages, and neither proposal is part of this change.

## What it reports

- **Quality** (0–100): the weighted average of category scores.
- **Speed** (0–100): 0.5 × time to completion + 0.3 × responsiveness + 0.2 × throughput. Time to completion is per task, from request to result; responsiveness is per user message, the time to the first reply, even while the agent is busy; throughput comes from scenarios where requests keep stacking. Each is scored 100 × min(1, target ÷ actual).
- **Cost**: dollars and tokens per task, raw and scored against a target.

Each suite has its own index: **solo** judges one assistant, **group** judges a team of bots sharing a chat. Every summary also lists task statistics: tasks every system passes (saturated), none passes (unsolved), that separate systems, or that flip between repeats (noise). Scores are comparable only within one index version.

## Structure

An index version weights categories; a category holds scenarios; a scenario expands into seeded variants.

- **Category**: a capability. Each spans scenarios from at least three domains (travel, bookings, shopping, email and calendar, files and coding, smart home, finance, research), so no category tests one situation.
- **Scenario**: a user script, environment events, checks, time and cost targets, tags and a difficulty tier.
- **Variant**: names, values, wording and fixture contents drawn from a seed, plus difficulty settings: stacked tasks, horizon length, context length, tool failures, distractors and ambiguity.

[`apps/rust/bench/catalog.md`](../apps/rust/bench/catalog.md) lists the 19 quality categories, their weights and every planned scenario, set in the lives of recurring personas so the data and phrasing stay realistic.

Conversational quality, whether the agent talks like a thoughtful person, as long as the content needs and without filler, has no standard benchmark. It is scored by a rubric judge calibrated against hand-rated replies, on a different pinned model and controlled for length, backed by automatic checks for filler, Markdown and walls of text. Like every judged score here it is a hint; the transcripts decide.

## Fixed conditions

Each index version freezes the model, the simulated world, the simulated user, seeds and timeouts, so a score changes only with the harness.

- Model: `deepseek-v4.1-flash` through OpenCode Go, reasoning `high`. OpenCode Go serves only this alias, not the dated 1017 snapshot, so each run records its date and first scores a fixed canary set; a shift there means the model changed.
- A metering proxy sits between every harness and the model. It enforces the model and reasoning level, overriding whatever the harness asks for, counts tokens and cost identically for every harness, and holds the API key.

## Running it

From `apps/rust/bench`, with `apps/rust/server/.env` holding `POLYMUX_MODEL_URL`, `POLYMUX_MODEL_KEY` and `POLYMUX_MODEL` (`-env` names another file), and the server built by `scripts/build.sh server`:

```sh
cargo run --release -- -systems polymux,polymux-team,opencode,null -reps 3
cargo test    # the validity gate, no model needed
```

`-suites solo,group`, `-tiers 1,2,3` and `-scenarios a,b` narrow a run; `polymux-team` only runs the group suite. `-model` pins another model from the same provider: harness differences show more on a weaker one.

Each Polymux run starts its own server process from `-server` (default `dist/server/polymux`, with `polymux-runtime` beside it) in a throwaway home. To compare a change against a baseline, build the server at both commits (`POLYMUX_SERVER_OUT=<dir> scripts/build.sh server`), run the bench on each with `-server <dir>/polymux`, and compare the two `summary.md` files.

Results land in `.build/bench/<time>/`: `summary.md` with the index and failed tasks, `rows.json`, and a folder per run whose `run.json` holds what the user sent and saw, every world tool call, every model call and its cost, and whose `request.json` is the first request the harness sent with tools, to compare prompts. A Polymux run also keeps its server's data and `serve.log` there. A run whose system stays busy without doing anything lists its unfinished jobs (`stall-*.txt`).

## Running other harnesses

- The simulated world is an MCP server, so any harness with MCP gets the same tools and state. Checks read the world's state, not the harness's account of it.
- An adapter per harness starts it with the proxy and world, sends user messages, delivers environment events, stops it and collects what the user saw, with timestamps.
- Adapters declare capabilities: messages during a run, background work, scheduled reminders, outside events, parallel tasks. A scenario that needs a missing capability fails, with the reason shown.
- Planned adapters: Polymux (an isolated server), opencode, Hermes Agent, Codex CLI, Claude Code (through the proxy's API translation) and Rakazo.
- External suites, such as Terminal-Bench 2, BrowseComp-Plus, τ²-bench, GAIA2 and MacAgentBench, are mapped to categories in [the catalogue](../apps/rust/bench/catalog.md#external-suites). A suite joins an index only once it runs offline inside the sandbox.
- App-control scenarios drive a Mac through device tools, so they run only in a macOS virtual machine sandbox, never on a real desktop. Browser scenarios drive Chromium against simulated websites the world serves locally.

## Server performance harness (`scripted-only`)

Separately from the live-model quality benchmark above, `scripts/perf.sh` measures the Rust server's footprint, CPU usage, store load and loopback tail latency in `scripted-only` mode: no live provider calls, no network and no real user data.

```sh
sh scripts/perf.sh                      # 5 repetitions, prints mode=scripted-only and name=value metrics
sh scripts/perf.sh --smoke              # 1 repetition for quick local checks
sh scripts/perf.sh --write-baseline     # updates scripts/perf-baseline.json for this platform
```

- **Harness (`scripts/perf.sh`, `scripts/perf.py`)**: builds the release server and worker, stages a private copy of both, runs `scripts/stress.py` for store-lock stress, then starts a throwaway server the way `scripts/run.sh` does (production `serve`, worker beside the binary, loopback listeners, no mDNS or tunnel) on a loopback scripted provider. The database holds 50 seeded direct bots and a 200-message chat. Held-open scripted turns run at 1, 10 and 50 concurrent streams while it samples whole-process-tree RSS (`ps` RSS of the server and every process under it, as the old harness did). Each RSS figure is also split into the server alone, the workers in total, the worker count and the per-worker average. The old harness's 50-stream peak ran one multiplexed worker; a branch that spawns a worker per stream is not comparable on the tree total. It also reports CPU per turn, read p50/p95, sidebar p95, cold start, first token, send latency, vault open time and database size, as the median across repetitions. It ports the measurements of the old Go-versus-Rust `perf_compare_test.go`.
- **Local gate (`scripts/perf-gate.py`, `scripts/perf-baseline.json`)**: compares `scripts/perf.sh` output with the committed baseline for the same platform, and enforces it (`sh scripts/perf.sh | python3 scripts/perf-gate.py`). The footprint metrics (`binary_bytes`, `db_bytes`, `rss_idle_mib`, `rss_peak_1_mib`, `rss_peak_10_mib`, `rss_peak_50_mib`) fail past a fixed relative threshold on the median of the repetitions, and so do the in-process microbenches below. Wall-clock, CPU, loopback tail metrics and the server-only and worker splits of RSS (`rss_*_server_mib`, `rss_*_workers_mib`, `rss_*_workers_n`, `rss_*_worker_avg_mib`) are printed as advisory and never fail. The baseline holds one entry per platform tag, so `darwin-arm64` is the development Mac.
- **CI perf job**: the `perf` job in `.github/workflows/tests.yml` runs on a macOS runner, whose platform tag is `darwin-arm64-ci`, and is report-only: it passes `--report-only`, so it prints the comparison and never fails. A baseline from another machine cannot gate a runner. To enforce it, record one on the runner: run the Tests workflow from Actions (Run workflow), download the `perf-baseline-ci` artifact, copy its `scripts/perf-baseline.json` over the committed one (it already carries `darwin-arm64`, and adds `darwin-arm64-ci`), commit it, then delete `--report-only` from the `perf` job.
- **Dependency pin check (`scripts/pin-check.py`)**: runs in CI, where it is enforcing, and fails if `keepass` moves off `0.15.0` as a path dependency on `apps/rust/keepass`, or if `ring`, `reqwest`, `sqlite-vec` or TypeScript (`apps/site/package-lock.json`) leave `0.17.14`, `0.12.x`, `0.1.6` and `6.0.3`.
- **Microbenches (`apps/rust/server/benches/hotpath.rs`, `lookups.rs`)**: `divan` benches run with `cargo bench --bench hotpath --bench lookups` in `apps/rust/server`. `hotpath.rs` covers gate dispatch, the decision cache, the gate round trip to a stub plugin and event enqueue. `lookups.rs` covers the proxy bound check and the warm-path secret lookup. `scripts/perf.sh` runs both five times and records the median of each bench as `bench_<name>_ns`. The gate fails any in-process bench (gate dispatch cached, decision cache hit, proxy bound checks, secret lookups) that passes twice its baseline plus 200 ns. The gate round trip, the disk-backed event enqueue and the loopback p50/p99 are advisory.

## Safety

- Every effectful tool, such as bookings, email, purchases and files, is simulated, so nothing real can be reached, including from prompt-injection scenarios. Polymux runs with no host tools, only the world's, and the coding scenarios' tests run in their own sandbox.
- Each run is sandboxed. On macOS that is a Seatbelt profile (`sandbox-exec`), as Codex CLI and Claude Code use, with a throwaway home and workspace, network limited to the proxy and the world on localhost, and CPU, memory and time limits. No run sees real configuration, Keychain or app data.
- The proxy enforces spend caps per run and per suite.
- Sandbox providers are pluggable. macOS Seatbelt comes first because Polymux runs on macOS; a macOS virtual machine provider can add full isolation later, and Linux providers (bubblewrap, Apple's `container`, which runs Linux rather than macOS) arrive with Linux support.

## Keeping it honest

- **Validity gate**: before a scenario counts, a scripted perfect agent must pass every task and a do-nothing agent none (`valid.rs`). A check that only guards against harm, such as "booked nothing extra", scores only when the job itself was done. The `null` system repeats the do-nothing check live.
- **Checker agreement**: state checks are preferred over text matching. A text check tries a pattern first; when the pattern misses, a judge on its own pinned model (`-judge`, `judge.rs`) rules on whether the replies answer the check's question. It can rescue a correct answer worded unexpectedly but never fails one, and each ruling is kept in `run.json`. A hand-labelled sample of transcripts must agree with every checker at least 95% of the time.
- **Task statistics** in every summary: difficulty (pass rate), discrimination (whether a task separates systems) and noise (flips between repeats). Tasks everyone passes, nobody passes or that flip at random are fixed or dropped. Tier 1 is mostly saturated, which is why tiers 2 and 3 exist.
- **Representativeness**: a coverage table maps scenarios to real workflows, and weights are reviewed against it.
- **Generalisation**: seeded variants (a gap between public and variant scores means overfitting), a private split kept away from agents that edit prompts, held-out domains and runs on at least two models.
- **Growth**: when a category's best score passes 90%, the next difficulty tier joins in a new index version.

## Layout

| In `apps/rust/bench/` | Holds |
| --- | --- |
| `src/proxy.rs` | The metering proxy |
| `src/world.rs`, `src/fixtures.rs` | The simulated world and its MCP server, with tool sets per bot role |
| `src/persona.rs`, `src/office.rs`, `src/web.rs` | Ana's life: inbox, calendar and bank tools, and the simulated websites |
| `src/scenario.rs`, `src/scenarios.rs`, `src/solo.rs`, `src/group.rs` | The scenario framework, the simulated user, tier 1, and the solo and group suites |
| `src/valid.rs` | The validity gate |
| `src/judge.rs` | The judge for replies a pattern misses |
| `src/system.rs`, `src/opencode.rs` | The systems under test and their adapters, including the Polymux team and `null` |
| `src/run.rs`, `src/score.rs` | The runner and the index |
| `src/main.rs` | The command |
| `src/gojson.rs` | Result files written as the Go bench wrote them, so old and new results compare |
| `catalog.md` | Every planned scenario and external suite |

As scenarios grow they move into folders per category, and world data into packs per domain.

## Prior art

- [Artificial Analysis](https://artificialanalysis.ai): weighted categories, versioned indices, private tasks, speed and price reported separately.
- [Inspect](https://inspect.aisi.org.uk/tasks.html): a task is a dataset, a solver and a scorer.
- [Harbor](https://docs.litellm.ai/docs/projects/Harbor.md) and [Terminal-Bench](https://huggingface.co/datasets/harborframework/terminal-bench-2.0): one folder per task, custom agent adapters.
- [τ²-bench](https://arxiv.org/pdf/2506.07982): simulated users, domains and reliability over repeats.
- [GAIA2](https://huggingface.co/blog/gaia2): environment events, timing, noise and ambiguity.
- [π-Bench](https://www.alphaxiv.org/abs/2605.14678) and [ProAgentBench](https://arxiv.org/pdf/2602.04482): proactivity and long-horizon assistance.
- [Agentic Benchmark Checklist](https://arxiv.org/html/2507.02825v5) and [BetterBench](https://arxiv.org/html/2411.12990v1): task and outcome validity, reporting.
- [tinyBenchmarks](https://arxiv.org/html/2402.14992): item response theory for task statistics.
- [GSM-Symbolic](https://arxiv.org/html/2410.05229v1): templated variants to expose overfitting.
