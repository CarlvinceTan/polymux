//! The Polymux benchmark: scripted scenarios played against harnesses with a pinned model, scored for quality,
//! speed and cost. See docs/benchmarks.md.
pub mod fixtures;
pub mod gojson;
pub mod group;
pub mod http;
pub mod judge;
pub mod office;
pub mod opencode;
pub mod persona;
pub mod proxy;
pub mod run;
pub mod scenario;
pub mod scenarios;
pub mod score;
pub mod solo;
pub mod system;
pub mod web;
pub mod world;

use scenario::Scenario;
use std::sync::LazyLock;

/// Every scenario: tier 1, then the harder solo ones, then the group suite.
pub static ALL: LazyLock<Vec<Scenario>> = LazyLock::new(|| {
    let mut all = scenarios::scenarios();
    all.extend(solo::scenarios());
    all.extend(group::scenarios());
    all
});

#[cfg(test)]
mod valid;
