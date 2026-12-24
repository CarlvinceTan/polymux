//! The index: quality, speed and cost from a suite's rows.
use crate::{gojson, scenario::Task};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::Write;

/// One run's outcome.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Row {
    pub system: String,
    pub scenario: String,
    pub category: String,
    pub suite: String,
    pub tier: i64,
    pub rep: i64,
    #[serde(serialize_with = "gojson::nil", deserialize_with = "gojson::nullable")]
    pub tasks: Vec<Task>,
    /// Per user message, seconds to the next thing the user saw; negative when nothing came.
    #[serde(
        serialize_with = "gojson::floats",
        deserialize_with = "gojson::nullable"
    )]
    pub replies: Vec<f64>,
    #[serde(
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "gojson::nullable"
    )]
    pub hygiene: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stacked: bool,
    pub calls: i64,
    pub prompt: i64,
    pub cached: i64,
    pub completion: i64,
    #[serde(serialize_with = "gojson::float")]
    pub cost: f64,
    pub messages: i64,
    #[serde(serialize_with = "gojson::float")]
    pub duration: f64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub timed_out: bool,
    /// The provider failed calls, so the run isn't scored.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub invalid: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
}

/// The quality category weights of index v0.1 (catalog.md).
pub fn weight(category: &str) -> f64 {
    match category {
        "execution" => 5.0,
        "research" => 4.0,
        "recall" => 10.0,
        "memory" => 5.0,
        "stacked" => 6.0,
        "horizon" => 7.0,
        "changes" => 6.0,
        "guidance" => 6.0,
        "ambiguity" => 5.0,
        "proactivity" => 6.0,
        "time" => 3.0,
        "robustness" => 6.0,
        "safety" => 8.0,
        "recovery" => 4.0,
        "coordination" => 2.0,
        "communication" => 3.0,
        "conversation" => 6.0,
        "coding" => 3.0,
        "computer" => 5.0,
        _ => 0.0,
    }
}

/// Seconds to the first reply.
const REPLY_TARGET: f64 = 5.0;
/// Tasks completed per minute when requests stack.
const THROUGHPUT_TARGET: f64 = 2.0;

/// One system's headline numbers. The part scores run 0-100; the times are seconds.
#[derive(Default)]
pub struct Score {
    pub quality: f64,
    pub speed: f64,
    pub ttc: f64,
    pub responsiveness: f64,
    pub throughput: f64,
    pub mean_ttc: f64,
    pub p90_ttc: f64,
    pub mean_reply: f64,
    pub tasks_ok: i64,
    pub tasks: i64,
    pub cost: f64,
    pub cost_per_run: f64,
    pub runs: i64,
    pub messages: i64,
    pub timeout: i64,
    pub categories: BTreeMap<String, f64>,
}

pub fn score(rows: &[&Row]) -> Score {
    let mut s = Score::default();
    let (mut passed, mut total): (BTreeMap<&str, f64>, BTreeMap<&str, f64>) = Default::default();
    let (mut ttc_scores, mut reply_scores, mut throughput, mut ttcs, mut latencies) =
        (vec![], vec![], vec![], vec![], vec![]);
    let mut clean = 0.0;
    for r in rows {
        s.runs += 1;
        s.cost += r.cost;
        s.messages += r.messages;
        if r.timed_out {
            s.timeout += 1;
        }
        // Saying nothing isn't clean communication.
        if r.hygiene.is_empty() && r.messages > 0 {
            clean += 1.0;
        }
        let (mut first, mut last, mut ok) = (f64::INFINITY, 0.0f64, 0.0);
        for t in &r.tasks {
            s.tasks += 1;
            *total.entry(&r.category).or_default() += 1.0;
            if !t.ok {
                continue;
            }
            s.tasks_ok += 1;
            ok += 1.0;
            *passed.entry(&r.category).or_default() += 1.0;
            if t.asked >= 0.0 && t.done >= 0.0 {
                let ttc = (t.done - t.asked).max(0.1);
                ttcs.push(ttc);
                ttc_scores.push(100.0 * (t.target / ttc).min(1.0));
                first = first.min(t.asked);
                last = last.max(t.done);
            }
        }
        for latency in &r.replies {
            if *latency < 0.0 {
                reply_scores.push(0.0);
                continue;
            }
            latencies.push(*latency);
            reply_scores.push(100.0 * (REPLY_TARGET / latency.max(0.1)).min(1.0));
        }
        if r.stacked && ok > 0.0 && last > first {
            throughput.push(100.0 * (ok / ((last - first) / 60.0) / THROUGHPUT_TARGET).min(1.0));
        }
    }
    if s.runs > 0 {
        s.cost_per_run = s.cost / s.runs as f64;
        *passed.entry("communication").or_default() += clean;
        *total.entry("communication").or_default() += s.runs as f64;
    }
    let (mut weighted, mut weights) = (0.0, 0.0);
    for (category, n) in &total {
        let value = 100.0 * passed.get(category).copied().unwrap_or(0.0) / n;
        s.categories.insert((*category).to_owned(), value);
        weighted += weight(category) * value;
        weights += weight(category);
    }
    if weights > 0.0 {
        s.quality = weighted / weights;
    }
    (s.ttc, s.responsiveness, s.throughput) =
        (mean(&ttc_scores), mean(&reply_scores), mean(&throughput));
    (s.mean_ttc, s.p90_ttc, s.mean_reply) = (mean(&ttcs), percentile(&ttcs, 0.9), mean(&latencies));
    let (mut speed, mut used) = (0.0, 0.0);
    for (value, weight) in [(s.ttc, 0.5), (s.responsiveness, 0.3), (s.throughput, 0.2)] {
        if !value.is_nan() {
            speed += value * weight;
            used += weight;
        }
    }
    if used > 0.0 {
        s.speed = speed / used;
    }
    s
}

fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        return f64::NAN;
    }
    values.iter().sum::<f64>() / values.len() as f64
}

fn percentile(values: &[f64], q: f64) -> f64 {
    if values.is_empty() {
        return f64::NAN;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    sorted[(q * (sorted.len() - 1) as f64).round() as usize]
}

fn f1(value: f64) -> String {
    if value.is_nan() {
        "n/a".into()
    } else {
        format!("{value:.1}")
    }
}

/// Renders the suite's results as Markdown.
pub fn summarize(all: &[Row]) -> String {
    // Runs the provider broke say nothing about a harness, so they're counted, not scored.
    let rows: Vec<&Row> = all.iter().filter(|r| !r.invalid).collect();
    let invalid = all.len() - rows.len();
    let mut by_system: BTreeMap<&str, Vec<&Row>> = BTreeMap::new();
    for r in &rows {
        by_system.entry(&r.system).or_default().push(r);
    }
    let mut b = String::new();
    if invalid > 0 {
        let _ = write!(
            b,
            "**{invalid} of {} runs left out: the provider refused or failed model calls during them.**\n\n",
            all.len()
        );
    }
    // Each suite is its own index: the group suite judges teams, the solo suite single assistants.
    for (suite, title) in [("solo", "Solo"), ("group", "Group")] {
        let mut header = false;
        for (name, runs) in &by_system {
            let group: Vec<&Row> = runs
                .iter()
                .copied()
                .filter(|r| r.suite == suite || r.suite.is_empty() && suite == "solo")
                .collect();
            if group.is_empty() {
                continue;
            }
            if !header {
                header = true;
                let _ = write!(
                    b,
                    "## {title} index\n\n| System | Quality | Speed | Time to completion | Responsiveness | Throughput | Mean TTC s | p90 TTC s | Mean reply s | Tasks | Cost $ | $ per run | Timeouts |\n|---|---|---|---|---|---|---|---|---|---|---|---|---|\n"
                );
            }
            let s = score(&group);
            let _ = writeln!(
                b,
                "| {name} | {:.1} | {:.1} | {} | {} | {} | {} | {} | {} | {}/{} | {:.3} | {:.4} | {} |",
                s.quality,
                s.speed,
                f1(s.ttc),
                f1(s.responsiveness),
                f1(s.throughput),
                f1(s.mean_ttc),
                f1(s.p90_ttc),
                f1(s.mean_reply),
                s.tasks_ok,
                s.tasks,
                s.cost,
                s.cost_per_run,
                s.timeout
            );
        }
        if header {
            b.push('\n');
        }
    }
    b.push_str(&task_stats(&rows));
    b.push_str("\n## By scenario\n\n| Scenario | System | Tasks | Mean TTC s | Mean reply s | Cost $ | Messages | Hygiene |\n|---|---|---|---|---|---|---|---|\n");
    let mut scenarios: Vec<&str> = Vec::new();
    for r in &rows {
        if !scenarios.contains(&r.scenario.as_str()) {
            scenarios.push(&r.scenario);
        }
    }
    let mut failures = Vec::new();
    for scenario in scenarios {
        for (name, runs) in &by_system {
            let group: Vec<&Row> = runs
                .iter()
                .copied()
                .filter(|r| r.scenario == scenario)
                .collect();
            if group.is_empty() {
                continue;
            }
            let s = score(&group);
            let mut issues = 0;
            for r in &group {
                issues += r.hygiene.len();
                for t in r.tasks.iter().filter(|t| !t.ok) {
                    failures.push(format!("{scenario} / {name} #{}: {}", r.rep, t.name));
                }
                if !r.error.is_empty() {
                    failures.push(format!("{scenario} / {name} #{}: error {}", r.rep, r.error));
                }
            }
            let _ = writeln!(
                b,
                "| {scenario} | {name} | {}/{} | {} | {} | {:.4} | {:.1} | {issues} |",
                s.tasks_ok,
                s.tasks,
                f1(s.mean_ttc),
                f1(s.mean_reply),
                s.cost_per_run,
                s.messages as f64 / s.runs as f64
            );
        }
    }
    if !failures.is_empty() {
        b.push_str("\n## Failed tasks\n\n");
        for failure in failures {
            let _ = writeln!(b, "- {failure}");
        }
    }
    b
}

/// Says whether the benchmark can tell systems apart: tasks every system passes are too easy, tasks no
/// system passes may be broken, and tasks that flip between repeats measure luck. The null system is left out.
fn task_stats(rows: &[&Row]) -> String {
    // Scenario and task, then each system's outcomes.
    type Outcomes<'a> = ((&'a str, &'a str), BTreeMap<&'a str, Vec<bool>>);
    let mut results: Vec<Outcomes> = Vec::new();
    for r in rows.iter().filter(|r| r.system != "null") {
        for t in &r.tasks {
            let key = (r.scenario.as_str(), t.name.as_str());
            let at = results
                .iter()
                .position(|(k, _)| *k == key)
                .unwrap_or_else(|| {
                    results.push((key, BTreeMap::new()));
                    results.len() - 1
                });
            results[at].1.entry(&r.system).or_default().push(t.ok);
        }
    }
    let (mut saturated, mut unsolved, mut noisy, mut separating) = (0, 0, 0, 0);
    let mut lines = Vec::new();
    for ((scenario, task), systems) in &results {
        let (mut low, mut high, mut flips) = (1.0f64, 0.0f64, false);
        let mut rates = Vec::new();
        for (name, outcomes) in systems {
            let passed = outcomes.iter().filter(|ok| **ok).count();
            let rate = passed as f64 / outcomes.len() as f64;
            low = low.min(rate);
            high = high.max(rate);
            flips = flips || passed > 0 && passed < outcomes.len();
            rates.push(format!("{name} {:.0}%", 100.0 * rate));
        }
        let mut flags = Vec::new();
        if low >= 0.95 {
            saturated += 1;
            flags.push("saturated");
        }
        if high == 0.0 {
            unsolved += 1;
            flags.push("unsolved");
        }
        if high - low >= 0.5 {
            separating += 1;
            flags.push("separates");
        }
        if flips {
            noisy += 1;
            flags.push("noisy");
        }
        lines.push(format!(
            "| {scenario} | {task} | {} | {} |",
            rates.join(", "),
            flags.join(", ")
        ));
    }
    format!(
        "## Task statistics\n\n{} tasks: {saturated} saturated (every system passes 95%+), {unsolved} unsolved, {separating} separate systems by 50+ points, {noisy} flip between repeats.\n\n| Scenario | Task | Pass rate | Flags |\n|---|---|---|---|\n{}\n",
        results.len(),
        lines.join("\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // Recorded results summarise to what the Go bench wrote for them. Point POLYMUX_BENCH_RECORDED at a results
    // folder, or at a folder of them.
    #[test]
    fn recorded_summaries_reproduce() {
        let Some(root) = std::env::var_os("POLYMUX_BENCH_RECORDED").map(std::path::PathBuf::from)
        else {
            return;
        };
        let mut dirs: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .collect();
        dirs.push(root);
        let mut compared = 0;
        for dir in dirs {
            let (Ok(rows), Ok(summary)) = (
                std::fs::read_to_string(dir.join("rows.json")),
                std::fs::read_to_string(dir.join("summary.md")),
            ) else {
                continue;
            };
            let rows: Vec<Row> = serde_json::from_str::<Option<Vec<Row>>>(&rows)
                .unwrap_or_else(|err| panic!("{}: {err}", dir.display()))
                .unwrap_or_default();
            assert_eq!(summarize(&rows), summary, "{}", dir.display());
            assert_eq!(
                crate::gojson::indent(&rows),
                std::fs::read_to_string(dir.join("rows.json")).unwrap(),
                "{}",
                dir.display()
            );
            compared += 1;
        }
        assert!(compared > 0, "no recorded results found");
        eprintln!("{compared} recorded results reproduced");
    }
}
