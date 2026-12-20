//! Timers for benchmarks. `timed` measures one operation and adds its time to the total of its
//! place. `main` shows the totals and clears them at each state check (see `take_times`).
//! If a timed operation runs inside another timed operation, the inner code calls `subtract`
//! for the outer place, so that each time is counted only once.

use std::{
    cell::RefCell,
    collections::HashMap,
    time::{Duration, Instant},
};

thread_local! {
    /// The total time of each place since the last check.
    static TIMES: RefCell<HashMap<&'static str, Duration>> = RefCell::new(HashMap::new());
    /// The time to take out of each place since the last check (see `subtract`).
    static SUBTRACTED: RefCell<HashMap<&'static str, Duration>> = RefCell::new(HashMap::new());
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

/// Takes `time` out of `place` at the next `take_times`. Use it for a time that is already in
/// another place because it ran inside the operation of `place`. The outer `timed` adds its
/// time only when it ends, so the subtraction waits until `take_times`.
pub fn subtract(place: &'static str, time: Duration) {
    SUBTRACTED.with_borrow_mut(|times| *times.entry(place).or_default() += time);
}

/// The times since the last check, from the largest to the smallest, one place on each line.
/// It clears them.
pub fn take_times() -> String {
    let subtracted = SUBTRACTED.with_borrow_mut(std::mem::take);
    let mut times: Vec<_> = TIMES
        .with_borrow_mut(std::mem::take)
        .into_iter()
        .map(|(place, time)| {
            let inner = subtracted.get(place).copied().unwrap_or_default();
            (place, time.saturating_sub(inner))
        })
        .collect();
    times.sort_by(|a, b| b.1.cmp(&a.1));
    let total: Duration = times.iter().map(|(_, time)| *time).sum();
    let mut text = format!("    timers: {total:.2?} in total");
    for (place, time) in times {
        text += &format!("\n      {time:>10.2?}  {place}");
    }
    text
}
