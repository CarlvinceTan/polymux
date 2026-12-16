use polymux_store::{MergeError, Store, merge_rules};
use serde::Deserialize;
use serde_json::json;
use std::{env, io, path::Path};

#[derive(Deserialize)]
struct Step {
    source: String,
    name: String,
    from: String,
    to: String,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let file = env::args_os()
        .nth(1)
        .ok_or("usage: merge_fixture DATABASE")?;
    let mut store = Store::open_existing(Path::new(&file))?;
    let input = serde_json::from_reader::<_, Vec<Step>>(io::stdin().lock())?;
    let mut results = Vec::with_capacity(input.len());
    for step in input {
        if step.source.is_empty() {
            store.rebase(&step.from, &step.to)?;
            results.push(json!("rebased"));
            continue;
        }
        let result = match store.merge(&step.source, &step.name, &step.from, &step.to) {
            Ok(counts) => json!(counts),
            Err(MergeError::Table(table, _)) => json!(format!("table:{table}")),
            Err(MergeError::SectionTaken(_)) => json!("section"),
            Err(other) => return Err(other.into()),
        };
        results.push(result);
    }
    let mut rules = merge_rules().collect::<Vec<_>>();
    rules.sort_unstable();
    println!("{}", json!({"results": results, "rules": rules}));
    Ok(())
}
