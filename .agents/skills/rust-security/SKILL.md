---
name: rust-security
description: Use for Polymux Rust security reviews or changes to unsafe code, FFI, credentials, vault access, untrusted requests, file handling or dependency trust.
---

# Rust security

Trace the changed path from input to side effect and back to the caller. Paths below start at `apps/rust/`.

- **Unsafe and FFI:** Prefer safe APIs. Check the exact Rust and native contracts, including ABI, pointer validity, aliasing, ownership and unwinding. State why each invariant holds in a local `SAFETY:` comment. For `store/src/vector.rs`, verify the callback against the linked sqlite-vec C signature; the Rust declaration omits arguments, and the `transmute` there has no `SAFETY:` comment. Transfer each successful raw descriptor to exactly one owner.
- **Secrets:** Follow `server/src/octet/tools/http.rs`. Authorize the agent and target origin before resolving a reference. Never forward filled credentials across origins. Redact before logging, persisting or returning results, including errors. Test with a synthetic marker and local endpoints; check denial on the wrong origin and absence of the marker in output.
- **Input:** Check authentication and resource ownership before effects. Bound bodies and decoded sizes before allocation. Keep remote tool output wrapped as untrusted. For file operations follow `server/src/serve/attachment.rs`: pin the directory, validate individual components and reject symlinks at open time. Test rejected inputs leave no partial writes.
- **Dependencies:** Review manifest and lockfile changes together. Verify source, pinned revision or checksum, enabled features, transitive additions, build scripts and native code. Check applicable RustSec advisories. Preserve the Octet pin and patch checks in `runtime/build.sh`; verify the affected crate with locked dependencies.
