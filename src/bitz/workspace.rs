//! Empty buffers shared by repeated openings on one PCS and its clones.
//! The measured allocation cliff was at 2^32 bits. Avoid retaining large
//! buffers for other sizes, or across independently constructed provers.

use field::Gf128 as Gf;
use std::sync::{Arc, Mutex};

#[derive(Debug, Default)]
pub(crate) struct Workspace {
    arena: Mutex<Vec<Gf>>,
    columns: Mutex<Vec<Vec<u64>>>,
}

impl Workspace {
    pub(crate) fn for_log_bits(bits: usize) -> Option<Arc<Self>> {
        (bits == 32).then(Arc::default)
    }

    // Only the exchange is locked. Concurrent provers get independent
    // allocations on a miss, and at most one spare of each kind survives.
    pub(crate) fn take_arena(&self) -> Vec<Gf> {
        std::mem::take(&mut *self.arena.lock().unwrap())
    }

    pub(crate) fn return_arena(&self, mut arena: Vec<Gf>) {
        arena.clear();
        let mut slot = self.arena.lock().unwrap();
        if slot.capacity() == 0 {
            *slot = arena;
        }
    }

    pub(crate) fn take_columns(&self, groups: usize) -> Vec<Vec<u64>> {
        let mut slot = self.columns.lock().unwrap();
        // One PCS can commit different splits. At a fixed bit count the
        // group count determines the length of every 64-lane column.
        if slot.len() == groups {
            std::mem::take(&mut *slot)
        } else {
            Vec::new()
        }
    }

    pub(crate) fn return_columns(&self, mut columns: Vec<Vec<u64>>) {
        for column in &mut columns {
            column.clear();
        }
        // Free the displaced split or a concurrent return outside the lock.
        std::mem::swap(&mut *self.columns.lock().unwrap(), &mut columns);
    }
}
