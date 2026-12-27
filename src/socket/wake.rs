//! A generation guards against submit between a lane's check and its
//! sleep. Timeouts still reconcile clocks, changed sources and old clients.

use std::sync::{Condvar, Mutex};
use std::time::Duration;

#[derive(Default)]
pub(crate) struct Wake {
    generation: Mutex<u64>,
    changed: Condvar,
}

impl Wake {
    pub fn seen(&self) -> u64 {
        *self.generation.lock().expect("wake lock")
    }

    pub fn signal(&self) {
        let mut current = self.generation.lock().expect("wake lock");
        *current = current.wrapping_add(1);
        self.changed.notify_all();
    }

    pub fn wait(&self, seen: u64, timeout: Duration) {
        let generation = self.generation.lock().expect("wake lock");
        let _result = self.changed.wait_timeout_while(generation, timeout, |n| *n == seen).expect("wake lock");
    }
}
