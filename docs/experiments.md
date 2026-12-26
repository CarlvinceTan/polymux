# Experiments

Experimental work lives on `experimental/*` branches so `dev` and `main` stay free of it. The commit guard only allows commits on `dev` or a detached HEAD, so work on a branch in a detached worktree and move the branch to your commit with `git branch -f experimental/<name> HEAD`. Nothing here ships until it is deliberately merged.

| Branch | About |
| --- | --- |
| `experimental/dreaming` | Ambient ingestion through an attention filter, short-lived impressions, and dreaming that turns goals and references into ideas, replayed over past repository days. See [Proactivity](proactivity.md). |
| `experimental/rust` | Earlier Rust port experiment; the Rust server is now the default on `dev` and `main`. |
| `experimental/windows` | Experimental Windows port of the Rust server. See [Windows](#windows). |

Add a row when you start a new experimental branch, and remove it when the branch is merged or deleted.

## Windows

Windows support is experimental. Targets are Windows 10 22H2 and Windows 11, x64 first, then ARM64; builds are unsigned.

- Tested only in CI ([`windows.yml`](../.github/workflows/windows.yml)): the `settings`, `providers`, `store`, `vault`, `polymux-server`, plugin kit and `permissions` tests, plus the runtime worker built inside Octet at its pin with `octet.patch`, on `windows-latest` (Windows Server 2025, x64), `windows-2022` (Windows Server 2022, x64) and `windows-11-arm` (Windows 11, ARM64). Tests that need Unix modes, symlinks or signals are Unix-only. The same workflow runs these tests on `macos-latest` and `ubuntu-latest` to check that the port leaves those platforms unchanged.
- Nothing has been run on a real Windows 10 or 11 PC. GitHub has no Windows 10 image, so Windows 10 is unverified; Server 2022 is the closest older build.
- `serve` builds on Windows. The platform calls are in [`sys`](../apps/rust/server/src/sys/mod.rs): handle-relative opens use `NtCreateFile` against the pinned folder and refuse any reparse point (symlink, junction or mount point) where Unix uses `O_NOFOLLOW`, and child process trees run in job objects that end them when closed.
- Data lives in `%LOCALAPPDATA%\Polymux`; home is `%USERPROFILE%`. Private files and folders rely on the user profile's default permissions; Unix modes are not applied. Folders are not flushed after renames, since Windows cannot flush a folder.
- Ctrl+C and closing the console stop the server. Stopping a child process ends it at once, except plugins and the `host run` server, which watch a named stop event instead of SIGTERM.
- The runtime worker is `polymux-runtime.exe` beside the server. Its prompt writer lock checks for no reparse point, one link and this user's ownership, and reports the volume serial and file index as the identity the server compares.
- The bash tool needs `bash` on `PATH` (Git for Windows provides one).
- Provider keys and the vault password live in Windows Credential Manager ([`wincred`](../apps/rust/wincred/src/lib.rs)) as generic credentials for this user on this machine, named like the macOS Keychain items. A secret over Credential Manager's 2,560-byte limit is sealed with DPAPI for the current user in a spill file next to the keys, and the credential holds the seal's entropy. `POLYMUX_KEYCHAIN_BACKEND=file` is an explicit experimental opt-in to plain files guarded only by profile permissions, and logs a warning. Moving a profile away from Windows carries these credentials like Keychain items.
- `export` and `import` refuse symlinks on Windows rather than copying their targets, and write no owner or group. Archives received from another server during a move refuse symlinks too.
- The SSH key agent serves each bot on a named pipe `\\.\pipe\polymux-ssh-<user>-<random>-<n>`, whose DACL admits only this user, whose first instance must be new and which refuses remote clients; commands get its path as `SSH_AUTH_SOCK`. Forwarding to a host agent named by `SSH_AUTH_SOCK` has no timeout on Windows.
- `polymux host install|remove|status` registers a Task Scheduler task for this user at logon ([`host_windows.rs`](../apps/rust/server/src/host_windows.rs)), with the user's own token so Credential Manager works. Task Scheduler can't pass environment variables, restarts only when an action fails to launch, and ends tasks by terminating them, so the task runs `polymux host run SETTINGS`: it reads the POLYMUX_* settings saved at install, leaves its console, and keeps `serve` running in a job object, starting it again 10 seconds after an exit. `remove` sets a named stop event that both watch, and ends the task only if they haven't stopped within 40 seconds. Settings live in `%LOCALAPPDATA%\Polymux\host`, output in `%LOCALAPPDATA%\Polymux\logs\host.log`. `host update`, `forget` and `delete` are not available on Windows yet.
- Plugins: the kit's `which` tries each `PATHEXT` extension. A Windows package's service is `SERVICE.exe`, which the server adds when a manifest's service has no extension. The server gives each plugin a named stop event in `POLYMUX_STOP_EVENT` and sets it to stop the plugin, so kit plugins clean up (opentunnel withdraws its route) before the job is ended after 10 seconds. `package.sh` and [`plugin-release.yml`](../.github/workflows/plugin-release.yml) build `windows-amd64` and `windows-arm64` packages of the tailscale and opentunnel plugins only. The tailscale plugin falls back to `%ProgramFiles%\Tailscale\tailscale.exe`. opentunnel ships no Windows build, so its plugin looks where `cargo install` (`%USERPROFILE%\.cargo\bin`) and `npm install -g` (`%APPDATA%\npm`) put it. CI packages tailscale on every runner without publishing; no Windows package has been released.
- The tunnel finds `dumbpipe.exe` through `POLYMUX_DUMBPIPE` or `PATH` (with `PATHEXT`), else downloads the pinned `windows-x86_64` zip and checks its SHA-256. dumbpipe has no Windows ARM64 build, so ARM64 uses the x64 one under Windows 11's emulation. Codemode runs QuickJS under wasmtime; a golden test checks that a script exercising math, number formatting, JSON, Unicode and dates prints the same on every runner.
- Not available yet, and failing closed: moving a profile onto a Windows server (there is no atomic folder swap).

## Rust

The existing Polymux build is the reference. A replacement must preserve
public APIs, saved state, and user-visible behavior on the same platforms
before it can take over. Port behavior first; compare performance separately.

The Go server, packages and evals this log compares against now live on the
`golang` branch. Run the Go commands and tests named below from a temporary
worktree of it ([Go reference](development.md#go-reference)).

Chat has no Stop button. The public `POST /threads/{id}/stop` endpoint is
live on the experimental server for direct and group conversations and for
running tools (`TestRustServeStopLive`). Rust matches Go's cancellation and queue
behavior without losing conversation history.

| Slice | Required comparison |
| --- | --- |
| Runtime and providers | Scripted provider requests, stream and usage, durable tools, crash recovery, steering, fallback and compaction. |
| Server, CLI and shared libraries | Real routes, including events, speech and maintenance; persisted SQLite, settings, keys and attachments; move, merge and rollback over populated data. The settings port passes a 79-case Go golden over stored bytes, snapshots and rejections. |
| Plugins | Same packaged executable protocol, authorization, stored formats and install/restart/uninstall behavior. The Canvas port passes its Go/Rust differential suite apart from encoder-specific thumbnail bytes. |
| macOS and iOS clients | Same screens, interactions, offline state and native integrations. Keep platform APIs behind narrow adapters while porting shared behavior. |
| Site and distribution | Same pages, installer and update endpoints, signed artifacts and existing upgrade paths. |

Before switching the default, run the signed candidate as the app's own
server and as a standalone install. Verify fresh setup, configured-provider
chat and crash recovery on populated Go data, then exercise drain, activation
and rollback after Rust has written new state. An external Debug client
against a fixture does not qualify any of those [activation gates](development.md#activation).

### Canvas plugin

[`apps/rust/canvas`](../apps/rust/canvas/) is the native Rust Canvas service.
It keeps the Go plugin's routes, authorization, HTTP framing, error text,
`reports.json` format and per-chat board files. `plugins/scripts/package.sh
canvas` builds and packages it; it is not installed in a running installation.

```sh
cd apps/rust/canvas
cargo test --release --locked
```

Fourteen unit tests cover Go-compatible JSON decoding, HTML escaping and
number formatting, report validation and expiry, board revision conflicts and
atomic writes, graph scoping, scans and thumbnail limits. A separate scratch
differential run compared the Go and Rust services on disposable data and
matched status, headers, bodies and stored files; only JPEG encoder bytes differ
for thumbnails, though type, status, cache header and 400×225 dimensions match.
The differential runner was not kept in this commit, so that run is not
reproducible from the branch alone. Install, uninstall and the installed app
are unverified.

### Computer Use, Context, OpenTunnel and Tailscale plugins

[`apps/rust/plugins`](../apps/rust/plugins/) is a Cargo workspace with the four
plugins and their shared `polymux-plugin-kit` crate. Each keeps the Go
plugin's routes, JSON shapes, status codes, error text, environment contract,
shell-outs and files written. `computer-use` is what the Mac app ships in
`Contents/Helpers` (`scripts/lib/server-app.sh` builds it with cargo).

```sh
scripts/test.sh plugins
```

Unit tests port every Go case, and each crate has an HTTP test that starts the
binary with the plugin environment. `computer-use` tests run against a fake
`cua-driver` (the `fake_cua` example), never the real desktop. A differential
runner, [`differential.py`](../apps/rust/plugins/differential.py), starts the
Go and Rust builds with the same environment and fake programs and diffs
their answers; it needs the Go binaries built from the `golang` branch. The Go
mux's redirect of unclean paths, percent-decoded routes and `Allow` headers are
matched. Known differences: a raw `"` in a request target is refused with 400
(hyper's parser), and a window title's unassigned Unicode code points may print
differently (`unicode.IsPrint` is approximated). `computer-use/verify.py` needs a
Mac with CuaDriver.app and has not been run against the Rust binary.

### Search core

[`apps/rust/search`](../apps/rust/search/) ports the storage-independent
reciprocal-rank fusion: lexical-only search, optional semantic ranking,
snippet retention, the 40-hit cap, ID tie-break and the escaped FTS5 query
builder. Its four tests mirror the Go cases for hybrid fusion, degradation,
failure and query escaping. The serve search routes rank through it and the
history tool uses its query builder.

### Search providers

The Rust server's `embed` module ports the parts of `packages/search` that
talk to the outside world: the OpenAI-compatible embedding client, the
llama-server it can spawn and supervise, and the media-text extractor. They
stay off unless `POLYMUX_EMBED_URL`, `POLYMUX_LLAMA` (with
`POLYMUX_EMBED_MODEL` and `POLYMUX_EMBED_MMPROJ`) or `POLYMUX_EXTRACTOR` is
set, so a server with no provider keeps the lexical-only behaviour the search
eval already pinned.

The indexer now runs Go's whole semantic pass: `PrepareSemantic`, the forced
model identification at startup, the per-minute retry of failed rows, a
per-batch reindex of other-model vectors, message vectors in `media_vectors`
and chat/bot vectors in `search_entities`. `GET /search` and
`GET /threads/{id}/search` fetch one query embedding before taking the store
lock and fuse it into the same reciprocal-rank result Go builds, including the
entity ranks Go filters against live entity text. The request body, the
task prefixes, the 768 dimensions, the `model@dims` key and Go's deadlines (two
minutes per request, three per extraction, ninety seconds for a spawned
llama-server to become healthy) follow `packages/search`.

`TestRustServeHybridSearch` starts both servers against one loopback
`/v1/embeddings` stub and one extractor script. It compares fourteen search
steps with their `X-Polymux-Search` mode, the index tables (including stored
vector bytes), and the exact embedding requests each server sent, so a
prefix, model, dimension or document-text drift shows up. The stub ranks one
message as reachable only by its vector, which fails outright if Rust answers
lexical-only. `TestRustServeSearch` still covers the providerless path.

Media embedding and semantic `recall_history` are now ported. With
`POLYMUX_EMBED_MMPROJ` set beside `POLYMUX_LLAMA`, the embedder sends images
(`image_url`), audio (`input_audio`) and video as typed content parts, falls
back to the text-only form when the server rejects them, and first runs Go's
`CheckMedia` probe (a red and a blue PNG that must not embed alike) before it
enables any of that. `src/video.rs` samples a clip with `ffprobe`/`ffmpeg` the
way `video.go` does: one frame per four seconds up to eight at 448 pixels
wide, and the first minute of sound as 16 kHz mono WAV. A non-`/embeddings`
URL now carries the real attachment list. `recall_history` offers `semantic`
only while a local llama-server runs (never for a remote URL), embeds the query
before the journal is locked so the async call stays off the store mutex, and
ranks with the 250 ms budget Go gives it, falling back to keyword matches.
`TestRustServeMediaEmbedding` spawns one fake llama-server (this test binary
re-run) under both servers, in a media variant and a blind variant where the
probe must switch media off, and compares the embedding requests (frame and
audio bytes included, PNGs by pixel), the stored vectors and both
`recall_history` results. It skips only if `ffmpeg` or `ffprobe` is absent.

### Chat style

[`apps/rust/chatstyle`](../apps/rust/chatstyle/) ports `Tidy` and `Tell`: the
autocorrect quote fixes, the four assistant "tells" and their fixes, and the
rule that code fences and inline code are never rewritten. Three tests mirror
the Go cases, and `tests/parity.rs` checks 79 strings — the Go table plus nested
fences, stray backticks, case variants and lone punctuation — against the Go
package's recorded output in `tests/go-golden.json`, which matches on every one.
Nothing consumes the crate yet.

### Settings

[`apps/rust/settings`](../apps/rust/settings/) ports the settings document: the
field types and their JSON tags, defaults, the `null`-leaves-the-zero-value and
nil-list rules, `omitempty`, Go's `<`, `>` and `&` escaping, the atomic
write-and-rename save, the file's `0600` mode, the legacy plaintext voice key
that is dropped on open, and every validation rule (live voices, fallbacks,
media orders, language tag, transport name, model and reasoning levels, the
default provider lookup, and the revision bump).

Its golden test replays 83 documents and step scripts against the recorded
output of `apps/server/internal/settings`: error kind, snapshot JSON, exact
stored bytes and permissions. `apps/server/internal/settings/golden_test.go`
rewrites the golden after a settings change:

```sh
POLYMUX_SETTINGS_GOLDEN=1 go test -tags sqlite_fts5 -run TestGoGoldenForRust ./apps/server/internal/settings
cd apps/rust/settings && cargo test
```

Foreground `serve` uses the crate for settings reads and writes. Unrelated
writes preserve capability choice escapes and duplicate members.

The settings file, provider records and capability choices now load the way Go's
`json.Unmarshal` reads them ([`gojson.rs`](../apps/rust/settings/src/gojson.rs)): the file is
read as bytes, so an invalid UTF-8 byte or an unpaired surrogate escape in a string becomes
U+FFFD, a byte outside a string is a load error, and the scanner's own
rules apply (nesting to 10000 levels, no raw control characters, no BOM). Member names match
struct fields case-insensitively (including the two non-ASCII letters that fold to ASCII),
and a repeated member merges into what it already filled: structs field by field, arrays
element by element, maps key by key, and a `null` clears only a slice, map or pointer. A
`json.RawMessage` (a capability choice) keeps its bytes, so invalid UTF-8 inside one survives
a rewrite; in memory those bytes ride as private-use characters U+10FF00 to U+10FFFF, which
only the file writer turns back into bytes. The golden corpus grew from 83 to 157 cases
for this (`utf8-*`, `surrogate-*`, `dup-*`, `case-*`, `deep-*`, `number-*`, `string-*`), with
`fileB64` for files that are not UTF-8 and `b64:` golden bytes.

### Providers

[`apps/rust/providers`](../apps/rust/providers/) ports the provider catalogue,
model and connection rules, registry validation, and credential storage. The
Go recording checks 128 credential documents, 21 fresh credential encodings,
29 credential-store scripts, and the remaining provider rules. It compares raw
chunk payload bytes (including split UTF-8), reopened registry metadata, and
credential JSON and expiry projections. Only generated chunk IDs are
normalized. The recommended generation-model tail is sorted by capability
because Go's map order is unspecified.

```sh
(cd apps/server && POLYMUX_PROVIDERS_GOLDEN=1 GOWORK=off go test -count=1 -run '^TestGoGoldenForRust$' ./internal/providers)
(cd apps/rust/providers && cargo test --offline)
```

This is crate-level parity on the recorded inputs. Foreground `serve` checks
scoped speech-key availability and supports one pinned registry chat route.
The catalogue uses recorded PiG metadata. The server adds OAuth refresh for
every provider PiG refreshes, GitHub Copilot catalogue discovery and
startup provider migration (see below); the macOS Keychain adapter is covered
by fake-`security` unit tests only.
Credential decode error wording is not compared.

`TestRustServeProviderScope` compares the provider write and login routes on
two real servers, on macOS and Linux. It byte-compares create, patch, delete,
test and connection replies with stored settings, including Go's patch merge
onto stored connections, discovery headers and every pre-engine refusal.
`TestRustServeProviderLogins` drives live sign-in sessions through
`POST /providers/logins`, long-poll `GET /providers/logins/{login}?after=`,
`POST /providers/logins/{login}/answer`, and `DELETE /providers/logins/{login}`,
matching Go across single-key and multi-step API-key flows (including Bedrock,
Vertex and Cloudflare), Anthropic/OpenAI/OpenRouter PKCE callback and manual
code flows, stale/blank/invalid-choice refusals, the 4-session concurrency cap,
cancellation, and credential persistence with rollback. ChatGPT sign-in
(`a_chatgpt_sign_in_*`) and the refresh of exactly the credential it stores are
tested against loopback servers. Device-code sign-in
for `kimi-coding`, `meta`, `xai`, headless OpenAI and GitHub Copilot (domain
prompt, device code, polling, token exchange, model enabling) is ported;
`radius` is not offered by either engine.

OAuth refresh (`serve/provider/oauth.rs`) mirrors PiG's `ResolveProviderAuth`:
a credential refreshes once now plus five minutes passes its expiry (an absent
expiry never does), under one lock with a second check, a 15 second limit, and
persisted even if the requesting call is dropped. Anthropic, Codex, ChatGPT,
xAI, Meta, Kimi (three retries, 1/2/4 second backoff), Radius, OpenRouter and
Copilot are unit-tested against loopback fake servers, including the failed
refresh that keeps the old credential. `POST /providers/{id}/test` resolves a
signed-in connection this way and, for Copilot, filters the catalogue by the
account's `availableModelIds`. The Keychain legacy-item move is unit-tested
through an injectable `security` command. Startup migration
(`serve/provider/migrate.rs`) merges legacy single-account records and
repoints bots, fallbacks, the default model and media orders;
`TestRustServeProviderMigration` compares Go and Rust on the same legacy
settings and bots.
Chat with a signed-in provider (`model/route.rs`): a bot pinned to a provider
that signed in with OAuth (anthropic, openai-codex, openai, github-copilot, xai,
meta, kimi-coding, openrouter; radius has no chat route in Go either) resolves
and refreshes its sign-in at every request, as PiG does, and sends the request
PiG shapes for it: the provider's endpoint (Copilot's from the token or the
enterprise domain), the wire API each model uses (recorded from the catalogue
in `tests/oauth-models.json`), PiG's headers (Claude Code identity, the ChatGPT
account id, the Codex originator, session headers, Copilot's static headers) and
the credential. The worker takes a `shape` (wire protocol and how the credential
is presented) and derives Copilot's per-request `X-Initiator` and vision
headers from each request body. `TestRecordOAuthRequests`
(`packages/runtime`) records the request PiG sends per provider and wire API
through the real runtime registry with an in-memory store, and fails when the
golden files are stale. In the server crate,
`a_signed_in_turn_sends_the_request_pig_sends` drives the worker (set
`POLYMUX_OCTET_HOST`) against a loopback server and requires the same method,
path and header set as the recording; the refresh tests cover a near-expiry
sign-in, a failed refresh and a plain key. `TestRustServeSignedInChat` runs a
whole turn through the Rust server for a Kimi Code sign-in (refresh at the
loopback host, refreshed bearer and PiG's user agent at the provider, rotated
credential stored; a debug build honours `POLYMUX_TEST_PROVIDER_URL` for a
loopback address only). `TestRustServeProviderRefresh` signs in to Kimi Code
on both servers, refreshes through a loopback host and compares the refresh
request and the stored credential after each step. Known differences: Octet
cannot send Anthropic's `?beta=true` query (the beta features travel in the
`anthropic-beta` header); the catalogue's Anthropic fallback models and their
beta marker are not replayed; request bodies come from Octet's codecs and are
not compared with PiG's (only the Polymux chat profile has an exact-body eval);
a turn that outlives the five-minute margin keeps its token, as Go's does for one
request; API-key credentials on built-in providers are still refused.
PiG's key-only providers (`tests/key-models.json`, `tests/key-requests.json`,
recorded by `TestRecordKeyRoutes` with the instructions and conversation id in
the system message, as the harness sends them) route the same way: ant-ling,
baseten, cerebras, deepseek, fireworks, groq, huggingface, minimax, minimax-cn,
moonshotai, moonshotai-cn, nvidia, opencode, opencode-go, qwen-token-plan (and
`-cn`, `-individual`), together, vercel-ai-gateway, xiaomi (and its three
token-plan providers), zai and zai-coding-cn (`KEYED` in `model/route.rs`).
Each matches its recorded request exactly. The server lays a model's compat over
PiG's detected compat (`detected` in `model/route.rs`), and the worker writes
PiG's thinking formats, developer role, tool streaming and second output clamp
(`pig.rs`). PiG providers on wires the worker lacks (Google, Mistral, Bedrock,
Vertex, Azure, Cloudflare) stay refused. Local types (custom, Ollama, LM Studio)
use the OpenAI-compatible path at the Settings URL: HTTPS, or plain HTTP in a
foreground turn to loopback and private-network hosts only (RFC 1918,
link-local, ULA, Tailscale's 100.64.0.0/10). The worker checks every address a
name resolves to and follows no redirect, so a public host is refused. A
`model.json` endpoint still needs HTTPS or literal loopback HTTP.

The Linux runs also fixed two environment-dependent checks: IANA zone
names are case-sensitive off APFS, and Stop recovery accepts the group-writable
directories produced by umask `0002`.

### SQLite

[`apps/rust/store`](../apps/rust/store/) opens a Go-written `polymux.db`
read-only. The live fixture comparison checks schema version, group history,
cursor and limit behavior, silent-message filtering, and a lookup in the
prebuilt FTS index. It also checks that the main database file is unchanged.
This covers canonical Go-written rows after Go closes the database; it does
not cover noncanonical rows, concurrent WAL access, indexing or search APIs,
general writes, or `durable.db`.

A separate read-acknowledgement test checks stale, repeated, oversized, and
missing-thread cursors against Go and compares all thread counters on reopen.
The history probe checks browsing and lexical search through the same
membership, cursor, status and role filters as Go. It compares marked FTS
snippets and tie ordering, including access after membership revocation.
Hybrid history uses the same sqlite-vec 0.1.6 C source and stored float32
format as Go. The fixture compares fused rank and snippets, model and cursor
scope, and lexical fallback when the vector is rejected. The Rust API takes
an already computed embedding and does not reproduce Go's shared deadline
for embedding generation and the vector scan.
The Rust search query builder uses Go's Unicode letter and decimal-digit
ranges. The Go test verifies the generated table; refresh it after changes
to those categories with `POLYMUX_RUST_WORDS_WRITE=1 go test -count=1
./packages/search -run '^TestRustQueryWordRanges$'`.

Rust also applies the v2 sequence backfill, v3 groups, v4 execution state, and
inbox order to populated v1–v4 fixtures, including either inbox column alone. The
test checks the Rust stage before Go can finish the upgrade, then compares the
reopened database with a Go-only upgrade. A second Rust run is a no-op; a
failing group migration rolls back and restores foreign key enforcement.
This check uses one opener at a time.

The full schema probe compares fresh and legacy databases with Go before Go
can change the Rust result. It checks notice and push retry migration,
proactivity and section defaults, schema SQL, and reopen behavior. Corrupt
legacy notice JSON aborts the rebuild in both implementations without undoing
earlier committed stages. A separate startup-card probe compares dismissing
retired focus cards and expiring interrupted approvals against Go reopen. It
checks mixed legacy rows, event and notice bytes apart from wall-clock times,
restart stability, and the different rollback boundaries of focus cards and
approvals. This does not exercise server crash recovery or live event delivery.
The combined Rust open path runs both steps on one connection and matches
fresh Go database creation beneath missing owner-only directories.

The transcript probe writes direct and group session paths and cleanup items.
Each implementation reopens the other's writes and checks path deduplication,
foreign-key refusals, and persistent cleanup order. The paths are metadata;
this does not exercise the transcript files or the cleanup worker.

The attachment metadata probe compares SQLite row bytes and paths after save,
duplicate save, update, and rejection, then reads the rows in both directions.
The corpus includes optional fields, escaped names, legacy keys, and dimension
rounding. Publication probes also compare the event and message
bytes, sequence and indexing updates, attachment path retention, notice
deduplication and push filtering. It verifies full rollback on missing
threads, conflicting messages, and a failure after the notice is inserted.
For run-linked cards, the probe checks rejection of late streaming writes,
notice filtering for completed cards, and unchanged run rows. Updating run
state and serving attachments over HTTP are separate.

The run-read probe compares a run by ID, active-plus-latest runs per thread,
and the runs referenced by a page of messages. It checks ordered lists,
tool output on full reads, and failures for malformed rows or missing links.
The private run probe verifies voice-run storage without public events,
rollback of job writes on run failure, and submission IDs after reopening.
The inbox probe checks separate claims for normal and child jobs, legacy job
payload fallback, and stable run IDs. The resume probe compares the recovery
eligibility decision against Octet session files and PiG's `durable.db`,
including records committed in WAL with the writer still open. The reply
recovery probe compares persisted messages and events from the same crash
fixture, including a resumable reply, a failed event write, and a retry.
The task recovery probe checks that running tasks lose their deadline and
move to `needs_review`, and that started effects become `unknown`. It checks
both write-failure boundaries, retry, and unchanged job, run, and event rows.
The active-run probe compares resume and requeue, interrupted tool and run
events, marked routine failures, and waiting-peer runs with a finished reply.
It checks which writes survive a failed requeue or terminal event. Rust
releases pending steers in the terminal run's transaction. A failed release
rolls back the queued jobs and their new runs and events, while an earlier
tool event stays committed. The descendant probe checks cancelled child runs,
job closure, streaming child replies, cross-thread activity, and rollback
when the child event fails. The queued-peer probe checks cancelled and
already-terminal targets, handoffs, timeout messages, receipts, and rollback
when the receipt write fails. A waiting-peer probe compares parent
transitions, follow-up jobs, turn notices, and rollback on a failed final
delivery event. The leftover job probe compares
per-job commits, task review, requeue, interrupted replies, and unfinished
handoffs and receipts against Go. Startup peer reconciliation compares
active targets, terminal targets with saved replies, and missing targets
whose synthesized runs survive a failed receipt write. The integrated store
startup probe kills two fixture writers with committed WAL data, then
compares Go and Rust recovery, thread wakeups, event replay, and job claims.
A separate receipt failure checks that a wake can precede rollback, as in Go.
These are store-level checks. The separate HTTP restart probe below uses a
fixture dispatcher, not production actors.

The SQLite merge probe checks workspace import, FTS rows, schedule parking,
attachment path rebasing, and rollback with connection reuse. Rust preserves
Go's rejection of a source-only project's membership when its project is not
already in the destination. It does not merge application files or secrets.

```sh
cargo build --manifest-path apps/rust/store/Cargo.toml --locked --examples
POLYMUX_RUST_DB_PROBE="$PWD/apps/rust/store/target/debug/examples/read_fixture" \
  go test -count=1 -v -tags 'sqlite_fts5 verifyfixture' ./apps/server/internal/fixture -run '^TestRust(DBReadParity|ReadCursorParity|HistoryParity|HybridHistoryParity)$'
POLYMUX_RUST_DB_UPGRADE="$PWD/apps/rust/store/target/debug/examples/upgrade_fixture" \
  go test -count=1 -v -tags sqlite_fts5 ./apps/server/internal/store -run '^TestRust(LegacyUpgrade|SchemaParity|SchemaNoticeRollback|CardRepairParity|StoreOpenParity)$'
POLYMUX_RUST_DB_TRANSCRIPTS="$PWD/apps/rust/store/target/debug/examples/transcript_fixture" \
  go test -count=1 -v -tags sqlite_fts5 ./apps/server/internal/store -run '^TestRustTranscriptParity$'
POLYMUX_RUST_DB_ATTACHMENTS="$PWD/apps/rust/store/target/debug/examples/attachment_fixture" \
  go test -count=1 -v -tags sqlite_fts5 ./apps/server/internal/store -run '^TestRustAttachmentParity$'
POLYMUX_RUST_DB_PUBLICATION="$PWD/apps/rust/store/target/debug/examples/publication_fixture" \
  go test -count=1 -v -tags sqlite_fts5 ./apps/server/internal/store -run '^TestRust(RunLinked)?PublicationParity$'
POLYMUX_RUST_DB_RUN_READS="$PWD/apps/rust/store/target/debug/examples/run_reads_fixture" \
  go test -count=1 -v -tags sqlite_fts5 ./apps/server/internal/store -run '^TestRustRunReadParity$'
POLYMUX_RUST_DB_PRIVATE_RUN="$PWD/apps/rust/store/target/debug/examples/private_run_fixture" \
  go test -count=1 -v -tags sqlite_fts5 ./apps/server/internal/store -run '^TestRustPrivateRunParity$'
POLYMUX_RUST_DB_INBOX="$PWD/apps/rust/store/target/debug/examples/inbox_fixture" \
  go test -count=1 -v -tags sqlite_fts5 ./apps/server/internal/store -run '^TestRustInboxParity$'
POLYMUX_RUST_DB_RESUME="$PWD/apps/rust/store/target/debug/examples/resume_fixture" \
  go test -count=1 -v -tags sqlite_fts5 ./apps/server/internal/store -run '^TestRust(ResumeReadiness|ReplyRecovery|TaskRecovery|ActiveRunRecovery|SteerRecovery|DescendantRecovery|QueuedPeerRecovery|JobRecovery)Parity$'
POLYMUX_RUST_DB_RESUME="$PWD/apps/rust/store/target/debug/examples/resume_fixture" \
  go test -count=1 -v -tags sqlite_fts5 ./apps/server/internal/store -run '^TestRustWaitingPeerParity$'
POLYMUX_RUST_DB_RESUME="$PWD/apps/rust/store/target/debug/examples/resume_fixture" \
  go test -count=1 -v -tags sqlite_fts5 ./apps/server/internal/store -run '^TestRustPeerReconciliationParity$'
POLYMUX_RUST_DB_RESUME="$PWD/apps/rust/store/target/debug/examples/resume_fixture" \
  go test -count=1 -v -tags sqlite_fts5 ./apps/server/internal/store -run '^TestRustStartupCrashRestartParity$'
POLYMUX_RUST_DB_MERGE="$PWD/apps/rust/store/target/debug/examples/merge_fixture" \
  go test -count=1 -v -tags sqlite_fts5 ./apps/server/internal/store -run '^TestRustMergeParity$'
```

### Vault

[`apps/rust/vault`](../apps/rust/vault/) opens, creates and edits the same
KeePass file as `packages/vault`: item mapping, revisions, history, deletion
records, TOTP, origins, recovery-code reservation and device release. The
fixture server serves `GET /vault`, `/vault/items` (list, read, save, delete),
`/vault/browser`, `GET /vault/sync`, `POST /vault/items/{id}/fill` with its
limits, `POST /vault/import` (CSV, JSON, Bitwarden, KDBX), both private card
routes, and `{{vault:id:field}}` in MCP headers.

`TestRustServeVault` compares those routes, then has each side read what the
other wrote. Go runs in process, and `POLYMUX_VAULT_TEST_KEYS` points Rust at a
password folder, so neither touches the login Keychain. The Keychain adapter
(`MacKeys`) has its own macOS test, `keychain_round_trips_the_password_per_vault_folder`,
which makes a throwaway keychain file, saves, loads, replaces and isolates two
folders through `/usr/bin/security`, and deletes it; `MacKeys.keychain` is the only
hook and stays `None` in the server. The test found that the account name did not
resolve `..` the way `filepath.Abs` does; both languages now pin the same digest.

```sh
POLYMUX_RUST_SERVER=… POLYMUX_OCTET_HOST=… \
  go test -count=1 -tags sqlite_fts5 ./apps/server/evals -run '^TestRustServeVault$'
```

Imports fingerprint entries as Go does, so either server skips what the other
imported. Identity and mapped extras are written to notes in a fixed order
where Go's map order varies. Explicit CSV column mappings belong to the unported
agent tool.

`PUT /vault/sync` and sync itself are ported
([`store/sync.rs`](../apps/rust/vault/src/store/sync.rs) and
[`store/merge.rs`](../apps/rust/vault/src/store/merge.rs)): the embedded copy merges the
synced file and its iCloud, Syncthing, Dropbox and Drive conflict copies (newer edit wins,
the loser joins history, deletes beat older edits), pushes back, reports `synced`,
`pending`, `unavailable` or `locked`, and re-keys to the shared password. The crate's
`tests/sync.rs` ports Go's `TestSyncFolder` and `TestSyncUnwritable`.
`TestRustServeVaultSync` compares the routes' replies step by step and then has a Go
server and a Rust server share one folder, each joining the other's file and seeing its
entries, edits, stale-edit refusals and deletes. Merging a moved server's vault in a host
merge uses the same code. Attachments inside history versions are not carried across a merge
(Polymux items have none).

Not ported: the vault agent tools, outbound requests and Chromium fill and passkeys. Unlike
Go, a Rust save writes KDBX 4.1 (Go writes 4.0 and reads both), does not preserve field order, and may
drop XML the `keepass` crate does not model.

### HTTP restart fixture

`apps/rust/server` is an opt-in loopback server for disposable databases.
It opens and recovers the store, claims the first recovered job, and serves
`/threads/{id}/events` and `/threads/{id}/stream`. The injected dispatcher
publishes a test event when the test releases it. The differential launches
both sides from copies of the same killed SQLite database and WAL and
compares Go's handlers against Rust over HTTP: multi-page SSE replay, a
caught-up live wake, and reconnect with `Last-Event-ID`.

The Octet mode also runs one recovered direct text job through the pinned
worker. On macOS, the differential kills the Go fixture after a tool result,
copies its database, WAL, and transcript, and compares Go and Rust over
HTTP/SSE through job completion. It checks the provider transcript and tool
declarations and that the saved tool effect is not repeated.
Failure fixtures cover EOF before the worker handshake and a provider that
streams past a shortened actor silence limit, then stalls. Both servers must
wait for a full quiet interval after the last delta. The test compares
terminal SSE events, the stored partial reply, provider disconnection,
idle presence, and submission records. Go's default silence limit is unchanged.

The fresh-turn differential starts both servers from the same pre-admitted
first direct message. It compares the provider request and HTTP/SSE, then
checks the new Octet transcript, reply, run, job, and submission. The fixture
copies Go's system prompt and tool declarations; Rust builds the text input.
The second-turn differential restarts both servers on their own saved
sessions, admits a distinct queued message before startup, and compares the
provider history and appended transcript alongside HTTP/SSE and job state.
The `--octet-http` mode also accepts plain text on `POST /threads/{id}/messages`.
The HTTP differential sends two turns without restarting and compares admission,
retry and conflict responses, provider history, SSE, and persisted state. A
second POST while the provider is blocked is parked as a steer. When the
first run finishes, the pending message normally gets its own queued run.
The opt-in steering fixture instead delivers up to eight pending text messages
after a single successful tool. Its batch differential also runs the Go
server with its production PiG runtime, inserting one steer before and one
after the tool completes. Both steers reach request two in order on the
original run. The comparison normalizes clocks, host tool IDs and tool
excerpts in SSE; it compares provider history order, not full request bytes.
This does not cover multi-tool steps, arrivals after the batch snapshot,
or a crash between the transcript and inbox commits.
The tool differential opts in to one `side_effect` call with empty arguments.
Its only action is to create a fixed marker in the disposable fixture directory.
It compares the tool chip and history, both provider requests, streamed reply,
and saved transcript result.
The unsaved-result crash differential withholds `tool_result` at the worker
pipe after the host has written the marker and committed `tool.done`. After
SIGKILL and restart, Octet records an indeterminate result, asks the provider
once without re-running the tool, and both hosts finish the resumed job.
The separate effect-ledger differential enables Go's reservation hook for
that same fixed tool. A normal return records `returned`. A SIGKILL after
the marker write but before the tool returns leaves a `started` receipt;
restart marks it `unknown` and interrupts the run without replaying it.
This does not establish production tool authorization or exactly-once behavior.

The opt-in `react_to_message` differential drives one real Go server tool
through the Octet adapter and compares the Rust port. It covers a direct
turn with a text follow-up, including a rejected cross-thread target.
After a kill between the committed reaction and the worker saving its
result, both preserve the reaction and resume with an indeterminate
result. Reactions are reversible database writes and do not use the
external-effect ledger. General dispatch, plugin approvals and silent
reaction-only turns are outside this slice.

The opt-in `generate_image` differential uses one OpenAI-style PNG endpoint
and an approval gate, both on a disposable loopback service. Go's real
tool and Rust's fixture port compare the approval card, external-effect
receipt, media intent and attached PNG. A denied call contacts no image
provider. Killing the server after the service records the submission but
before it responds leaves the media job uncertain and the receipt unknown;
neither implementation submits again on restart. This excludes production
provider settings, credentials, thumbnail creation, downloads and plugin
lifecycle on Rust.

`--octet-http-auth` requires the fixture's Go-created `devices/pairing.db`.
The auth differential compares bearer checks on direct message admission,
SSE, and event replay. It also revokes a device through a second store and
checks that its open SSE stream closes. The fixture still binds loopback;
TLS, enrollment, peer routes, and device reports are outside this mode.

`--octet-https-auth` adds loopback TLS 1.3 and `POST /network/pair`.
On Unix, Rust provisions an empty pairing database with a loopback issuer
or issues leaves from an existing Go issuer. It refuses to replace a
missing issuer in an initialized database. The TLS differentials cover
invitation retries, expiry, rate limits, a direct chat with 11 matching SSE
events, and reuse of an issuer pin and enrolled credential after restart
and between Go and Rust. Go reopens the Rust-created database without
migrating it. Legacy `/redeem` is not covered.

This does not verify general tool dispatch,
arbitrary saved event payloads, slow clients, or shutdown behavior. Do not
use it with live data or as a replacement for the Go server.

```sh
cargo build --manifest-path apps/rust/server/Cargo.toml --locked
POLYMUX_RUST_SERVER="$PWD/apps/rust/server/target/debug/polymux-server-fixture" \
  go test -count=1 -v -tags sqlite_fts5 ./apps/server/internal/server -run '^TestRustStartupHTTPParity$'
POLYMUX_OCTET_HOST="$(sh apps/rust/runtime/build.sh /tmp/polymux-octet-build)" \
POLYMUX_RUST_SERVER="$PWD/apps/rust/server/target/debug/polymux-server-fixture" \
  go test -count=1 -v -tags sqlite_fts5 ./apps/server/evals -run '^TestRustServerOctet(TLS|TLSFreshIssuer|Auth|Tool|Reaction|ReactionRecovery|Image|Steer|SteerBatch|EffectLedger|UnsavedToolResult|HTTP|Overlap|Fresh|Second|Restart|Failures)$'
```

On macOS, the headless `PolymuxKit` probe uses the real pairing, outbox and
chat-cache code against both TLS servers. It waits for a live reply,
restarts the server, catches up a turn missed while disconnected, then
sends another message live. It also checks `GET /threads/{id}/tool-runs`
and its `before` cursor. This does not cover app UI, read acknowledgements,
tunnels or device trust setup outside the probe's private URLSession.

With `POLYMUX_RUST_SERVER` and `POLYMUX_OCTET_HOST` set as above:

```sh
scratch="$(mktemp -d)"
swift build --product polymux-wire-probe --scratch-path "$scratch"
POLYMUX_SWIFT_PROBE="$scratch/debug/polymux-wire-probe" \
  go test -count=1 -v -tags sqlite_fts5 ./apps/server/evals -run '^TestRustServerOctetSwift$'
```

The packaged macOS app probe launches disposable Debug `.app` copies via
`scripts/run.sh --against`, with private credentials and caches. On equivalent
Go-initialized stores, the app gets matching agent, chat and sidebar
snapshots. It caches four chats and a custom placement at sidebar cursor
`42`, replays a saved chat message and advances the server's read cursor
from `0` to `1`. The read route comparison also checks invalid requests,
clamping and repeated acknowledgements. This does not cover fresh server
provisioning, live sidebar updates or rendering.

The packaged send probe triggers one plain-text send from the Debug chat
pane; it does not type in the composer. Both backends accept the send, call
the scripted provider once, and persist a completed run and reply. The
client caches both messages and drains its outbox. The probe exercises a
chat with a saved reply but no engine transcript and a second bot on the
roster. The app sends an authenticated `PUT /client` on both backends.
The probe compares the ordered provider user parts, including the paired
device label, platform, timezone, UTC offset and capabilities. It checks
local time against the reported zone before normalizing clock values.
Client tool relay, device renaming, session migration and multi-bot
execution are outside this probe.

```sh
scratch="$(mktemp -d)"
scripts/check.sh macos "$scratch/Polymux.app"
POLYMUX_OCTET_HOST="$(sh apps/rust/runtime/build.sh "$scratch/octet")" \
POLYMUX_RUST_SERVER="$PWD/apps/rust/server/target/debug/polymux-server-fixture" \
POLYMUX_PACKAGED_APP="$scratch/Polymux.app" \
  go test -count=1 -v -tags sqlite_fts5 ./apps/server/evals -run '^TestRustServerOctetPackaged(App|Send)$'
```

### Foreground serve

On Unix, the Rust binary also accepts `serve --bootstrap-only` without any
fixture arguments. This is an opt-in loopback startup slice: it takes the
same data lock as Go, opens the chat and pairing stores, and serves owner
proof, authenticated health and supported reads. It retains a valid owner
token and replaces a revoked one. SIGTERM stops accepting connections
and gives them a five-second HTTP drain window. Idle SSE closes when
shutdown starts; synchronous SQLite waits under contention can still
extend process exit beyond that window.

Use an explicit disposable data directory and disable Bonjour and tunnels.
`--bootstrap-only` still serves reads without job admission. To admit plain
direct text for one pre-registered agent, use `--octet-worker PATH --octet-agent ID`
instead. Configure a literal loopback HTTP provider with
`POLYMUX_MODEL_URL`, `POLYMUX_MODEL`, and `POLYMUX_MODEL_KEY`, or configure an
HTTPS provider in `model.json`. Overlapping sends queue rather than steer.
Health identifies the running engine as `Octet`.

The real-binary test compares persisted replies and recovery after a whole-runtime
kill during a tool-free provider request. The same run and reply settle as
failed on attempt two without another provider call, the duplicate send returns
200, and a new send completes. This does not establish recovery after a tool
call or after a provider result has committed. `TestRustServeWorkerDiesWithHost`
kills only the server PID during a held provider request and checks that the
worker exits and closes the connection before restart, then completes a new turn.
Build the worker from this checkout: in foreground `serve` it stops when the
host pipe closes. For the first Octet transcript, it waits for the host to
commit the session pointer before calling the provider.
`TestRustServeFirstTranscript`
kills the runtime after saving the pending pointer but before creating the file,
then checks restart, a fresh reply, and refusal to replace a missing committed
transcript. `TestOctetSessionCommitEOF` checks that the worker exits without a
provider call if the host closes stdin before committing.
Startup refuses pending move state and database symlinks. `--bootstrap-only`
also refuses a maintenance marker.

On macOS, `TestRustServeLaunchd` runs both binaries under the Go app's
LaunchAgent template with disposable data, loopback listeners, and test-only
arguments. It checks authenticated readiness and local proof, SIGTERM with
open SSE, a zero exit status, KeepAlive restart, and bootout with open SSE.
`TestRustServeLaunchdActivation` uses Go's `drain` CLI to seal a queued text
turn before replacing the disposable Go job with opt-in Rust. Rust verifies
there is no unfinished execution, preserves the seal, and does not claim the
queue or accept writes until the owner activates it with the matching update
ID (`drain --cancel`). The handoff requires Go to acknowledge the seal first:
the marker is also present during draining. Rust does not automatically
expire inherited seals.
`TestRustServeLaunchdRollback` runs the rollback function used by
`scripts/deploy.sh` against disposable paths and one launchd label and plist.
An owner-only `POST /maintenance` with the matching ID and `action: "confirm"`
only observes the seal. A stale ID or an unreachable live candidate prevents
replacement. The script restores and verifies Go before reopening admission;
the queued turn completes once. The confirmation is point-in-time, not a
lock against a concurrent owner activation.

Deploy the updated wrapper before relying on it for a Rust candidate: a
rollback runs the wrapper that was already installed. Go's legacy full
drain is rejected on Rust because its failure cleanup can reopen admission.
The deployer defers replacement if it cannot save and verify a fresh copy of
the installed executable; it never falls back to a stale copy from an earlier
deploy.
The deploy test stages its candidate without the production installer.
`TestRustServeAppHost` instead launches a disposable Debug app with Rust
as its bundled helper. The app runs `host install`; launchd executes the
embedded Rust binary directly. The test checks sealed authenticated
readiness, the app's cached chat, owner activation, and a completed API
chat turn. The Rust host commands keep a test-only fixture mode behind
`POLYMUX_RUST_HOST_FIXTURE=1`; without it they run the production launchd
commands from Go's `internal/host` and `cmd/polymux/host.go`. Release app
installation and production provider parity remain unverified.

`TestRustServeAppUpdate` starts with embedded Go, swaps in build-stamped
Rust at the same helper path, and relaunches the same disposable Debug app.
The updater checks the loaded job and binds the owner proof and maintenance
requests to one accepted socket owned by the launchd PID. It drains Go and
keeps the marker until a different PID and instance report the expected
Octet build and confirm the same seal. The app test checks the retained
owner, PiG conversation continuation, and stable PID on same-build relaunch.
`TestRustHostUpdateLeavesFailedCandidateSealed` covers unbundled refusal
and a candidate that cannot start after the seal. `TestRustHostUpdateResumesSealedIncumbent`
kills the coordinator before `bootout`, then resumes against the same
sealed PID using the synced intent. It also kills the coordinator after
confirmed unload and after the plist rename, before its sync. A retry at
either offline checkpoint verifies the seal, owner, and exact plist
before starting Rust. Changed plists and uncertain in-flight launchd
commands are refused. After Rust confirms the seal, the synced journal
also permits an activation retry on the same PID and instance, or
retirement if that instance is already running with no marker. Ready
admission with a missing marker remains indeterminate; the updater
does not repair it. The bound Rust launch unit also requires that
update's durable activation receipt before starting without a marker.
An unlink/sync fault leaves no receipt, so a new launchd PID cannot
open admission. A committed receipt permits a normal Rust restart but
does not let the updater retire a different instance's journal. A
retry never opens a new drain after Go cancels.
These are fixture-only tests: no release app, real profile, app move, or
automatic rollback.

`TestRustReleaseUpgradeGate` verifies the macOS arm64 CLI release archive
layout with ad-hoc-signed binaries and disposable launchd jobs. The Rust
candidate's `drain` CLI seals the running Go server over loopback HTTP.
The shared installer helpers verify the new build and seal, then the same
Rust CLI activates it. A separate run rolls back the still-sealed candidate
through the production rollback helper, restoring the original signed Go
bytes, history and owner. A packaged Go candidate provides both controls.
Both binaries run directly from the installed path; Rust uses its
own fixture plist. Set `POLYMUX_TEST_SIGN_IDENTITY` to the exact name or
certificate SHA-1 of a local Developer ID Application identity to test
that signature in `TestRustReleaseUpgradeGate` and `TestRustServeAppUpdate`.
Without it, both use ad-hoc signing. The Developer ID rehearsal continued a
populated Go conversation through the app-owned and standalone Rust helpers,
and restored the original signed Go CLI from a still-sealed Rust candidate.
Neither test runs the full installer or verifies notarization or a production
`host update`.

With `serve --import-pig`, Rust stages one settled, linear PiG
OpenAI-compatible direct conversation from `durable.db`, opened
read-only under the server lock.
Octet reopens and checks the native transcript before Rust reports readiness.
Rust leaves the Go pointer unchanged while sealed and swaps it before
claiming work after activation. The packaged migration and preactivation
rollback probes check the next provider request for both prior roles and
text, once and in order. A turn can contain successive batches of up to 16
function calls each, with successful single-text results and a final answer.
PiG replays each batch's results in call order even when they were stored
in another order. Packaged probes compare Go's next provider request with
Rust's for one call, one two-call batch, and two successive two-call batches.
Call IDs and names, raw argument strings, and exact result text match in order,
with no additional tool starts recorded. The comparison excludes
host-generated prompt text.

`TestRustServeImportStoppedPiG` covers a
settled Go Stop both at cutover and before a later completed turn. Rust
keeps the stopped user prompt separate and omits the aborted assistant
partial. This accepts only matched, tool-free text stops with a persisted
partial; it does not add live Rust Stop or handback of stopped histories.

`RustContinuePiGImage` uploads a PNG to Go and checks the next provider
request in both packages for the same original image bytes, `image/png`,
and ordered user text, image, attachment label, assistant reply and follow-up.

Image import accepts one inline static PNG up to 128 KiB and 4000 pixels on
each axis within the existing 256 KiB history budget. The Rust model profile
must set `imageInput: true` for the configured URL and model; switching
either via an environment override disables that flag. A migrated image
session refuses to replay on a route without it when the server and worker
are built from the same revision. New image sends in Rust, other attachment
formats, failed or incomplete tools, and branched or compacted histories
are outside this slice. Historical PiG system entries do not override the
Rust system prompt. Rolling back after activation is not supported.

`TestRustPiGPublicationRestart` SIGKILLs an unsealed importer after its
worker verifies the first transcript but before pointer publication, then
again after publication. The first crash preserves the PiG pointer; the
second preserves the exact Octet pointer and its file. The next provider
request still contains the original context. The importer syncs `data/`
before staging and syncs the transcript and `octet/` before publication.
The test covers process crashes, not storage power loss.

`TestRustReleaseDrain` replaces a packaged Rust incumbent with a different
packaged Rust build on the same disposable job. Draining pauses new claims
while accepting queued messages. The seal waits for both the in-flight turn
and an outstanding HTTP write, and the queued job stays untouched on both
processes until explicit activation. It then uses the incumbent's Octet
transcript and finishes on attempt one. An inherited marker with unfinished
execution still blocks startup; forced termination during a drain is not a
supported cutover.

On a failed Rust CLI drain, automatic cleanup stays on the original
connection. The installer also skips cleanup after an unsuccessful drain
or when its PID check detects a replacement. Explicit activation by update
ID still works after a verified restart.

Opt-in Octet `serve --device-listen 127.0.0.1:PORT` separates the local HTTP API,
the pinned TLS 1.3 `/redeem` listener, and the loopback HTTP tunnel origin
(`--public-listen`). The tunnel origin never serves local proof.
`TestRustServeListeners` exercises these listeners on the real Go and Rust
binaries with Go-issued disposable tickets. Both handoff directions reuse the
issuer pin and paired credentials. The test also checks shutdown with open
public SSE and an unfinished device TLS handshake. LAN binds, Bonjour, and
live tunnels are outside this slice.

`TestRustServeMessagePages` compares authenticated message history on real Go
and Rust binaries reading the same disposable store. It covers newest-first
selection with chronological output, exclusive `before` cursors, hidden
silent replies, legacy payload defaults, empty pages, errors, and `HEAD`.

`TestRustServeAttachments` compares authenticated downloads and thumbnails
from a Go-populated store, including `GET`, `HEAD`, single ranges, and selected
conditional requests. It restarts Rust, then reopens Go and verifies both an
existing download and a new Go upload. Rust only serves regular files named
for their attachment IDs inside the attachment directory; it refuses symlinked
and out-of-directory paths. Comma-separated ranges fall back to the full
file, and conditional headers are not fully Go-equivalent.

`TestRustServeUpload` compares authenticated file and audio uploads with
Go and reopens the same bytes and metadata on both engines. The upload
validates the form before publishing the completed file, then inserts the
attachment row. A crash before the insert can leave unreferenced bytes.
Image and video thumbnails, quoted-printable files, attachment message
sends, and cross-origin WebView preflight remain unported.

`TestRustServeSettings` compares authenticated `GET` and `HEAD` in bootstrap
and Octet mode, including persisted preferences and paired/peer access.
Startup opens `settings.json` with Go's defaults and legacy plaintext
cleanup. Reads check only credentials scoped to that profile; they never
move unscoped Keychain items. `TestRustServeSettingsPatch` compares native
PATCH responses, persisted settings, failed-save rollback and cross-engine
restart on profiles with current provider records. Rust refuses pairing
transport changes; it stores speech, media and default-agent preferences
without applying those integrations. Legacy provider migration is compared by
`TestRustServeProviderMigration`; positive macOS Keychain lookup remains
unverified.

`TestRustServeProviderReads` compares authenticated `GET` and `HEAD` for
`/providers` and `/providers/options`, including catalogue order, native-only
access, and unchanged settings bytes. Fresh profiles were tested on macOS and
Linux; Linux also checks connection status and redaction with scoped raw and
chunked credentials. These routes do not migrate legacy records or secrets,
and no external discovery or provider writes are enabled.

`TestRustCreateDefinitionParity` compares the store transaction for a new
direct bot, including its sidebar record, queued run, and hidden intro job.
`TestRustServeQueuedIntro` runs that Go-created job in either runtime and
checks that a restart preserves the hidden prompt and visible greeting in
provider context. `TestRustServeQueuedIntroCrash` checks that Rust does
not repeat a provider request after a kill. `TestRustServeIntroHandback`
verifies Go can replay that pair and refuses handback without the committed
greeting. Tool-based introductions and role and memory prompts remain
outside these probes.

`TestRustServeFirstBot` uses `--octet-first-bot` with the pinned worker, a
disposable empty store and a preconfigured provider. The local owner can
create one bot with the default avatar and model; the store commits its
owner ID and queued intro together. Restart restores that ID instead of
adopting other saved agents. The fixture requires reasoning off and saves
fallback off explicitly. It does not implement full provider setup, arbitrary
profiles, multiple bots or full native onboarding.

Before the first bot exists, that disposable mode also accepts native
`POST /providers` for adding a custom OpenAI-compatible provider.
`TestRustServeProviderSave` compares responses, stored settings and restart
reads with Go. On Linux it can also write or rotate a scoped raw key for
that provider before activation. `TestRustServeProviderKey` verifies the
masked response, restart and first greeting with the rotated key, without
SQL seeding. An optional owner-only Linux discovery probe pins one
loopback HTTP base with `POLYMUX_FIXTURE_DISCOVERY_BASE`. Use it only with
a disposable endpoint and synthetic keys. `TestRustServeProviderDiscovery`
checks `/models` discovery, persistence, redirect refusal, and key rotation
during a request. Existing provider edits, remote discovery, OAuth and
macOS Keychain writes remain outside this fixture; Copilot discovery and
refresh are covered by loopback unit tests.

The separate `--octet-agents ID,ID` mode runs explicitly listed direct
bots in one loopback-only disposable server. Each bot needs a saved,
tool-free definition and its own pinned registry route with reasoning and
fallback off; sessions and histories stay separate even when bots share a
provider. Startup refuses unsupported or unlisted unfinished work. With
`--import-pig`, all selected imports are staged before readiness and each
pointer is published under maintenance admission before its first claim.
A crash may leave a mixture of Go and Octet pointers; this is not an atomic
profile cutover. An unsealed restart can stage a PiG chat even if a
different, already-migrated chat was interrupted. The PiG target must have
no running work of its own, and an inherited seal still requires the
whole profile to be settled. On Linux, `TestRustServeMultiBot` verifies
both pointers stay in Go while sealed, one bot finishes while the other
provider is held, and both resume with their own histories and provider
credentials after restart.
`TestRustServeMixedRestart` kills the server during an Octet turn and
verifies the interrupted run settles without a model retry while a
different bot imports its PiG history and runs its queued turn.
Its requeue variant constructs the durable state left by a second crash
before dispatch and checks that the worker closes the terminal job without
another request or blocking the other bot.

`TestRustServeDraft` passes direct and group drafts from Go to Rust and
back. It checks revision conflicts, write-ID retries, UTF-16 mention
ranges, Go's Unicode normalization, concurrent writes, and clears that
preserve the revision. Reads work in Bootstrap and while sealed; writes
do not. Linked draft files are refused. The fixture
preserves Go's bodyless `HEAD` conflict on a saved draft and does not
permit a read to rewrite an invalid draft.

Rust issues direct app invitations through authenticated `GET /network/invite`
on the opt-in listeners. `TestRustServeAppPairing` sends the resulting
`polymux://connect` link to a disposable Debug app through its native URL
handler. It uses the app's existing loopback trust rule with no custom
trust root or replacement endpoint. The app saves its own credential, then
fetches a new chat after both processes restart without replaying the link.
This does not implement Rust issuance of legacy TLS enrollment tickets.

For a disposable live tunnel, pass `--tunnel-sidecar PATH` in place of
`--no-tunnel`, with split listeners enabled. It runs the same dumbpipe
sidecar as Go, forwards only to the loopback public HTTP listener, and
issues a tunnel-only invitation so the app cannot connect directly.
`TestRustServeAppTunnelPairing` restarts both app and server, changes the
sidecar's forwarding port, and checks the app fetches a new chat with its
original credential and ticket. Rust keeps the sidecar identity in the
Go-compatible `tunnel/secret`. The test does not distinguish relayed from
direct Iroh QUIC transport or verify release installation.

`TestRustServeProviderConfig` runs both real binaries with identical
`model.json` files and a controlled loopback OpenAI-compatible provider.
The provider verifies the model, private key-file bearer, custom header, and
stable per-conversation header. The owner sees 23 input and 7 output tokens
on completion, and replay preserves the same events. Rust sends text while
the provider holds completion; the current Go/PiG build did not send a text
delta in the two-second hold window. Both fail an HTTP 400 once without
retrying and show the same public error message. With
`"providerDiagnostics": true` in `model.json`, Rust preserves the same
redacted detail as Go in live and replayed `message.error` and `run.done`
for the tested OpenAI-style JSON rejection. Enable this only for a trusted
loopback provider: diagnostic prose is persisted, and redaction cannot
recognize arbitrary prompt or credential fragments. Without the opt-in,
or if the URL is overridden to a different endpoint, Rust keeps the
generic diagnostic.
Foreground HTTPS requires an explicit `url` in `model.json` or a supported
registry route, and a matching worker from this checkout.
`POLYMUX_MODEL_URL` cannot retarget a configured HTTPS profile.
The worker verifies certificates and hostnames using the bundled public roots
by default. An optional `providerCAFile` names an absolute, trusted PEM
certificate file (owner or root, not writable by others); its certificates
replace the public roots for that provider. Keep it in a trusted directory.
The worker does not use a proxy or follow redirects. Provider error details
remain private on HTTPS.

`TestRustServeRegistryModel` uses a Go-persisted agent and provider registry
without `model.json` or model overrides. The direct agent must pin an enabled
custom OpenAI-compatible text model with reasoning and fallback off and a
single active connection whose ID matches the provider. A Linux probe checks
the scoped API key, headers and context on both engines before and after
restart. macOS Keychain reads, authenticated public providers, and other
registry selection or credential types remain unverified.

`TestRustServeHTTPS` uses real Rust binaries, a disposable CA and a local
OpenAI-compatible TLS server. It checks the authenticated stream on a
nested base path, unknown-root and wrong-hostname refusals before any HTTP
request, no redirected request, and no persisted provider rejection detail.
`TestRustHTTPSRequiresConfiguredURL` checks refusal before credential lookup.
A separate worker smoke test reached `api.openai.com` using bundled public
roots and received HTTP 401 with a disposable invalid credential. Authenticated
public-provider chat, registry-backed accounts and model selection, context
compaction, and usage across multiple provider steps remain unverified.

```sh
scratch="$(mktemp -d)"
go build -tags sqlite_fts5 -o "$scratch/polymux" ./apps/server/cmd/polymux
cargo build --manifest-path apps/rust/server/Cargo.toml --locked
POLYMUX_GO_SERVER="$scratch/polymux" \
POLYMUX_RUST_SERVER="$PWD/apps/rust/server/target/debug/polymux-server-fixture" \
POLYMUX_OCTET_HOST="$(sh apps/rust/runtime/build.sh "$scratch/octet")" \
  go test -count=1 -v -tags sqlite_fts5 ./apps/server/evals \
    -run '^Test(RustServe(Lifecycle|Listeners|Turn|ProviderConfig|FirstTranscript|WorkerDiesWithHost)|OctetSessionCommitEOF)$'
```

For the TLS provider checks, use
`-run '^TestRust(ServeHTTPS|HTTPSRequiresConfiguredURL)$'` with the Rust
server and worker from the command above.

For the launchd comparison, add `POLYMUX_TEST_LAUNCHD=1` to the command
above and use `-run '^TestRustServeLaunchd(Activation|Rollback)?$'`. Run it on a Mac with a GUI
login domain. The test uses unique labels and unloads the jobs afterwards.
For the CLI release gate, build Rust with `--release` and
`POLYMUX_BUILD_SHA="$(git rev-parse HEAD)"`, point `POLYMUX_RUST_SERVER`
at the release binary, and build two Go CLIs with different
`-ldflags '-X main.buildSHA=...'` stamps. Set `POLYMUX_GO_RELEASE_PREVIOUS`
to the older control, `POLYMUX_GO_SERVER` to the newer one, and
`POLYMUX_TEST_RELEASE_UPGRADE=1`; use `-run '^TestRustReleaseUpgradeGate$'`.
Use `-run '^TestRustReleaseUpgradeGate$/^Rust(Continue|Rollback)PiG(Tool|MultiCall|SuccessiveBatches|Image)?$'`
for the text, tool-batch and PNG migrations and text preactivation rollback.

**Rehearse a Go replacement without touching your installation.** On an
Apple silicon Mac with a GUI login, set `POLYMUX_OCTET_HOST` to the absolute
path of the pinned worker built above. Run this from the repository root:

```sh
(
  set -eu
  : "${POLYMUX_OCTET_HOST:?set the absolute path to the pinned Octet worker}"
  case "$POLYMUX_OCTET_HOST" in
    /*) ;;
    *) echo "Worker path must be absolute" >&2; exit 2 ;;
  esac
  if [ ! -f "$POLYMUX_OCTET_HOST" ] || [ ! -x "$POLYMUX_OCTET_HOST" ]; then
    echo "Pinned Octet worker is not executable" >&2
    exit 2
  fi
  if [ "$(uname -sm)" != "Darwin arm64" ] ||
    ! launchctl print "gui/$(id -u)" >/dev/null; then
    echo "The trial requires an Apple silicon Mac with a GUI login" >&2
    exit 2
  fi
  scratch="$(mktemp -d)"
  trap 'rm -f "$scratch/go-old" "$scratch/go-control"; rmdir "$scratch"' EXIT
  go build -tags sqlite_fts5 -ldflags '-X main.buildSHA=trial-go-incumbent' \
    -o "$scratch/go-old" ./apps/server/cmd/polymux
  go build -tags sqlite_fts5 -ldflags '-X main.buildSHA=trial-go-control' \
    -o "$scratch/go-control" ./apps/server/cmd/polymux
  POLYMUX_BUILD_SHA="$(git rev-parse HEAD)" \
    cargo build --manifest-path apps/rust/server/Cargo.toml --locked --release
  POLYMUX_TEST_RELEASE_UPGRADE=1 \
  POLYMUX_GO_RELEASE_PREVIOUS="$scratch/go-old" \
  POLYMUX_GO_SERVER="$scratch/go-control" \
  POLYMUX_RUST_SERVER="$PWD/apps/rust/server/target/release/polymux-server-fixture" \
  POLYMUX_OCTET_HOST="$POLYMUX_OCTET_HOST" \
    go test -count=1 -v -tags sqlite_fts5 ./apps/server/evals \
      -run '^TestRustReleaseUpgradeGate$/^Rust(Continue|Rollback)PiG$'
)
```

Look for `RustContinuePiG` and `RustRollbackPiG` both passing; a skipped test
is not a pass. One disposable job activates Rust and continues a Go chat.
The other restores Go **while Rust is still sealed**, then continues the chat
in Go. The tests use no live provider credentials. Let the command finish
so test cleanup can unload the temporary jobs and remove their data.
Do not run the installer, point the trial at your real data, or
try to restore Go over data Rust has already written. The installed app's
`host update` and general rollback after Rust activation are not supported
by this release rehearsal.

`-run '^TestRustReleaseUpgradeGate$/^RustRefuseRollbackAfterTurn$'` exercises
the rollback guard after Rust completes a turn on a migrated Go conversation.
The binary-only helper refuses Octet transcript pointers, including pending
ones, before replacing the executable. The probe keeps the seal and Rust
process in place, then explicitly resumes Rust and checks the next provider
request still includes both prior turns. This guard alone does not guarantee
that every Rust-written state without a pointer is Go-compatible.

`-run '^TestRustReleaseUpgradeGate$/^RustHandbackText$'` rehearses a data
handback for one completed direct text conversation imported from PiG.
Build `POLYMUX_GO_SERVER` from this checkout for the offline coordinator;
the earlier Go binary only serves as the incumbent and rollback target.
The matching worker records the original PiG identity before publishing the
Octet journal. The offline `handback-fixture` command requires a sealed,
stopped temporary store and holds the shared server lock through export,
PiG commit, reopen verification and pointer swap. The probe forces pointer
publication to fail after the PiG commit, retries, then restores the original
Go binary and verifies the next provider request contains both turns exactly
once. A message queued during the drain runs on Go on its first attempt; a
retry is deduplicated. The worker refuses torn or unrecognized journals, and
the offline command requires a committed Polymux reply for every exported
Rust turn. `RustRefuseUnacceptedHandback` drops the worker's result after it
has written the transcript and verifies that the host-failed turn is refused.

`RustHandbackPiGImage` extends that rehearsal to text turns written after a
Go chat with one inline PNG. Handback checks the original PNG bytes, MIME
and block order against the existing PiG history and appends only Rust
text. A changed PNG is refused before writing; retry after a failed pointer
publication keeps one copy of each turn. New images and tool-batch histories
remain outside handback.

`RustHandbackFreshText` exercises a text chat created on Rust, in a disposable
profile that already has a PiG database. Octet records a distinct journal
identity before its first publish. PiG allocates the new conversation and
commits the text and a journal-keyed retry receipt together. The probe forces
the pointer swap to fail once, then verifies the retry reused the same PiG
ID and Go sent the exact ordered Rust text to the provider.

`TestRustServeMultiHandback` covers a sealed batch containing both an
imported and a Rust-born chat. The coordinator preflights each transcript
against the PiG store, including committed WAL pages, and publishes up to 16
direct pointers in one transaction. The probe makes the second update affect zero rows, checks
both pointers stay unchanged, and verifies the retry reuses the same PiG
conversations and Go replays each chat separately.

Earlier journals without provenance, Rust-only profiles without a PiG store,
tools, images, branches, and broader runtime state are outside these probes.
They preserve the tested model-visible text, not all runtime metadata, and
are not wired into app or production updates. If the coordinator exits
ambiguously, verify the published PiG pointers before starting Go; a
repeat after successful publication has no Octet pointers to process.
After failed publication, keep the fixture sealed until retry. A new Rust
turn can change the transcript after PiG has recorded its retry receipt,
which the coordinator refuses rather than overwriting.

For the process-crash probe, use `-run '^TestRustPiGPublicationRestart$'`
with the Go server, Rust server, and Octet worker from the base command.
For Rust-to-Rust, build two Rust CLIs with different `POLYMUX_BUILD_SHA`
stamps and set `POLYMUX_RUST_RELEASE_PREVIOUS` and `POLYMUX_RUST_SERVER`
to the two binaries. With the same worker and opt-in, run
`-run '^TestRustReleaseDrain$'`.
To run the app-managed probe, also set `POLYMUX_PACKAGED_APP` to a Debug
`Polymux.app` from `scripts/check.sh macos` and use
`-run '^TestRustServeApp(Host|Pairing|Update)$'`.
For live Iroh also set `POLYMUX_DUMBPIPE` to the pinned `dumbpipe` v0.40.0
executable and use `-run '^TestRustServeAppTunnelPairing$'`.

### Live device tools

`TestRustServeDeviceTools` closes Go's device-call loop. A paired client
reports a connection on `PUT /client` and listens on `GET /client/requests`;
the server offers one tool per connection any device reported (`get_location`,
`control_home`, `manage_alarms`, `control_computer`, declared with Go's exact
schemas), relays a model's call to the listening device as the `event:
request` frame stamped with Go's delivery-plus-answer expiry, and the device's
`POST /client/requests/{id}` answer reaches the waiter so the model sees the
result or the device's refusal wrapped as untrusted data. An answer that
arrives after the tool returned finds no waiter and answers Go's 404.
`control_home` and `manage_alarms` reserve an effect row before they run, as
Go's external tools do. Device selection, the presence window, the per-device
computer-control lock and the timeout refusals are ported with Go's messages.

Deliberate divergences: a device answer's screenshots are accepted and dropped,
because the Octet worker carries tool results as text only; and the intro turn
still offers `ask_user` alone, so it declares no device tools.

### Production CLI

`apps/rust/server/src/cli/` ports the `cmd/polymux` command table: `help`,
`version`, `pair`, `export`/`import`, `permissions`, `app download`, and
`move --to`, with Go's stdout, stderr, exit codes and written files. `serve`
now also takes Go's production flags with its defaults and checks: `--data`,
`--listen`, `--device-listen` (default backend port + 2), `--public-listen`,
`--log-dir`, `--public-url`, `--dev`, `--no-mdns`, `--no-tunnel`, and
`--version`. `serve --help` prints Go's flag listing. A `serve` with no fixture
flags is production: it defaults to `~/.polymux/{data,logs}`, drops the fixture
requirements (an explicit data folder, `--no-mdns` and `--no-tunnel`), and lifts
the disposable-profile guard. When a `polymux-runtime` sits beside the binary it
is used as the roster worker; otherwise the server still starts and serves
reads only.

The parity probe compares each subcommand's output and the archives both
binaries write, restoring each other's archives into empty data folders. The
production probe starts without fixture arguments and checks the derived device
port, owner authentication, and SIGTERM.

```sh
POLYMUX_GO_SERVER=... POLYMUX_RUST_SERVER=... \
  go test -count=1 -v -tags sqlite_fts5 ./apps/server/evals -run '^TestRustCLI'
POLYMUX_RUST_SERVER=... \
  go test -count=1 -v -tags sqlite_fts5 ./apps/server/evals -run '^TestRustServeProduction$'
```

Deliberate differences from Go. `pair` prints a QR block rendered from the
`qrcode` crate rather than `rsc.io/qr`, so the module pattern can differ because
each picks its own mask, though a test decodes the printed text back to the link
to prove it scans. `move-worker` and `handback-fixture` are replaced, not ported: the transfer
happens in-process while the server is sealed (`serve/mover.rs`, compared with
Go by `TestRustServeMover`) where Go hands it to a worker, and `handback-fixture`
only mints a Go PiG transcript for Go-side tests. Both names now fail with a
message saying so (`tests/replaced_commands.rs`) instead of `unknown command`. `--public-url` is validated but not yet used
to advertise an origin, and `POLYMUX_AGENTS` is refused. The device identity
names the device listener's host, as Go does, so a LAN address is covered; Go's
fallback to a discovered LAN address for an unspecified listener is not ported.
Tar members from Rust list directories without the
trailing slash Go writes; both readers accept either, and the gzip framing
differs.

### Merge folders

The folder-adoption probe compares Go and Rust on disposable incoming and
destination directories. It checks the ordered allowlist, whole-directory
renames, destination collisions, links, modes, and the partial state left
after a later folder fails. It does not exercise transport or archive
extraction.

```sh
cargo build --manifest-path apps/rust/store/Cargo.toml --locked --example adopt_merge_fixture
POLYMUX_RUST_MERGE_FOLDERS="$PWD/apps/rust/store/target/debug/examples/adopt_merge_fixture" \
  go test -count=1 -v -tags sqlite_fts5 ./apps/server/internal/server -run '^TestRustMergeFolderParity$'
```

### Move and merge

[`apps/rust/server/src/serve/mover.rs`](../apps/rust/server/src/serve/mover.rs)
ports Go's `move.go` and `merge.go`: `POST /network/move` seals the server with
`Maintenance`, packs the data folder as a gzipped tar, seals it to the target's
check key (X25519, HKDF-SHA256, AES-256-GCM frames with a marked last frame),
sends it to `/network/peer/move/receive`, and commits with `/abort` on any
failure before the commit. `POST /network/peer/move/commit?merge=1` runs the
merge in the destination: credentials and provider keys are read up front,
then folders are adopted, `polymux-store`'s `merge` runs in one transaction,
credentials are re-sealed under the destination key, providers are merged by
account, and the source peer is absorbed. `/network` reports the live move and
any issue a failed one leaves.

Go hands the transfer to a worker process that outlives the server and copies
the folder once the server has exited. The port runs it in the server, sealed
first, so it writes the SQLite journals back before packing and leaves the
`-wal`/`-shm` files out of the copy. Deliberate divergences, all because the
activation protocol is not ported: the source keeps its data folder instead of
renaming it aside, and a destination does not exit after a plain commit (it
would refuse to start again with a pending incoming copy) though it does exit
after a merge. The vault is merged with the same newer-edit-wins rule as a sync
(`Store::merge_file`, Go's `MergeFile`); its password is read up front so a
missing key stops the merge the way it stops Go's.

`TestRustServeMover` runs both flows between two loopback servers per runtime
and compares the received copy and the destination's tables, attachment files
and re-readable credential. Both sides must look like a supervised service, and
the destination of a plain move is left with no bot, which is what an unused
server holds.

```sh
POLYMUX_GO_SERVER=... POLYMUX_RUST_SERVER=... POLYMUX_OCTET_HOST=... \
  go test -count=1 -v -tags sqlite_fts5 ./apps/server/evals -run '^TestRustServe(Mover|NetworkPeersAndMove)$'
```

### Sealed credentials

Rust and Go authenticate each other's SQLite credential rows with the same
32-byte key and owner/name binding. Disposable fixtures check key creation
and reuse, exact decrypted JSON, expiry, redacted lists, ephemeral replacement,
and rejection of corrupt data and missing or wrong keys. The credential state
survives unrelated SQLite transactions without reserving a connection borrow.
If deleting the old disk row during an ephemeral replacement fails, the old
row can survive a restart, as in Go. This is the database credential store,
not macOS Keychain or live OAuth.

The credential-import probe invokes Go's server preflight and apply on
disposable stores and compares the corresponding Rust operations. Both
re-seal source credentials with the destination key, preserve a live
destination value, continue after an isolated write failure, and stop before
writing when the source key is missing.

```sh
cargo build --manifest-path apps/rust/store/Cargo.toml --locked --examples
POLYMUX_RUST_DB_CREDENTIALS="$PWD/apps/rust/store/target/debug/examples/credentials_fixture" \
  go test -count=1 -v -tags sqlite_fts5 ./apps/server/internal/secrets -run '^TestRustSealedCredentials$'
POLYMUX_RUST_DB_CREDENTIAL_IMPORT="$PWD/apps/rust/store/target/debug/examples/import_credentials_fixture" \
  go test -count=1 -v -tags sqlite_fts5 ./apps/server/internal/server -run '^TestRustCredentialImportParity$'
```

### Secret proxy

[`apps/rust/server/src/proxy`](../apps/rust/server/src/proxy/) ports Go's
`internal/proxy`: a loopback proxy that fills `{{secret:name}}` and
`{{vault:id:field}}` only for the origin a value is bound to, redacts every
value it used from the reply, and tunnels any other HTTPS host untouched. It
writes `ca.pem` and a `bundle.pem` of the host's roots plus that CA for the
commands it serves, and authenticates a per-bot `Proxy-Authorization` token.
It starts with `serve` whenever a runtime runs commands, and stops when the
server drops.

The crate's tests mirror `internal/proxy/proxy_test.go`: a bound origin
receives the value in the query, a header, a JSON body and Basic credentials
and gets it redacted back; another origin is left untouched; an unknown token
is refused with `407`; an unbound HTTPS host is tunnelled with the origin's own
certificate; and a bound HTTPS host is intercepted with a leaf from the local
CA. Leaf issuance and reuse, the reference matcher, and the redactor's
split-value, encoded and JSON-escaped forms are covered too.

```sh
cargo test --manifest-path apps/rust/server/Cargo.toml --bins proxy::
```

Deliberate differences: a request body is buffered before it is filled, so a
body larger than 8 MiB is held in memory where Go streams it. A body that is
not UTF-8 text is forwarded without filling. `CONNECT` answers are written by
hyper, so the reason phrase is `200 OK` rather than Go's
`200 Connection Established`.

### SSH key agent

[`apps/rust/server/src/sshagent.rs`](../apps/rust/server/src/sshagent.rs) ports
Go's `internal/sshagent`. Each bot gets a private unix socket under a temporary
`0700` directory; a command signs with a saved key but never reads it. The
socket speaks `draft-miller-ssh-agent`: identities, sign, and failure for the
opcodes that belong to an agent rather than to us. A bot with no saved keys
keeps the environment it would otherwise have. `SSH_AUTH_SOCK` is chained to the
host agent when there is one, so its identities are offered after the bot's and
its keys can still be changed; without one, those changes fail instead of
silently forgetting a key. An OpenSSH `none`-cipher Ed25519 key is parsed
directly; other key types are skipped. Sockets and the temporary directory go
away when the server drops the agent.

The crate's tests mirror `internal/sshagent/agent_test.go`: a listed key signs
data that `ring` verifies, the socket is `0600`, a bot without keys is given no
agent, a newly saved key appears on the next connection, changing requests fail
without a host agent, and closing removes the sockets. The parser round-trips an
unencrypted OpenSSH key built in the test.

```sh
cargo test --manifest-path apps/rust/server/Cargo.toml --bins sshagent::
```

Keys: the agent now serves Ed25519, RSA and ECDSA (P-256, P-384, P-521) keys,
from OpenSSH, PKCS#1, SEC1 and PKCS#8 encodings. An RSA key signs `ssh-rsa`,
`rsa-sha2-256` or `rsa-sha2-512` as the sign flags ask; other keys refuse a flag,
and a key that cannot give the signature falls through to the host agent, as in Go.
A key with a passphrase (OpenSSH or legacy PEM) is accepted when saved but never
loaded, because Go's agent skips it too (`PassphraseMissingError`); it stays usable
as a file. Constrained adds (message 25) forward to the host agent with the other
changes. Extensions are not forwarded: Go's keyring answers them with failure and
so does Rust. DSA keys are not served. `parses_and_signs_every_supported_key`
parses key files written by `ssh-keygen` and OpenSSL
(`apps/rust/server/src/sshagent/fixtures`), compares each public key with the one
`ssh-keygen` derived and verifies every signature; `TestRustKeyFixtures` in
`apps/server/internal/sshagent` holds Go to the same files and the same flag rules.

### APNs push delivery

[`apps/rust/server/src/push.rs`](../apps/rust/server/src/push.rs) ports Go's
`internal/push`, and the delivery worker in
[`apps/rust/server/src/serve/notices.rs`](../apps/rust/server/src/serve/notices.rs)
ports `sendNotices`. The sender opens the PKCS#8 P-256 `.p8` key (an owner-only
regular file of at most 16 KiB), mints one ES256 provider token and reuses it for
forty minutes, then posts an alert to the sandbox or production host. The
`200`/`400`/`410`/`429`/`5xx` outcomes settle or requeue a row exactly as Go
classifies them: an invalid token disables the installation, a retry waits for
`Retry-After` capped by the caller's deadline, and a dropped connection stays
`unknown` and is never replayed. The worker claims up to 32 due rows every two
seconds while admitted, and cancels a row whose pairing was revoked elsewhere.
`claim_push` and `finish_push` live in
[`apps/rust/store/src/notices.rs`](../apps/rust/store/src/notices.rs) with the
rest of the queue. `available: true` on `/notifications/device` now means a key
is configured.

The crate's tests mirror `internal/push/apns_test.go`: the ES256 signature
verifies with the sender's public key, the alert stays under 4 KiB with the
routing fields and collapse id Go sets, each status maps to the same outcome and
retry delay, `Retry-After` is read as seconds or an HTTP date and capped by the
deadline, and `Open` rejects an incomplete configuration, a missing or
world-readable key, a non-PKCS#8 file and a non-P-256 key. `TestRustServePush`
compares installation registration against the Go server with a key configured,
then drives the Rust worker against a loopback APNs stub for the delivered,
unregistered, throttled and provider-failure rows.

```sh
cargo test --manifest-path apps/rust/server/Cargo.toml --bins push::
```

Deliberate differences: `reqwest`'s `http2` feature is enabled, so the client
offers `h2` over TLS as Apple requires and a gateway is reachable; a test asserts
that negotiation against a loopback TLS stub. A response body is read whole and
then truncated to 4 KiB, where Go decodes from a limited reader, and
`POLYMUX_APNS_ENDPOINT` exposes Go's test-only `push.Config.Endpoint` to the
binary so the stub can be reached.

### Octet runtime

The [Rust worker](../apps/rust/runtime/src/main.rs) embeds Octet 0.10.10. Its
explicit Polymux profile preserves ordered text parts and PiG's OpenAI Chat
request settings. The fixture (`golang:packages/runtime/octet_parity_test.go`)
compares it with the PiG 0.7.0 library Polymux embeds, using the same scripted
provider. The worker uses a fresh home, no tools or workspace context, and
can reach only the fixture's port. Use a trusted binary: the test process has
a network sandbox, not a filesystem sandbox.

On macOS, build in a private scratch directory and run the qualification:

```sh
build=$(mktemp -d) &&
worker=$(sh apps/rust/runtime/build.sh "$build") &&
cargo test --locked --offline --manifest-path "$build/octet/Cargo.toml" -p polymux-runtime &&
(cd packages/runtime && POLYMUX_OCTET_HOST="$worker" GOWORK=off go test -count=1 -run '^TestOctet')
```

The suite checks final text, per-turn tokens, reopening a completed
conversation, live Octet text before settlement, and aborting a held stream.
It also sends another turn through the same handle after an interrupted first
turn, which must reopen the session the host already created.
The fixture refuses PiG conversation IDs, ephemeral definitions and empty
input rather than silently changing their behavior.

`TestPiGServeStopHistory` captures the real Go server's Stop contract:
the run settles as cancelled, the stopped user prompt stays in provider
history after restart, and the aborted assistant partial stays out. This
is the reference for both the Stop API and importing existing stopped
conversations. `TestPiGServeStopQueue` also verifies that plain Stop leaves
queued jobs alone, while `?queued=1` withdraws them without dispatching them.

`TestOctetPromptFence` covers a worker-side prerequisite for Rust Stop.
For opt-in foreground text runs, the worker syncs the submitted user
entry and waits for host acknowledgement before dialing the provider.
The worker holds a private per-journal writer lock from before opening the
journal until the turn can no longer write. A preheld lock blocks creation
and append.
In a disposable single-worker profile, `TestRustServePromptReceipt` verifies
that Rust `serve` syncs a run-bound checkpoint naming the held lock's device
and inode before acknowledging the worker. Normal settlement clears the
receipt. If the host dies before settlement, restart refuses to listen
while the receipt remains, even when the worker has already saved its reply.

The same opt-in restart repairs a journal whose run Go has since committed as
stopped. Repair opens the profile through directory descriptors that refuse
symlinks, requires the receipt's exact writer lock to be free and unchanged,
and demands one exact filesystem owner for the journal among all Octet
pointers. It syncs the committed database and WAL before discarding the
partial assistant frames and truncating the journal to the receipt's prefix,
so a committed Stop wins even when the worker saved its reply first. A held
lock, a pending pointer alias, or a failure at any of the three write steps
leaves the receipt in place and refuses to listen.

The same pieces drive the live route. `TestRustServeHTTPStop` holds a real
provider turn in a disposable receipt profile and stops it over
`POST /threads/{id}/stop`: the run settles as cancelled with error `stopped`
and an errored reply, `?queued=1` withdraws a queued message without
dispatching it, and the worker is killed while its writer lock is held. The
route waits, settles the receipt through the same repair steps, and replies
only after the journal is back at the stopped prompt with the lock free. A
repeat stop answers 200, a missing thread 404, a group thread stops its running
replies as Go does, and a non-POST method 405 with `Allow: POST`. The next turn then continues from the settled
journal with the stopped prompt as its only new history.

`TestRustServeSidebarSections` brings the sidebar route group to parity:
`GET/POST /sections`, `PATCH/DELETE /sections/{id}`,
`PATCH /threads/{id}/placement`, `POST /sidebar/reorder`,
`POST /sidebar/import`, `GET /sidebar/sources/{source}`,
`GET /sidebar/events` and the `GET /sidebar/stream` event stream. Eighty-six
steps run against both servers on disposable profiles and compare every
status, header, body and stream frame after masking random section IDs; the
section events, cursors and `changedThreadIDs` diffs match. `DELETE` with
`?chats=1` first erases the section's chats, a bot's profile chat as a bot and
a group as a group, and reports them in `deletedChatIDs`; other `chats` values
return the chats to Unassigned instead. The grokbot import previews and applies
the same manifest identically: unresolved IDs, the name-taken, section-limit
and validation refusals, and the stored source round-trip all match.

`TestRustServeNotifications` adds the notification feed and registration:
`GET /notifications` pages by sequence (cursor mode reports the newest
sequence), and `PUT /notifications/device` refuses browser origins, validates
the installation the same way, upserts it and binds the calling device. An
hourly janitor prunes stale feed entries and settled delivery rows, first at
startup, like the Go scheduler loop does. A device is only enabled once an APNs
key is configured, and the delivery loop claims due rows every two seconds,
records the outcome, and cancels a notification whose pairing was revoked.
`GET /privacy` answers from a fresh `privacy`
child of the server binary, so the live Screen Recording answer matches the
Go server's.

`TestRustServeDeletions` brings `DELETE /threads/{id}` and `DELETE /agents/{id}`
to parity. A missing thread answers 404, an agent's own profile chat 409 (the
bot, not the chat, is deleted), and deleting a bot is idempotent: it reassigns
the groups that gain a new primary, deletes the chats nothing remains in, and
tombstones the name in `deleted_agents`. Committed deletions queue file work in
the cleanup journal; a sweeper runs it inline, at startup and on a thirty-second
retry loop, removing agent folders (keeping what the bot wrote outside
`sessions/`), drafts, credentials, the owner's finished media jobs, group
folders, released attachments with their thumbnails, and this server's worker
transcripts, while another engine's transcript pointers stay inert on both
servers. Twenty-seven steps match on every status, body, file presence and
database table after a clean shutdown.

`TestRustServeAgentProfile` and `TestRustServeAgentsList` compare full bodies,
backed by a startup reconcile that mirrors Go: stored agent definitions are
adopted into the store, their `agents` rows written, and the built-in default
avatar applied to the running agent while the stored definition keeps its null
avatar.

Requests the Rust serve has not reached yet answer with Go's `ServeMux`
semantics instead of a blanket fallback: the full Go route table decides
`405 Method Not Allowed` with the same sorted `Allow` list (HEAD matches GET,
OPTIONS is always allowed) and the same plain `404 page not found` for paths no
pattern registers.

`TestRustServeAgentsState` brings the stored-agent read family to parity:
`/agents/{id}/configuration` and the MCP connection list gate on the stored
definition the way Go gates on the live actor, proactivity, routines, runs,
routine cancellation and peer history gate on the profile, and routine rows are
re-emitted through Go's struct fields. Peer history answers empty because the
Rust serve has no delivery writer yet, and MCP status reports every enabled
connection as disconnected with no tools — the shape Go produces when a probe
fails — until the runtime slice can run the handshake.

`TestRustServeReads` takes the remaining standalone reads: `activity/{seq}`
renders Go's exact cursor, memory, skill-file (including the 64 KiB ceiling),
subagent-transcript and error states, thread search gates on the conversation
and answers empty until the index slice lands (below), `/speech/live` answers
`missing_key` from the same provider-keychain lookup Go makes, `/vault` reports
the vault file and host protection, and `/network/invite` issues grants through
the already-ported pairing store. Live audio relaying and vault opening wait
for their own slices.

`TestRustServeWrites` takes the routine and proactivity writes. Routines
create, patch and proactivity set follow Go exactly: the profile gate runs
before the body decodes, request bodies decode Go's way (a `null` document
leaves the zero value, null fields and list elements leave zeroes, trailing
content answers "Expected one JSON object."), schedules validate through a
faithful port of robfig cron `SpecSchedule.Next` and Go's `LoadLocation`
lookup, and a resumed or renamed routine recomputes its due second with Go's
precedence. Proactivity answers with the row as re-read and ignores a client
`nextAt`. Pausing collects the review runs to stop; withdrawing their queued
jobs and ending the runs waits for the scheduler slice, and creating a routine
at the 64-routine cap answers Go's 500.

`TestRustServeThreadWrites` takes the chat writes. Creating a group chat
answers Go's 201 with the member-named or given title, refusing members with
no stored definition, a missing section and the two-to-sixteen member rules
in Go's order. Renames, pins and member lists patch through Go's update,
including the twelve-chat pin limit, the nonnegative pin order and the
group-chat-only member rule; a task edit checks its status before the thread
lookup and answers the row as re-read. Each write leaves the same sidebar
event stream, which the eval compares. Starting the group worker waits for
the actor-runtime slice.

`TestRustServeTriggerIngest` takes the adapter event route. A browser
fingerprint is refused before the body is read; a valid event queues a system
job and a run-start event with Go's deterministic job and run ids, replays
the stored job for an identical digest, and answers 500 for a conflicting
digest or a missing binding, as Go's responder maps every store error apart
from the trigger 400. The enabled, foreign-source, thirty-two-job and text
bounds refuse with Go's message. The route admits jobs for chats whose agents
have no definitions, which is also how Go leaves them: nothing dispatches.

`TestRustServeChoiceAnswer` answers question cards. An option closes the card
with a message.done event and the chosen label continues as a user message
that queues a deterministic run; dismissals stop at the card, free text lands
only where the card offers it, and replays answer from the stored card, down
to a blank-text replay matching an answer that stored nothing. A card whose
asking bot left the chat rolls back whole, so the retry still sees it open.
Install cards commit and then fail Go's plugin-adoption refusal, which is what
a machine without that plugin answers; adoption itself waits for the plugin
slice.

`TestRustServeApprovalAnswer` answers approval cards. Startup recovery expires
any card left pending, and the eval compares that pass: settled and expired
cards replay as stored, malformed shapes take Go's one refusal, and option
bounds or the missing waiter belong to the runtime slice that leaves cards
waiting.

`TestRustServeClientAnswer` covers the device-call routes while no call is in
flight: the stream's attach gate, where an unreported device takes Go's 409
and a reported one gets the event stream and its ready greeting, the report
echo, Go's 24 MiB decoder, and the answer of "no longer waiting" that Go gives
once its waiter is gone. Delivery to a live call is below.

`TestRustServeNetworkDevices` drives the network page and the device-management
writes over seeded pairings: the fresh and seeded reads with the host identity
masked, the lenient name decoder Go uses there (trailing bytes, unknown
fields and wrong-case keys pass), the revoked-row filter that separates
renaming from revoking, silent refusal of a bad system report, an ID claim that
only sticks once, vault-fill grants across ordinary, null-capability and
linked-server devices, and the self guard ahead of the host check. The eval
dumps the pairing table afterwards, so the resulting rows are compared too.
The read brought the server's link identity with it: startup now creates or
validates `devices/identity.ed25519` like Go does, and its fingerprint is the
server's network ID. A device counts as online while it holds a call stream
open and checked in within Go's thirty-second window.

`TestRustServeNetworkPeersAndMove` covers the remaining network, peer and move
routes: network naming (`PATCH /network` with `first` guard), network icon
(`PUT /network/icon`), re-admitting restricted devices
(`POST /network/devices/{id}/allow`), issuing own-device tokens ahead of a move
(`POST /network/move/own`), two-server peer linking (`POST /network/peers`,
`GET /network/peer/state`, `POST /network/peer/link`) with bidirectional
`/network/peer/` route isolation, move and merge previews (`GET /network/move`),
move blocker refusals (`POST /network/move`), peer address relocation
(`POST /network/peer/address`), and X25519 + HKDF-SHA256 + AES-256-GCM sealed
tar.gz archive receipt (`POST /network/peer/move/{check,receive,commit,abort}`)
with SQLite `PRAGMA quick_check`. Live mover execution and server-side merge
commit wait for the host mover slice.

The search index worker makes both search routes real. Once a second it carries
finished messages into Go's keyword corpus, reads text-like attachments straight
from disk, and fails every other media type exactly as a Go server without an
extraction tool does; each extraction writes back to the attachment record and
tells the conversation. `TestRustServeSearch` drives the worker and the routes:
the global page with its entity list, per-type filters over attachments and
media, thread scoping and `X-Polymux-Search` mode, and the per-conversation page
with its gates. Afterwards the corpus tables, message indexing states and
journal events are dumped and compared. The credential answer, voice tasks and
the agent write family wait for their runtime slices: the secrets vault, the
actor runtime and the providers.

The agent write family is now largely real. `TestRustServeAgentWrites`
drives `POST /agents` beside `PATCH /agents/{id}`, its configuration route
and its avatar route: Go's browser gate on the configuration route, every
rejection code and message, the definition-row gate for the actor, and the
stored documents afterwards — the patched definition, the profile row, the
instructions card a prompt edit leaves in the journal, startup's
default-avatar backfill, and what a create commits for each new bot (its
definition, profile, chat, placement, initial task and the sidebar event,
ids, run hashes, clocks and the drawn name masked). Creating through the API
does not yet start an actor here, so a fresh bot's queued work waits for the
runtime port; Go's actor would claim it at once. The model checks port Go's
provider rules over the settings list; no runtime factory implements the
fallback endpoint today, so it always serves.

`TestRustServeCredentialAndVoice` covers the two remaining thread write routes:
`POST /threads/{id}/messages/{messageID}/credential` (browser gate, card and
membership gates, API/SSH/ephemeral validation, AES-256-GCM sealing into
`credentials` via `data/credentials/key`, skip and idempotent replay, and
continuation queueing) and `POST /threads/{id}/voice` (direct/task chat gate,
bounded identity/text validation, one-shot deduplication up to 4096 IDs, and
non-retryable failure). Live multi-tool voice consultation waits for the
ephemeral actor slice.

The ServeMux fallback gained its two missing rules: `Allow` lists HEAD beside
GET but never invents OPTIONS, and an OPTIONS request to a registered path is
a method mismatch like any other method Go does not register.

`TestRustServePlugins` drives the plugin family against a local index: the
install ladder (accepted, checksum-failed and mismatched packages with the
issue text each leaves), the market live and from its offline copy, pages with
Go's content types and `no-store`, the settings ladder, layout normalisation,
chat binding, the workspace plugin's activity read, the forwarding ladder
(`/tools` and `/gate` answer the plain page, everything else 503s while no
service runs), the method refusals the mux makes beside the plugin routes, and
the startup reconcile of a record left installing. Afterwards the plugin
rows, chats, layout and the plugins folder are dumped and compared, modes
included. `TestRustServePluginService` covers live plugin service supervision:
launching ready and newly installed service executables in their own process
group with Go's plugin environment (`POLYMUX_PLUGIN_*`, `POLYMUX_PUBLISH_*`),
health-check gating, HTTP reverse proxying of `/plugins/{name}/api/{path...}`
(replacing `Authorization`, stripping `Cookie`, blocking `/tools` and `/gate`),
concurrent `GET /transports` probing, settings-change restarts, crash backoff,
and clean shutdown on removal or server exit. Page serving skips Go's Range and
conditional handling in `ServeContent`, and the mux's 307 cleanup of unclean
paths (dot segments, empty segments, a missing trailing slash) is still owed
globally.

`TestRustServeMCP` drives the MCP family: the shared registry ladder (name,
endpoint and inline-credential refusals, the update that keeps a stored
command's env, headers and native flag, the sixty-four-row cap and its
release on rewrite), one connection's binding (hiding also disables, enabling
a hidden row refuses, a local-only definition binds on the legacy path), the
inventories the reads and binds answer with, and the status probes over local
stdio fixture servers: the live connection, its tool pagination, the
native-only browser filter, and the refused handshakes all answer with byte
equal pages. The registry rows, bindings and stored documents are dumped and
compared afterwards. `TestRustServeMCPHTTP` adds streamable HTTP servers (JSON
and SSE replies, session ids, pagination, the native-only filter) and headers
filled from saved secrets only on their own origin, plus the `/speech/live`
refusals; the live speech relay itself is covered by unit tests, not against a
provider. Two gaps stay open: a header referencing a vault entry fails its own
auth because this serve does not open vaults yet, and an agent whose stored
definition cannot read leaves its routes as Go's missing actor. The inventory
lists registry rows by their stored column name without decoding the document
(an unreadable row only skews status, as in Go), and each probe runs in the
agent's own folder under the data directory.

`--octet-worker` with no agent selector runs one actor for every stored agent
definition, on a disposable data directory. A bot created through the API
answers its introduction at once, a model or provider edit applies to its next
turn, and deleting it kills its live turn and retires the actor. A job the actor
cannot run ends as a failed run and the server keeps serving: a model that cannot
be built, or a kind with no runtime yet such as a routine, which Go would run.
`TestRustServeRefused` compares the missing-provider failure with Go and holds
the routine case. Rust-only model limits (such as built-in providers) fail the
same way with Go's generic provider error, and no routine failure notice is
posted.
`TestRustServeRoster` compares create, turns, rename, Stop, delete during a
turn and restart from an empty profile. `TestRustServeGroup` compares live
group chats in the same roster mode: group creation, ambiguous and non-member
mention refusals, auto-routing on the lead member's model, `@everyone` with
`NO_RESPONSE` silence, `@Name` handoff relays with `group.handoff` events and
delivery receipts, `POST /threads/{id}/stop?queued=1` on a running group, and
restart persistence. `TestRustServeSchedule` compares live scheduling and
isolated turns for routines (including failure streak tracking and
`routine_failed` notices), proactivity reviews (`finish_review` notice delivery
and deduplication, pausing/cancelling queued and running turns), and trigger
events (`POST /triggers/{id}/events`). Roster turns now send Go's system
prompt and the four core chat tools: `set_status`, `send_to_user`, `ask_user`
and `react_to_message`. The prompt carries Go's verbatim default instructions,
identity line, Polymux policy and the guides its offered tools gate, and sends
the default agent prompt from the stored definition; an introduction offers only
`ask_user`. `send_to_user` and `ask_user` tidy through `polymux-chatstyle`,
split paragraphs into bubbles with Go's message IDs, and observe the group byte
budget, and a direct chat whose bot spoke that way drops its final text. A
reaction defaults to the turn's own message and counts as a post, so a
reaction-only turn is silent, and a question card is dismissed when the user
sends a message instead of answering. `TestRustServeTools` compares all of it
with Go, including the provider request's prompt text and tool declarations,
group bubbles and their reply targets, and reaction-only turns.

Roster turns also offer `track_work`, `recall_history`, `save_memory`,
`recall_memory`, `forget_memory` and `manage_routines`, and a parked
`waiting_for=user` item makes the turn's outcome `waiting_input`.
`TestRustServeCoreTools` drives all of them through the model and compares
results, stored rows and the turn outcome with Go, then fires
`POST /triggers/{id}/events`. Memory reproduces Go's durable
`memory.sqlite` format (current-only base revisions, the metadata counters and
retire) byte for byte, so either server reopens the other's file; the store
tests round-trip a file both ways. `manage_projects` and `manage_triggers` are
reachable in Go only through `tool_search`; Rust declares and dispatches both
directly instead, a deliberate divergence, so the eval runs those two calls on
the Rust turn and seeds Go's rows to match.

Bundled skills, the card reference and the turn's memory are ported.
`octet/skills.rs` embeds the `polymux`, `bot-creator`, `report`,
`skill-creator` and `plugin-creator` guides and the `html-cards` reference
from `apps/rust/server/skills/`, substitutes the issue repo and
parses the front-matter name and description. `chat_prompt.rs` lists the skills
and the card reference the way Go's `skillPrompt` and `cardPrompt` do: an agent
with file `read` gets each `<skill>` element's `location` and the card's path,
while one without gets the card inlined and the three loadable skills listed
for `read_skill`. `read_skill` is declared on non-intro turns only when `read`
is absent, and serves the bundled skills and any configured integration skill,
refusing an unknown name with Go's `no skill named` error. Turn memory
(`octet/memory_ctx.rs`) rebuilds Go's `memoryContext`: the agent's private,
project and shared pools, profile facts first and faded notes dropped, ranked
against the message, bounded per block (16 KiB shared, 8 KiB a project, 32 KiB
private, three projects then a note naming the rest), with the voicing reminder
on direct chats. Go rebuilds this for every model request and never stores it.
Octet has no host callback at that boundary, so Rust reads it once at turn start
and sends it to the worker as `fresh_parts`. The pinned Octet patch adds
`Agent::set_fresh_context`, which puts those texts before the latest prompt (the
latest user message with no tool result) in every request and never writes them
to the journal, so the stored turn holds only the real prompt and memory does not
pile up in history, as in Go. The Octet differential evals (`octet_rust_server_test.go`)
assert that the transcript never holds the reminder and that a request carries it
once. Private consultations keep Go's stored memory and add no reminder. Go's
"A server update is pending" notice, which joins the same per-request text, is
not sent by Rust. A memory store that
can't be read fails the turn before the model is dialled, as Go's `turnInput`
does. `tool_search` is a host-side tool: Octet 0.10.10 rejects
`deferred_tool_loading` and has no add-tools control, so Rust declares the
deferred tools directly and `tool_search` only describes the ones the turn
already declares, ranked by an exact/term score (not Go's BM25), returning Go's
"Loaded N tools" text. It is a discovery aid rather than a loader: the tool it
names is callable because the turn already declared it. `TestRustServeSkillsMemory`
compares the intro and non-intro prompt's skill listing and card reference,
`read_skill`'s served and refused names, the saved profile and regular facts
reaching the next turn's request in order, and a `tool_search` that finds
`manage_projects` and then runs it, all with Go.

Coordination runs as it does in Go: every bot has a sibling child worker loop
that runs `task` subagents beside its own turns, so a parent that waits for one
never blocks it, and a parent that fails or is stopped cancels its descendant
tree. Child turns run Go's worker prompt in a fresh session (no client, open-work
or memory context) and record `subagent.started` / `subagent.finished` cards.
A direct chat offers `message_agent`, a group chat `handoff_agent`; a peer
request queues a `peer` turn in the target chat, records the delivery and its
`agent.messaged` activity, and the target's receipt starts the sender's
`follow_up` turn. A group handoff appends `Handed off to <name>.`, ends the
stage with outcome `handoff` and replaces the target's pending turn. Durable
tasks run through `manage_tasks`: a checkpoint seals the stage and the 15-second
scheduler queues the continuation from `tasks` when the thread is idle; the
context carries parked and `needs_review` tasks. The task-thread trio
`create_task`, `read_task` and `update_task` starts a task thread on the same
worker loop, whose worker prompt is Go's task context. `GET
/agents/{id}/history/{peerID}` replays a pair's explicit exchanges.
`TestRustServeCoordination` drives all of it through the model and compares
child runs and cards, the peer delivery and follow-up, the group handoff text,
the durable task row, the task thread and the peer history with Go.

The bot, group and output tools Go declares without deferral are ported.
`update_agent` patches the bot's own or a named bot's name, role, prompt,
workspace, avatar and task delegation, writing the `agents` and
`agent_definitions` rows and the `instructions.updated` card, and
`TestRustServeMgmtOutputTools` compares the stored profile and definition with
Go. `select_model` lists the enabled chat models, the bot's own and the
settings default, and is declared only while a provider offers models, as in Go.
`show_html` validates the card markup and size, saves the HTML under
`<data>/attachments/`, records its `attachments` row, publishes the part onto
the streaming reply, and makes the turn's outcome `artifact`; `attach_file`
copies one regular workspace file up to 128 MB into the same folder, records
its row and attaches it. The eval compares the card and file rows, the message
parts, the run outcome and the stored bytes with Go. `create_agent`,
`delete_agent`, `create_group_chat`, `update_group_chat` and `organize_chats`
are deferred behind `tool_search` in Go; Rust declares them directly so the
model can call them, and `tool_search` finds them by name.

Saved secrets and outbound API requests work in every roster turn. `request_secret`
posts a masked credential card and starts a fresh turn when the user answers it
through `POST /threads/{id}/messages/{msgID}/credential`, which seals the value
into `credentials`. `http_request` substitutes `{{secret:name}}` and
`{{vault:id:field}}` in its URL, headers, body and basic auth only at the origin
the value is bound to, refuses an unbound origin and every supplied value's URL-
and JSON-escaped forms from the response body and headers. `list_secrets`,
`forget_secret` and `write_secret` (an owner-only `0600` file, never the value in
the result) round out the secret tools. `TestRustServeSecretsWatch` compares the
card flow (a posted card, a sealed credential, no leak into chat), the bound and
refused requests, and the content-watch worker with Go: a due watch polls every
15 seconds under admission, four at a time, bounds the response to 1 MiB of UTF-8,
selects `jsonPointers` or extracts visible HTML and plain text, and its first
reading is a quiet baseline. The `manage_routines` schema and the watch input now
agree on `jsonPointers`, so a watch the model creates actually selects its
pointers. Go's vault tools (`vault_list`,
`vault_manage`, `vault_import`, `vault_request`, `vault_write`, and
`vault_reveal`/`vault_fill`/`vault_passkey` refusals) are declared and dispatched
too, backed by `polymux-vault`; `vault_reveal` refuses, and fill/passkey refuse
without an attached Chromium page. As with `manage_projects`, Go defers these
vault tools and the non-request secret tools behind `tool_search`; Rust declares
them directly, the same deliberate divergence, and unit tests cover them.
`tool_search` is the host-side discovery aid described above, so the prompt
carries both its guide and the vault guide.

Direct sends take `replyToID` and `replyPart` in every mode, store Go's reply
context and give the model Go's quote block ahead of the message.
`TestRustServeQuote` compares the refusals, replay, stored message and block.

`TestOctetExactRequests` compares the entire provider JSON body apart from
the generated UTC clock. As a negative control, point `POLYMUX_OCTET_HOST`
at the stock [`octet-host` v0.10.10](https://github.com/skaft-software/octet/releases/tag/v0.10.10).
In the 0.10.7 baseline, the stock host joined plain user parts, added `max_completion_tokens`, and omitted
`store: false`. The Rust worker refuses hard ceilings rather than relying on
a provider limit it does not send.

The earlier `c2ce97a` Octet socket prototype on `cvmac` reduced streaming
footprint at 50 sessions (49.2 vs 61.8 MiB) and increased full-turn CPU (2.09 vs
1.74 s) against **PiG 0.9.0 RPC**, not embedded Polymux. It creates a new
session per connection with a fixed workspace and no extensions. The follow-up
32 ms batching cut bytes but raised combined CPU, so neither socket nor
batching is part of this fixture. No Polymux speedup is established.

`TestOctetHostTool` exercises one Go-hosted tool through the worker: the
model calls `side_effect`, Go executes it once, the result reaches the next
model request, and both engines finish with the same text. The worker refuses
tools without an explicit schema and keeps unknown effects unsafe to replay.

`TestOctetPersistedToolHead` stops a turn after its tool result, then opens a
new worker on the same JSONL head and continues without appending a user
message. The resumed model request carries the original tool result; the tool
does not run again.

`TestX2Octet` runs the real server and its eval harness on the Rust worker. It
records one `side_effect`, holds the next model call, restarts the server, and
resumes from the saved tool result. The tool runs once, the resumed request
carries `effect-ok`, and exactly one assistant reply completes.

`TestX2ProcessKill` runs the same turn in a child server process, waits for the
held model call, kills the server and worker with SIGKILL, then starts a fresh
server on the same data. The side-effect file contains one line, the resumed
request carries `effect-ok`, and the run completes. The adapter is test-only
(`apps/server/evals/octet_fixture_test.go`); `resumeReady` recognizes an
`octet:` JSONL path only for this experimental backend. The actual desktop and
server binaries and every other eval remain unverified on Rust.

### External agents (ACP)

[`apps/rust/server/src/acp`](../apps/rust/server/src/acp/) ports
`apps/server/internal/acp`: the registry of launchable agents with its cached
copy and installed-command scan, launch resolution (an installed binary, then
npx or uvx, then a checksum-verified download and unpack), and the stdio
JSON-RPC 2.0 client that drives one session (`initialize`, `session/load` or
`session/new`, `session/prompt`, `session/update` notifications, permission
requests, and `session/cancel`). A child task the `task` tool marks `external`
runs on that agent instead of the model: its streamed text and tool activity
become the child's reply, and the tool's `agents` action lists the registry.

The unit tests mirror Go's `acp` package: a test binary re-executes itself as a
scripted agent (the same trick as Go's `acptest`) to check streamed text and
tool deltas, permission selection, session load and fresh fallback, a cancelled
turn that writes a marker when `session/cancel` arrives, a crash, and session
close; a loopback HTTP server stands in for the registry and for an agent
archive, covering detection, launch preference, environment, checksum refusal
and unpacking paths that leave the agent's folder.

`TestRustServeACP` compares both servers with the delegated command set to the
evals test binary, which serves ACP in place of running tests. It covers a
delegated task (child `completed`, its `Read file` tool row and the agent's
text in the reply), an agent that exits mid-turn (child `failed`), the
`external.agent`/`external.command` and newline refusals reaching the model's
transcript, and a Stop that sends `session/cancel` and ends the child
`cancelled` with its partial reply.

The agent's prompt is Go's: the peer roster and the child framing, the task, and
each attachment as `Attachment <name>:` and its extracted text (the bare name
when none was extracted). Its session opens in the child's worktree when the bot
has a workspace, else under `data/acp/`. A failed run stores the agent's own error text
(redacted and cut to 1 KiB, as Go's `redactError`), and an agent that ends its
own turn as cancelled is a cancelled child, both pinned by `TestRustServeACP`
with a fixture that echoes its working directory and prompt. Registry archives
unpack from `.zip`, `.tar.gz`/`.tgz` and `.tar.bz2` or as a bare executable.

Divergences from Go: the Rust serve opens one agent session per turn instead of
reusing the actor's session, so it never reopens a saved `acp:` session, and
child tasks are the only external runs it starts (the only way an attachment
could reach an agent is a child task's text, so extraction is unit-tested
rather than driven end to end). The `agents` action needs the live registry, so the differential test leaves it
to the unit tests.

Before switching any defaults, the replacement must also preserve existing
history, steering, cancellation in supported flows, approvals and effect
replay, MCP/codemode, provider routing and fallback, and compaction. Measure
[performance](benchmarks.md) only after those behaviors pass on both engines.

### Live voice consultation

`POST /threads/{id}/voice` now runs Go's live consultation instead of the
shell that only validated and deduplicated the task. The route keeps Go's
checks: a direct or task thread, a bounded task ID and text, one shot per task
ID in a channel of 4096, at most sixteen consultations at once, and a ten
minute bound. A conversation whose roster is not running still answers with
Go's `voice_task` failure, since no worker can open a session there.

`apps/rust/server/src/octet/private.rs` runs the private turn: a fresh Octet
session in the profile's `octet` directory, deleted afterwards, Go's voice
role appended to the prompt, and the tool set `voice.go` assembles (`send_to_user`,
`message_agent` with the private schema, the history, work, routine, memory,
sidebar, card, file, secret, vault and `tool_search` tools). Only declared
tools run, so a bot cannot reach a management tool the turn never offered.
`apps/rust/server/src/serve/voice.rs` owns Go's `voiceWork`: the task queue a
consulted bot extends with `request`/`question`, the private `result`/`status`
notes, the shared output budget, one published message per tool-call identity,
and `stopVoices`, which cancels a deleted bot's consultations and waits for
them before the bot is erased. Each task stores a private run
(`voice-job:<work>:<bot>`) that never enters the chat journal, and the answer
is Go's `{"text": "<json array of agentID, name, text>"}`.

`TestRustServeVoiceLive` compares both servers on one live consultation: the
prompt carries the voice role, the tool set omits `ask_user`, `set_status`,
`react_to_message`, `handoff_agent` and the task tools, `send_to_user`
publishes one `voice-publish-*` message into the chat, the private run settles
completed with outcome `reply`, the answer is Go's JSON, a replay answers 409,
and an unknown thread, a group chat and blank text are refused.

Deliberate divergences: the published message's event is a `message.done`
carrying the row, where Go writes `message.end` naming only the id; a card
published from a consultation is filed under the run id rather than Go's
`voice-publish-*` id, because the card tool keys artifacts by its message; the
port declares the secret and vault tools directly instead of deferring them
behind `tool_search`, as the roster turn already does, so `manage_projects`,
`manage_triggers` and those tools appear in the tool list where Go leaves them
deferred; the JSON reply is encoded without Go's HTML escaping of `<`, `>` and
`&`; and Go's per-task resource gate is a no-op here because its key is unique
per consultation.

### Provider device-code logins

The [Rust sign-in engine](../apps/rust/server/src/serve/provider/login.rs) runs
PiG's RFC 8628 device flows for `kimi-coding`, `meta`, `xai` and OpenAI's
headless method over one polling state machine: the server's interval (five
seconds when it sends none), `authorization_pending` keeps polling, `slow_down`
widens the interval or takes the one the server reports, the deadline ends the
flow, and cancelling ends it through the sign-in route. Each flow surfaces its
code as a `device_code` event, and the credential is persisted by the same
sign-in path as the other providers.

Radius stays unsupported on purpose. PiG's radius provider advertises OAuth but
carries no login, so `{"type":"radius","auth":"oauth"}` starts and ends at once
in both runtimes; `CreateRadiusOAuth` has a device flow, but nothing in the
server reaches it.

A sign-in that ends after cancellation reports "Sign-in cancelled." whatever
error its flow raised, which is how PiG's `awaitModelsOperation` reports a
cancelled operation. The server applies that rule once, in `run_flow`.

`TestRustServeProviderDeviceLogin` points `KIMI_CODE_OAUTH_HOST` at a loopback
device server and compares both binaries on the device code and its event, one
pending poll, one slow-down poll, the stored credential, a cancelled sign-in,
radius's immediate failure, the OpenAI Codex method prompt, and every request
the fixture received (path, form body, headers). The other three providers'
hosts are hardcoded in PiG, so pointing them at a loopback would make both
binaries reach the real service; their poll steps are covered by the crate's
unit tests instead.

```sh
cargo test --manifest-path apps/rust/server/Cargo.toml --bins serve::provider::login
POLYMUX_GO_SERVER=... POLYMUX_RUST_SERVER=... POLYMUX_OCTET_HOST=... \
  go test -count=1 -v -tags sqlite_fts5 ./apps/server/evals -run '^TestRustServeProvider'
```

Deliberate differences: a stored credential keeps the Rust codec's refresh-first
key order where PiG writes what its provider built (kimi access-first, meta
refresh-first). `openai` signs in with ChatGPT, as PiG's registry does (a client
OpenAI registers per sign-in, kept as `clientId` and used by every refresh,
with the `scopes` granted and a three-minute margin), and `openai-codex` keeps
the method prompt and now requires and stores the `accountId` claim. The
callback pages are Rust's own plain pages, not PiG's HTML.

### Workspace and shell tools

[`octet/tools/workspace.rs`](../apps/rust/server/src/octet/tools/workspace.rs)
ports PiG's `durable/tools` `read`, `write`, `edit` and `bash` with the same
declarations. A turn offers the tools its bot configured, and paths resolve
against its folder exactly as Go's node execution environment resolves them:
`~`, `~/`, `file://` and relative paths, cleaned lexically, with no other
confinement. Without a named workspace the folder is `data/agents/<agent>`,
created `0700`; a named workspace is checked out per conversation (below). `bash` runs `/bin/bash
-c` in its own process group with the bot's proxy and SSH environment, so
`{{secret:name}}` is filled and redacted for its bound origin and a stop
reaches the command and everything it started. Tool results carry Go's own
text, including the `(no tool output)` placeholder and the `<harness>` block a
nonzero exit or a timeout appends.

A successful `write` or `edit` of `SKILL.md`, `AGENTS.md`, `CLAUDE.md` or
`GEMINI.md` reports `skill.saved` or `instructions.updated`, as Go's
`fileActivity` does. Go's durable deltas carry no tool arguments, so its
`fileActivity` never actually fires; the Rust turn can see them and does.

[`serve/diffcard.rs`](../apps/rust/server/src/serve/diffcard.rs) ports
`diffcard.go`: after a non-isolated, non-created turn finishes in a named
workspace, the checkout is diffed against `origin/dev` (else `origin/main`) and
published as a `Changes.html` card on the thread, on a group's thread too.

[`octet/worktree.rs`](../apps/rust/server/src/octet/worktree.rs) ports
`packages/runtime/workspace.go`. A bot's tools, an external agent's session
and the diff card all use `data/worktrees/<agent>--<scope>`, a detached
checkout of `origin/dev` (else `origin/main`, else origin's default) made after
`git fetch origin`. The scope is the agent for a direct chat, the group thread
in a group, `child-<sha256 of the run ID>` for a child, and the conversation for a routine,
review, event or task run.
An existing checkout is reused only when it belongs to the same repository and
is detached again if it was attached. A folder that is not a repository ends
the turn as Go does: code `workspace`, summary `Repository unavailable`,
message `Can't open repo: git fetch origin: ...`. Deleting a bot or a group
removes its clean checkouts, `<id>--child-*` and `<id>--peer-*` included; one
with uncommitted files or commits that never reached dev or main stays.

`find` and `ls` are declared before the other tools, as Go registers them.
`read` returns images (still PNG, JPEG, GIF, WebP and BMP whose header
fits 2000x2000 and 4.5 MiB of base64, otherwise a text note) and Go's
truncation markers, `edit` matches fuzzily (NFKC, smart quotes, dashes and
spaces, trailing whitespace) with Go's error text, and `bash` keeps the full
output of a long command in `pi-output-<uuid>.log` under a temporary folder and
reports it in the `<harness>` block with the dropped line and byte counts. The
worker's text cap is 64 KiB so Octet does not clip what these tools already
bounded to 50 KiB, and a tool result can carry images, which the worker hands
to a vision model (`imageInput` in `model.json`); a model without vision sees
Go's `(tool image omitted: ...)` line.

`TestRustServeWorkspace` compares both servers on the four tools: declared
names, schemas, `write`/`edit`/`read`/`bash` results, the failing-command
block, a `curl` through the secret proxy (filled on the way out, `[redacted]`
coming back) and a `sleep 30` ended by `POST /threads/{id}/stop`, whose process
group dies before its next command can run. `TestRustServeDiffCard` compares
the published card's attachment, extracted text and message. `TestRustServeAgentTools`
runs about fifty scripted calls of `find`, `ls`, `read`, `edit`, `write` and `bash` on both servers and
compares the declared order and schemas, every result the model sees, and the
spill file's size and hash; `TestRustServeWorktree` compares the checkout
path, an unusable repository and what deletion keeps; `TestRustServeReadImage`
checks, on Rust alone because Go ignores `imageInput`, that a vision model is
sent the image. All skip unless
`POLYMUX_GO_SERVER`, `POLYMUX_RUST_SERVER` and `POLYMUX_OCTET_HOST` are set:

```sh
go test -count=1 -v -tags sqlite_fts5 ./apps/server/evals \
  -run '^TestRustServe(Workspace|DiffCard)$'
```

Divergences left by the first pass, and what closed them:

- An assigned task's diff card: `TestRustServeTaskDiffCard` creates a task thread
  from a bot with a workspace, runs the task's turn (an edit through `bash`, then
  `update_task`) and compares the card on both servers. Both publish it on the task
  thread from the checkout named for that thread, with the same attachment and
  text. Rust already did; the test pins it. (Go's `task` trigger, a durable task
  continuation, runs isolated and publishes none, as Rust.)
- ACP sessions: Go opens one session per external run. External agents only run
  as children, a child is isolated, and an isolated turn never loads or saves a
  session path, so the `session/load` branch is not reachable from a Go server and
  one session per run is Go's rule; Rust does the same. Go's `task` tool sends
  the child its prompt as text only (`Store.Spawn` builds one text part), so no
  child can carry an attachment and the attachment blocks are covered by the
  unit test of `prompt` rather than end to end.
- Checkout reuse: Go calls `Ensure` only when a session opens (a reused session
  keeps its folder), so the reuse check runs once per open session. Rust now
  keeps the same table: a conversation's turns reuse the open session's checkout
  until the bot's stored definition or model changes, an introduction closes it,
  and an isolated turn never keeps one. `TestRustServeCheckoutReuse` removes the
  checkout between turns: both servers' second turn runs `bash` against the
  missing folder (Go's text, `Working directory does not exist`, now also
  Rust's) and do not recreate it, and after a configuration edit both fail the
  next turn on git's registered-but-missing worktree. The reuse key also covers the revision, MCP scope, device set and connection health (closer 1).
- Cancel during the checkout: git runs in its own process group and is killed as
  soon as the turn's Stop trips, and the step fails like Go's
  `git fetch origin: context canceled`. `TestRustServeCheckoutCancel` points
  origin at an ssh command that never answers, sends Stop and compares the run
  (cancelled, `stopped`), the reply, and that the turn ends at once; before the
  change Rust's fetch kept running and the server did not shut down. The checkout is
  registered with `track_run`, so a thread Stop and a run cancel both reach it.
- `ls` collation: the collator is a port of Go's x/text in `apps/rust/collate`, generated by
  `apps/server/tools/lscollategen`. `TestRustLsCollationEveryCodePoint` and `TestRustLsCollationRandomNames`
  compare Rust's order with Go's for every code point and for random names. Go skips names that are not
  UTF-8 (its stat after the Node-style decode misses them) and Rust skips them too; such a name cannot be
  created on APFS, so only a Linux run could exercise it.
- Checkout reuse follows the same keys as Go (see Integration status).

`find` needs `fd` on the path, as Go does.

### Live Stop

`TestRustServeStopLive` runs one scripted conversation through Go and Rust for
a direct chat and a group chat, each with the model still answering and with a
`bash` command running, and compares what is left behind: the run settles as
cancelled, the stopped reply ends as an error with no streamed text, the command's
process group is gone, a message queued behind the stopped turn survives a plain
Stop and runs after it, and the next provider request carries the same history
(the stopped prompt kept, the aborted partial dropped, and an unfinished tool call
answered with Go's `[error] Tool bash was aborted` result). Three gaps it found:

- A stopped reply kept the text it had streamed; Go ends it empty. `end_run` now
  clears the parts of a reply a Stop closes.
- A tool call left unresolved by a stop was repaired on the next turn with Octet's
  crash text ("indeterminate after restart"). The worker takes
  `abort_pending_tools`, set when the previous run for that thread and agent was
  cancelled, and records the call as aborted instead. A crash keeps Octet's text.
- Only the shell was cancelled; any other host-side tool kept running to its end
  while the worker was already dead. The turn now races each host tool call
  against a per-run cancel that a thread Stop or a run cancel trips, so the tool
  future is dropped as Go cancels its context. A unit test covers the registry;
  no eval has a slow non-shell tool to hold open.

Group Stop is no longer refused when the server runs without a roster, so an
imported Go database's group thread answers 200 as Go does.

### Integration status

`fix/rust-parity-fin` is `fix/rust-parity-int` plus the closer branches c1, c3, c5, c2, c7, c11, c6, c9, c12, c14,
c10 (which carries c4) and c13, merged in that order. `octet.patch` was regenerated from the merged Octet tree
with build.sh's own diff flags and applies to a fresh clone; the host is built fresh from it. On an arm64 Mac,
with the Go server (`-tags 'sqlite_fts5 polymux_test_gateway'`, `-X main.buildSHA`), a debug Rust server built
with the same `POLYMUX_BUILD_SHA`, and that host, every `^TestRust` eval passes.

Gate results (this branch):

- Full `^TestRust` with the debug build: runs 3, 4 and 5 clean (145 passing and 17 skipped without the Radius
  gateway variables, then 148 and 14 twice), and runs 6 and 7, on the final server code with the launchd and
  packaged-app variables set, clean (158 passing, 4 skipped each). Skips are opt-in only: the Swift wire probe (`POLYMUX_SWIFT_PROBE`), live Iroh
  (`POLYMUX_DUMBPIPE`) and the release-only gates when run against the debug build.
- Release, launchd and app gates (`TestRustReleaseUpgradeGate`, `TestRustReleaseDrain`, `TestRustServeLaunchd*`,
  `TestRustServeApp*`, `TestRustCLICommands`) with release binaries and ad-hoc signing: two clean runs
  (all pass, one skip: `AppTunnelPairing`, which needs `POLYMUX_DUMBPIPE`).
- The six `linux` evals (registry, multi_bot, first_bot, mixed_restart, provider_discovery, provider_key) ran in a
  disposable colima VM (Debian, arm64, built from this tree) and pass, including the registry subcase for a
  structured credential with a raw key present (both servers refuse it).
- `cargo build/test --locked` and `cargo fmt --check` for every crate; `git diff --check`; `go vet`.
- Both build kinds are needed: `TestRustServeSignedInChat`, `LongTurn` and the host-update fixture pauses
  only exist in a debug build; the release gates need a release build. Both take the Go binary's
  `POLYMUX_BUILD_SHA`.

Closed per closer (from their commits and evals):

- c16: Go's per-host provider limiter (`TestRustServeProviderLoad`); equal window estimate and clamp after a
  reconfiguration (`TestRustServeConversationID` compares every cap); the Linux-only evals and the raw-byte
  `ls-bytes` cases run on Linux. Gate on the final tree: the full `^TestRust` three times (run 1 passed with no
  counts kept; runs 2 and 3: 152 passing, 14 skipped, 0 failed), the server crate's 249 unit tests and the worker's 11.

- c1: session revisions counted like Go; steer-aware stop; slow host tools stopped like Go (pipe read refused,
  tool chips kept on a stopped reply, only what was running is stopped); a session reopens on the same keys as
  Go (revision, model, MCP scope, device set, connection health).
- c2, c7: Radius behaviour pinned in both servers; PiG's callback pages and statuses; signed-in providers get
  PiG's request bodies, the sign-in is refreshed before every request, Anthropic's `?beta=true` is carried by the
  patch, a stored API key is accepted on built-in providers; PiG's failure mapping, wrapped instructions and
  output-cap clamp; ChatGPT callback answers replayed against Rust.
- c3: the pending-update notice, per-request memory, `--public-url` and the pairing transport, Bonjour as Go
  advertises it, device certificate comparison.
- c4: vault agent tools, Chromium fill and passkeys; KeePass field order, history attachments and KDBX version kept
  through merges; DSA keys proven refused by both servers; tool_search pinned to Go's BM25 and deferred tools kept
  out of the prompt.
- c5: `ls` collation ported from x/text (every code point compared).
- c6: a mid-turn message reaches the running worker; manage_projects and manage_triggers deferred behind
  tool_search in Go's declaration order (kept alongside c14's rank); host tool calls named by the model call id;
  an unknown MCP binding fails the turn like Go. The per-session `.tools` sidecar is kept instead of c4's
  in-memory loaded tools.
- c9, c12: codemode engine under wasmtime, MCP tools through codemode, argument checks, schema validation like
  pi-schema, plugin tools; a script that pauses and a long nested call or bash command that leave the turn when a
  message waits; gate plugins asked before every tool call; MCP sessions closed where Go closes them.
- c10, c13: Go's argument validation and coercion, refusals of malformed or unavailable tools, lone surrogates and
  overflowing numbers; manage_integrations, install_plugin, generate_image and generate_video with journaled jobs;
  tool_search word splitting like Go's ICU segmenter.
- c11: host-owned retry, wait and fallback chain for registered bots; per-reply usage and a usage anchor for the
  window estimate; thinking on custom providers; ChatGPT paste verdicts and per-wire refusal text.
- c14: pi-schema's three coercion passes and exact multipleOf (5000-case Go golden corpus); a gate plugin's ask
  reaches the person as an approval card; child and peer turns send what Go sends.
- Stream 7 (Keychain): no eval or test reaches the login Keychain (see the guard below).

Fixed while integrating: the voicing-reminder strip accepts both key orders (it had left twelve Octet evals
failing); a failed codemode script is returned as its own text, as Go does; a resumed run clones its callback
context; a plugin gate reply is read as Go reads it (one U+FFFD per invalid byte, `TestRustServeGateBadBytes`,
which fails on the old code); a message sent while the server drains is queued, and one sent during a turn is a
steer, as in Go (`TestRustReleaseDrain` and the handback gates); the shell-detach eval recorded its job note
before the turn ended and raced the provider request; the provider-key refusal eval listed providers without
connections, which startup migration (as in Go) rewrites. Rebuild the worker after any patch change.

One-off failures traced: `TestRustServeStopTools` (the "child finished its command: false" note is only the last line
of the failure output) flakes on the c15 base too, under CPU load (4 of 26 runs), because Go's own `http_request`
tool reports a stopped call as "API request failed" instead of "Tool http_request was aborted" when the transport
sees the cancel first; the eval now compares the two spellings as one. `TestRustServeHTTPS` takes about 20 s (three
refusal subtests retry six TLS connections at about 6.6 s each) and `TestRustServeGateAsk` about 11 s; neither
hung in 12 loaded runs each and 20 quiet runs of GateAsk, so the two earlier looking-hung attempts have no cause
beyond load and the retry schedule.

Cannot be verified here (input needed):

- Developer ID signed release, launchd and app gates and notarization: need the owner's direct approval to use the
  identity (ad-hoc gates pass).
- A decision on the 36 Oct-24 login-Keychain vault items; the legacy-item move is covered only with a fake
  `security` command.
- Live OAuth sign-in and refresh on Copilot, Kimi, Meta, xAI and other hosts (an account for each); a real
  ChatGPT paste; a real provider outage (the Radius gateway fixture stands in).
- A real llama-server with a working media path; real image and video generation provider keys. `TestRustServeMediaEmbeddingReal`
  (opt-in, `POLYMUX_REAL_LLAMA_URL`) ran both servers against a real llama-server with a Qwen-VL projector (a Prism
  llama.cpp fork on aorus, CPU only, `--embeddings --pooling mean`). That server answers HTTP 500 to the
  `[{"content":[typed parts]}]` input Go and Rust both send for media (it only takes
  `{"prompt_string":"... <media marker>","multimodal_data":[base64]}`, the marker coming from `/props`), so both fall back
  to text, the red/blue probe sees identical vectors and media stays off in both. Requests, stored vectors (bit-exact),
  probe verdict and `recall_history` (semantic and keyword) agree between Go and Rust.
- Live Iroh (`POLYMUX_DUMBPIPE`) and the Swift wire probe (`POLYMUX_SWIFT_PROBE`).
- Invalid-UTF-8 file names in `ls`: `ls` decodes them as Node and Go do (one U+FFFD per ill-formed subpart,
  unit-tested with raw bytes). APFS cannot hold a raw invalid-byte name, so on macOS the live `ls-bytes` cases of
  `TestRustServeAgentTools` list only the valid names. They ran on Linux (a disposable colima VM, whose Docker
  runs a `golang:1.27-bookworm` Debian arm64 container; everything was built in the container from this tree: the Rust server, the Octet host from `octet.patch`, the Go server and
  the evals) with the raw-byte files created, and Go and Rust agree, so no further fallback was needed. The six
  `linux` evals, `TestRustServeProviderLoad` and `TestRustServeConversationID` pass there too. The evals
  package needs two constants (`voiceReminder`, `scriptedCall`) that only darwin-tagged files define; the VM run
  supplied them from a scratch file.

Still differing:

- Conversation-id digits: Rust keeps a ledger of Go's shared record counter (`mints.rs`), and
  `TestRustServeConversationID` compares every conversation number against Go's durable store across 10, 100, 1000
  and a restart, plus the output cap of every request, now including the first request after a reconfiguration
  (a bot's first turn after its intro, fewer tools, more tools). The ledger also remembers what each conversation
  showed the model (instructions, tool names and declarations) and plans the change as Go's `planSections` and
  `planTools` do; the worker anchors the estimate on the last reply and counts that planned entry after it, as Go
  does. The estimate, the clamp and the request body are equal: Go keeps every configuration change as its own system
  message and sends all of them on every later request, and the worker now does the same. It keeps a log beside the
  session (`<session>.system`): the first request declares everything, and each later turn replays the log and plans
  the change as `planSections` and `planTools` do (a changed declaration removed and declared again, a reorder removing
  and declaring every tool), adds it once per host run (`config_run`) and inserts every entry behind the message that
  was last when it was made. A turn that names no run (an isolated child or routine turn, a routing or voice call)
  keeps no log file, and a PiG import removes a log left at its path. `TestRustServeConfigChangeBodies` compares whole
  request bodies, instructions text included, across a bot's first turn after its intro, a tool change, no change,
  fewer, more and reordered tools, a switch to another provider (Radius offers one usable model, so the model id stays
  `balanced`, and the two bodies are equal), a tool step across a change and an instructions change,
  with the peer roster (random ids, random order) the one thing blanked. The eval no longer drops `manage_projects`,
  `manage_triggers` or the task description from the bodies it compares. Not compared: a conversation Octet has compacted
  (the log is then collapsed to one baseline at the start, as PiG's first `PlanSystemEntries` branch writes one, but no
  eval reaches a compaction), and a Go conversation Rust takes over (its log starts at the first Rust turn). The
  ledger no longer counts tools still deferred behind `tool_search`, which had made its removed list longer than Go's.
- Provider load: Go's per-host in-flight limiter (`providerLoad`) is ported (`octet/load.rs`) as a host-mediated
  slot protocol. A worker that advertises `features.provider_slots` asks the host for a slot (`slot`) before each
  model request, from the `fresh_source` seam, so the wait has no 5 s hook timeout and is inside the 30 s
  first-event timer as in Go; the host replies `{"type":"slot"}` once admitted. The worker reports the response
  status (`slot_status`) and the end of the stream or run (`slot_end`). The host applies Go's arithmetic: no limit
  until a host answers 429, 503 or 529, then `max(1, inflight/2)`, each success while limited adds one and 64
  lifts it, a 2xx holds its slot until the stream ends, a non-2xx or no response leaves at once, waiters wake
  together. The map is process wide, keyed by the URL's host and port. `TestRustServeProviderLoad` drives twelve
  bots through a loopback provider that holds streams and answers 503 past five, and compares the per-step
  arrival profile of Go and Rust (it fails on the previous build).- The task tool's description lists the installed external agents, and the ACP registry fetch decides that list by
  timing: in the conversation-id eval the two servers differed by that text alone (a 47-token cap difference), so the
  eval keeps both offline. Rust now also shares one registry (and its five-minute scan) across the turns of a
  process, as Go's single registry does. Go plans tools by full declaration, so a registry refresh in mid-conversation
  changes the `task` description and is a configuration entry in Go, and Rust now records it the same way: the ledger no
  longer blanks the description. Go declares its tools when a session opens and a turn on an open session keeps them,
  so the new text reaches the model only when the bot's revision, model, MCP scope or devices change, the server
  restarts, or an introduction runs; Rust keeps the text per open session on the same keys (`decide_installed`).
  `TestRustServeRegistryRefresh` serves a local registry that answers when the test lets it (debug builds of Rust and
  `polymux_test_gateway` builds of Go honour `POLYMUX_TEST_REGISTRY_URL` for a loopback address) and a fake agent on
  PATH, and compares whole bodies before the refresh, with the session still open, after a revision, and after a restart.
  The other evals point both servers at an unreachable registry (`offlineRegistry`) in place of the earlier
  `HTTPS_PROXY` workaround. Fallback notices and requests per request versus per attempt are compared against Go
  (`TestRustServeFallbackRequests`: tool steps on a replacement, switches after one or two tool calls, a blip after
  a tool, the next turn) and match; the 30 s first-event timeout is exercised by the Radius outage eval.
- A resumed run's approval card is compared live against Go (`TestRustServeApprovalResume`: stored answer, closed
  card refusal) and matches.
- Vault: Rust writes KDBX 4.1; the vault's outbound-request tools stay as c4 left them.
- Callback pages for device sign-ins in an unsupported host are Rust's own plain pages; `move-worker` and
  `handback-fixture` are replaced by the in-process move and say so.

### Keychain guard

No eval or unit test may touch the macOS login Keychain. `POLYMUX_KEYCHAIN_BACKEND=file` keeps provider and vault
secrets in owner-only files in Go (`providers.FileBackend`, always on inside a Go test binary), the hub plugin
and Rust (`apps/rust/.cargo/config.toml` sets it for `cargo test` and `cargo run`). With it, the Octet-era
mover skips Keychain items too. The evals' `TestMain` sets it for every server and CLI it spawns, points
`POLYMUX_SECURITY_BIN` (honoured only with the file backend) and a `security` on PATH at a stand-in that
records the call and fails, and fails the run if the stand-in was ever called
(`TestRustKeychainGuardCatchesSecurity`, `TestRustNoEvalReachedKeychain`). A new spawn that builds its own
environment must add `guardEnv()`.
