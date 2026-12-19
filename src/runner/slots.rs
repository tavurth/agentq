//! Small CPU jobs side by side, a few at a time: the test binaries of a
//! merged `cargo test` batch, one requester a slot (`runner.test_slots`),
//! never more than one while a timed measurement runs.

use std::sync::Mutex;

use crate::config::Rules;
use crate::job::{Job, Status};

/// How many may run at once now: the rules' slots, one while any timed job
/// (a request carrying its kind's `timed_flag`) is running.
pub fn allowed(rules: &Rules, jobs: &[Job]) -> usize {
    let timed =
        |j: &Job| rules.kinds.get(&j.kind).and_then(|k| k.timed_flag.as_ref()).is_some_and(|t| j.args.contains(t));
    match jobs.iter().any(|j| j.status == Status::Running && timed(j)) {
        true => 1,
        false => rules.runner.test_slots.max(1),
    }
}

/// `f` on every item, at most `n` at once, each item once; returns when all are done.
pub fn in_slots<T: Send>(items: Vec<T>, n: usize, f: impl Fn(T) + Sync) {
    let n = n.clamp(1, items.len().max(1));
    if n == 1 {
        items.into_iter().for_each(f);
        return;
    }
    let work = Mutex::new(items.into_iter());
    let next = || work.lock().expect("the slots' work lock is not poisoned (a slot panicked holding it)").next();
    std::thread::scope(|s| {
        for _ in 0..n {
            s.spawn(|| {
                while let Some(item) = next() {
                    f(item);
                }
            });
        }
    });
}
