# Experiments

Experimental work lives on `experimental/*` branches so `dev` and `main` stay free of it. The commit guard only allows commits on `dev` or a detached HEAD, so work on a branch in a detached worktree and move the branch to your commit with `git branch -f experimental/<name> HEAD`. Nothing here ships until it is deliberately merged.

| Branch | About |
| --- | --- |
| `experimental/tauri` | A work-in-progress Tauri port of the app. |
| `experimental/kmp` | A Kotlin Multiplatform client and shared Compose Multiplatform UI in `apps/kmp/` for Android, iOS, macOS, Windows and Linux, generated from `contracts/`. |
| `experimental/dreaming` | Ambient ingestion through an attention filter, short-lived impressions, and dreaming that turns goals and references into ideas, replayed over past repository days. See [Proactivity](proactivity.md). |
| `experimental/rust` | Ports Polymux to Rust in parity-tested slices, starting with Octet as a replacement for embedded PiG. No default changes yet. |
| `experimental/canvas` | Native graph and board prototypes, separate from the Canvas plugin's packaged workspace. |
| `experimental/menubar-notch` | An optional menu bar icon listing recent and working chats, and a pill around the MacBook notch while bots work (`apps/Polymux/Sources/StatusBar/`). |

Add a row when you start a new experimental branch, and remove it when the branch is merged or deleted.

## Rust

The existing Polymux build is the reference. A replacement must preserve
public APIs, saved state, and user-visible behavior on the same platforms
before it can take over. Port behavior first; compare performance separately.

### Octet runtime

The [runtime fixture](../packages/runtime/octet_parity_test.go) compares Octet
native-host 0.10.7 with the PiG 0.7.0 library Polymux embeds. Both get the same
scripted, loopback-only provider. Octet uses a fresh home, no tools or workspace
context, and can reach only the fixture's port. Use a trusted binary: the
process has a network sandbox, not a filesystem sandbox.

On macOS, use `octet-host` from the [v0.10.7 release](https://github.com/skaft-software/octet/releases/tag/v0.10.7):

```sh
export POLYMUX_OCTET_HOST=/absolute/path/to/octet-host
cd packages/runtime
GOWORK=off go test -count=1 -run '^TestOctet(TextSession|Abort|RejectsUnsupported)$'
GOWORK=off go test -count=1 -run '^TestOctetExactRequests$'
```

The first command checks final text, per-turn tokens, reopening a completed
conversation, live Octet text before settlement, and aborting a held stream.
The fixture refuses PiG conversation IDs, ephemeral definitions and empty
input rather than silently changing their behavior.

The second command is the request-parity gate and **fails on stock Octet**,
even after matching the system prompt. It compares the entire provider JSON
body (ignoring only the generated UTC clock). Octet joins plain user parts
into one string, adds `max_completion_tokens`, and omits PiG's `store: false`.
Treat those as behavior differences, not fields to ignore.

The earlier `c2ce97a` Octet socket prototype on `cvmac` reduced streaming
footprint at 50 sessions (49.2 vs 61.8 MiB) and increased full-turn CPU (2.09 vs
1.74 s) against **PiG 0.9.0 RPC**, not embedded Polymux. It creates a new
session per connection with a fixed workspace and no extensions. The follow-up
32 ms batching cut bytes but raised combined CPU, so neither socket nor
batching is part of this fixture. No Polymux speedup is established.

The next gate is exact model requests through a Rust embedding and the real
server's `TestX2PersistedToolResult` eval: one Go-hosted tool call, one effect,
one reply after a controlled restart. Test a process kill separately. Before
switching any defaults, the replacement must also preserve existing history,
steering and cancellation, approvals and effect replay, MCP/codemode,
provider routing and fallback, and compaction. Measure [performance](benchmarks.md)
only after those behaviors pass on both engines.
