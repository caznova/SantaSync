use std::sync::{Condvar, Mutex};

/// Reserve a whole window before allocating its first buffer: workers can never deadlock
/// waiting for more capacity while each holds only part of a window.
pub(crate) struct Budget {
    capacity: u64,
    available: Mutex<u64>,
    changed: Condvar,
}
impl Budget {
    pub fn new(bytes: u64) -> Self {
        Self {
            capacity: bytes,
            available: Mutex::new(bytes),
            changed: Condvar::new(),
        }
    }
    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    pub fn take(&self, bytes: u64) -> Option<impl Drop + '_> {
        if bytes > self.capacity {
            return None;
        }
        let mut free = self
            .changed
            .wait_while(self.available.lock().unwrap(), |free| *free < bytes)
            .unwrap();
        *free -= bytes;
        Some(Reservation(self, bytes))
    }
}
struct Reservation<'a>(&'a Budget, u64);
impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        *self.0.available.lock().unwrap() += self.1;
        self.0.changed.notify_all();
    }
}
