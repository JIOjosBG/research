//! Timers for benchmarks. `timed` measures one operation and adds its time to the total of its
//! place. `main` shows the totals and clears them at each state check (see `take_times`).
//! Do not put a timed operation inside another one: its time is then counted in both places.

use std::{
    cell::RefCell,
    collections::HashMap,
    time::{Duration, Instant},
};

thread_local! {
    /// The total time of each place since the last check.
    static TIMES: RefCell<HashMap<&'static str, Duration>> = RefCell::new(HashMap::new());
}

/// Runs `operation` and adds its time to `place` in `TIMES`.
pub fn timed<T>(place: &'static str, operation: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let value = operation();
    add(place, start.elapsed());
    value
}

/// Adds `time` to `place` in `TIMES`.
pub fn add(place: &'static str, time: Duration) {
    TIMES.with_borrow_mut(|times| *times.entry(place).or_default() += time);
}

/// The times since the last check, from the largest to the smallest, one place on each line.
/// It clears them.
pub fn take_times() -> String {
    let mut times: Vec<_> = TIMES
        .with_borrow_mut(std::mem::take)
        .into_iter()
        .collect();
    times.sort_by(|a, b| b.1.cmp(&a.1));
    let total: Duration = times.iter().map(|(_, time)| *time).sum();
    let mut text = format!("    timers: {total:.2?} in total");
    for (place, time) in times {
        text += &format!("\n      {time:>10.2?}  {place}");
    }
    text
}
