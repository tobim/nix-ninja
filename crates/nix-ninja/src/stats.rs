//! A timing report for finding where nix-ninja spends its time, printed when
//! `NIX_NINJA_STATS` is set.

use std::collections::BTreeMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

static STATS: LazyLock<Mutex<BTreeMap<&'static str, (u64, Duration)>>> =
    LazyLock::new(Default::default);

/// Runs `f` and adds its duration to the total of `name`.
///
/// Totals of work done in parallel can exceed the wall-clock time.
pub fn time<T>(name: &'static str, f: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let result = f();
    let elapsed = start.elapsed();
    let mut stats = STATS.lock().unwrap();
    let entry = stats.entry(name).or_default();
    entry.0 += 1;
    entry.1 += elapsed;
    result
}

/// Prints the totals if `NIX_NINJA_STATS` is set.
pub fn report() {
    if std::env::var_os("NIX_NINJA_STATS").is_none() {
        return;
    }
    for (name, (count, total)) in STATS.lock().unwrap().iter() {
        eprintln!("nix-ninja: stats: {name}: {count} times, {total:.2?} in total");
    }
}
