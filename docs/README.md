# Developer guide

Start here for a quick map of Polymux and its documentation. These docs explain how the codebase fits together; follow the links when you need more detail.

## The big picture

Polymux is a native macOS and iOS client for AI agents running on your own server. The Rust server runs agents and owns the data; the app connects to it through a shared API. The Go server remains as the parity reference for evals and benchmarks. The website is a separate project, not the app client.

Read [Architecture](architecture.md) first for the boundaries every change must respect.

## Repository map

Paths below are relative to the repository root.

| Directory | What lives here |
| --- | --- |
| [`apps/Polymux/`](../apps/Polymux/) | SwiftUI app, platform integrations, and app-specific tests. Start with `Sources/Views/` for screens. |
| [`apps/rust/`](../apps/rust/) | Rust server, Octet worker, and shared crates that ship as Polymux. `server/` is the CLI and HTTP server; `runtime/` builds the worker; parity evals live beside the Go reference in `apps/server/evals/`. |
| [`apps/server/`](../apps/server/) | Go reference server and CLI, kept on `dev` for parity evals and benchmarks. `evals/` checks agent behaviour against both servers; `bench/` scores quality, speed and cost against a real model. |
| [`apps/site/`](../apps/site/) | Public website and user-facing documentation. |
| [`packages/`](../packages/) | Reusable Go backend modules (`runtime`, `memory`, `vault`, `search`) and shared Swift app code. See [Backend packages](packages.md) for backend usage and boundaries. |
| [`contracts/`](../contracts/) | Shared API schema and code generation for the server and clients. |
| [`plugins/`](../plugins/) | The official plugins and the scripts that package them. See [Plugins](plugins.md). |
| [`scripts/`](../scripts/) | Build, run, test, installation, and delivery commands. |
| [`e2e/`](../e2e/) | UI test flows and fixtures. |
| [`.agents/skills/`](../.agents/skills/) | Task-specific guidance and helper tools for coding agents. See [Project skills](skills.md). |
| [`docs/`](./) | Developer overviews and focused references, indexed below. |
| [`.github/workflows/`](../.github/workflows/) | CI checks and release workflows. |

Generated output is separate from source: `.build/` holds caches and local build staging, root `dist/` holds app/server distribution artifacts, and `apps/site/dist/` holds the built website.

## Documentation index

| Document | Read it for |
| --- | --- |
| [Architecture](architecture.md) | Server/client responsibilities, ownership, privacy, dependency rules, and the prompt-layer hierarchy. |
| [Backend packages](packages.md) | Reusable Go backend modules, import examples and product adapters. |
| [Project skills](skills.md) | Available coding-agent skills, what they do, and when to use them. |
| [Development delivery](development.md) | Development-channel builds, deployment, TestFlight, and delivery status—not general local setup. |
| [Vault](vault.md) | Credential handling, private cards, secret references, and security boundaries. |
| [Experiments](experiments.md) | Experimental branches kept out of `dev` and `main`, and what each is about. |
| [Plugins](plugins.md) | Global and Scoped plugins, packages, the index, and Hub. |
| [References](references.md) | Other products that inform Polymux's behaviour. |
| [Chat style](chat-style.md) | How bots' messages to the user read, what the style is modelled on, and where it is enforced. |
| [Proactivity](proactivity.md) | Design for proactive behaviour: the goal hierarchy, intentions, ambient ingestion through an attention filter, and dreaming. |
| [Intake sources](intake-sources.md) | Catalogue of sources for ambient ingestion by field and kind, with trust tiers, learned weights and swappable source, search and fetch interfaces. |
| [Speech](speech.md) | Dictation stages, the review gate, and how its on-device model is converted and checked. |
| [Benchmarks](benchmarks.md) | The planned benchmark index: quality, speed and cost across harnesses, and how it stays honest. |

## Working on a change

- Read [`AGENTS.md`](../AGENTS.md) for repository conventions, test commands, and safe isolated runs.
- For UI work, read [`DESIGN.md`](../DESIGN.md) for Polymux policies and the `cdesign` skill, installed from cstack, for general design rules.
- For the product introduction and requirements, see the [root README](../README.md).
- User-facing documentation lives in [`apps/site/src/content/docs/`](../apps/site/src/content/docs/); this folder is for understanding and developing the repository.
