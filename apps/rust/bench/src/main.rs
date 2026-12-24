//! Plays benchmark scenarios against harnesses with a pinned model and reports quality, speed and cost.
//!
//!     cargo run --release -- -scenarios quick,decision -reps 3
use polymux_bench::{
    ALL, gojson,
    judge::Judge,
    proxy::Proxy,
    run::Suite,
    score::{Row, summarize},
};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::Semaphore,
};

const FLAGS: [(&str, &str, &str); 13] = [
    (
        "env",
        "../../server/.env",
        "file with POLYMUX_MODEL_URL, POLYMUX_MODEL_KEY and POLYMUX_MODEL",
    ),
    (
        "server",
        "../../../dist/server/polymux",
        "Polymux server binary to test, with polymux-runtime beside it (scripts/build.sh server)",
    ),
    ("systems", "polymux", "comma-separated systems"),
    ("scenarios", "all", "comma-separated scenarios, or all"),
    (
        "suites",
        "solo,group",
        "comma-separated suites: solo, group",
    ),
    ("tiers", "1,2,3", "comma-separated difficulty tiers"),
    ("reps", "1", "repetitions per scenario"),
    ("parallel", "4", "runs at once"),
    ("effort", "high", "pinned reasoning effort"),
    ("model", "", "pinned model, instead of POLYMUX_MODEL"),
    (
        "judge",
        "qwen3.8-max",
        "pinned model that rules on replies a check's pattern misses; empty for patterns alone",
    ),
    ("cap", "5", "spend cap in USD for this suite"),
    (
        "out",
        "",
        "results directory (default ../../../.build/bench/<time>)",
    ),
];

fn fail(message: impl std::fmt::Display) -> ! {
    eprintln!("bench: {message}");
    std::process::exit(1)
}

fn usage() -> ! {
    eprintln!("Usage of bench:");
    for (name, default, help) in FLAGS {
        eprintln!(
            "  -{name} value\n    \t{help}{}",
            if default.is_empty() {
                String::new()
            } else {
                format!(" (default {default:?})")
            }
        );
    }
    std::process::exit(2)
}

// Go's flag syntax: -name value, -name=value, and the same with two dashes.
fn flags() -> HashMap<&'static str, String> {
    let mut values: HashMap<&'static str, String> = FLAGS
        .iter()
        .map(|(name, default, _)| (*name, (*default).to_owned()))
        .collect();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let Some(flag) = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-')) else {
            eprintln!("unexpected argument {arg}");
            usage();
        };
        let (name, inline) = flag
            .split_once('=')
            .map_or((flag, None), |(name, value)| (name, Some(value.to_owned())));
        let Some((known, _, _)) = FLAGS.iter().find(|(known, _, _)| *known == name) else {
            if name != "h" && name != "help" {
                eprintln!("flag provided but not defined: -{name}");
            }
            usage();
        };
        let Some(value) = inline.or_else(|| args.next()) else {
            eprintln!("flag needs an argument: -{name}");
            usage();
        };
        values.insert(known, value);
    }
    values
}

fn read_env(path: &str) -> std::io::Result<HashMap<String, String>> {
    Ok(fs::read_to_string(path)?
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| {
            (
                key.trim().to_owned(),
                value.trim().trim_matches(['"', '\'']).to_owned(),
            )
        })
        .collect())
}

fn listed(list: &str, item: &str) -> bool {
    list.split(',').any(|value| value.trim() == item)
}

fn absolute(path: &str) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|err| fail(err))
}

#[tokio::main]
async fn main() {
    let flags = flags();
    let number = |name: &str| {
        flags[name]
            .parse::<f64>()
            .unwrap_or_else(|_| fail(format!("invalid value {:?} for flag -{name}", flags[name])))
    };
    let (reps, parallel, cap) = (
        number("reps") as i64,
        (number("parallel") as usize).max(1),
        number("cap"),
    );
    let mut env =
        read_env(&flags["env"]).unwrap_or_else(|err| fail(format!("{}: {err}", flags["env"])));
    if !flags["model"].is_empty() {
        env.insert("POLYMUX_MODEL".into(), flags["model"].clone());
    }
    let get = |key: &str| env.get(key).cloned().unwrap_or_default();
    let (upstream, key, model) = (
        get("POLYMUX_MODEL_URL"),
        get("POLYMUX_MODEL_KEY"),
        get("POLYMUX_MODEL"),
    );
    if upstream.is_empty() || key.is_empty() || model.is_empty() {
        fail(format!(
            "{} needs POLYMUX_MODEL_URL, POLYMUX_MODEL_KEY and POLYMUX_MODEL",
            flags["env"]
        ));
    }
    let out = absolute(&if flags["out"].is_empty() {
        format!(
            "../../../.build/bench/{}",
            jiff::ZonedDateTime::now().strftime("%Y%m%d-%H%M%S")
        )
    } else {
        flags["out"].clone()
    });
    let systems: Vec<&str> = flags["systems"].split(',').collect();
    let server = absolute(&flags["server"]);
    if systems.iter().any(|system| system.starts_with("polymux"))
        && !(server.is_file() && server.with_file_name("polymux-runtime").is_file())
    {
        fail(format!(
            "{} and polymux-runtime beside it are needed; build them with scripts/build.sh server, or pass -server",
            server.display()
        ));
    }
    fs::create_dir_all(&out).unwrap_or_else(|err| fail(err));
    let requests = out.join("runs");
    let first = move |run: &str, body: &[u8]| {
        let dir = requests.join(run);
        if fs::create_dir_all(&dir).is_ok() {
            let _ = fs::write(dir.join("request.json"), body);
        }
    };
    let proxy = Proxy::start(
        upstream.clone(),
        key.clone(),
        model,
        flags["effort"].clone(),
        cap,
        Some(Box::new(first)),
    )
    .await
    .unwrap_or_else(|err| fail(err));
    let judge = (!flags["judge"].is_empty()).then(|| {
        Arc::new(Judge {
            upstream,
            key,
            model: flags["judge"].clone(),
            runtime: tokio::runtime::Handle::current(),
        })
    });
    let suite = Arc::new(Suite {
        proxy: proxy.clone(),
        out: out.clone(),
        server,
        judge,
        stop: AtomicBool::new(false),
        lock: Mutex::default(),
    });
    for system in &systems {
        if suite.system(system).is_none() {
            fail(format!("unknown system {system}"));
        }
    }
    let chosen: Vec<_> = ALL
        .iter()
        .filter(|sc| {
            (flags["scenarios"] == "all" || listed(&flags["scenarios"], sc.name))
                && listed(&flags["suites"], sc.suite)
                && listed(&flags["tiers"], &sc.tier.to_string())
        })
        .collect();
    let stopper = suite.clone();
    tokio::spawn(async move {
        let (mut interrupt, mut terminate) = (
            signal(SignalKind::interrupt()).expect("signals"),
            signal(SignalKind::terminate()).expect("signals"),
        );
        tokio::select! { _ = interrupt.recv() => {}, _ = terminate.recv() => {} }
        stopper.stop.store(true, Ordering::Relaxed);
    });
    let gate = Arc::new(Semaphore::new(parallel));
    let rows: Arc<Mutex<Vec<Row>>> = Arc::default();
    let mut runs = Vec::new();
    for rep in 1..=reps {
        for sc in &chosen {
            for system in &systems {
                // A team only makes sense where there's a group to run.
                if *system == "polymux-team" && sc.suite != "group" {
                    continue;
                }
                let (suite, gate, rows, proxy, system, sc) = (
                    suite.clone(),
                    gate.clone(),
                    rows.clone(),
                    proxy.clone(),
                    (*system).to_owned(),
                    *sc,
                );
                runs.push(tokio::spawn(async move {
                    let _turn = gate.acquire().await;
                    if proxy.cap > 0.0 && proxy.spent() >= proxy.cap {
                        println!("skip {system} {} #{rep}: spend cap reached", sc.name);
                        return;
                    }
                    if proxy.exhausted() {
                        println!("skip {system} {} #{rep}: the provider's usage limit is spent", sc.name);
                        return;
                    }
                    let row = suite.run(&system, sc, rep).await;
                    let ok = row.tasks.iter().filter(|task| task.ok).count();
                    println!("{system} {} #{rep}: {ok}/{} tasks, ${:.4}, {} calls, {:.0}s{}{}, spent ${:.4}", sc.name, row.tasks.len(), row.cost, row.calls, row.duration,
                        if row.timed_out { ", timed out" } else { "" }, if row.error.is_empty() { String::new() } else { format!(", error: {}", row.error) }, proxy.spent());
                    rows.lock().unwrap().push(row);
                }));
            }
        }
    }
    for run in runs {
        let _ = run.await;
    }
    proxy.close();
    let rows = rows.lock().unwrap();
    let summary = summarize(&rows);
    write(&out.join("summary.md"), &summary);
    write(&out.join("rows.json"), &gojson::indent(&*rows));
    println!("{summary}");
    println!("spent ${:.4}, results in {}", proxy.spent(), out.display());
}

fn write(file: &Path, text: &str) {
    let _ = polymux_bench::world::write_private(file, text);
}
