---
name: rust-sqlite
description: Use when changing or debugging the Polymux Rust SQLite store, schema upgrades, database opens, busy errors, WAL checkpoints or transfers.
---

# Rust SQLite store

Start in `apps/rust/store/src/`. Preserve compatibility with Go's `polymux.db`; the Go server and the parity evals remain the reference.

1. **Choose the opener** in `lib.rs`. Server startup calls `Store::open_locked` (`serve.rs`) under the caller's directory lock; it adds `SQLITE_OPEN_NOFOLLOW` to `Store::open` semantics. Both prepare a private directory, open or create, migrate and repair cards. `open_existing` is read-write without creation; `open_read_only` is for inspection. Neither migrates or repairs.
2. **Keep setup ordered.** `migrate/schema.rs::open_schema_with` registers sqlite-vec before connecting, sets a five-second busy timeout, switches to WAL with `pragma_update(journal_mode)`, then turns foreign keys on. It sets no `synchronous` or `cache_size`. Switching journal mode can skip the busy handler, so don't assume the timeout covers that statement or add retries that replay other writes. The memory store (`memory.rs`, per-owner `memory.sqlite`) and pairing store (`devices.rs`) open their own files with their own timeout and WAL switch.
3. **Make upgrades restartable.** Follow base schema → `migrate.rs` legacy steps (`user_version` 2 to 4) and inbox backfill → proactivity → automation (`PRAGMA user_version=6` lives in that block) → notices (`migrate/notices.rs`) → layout → feature tables and indexes. `migrate::upgrade_legacy` alone stops after the inbox backfill. Check `user_version` and actual columns (`has_column`) as appropriate. Bind values, transact related changes, restore foreign keys even on failure and create indexes after their columns.
4. **Check transfers.** `server/src/serve/mover.rs::checkpoint` calls `Store::checkpoint` for the state and device stores before the archive is packed, and only logs a failure. `Store::checkpoint` runs `wal_checkpoint(TRUNCATE)` through `query_row` and discards its row, which holds the busy flag and frame counts. Don't infer a complete copy from `Ok(())`. The archive skips `.db-wal` and `.db-shm`, so an incomplete checkpoint loses writes; check the reopened destination for the last committed write.

Run `cargo test --locked --manifest-path apps/rust/store/Cargo.toml`. Use temporary files for WAL tests. Cover new and old schemas, reopen twice, force rollback (see `migrate::tests::failed_group_upgrade_rolls_back_and_restores_foreign_keys`) and contend with a second connection; no WAL contention test exists yet.
