//! Times durable commits on this machine's disk: the store's real write path with its real open
//! settings, the same commit with SQLite's sync turned off, and the flush calls on their own.
//! Usage: durable_writes [FOLDER] (defaults to the system temp folder, where tests write).

use polymux_store::{Message, MessageEvent, Run, Store};
use rusqlite::Connection;
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const COMMITS: usize = 400;
const TURNS: usize = 40;
const WARMUP: usize = 20;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() -> Result<()> {
    let base = env::args_os()
        .nth(1)
        .map_or_else(env::temp_dir, PathBuf::from);
    let dir = base.join(format!("polymux-durable-{}", std::process::id()));
    fs::create_dir_all(&dir)?;
    let result = run(&dir);
    let _ = fs::remove_dir_all(&dir);
    result
}

fn run(dir: &Path) -> Result<()> {
    let file = dir.join("polymux.db");
    let mut store = Store::open(&file)?;
    let raw = Connection::open(&file)?;
    raw.execute_batch(
        "INSERT INTO agents(id,data) VALUES('a','{}');
         INSERT INTO threads(id,agent_id) VALUES('a','a');",
    )?;
    // The store never sets these, so a fresh connection on its file shows what it runs with.
    let pragma = |name: &str| -> String {
        raw.query_row(&format!("PRAGMA {name}"), [], |row| {
            row.get::<_, rusqlite::types::Value>(0)
        })
        .map_or_else(|e| e.to_string(), |v| format!("{v:?}"))
    };
    println!("folder: {}", dir.display());
    println!(
        "settings: journal_mode={} synchronous={} fullfsync={} checkpoint_fullfsync={} wal_autocheckpoint={}",
        pragma("journal_mode"),
        pragma("synchronous"),
        pragma("fullfsync"),
        pragma("checkpoint_fullfsync"),
        pragma("wal_autocheckpoint"),
    );

    let mut rows = Vec::new();
    let mut next = 0;
    let mut message = |store: &mut Store| -> Result<()> {
        next += 1;
        let reply = Message {
            id: format!("m{next}"),
            thread_id: "a".to_owned(),
            role: "assistant".to_owned(),
            status: "streaming".to_owned(),
            agent_id: Some("a".to_owned()),
            ..Default::default()
        };
        store.append_message(event("message.start", &reply), reply)?;
        Ok(())
    };
    rows.push((
        "store append_message (1 commit)",
        measure(COMMITS, || message(&mut store))?,
    ));
    rows.push(("store turn (12 calls; per second = turns)", {
        let mut turn = 0;
        measure(TURNS, || {
            turn += 1;
            direct_turn(&mut store, &format!("t{turn}"))
        })?
    }));
    drop(store);

    for (label, sync) in [
        ("sqlite insert, synchronous=FULL (store default)", "FULL"),
        ("sqlite insert, synchronous=OFF (no flush)", "OFF"),
        ("sqlite insert, FULL + fullfsync=ON", "FULLFSYNC"),
    ] {
        let db = Connection::open(dir.join(format!("raw-{sync}.db")))?;
        db.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))?;
        if sync == "FULLFSYNC" {
            db.execute_batch("PRAGMA synchronous=FULL; PRAGMA fullfsync=ON;")?;
        } else {
            db.execute_batch(&format!("PRAGMA synchronous={sync}"))?;
        }
        db.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY, data TEXT)")?;
        let mut db = db;
        rows.push((
            label,
            measure(COMMITS, || {
                let tx = db.transaction()?;
                tx.execute("INSERT INTO t(data) VALUES(?)", ["{\"text\":\"hello\"}"])?;
                tx.commit()?;
                Ok(())
            })?,
        ));
    }

    let mut flushed = fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(dir.join("flush.bin"))?;
    let page = [7u8; 4096];
    // std's sync_all is F_FULLFSYNC on macOS, fsync on Linux and FlushFileBuffers on Windows.
    rows.push((
        "4 KiB write + File::sync_all",
        measure(COMMITS, || {
            flushed.write_all(&page)?;
            flushed.sync_all()?;
            Ok(())
        })?,
    ));
    // What SQLite itself calls on Unix without fullfsync.
    #[cfg(unix)]
    rows.push((
        "4 KiB write + fsync()",
        measure(COMMITS, || {
            use std::os::fd::AsRawFd;
            flushed.write_all(&page)?;
            // SAFETY: the descriptor belongs to `flushed`, which is open for the whole call.
            if unsafe { libc::fsync(flushed.as_raw_fd()) } != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(())
        })?,
    ));

    println!();
    println!("| operation | n | p50 ms | p99 ms | per second |");
    println!("|---|---:|---:|---:|---:|");
    for (label, times) in rows {
        println!(
            "| {label} | {} | {:.3} | {:.3} | {:.0} |",
            times.len(),
            ms(quantile(&times, 0.50)),
            ms(quantile(&times, 0.99)),
            times.len() as f64 / times.iter().sum::<Duration>().as_secs_f64(),
        );
    }
    Ok(())
}

/// One direct-chat turn, in the order octet.rs writes it: admit, run start, presence, reply
/// start, session, a few tool updates, then the finished reply and the job.
fn direct_turn(store: &mut Store, id: &str) -> Result<()> {
    store.admit_text("a", id, "hello", None, None, false, (None, None))?;
    let run_id = store.new_run(id, "a", "a", "message")?.id;
    let mut run: Run = store.run(&run_id)?;
    run.status = "running".to_owned();
    run.started_at = Some(store.timestamp()?);
    store.run_event(&mut run, "run.update")?;
    store.presence("a", true)?;
    let mut reply = Message {
        id: format!("reply:{run_id}"),
        thread_id: "a".to_owned(),
        role: "assistant".to_owned(),
        status: "streaming".to_owned(),
        created_at: store.timestamp()?,
        agent_id: Some("a".to_owned()),
        run_id: Some(run_id.clone()),
        reply_to_id: Some(id.to_owned()),
        ..Default::default()
    };
    run.message_id = Some(reply.id.clone());
    reply = store.append_message(event("message.start", &reply), reply)?;
    store.save_session("a", "octet:session.jsonl")?;
    for _ in 0..3 {
        store.run_event(&mut run, "run.update")?;
    }
    reply.status = "done".to_owned();
    run.status = "done".to_owned();
    run.finished_at = Some(store.timestamp()?);
    store.finalize_turn(event("message.done", &reply), reply, &mut run)?;
    store.presence("a", false)?;
    store.finish_job(id)?;
    Ok(())
}

fn event(kind: &str, reply: &Message) -> MessageEvent {
    MessageEvent {
        conversation_id: reply.thread_id.clone(),
        kind: kind.to_owned(),
        message_id: Some(reply.id.clone()),
        agent_id: reply.agent_id.clone(),
        run_id: reply.run_id.clone(),
        ..Default::default()
    }
}

fn measure(n: usize, mut step: impl FnMut() -> Result<()>) -> Result<Vec<Duration>> {
    for _ in 0..WARMUP.min(n) {
        step()?;
    }
    let mut times = Vec::with_capacity(n);
    for _ in 0..n {
        let started = Instant::now();
        step()?;
        times.push(started.elapsed());
    }
    times.sort_unstable();
    Ok(times)
}

fn quantile(sorted: &[Duration], q: f64) -> Duration {
    sorted[((sorted.len() - 1) as f64 * q).round() as usize]
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}
