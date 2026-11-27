use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use parking_lot::{Condvar, Mutex};

pub(crate) const STAGING_RING_SIZE: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotState {
    Free,
    Ready(Instant),
    InUse,
}

pub(crate) struct StagingRing {
    slots: Mutex<[SlotState; STAGING_RING_SIZE]>,
    condvar: Condvar,
}

impl StagingRing {
    pub(crate) fn new() -> Self {
        Self {
            slots: Mutex::new([SlotState::Free; STAGING_RING_SIZE]),
            condvar: Condvar::new(),
        }
    }

    pub(crate) fn reserve_slot(&self) -> usize {
        let mut slots = self.slots.lock();
        // Overwrite a Ready slot. Never touch an InUse slot. The converter can hold that slot mapped. CopySubresourceRegion rejects a mapped destination.
        let idx = match *slots {
            [SlotState::Free, _] => 0,
            [_, SlotState::Free] => 1,
            [SlotState::Ready(t0), SlotState::Ready(t1)] => {
                if t0 <= t1 {
                    0
                } else {
                    1
                }
            }
            [SlotState::Ready(_), _] => 0,
            [_, SlotState::Ready(_)] => 1,
            // This reserve always succeeds. Capture holds no slot here. The converter holds at most one InUse slot.
            _ => unreachable!("staging ring has a Free or Ready slot"),
        };
        slots[idx] = SlotState::InUse;
        idx
    }

    pub(crate) fn drop_ready(&self) {
        let mut slots = self.slots.lock();
        for slot in slots.iter_mut() {
            if matches!(slot, SlotState::Ready(_)) {
                *slot = SlotState::Free;
            }
        }
    }

    pub(crate) fn mark_ready(&self, idx: usize, acquired_at: Instant) {
        let mut slots = self.slots.lock();
        slots[idx] = SlotState::Ready(acquired_at);
        self.condvar.notify_one();
    }

    pub(crate) fn wait_idle(&self, stopped: &AtomicBool) {
        let mut slots = self.slots.lock();
        while !stopped.load(Ordering::Acquire) && slots.iter().any(|slot| matches!(slot, SlotState::InUse)) {
            self.condvar.wait(&mut slots);
        }
    }

    pub(crate) fn take_newest(&self, stopped: &AtomicBool) -> Option<(usize, Instant)> {
        let mut slots = self.slots.lock();
        loop {
            let newest = match *slots {
                [SlotState::Ready(t0), SlotState::Ready(t1)] => {
                    // On equal Instant values, take slot 1. Reserve overwrites slot 0 when the times are equal.
                    if t0 > t1 { Some((0, t0)) } else { Some((1, t1)) }
                }
                [SlotState::Ready(t0), _] => Some((0, t0)),
                [_, SlotState::Ready(t1)] => Some((1, t1)),
                _ => None,
            };

            let Some((idx, acquired_at)) = newest else {
                if stopped.load(Ordering::Acquire) {
                    return None;
                }
                self.condvar.wait(&mut slots);
                continue;
            };

            slots[idx] = SlotState::InUse;
            // An older Ready snapshot is unused after this take.
            let other = 1 - idx;
            if matches!(slots[other], SlotState::Ready(_)) {
                slots[other] = SlotState::Free;
            }
            return Some((idx, acquired_at));
        }
    }

    pub(crate) fn free_slot(&self, idx: usize) {
        let mut slots = self.slots.lock();
        slots[idx] = SlotState::Free;
        self.condvar.notify_all();
    }

    pub(crate) fn wake_waiters(&self) {
        let _slots = self.slots.lock();
        self.condvar.notify_all();
    }
}
