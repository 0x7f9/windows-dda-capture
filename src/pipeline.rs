use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex, RwLock};

use crate::Error;
use crate::capture::{CropCallback, Geometry};
use crate::dda::{DdaCapture, MapOutcome, map_staging_to_vec};
use crate::slot_state::{STAGING_RING_SIZE, StagingRing};

const REINIT_BACKOFF_MS: u64 = 500;
const PAUSE_POLL: Duration = Duration::from_millis(50);

pub(crate) struct Control {
    pub target_fps: AtomicU32,
    pub pause: AtomicBool,
    pub stopped: AtomicBool,
    pub rebuild: AtomicBool,
    pub stop_reason: Mutex<Option<Error>>,
    stop_signal: Condvar,
}

impl Control {
    pub(crate) fn new(target_fps: u32) -> Self {
        Self {
            target_fps: AtomicU32::new(target_fps),
            pause: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            rebuild: AtomicBool::new(false),
            stop_reason: Mutex::new(None),
            stop_signal: Condvar::new(),
        }
    }

    pub(crate) fn store_stop_reason(&self, reason: Error) {
        self.stop_reason.lock().get_or_insert(reason);
    }

    pub(crate) fn set_stopped(&self) {
        let _reason = self.stop_reason.lock();
        self.stopped.store(true, Ordering::Release);
        self.stop_signal.notify_all();
    }

    fn wait_stopped(&self, timeout: Duration) {
        let mut reason = self.stop_reason.lock();
        // Do not wrap this wait in a loop. Only set_stopped notifies, and parking_lot has no spurious wakeups.
        if !self.stopped.load(Ordering::Acquire) {
            self.stop_signal.wait_for(&mut reason, timeout);
        }
    }
}

struct PendingInner {
    frame: Option<(Vec<u8>, Instant, Geometry)>,
    spare: Option<Vec<u8>>,
}

pub(crate) struct PendingSlot {
    inner: Mutex<PendingInner>,
    condvar: Condvar,
}

impl PendingSlot {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(PendingInner { frame: None, spare: None }),
            condvar: Condvar::new(),
        }
    }

    pub(crate) fn push(&self, control: &Control, pixels: Vec<u8>, acquired_at: Instant, geometry: Geometry) {
        let mut inner = self.inner.lock();
        // Do not queue a frame while pause is set. set_paused clears the slot, and a map can finish after that clear.
        if control.pause.load(Ordering::Acquire) {
            inner.spare = Some(pixels);
            return;
        }
        if let Some((buf, _, _)) = inner.frame.replace((pixels, acquired_at, geometry)) {
            inner.spare = Some(buf);
        }
        self.condvar.notify_one();
    }

    pub(crate) fn pop(&self, control: &Control) -> Result<(Vec<u8>, Instant, Geometry), Error> {
        Ok(self.wait(control, None)?.expect("wait without a deadline"))
    }

    pub(crate) fn pop_timeout(&self, control: &Control, timeout: Duration) -> Result<Option<(Vec<u8>, Instant, Geometry)>, Error> {
        self.wait(control, Some(Instant::now() + timeout))
    }

    pub(crate) fn discard(&self) {
        let mut inner = self.inner.lock();
        let Some((buf, _, _)) = inner.frame.take() else {
            return;
        };
        inner.spare = Some(buf);
    }

    pub(crate) fn give_back(&self, buf: Vec<u8>) {
        self.inner.lock().spare = Some(buf);
    }

    pub(crate) fn take_recycle(&self) -> Option<Vec<u8>> {
        self.inner.lock().spare.take()
    }

    pub(crate) fn wake_waiters(&self) {
        let _inner = self.inner.lock();
        self.condvar.notify_all();
    }

    fn wait(&self, control: &Control, deadline: Option<Instant>) -> Result<Option<(Vec<u8>, Instant, Geometry)>, Error> {
        let mut inner = self.inner.lock();
        loop {
            if let Some(frame) = inner.frame.take() {
                return Ok(Some(frame));
            }
            if control.stopped.load(Ordering::Acquire) {
                // Do not use a default Stopped here. stop stores Stopped, and an acquire error stores its reason, before stopped is visible.
                return Err(control.stop_reason.lock().clone().expect("stop reason"));
            }
            let Some(deadline) = deadline else {
                self.condvar.wait(&mut inner);
                continue;
            };
            let remain = deadline.saturating_duration_since(Instant::now());
            if remain.is_zero() {
                return Ok(None);
            }
            self.condvar.wait_for(&mut inner, remain);
        }
    }
}

struct CaptureExit<'a> {
    dda: &'a RwLock<DdaCapture>,
    staging_ring: &'a StagingRing,
    pending: &'a PendingSlot,
    control: &'a Control,
}

impl Drop for CaptureExit<'_> {
    // Do not move this exit work back after the capture loop. A panic skips that code, and the converter and next_frame then wait forever.
    // Do not hold a DDA lock across the capture loop. This drop takes the write lock after unwind releases the inner guards.
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.control.store_stop_reason(Error::Other("capture thread panicked".into()));
        }
        // Only this thread uses the duplication. Release it here so that a new session can duplicate this output before drop.
        self.dda.write().duplication = None;
        self.control.set_stopped();
        self.staging_ring.wake_waiters();
        self.pending.wake_waiters();
    }
}

fn retry_after_access_lost(control: &Control, err: Error) -> bool {
    // Do not retry Other. AccessLost covers mode change, session disconnect, and denied desktop access.
    // Do not bring back a 30-count retry on the live duplication.
    // Do not grow this wait. DuplicateOutput fails until the output is ready. A fixed wait retries soon after resume.
    // Do not keep a light DuplicateOutput path. Full init covers mode, origin, and crop.
    match err {
        Error::AccessLost => {
            control.wait_stopped(Duration::from_millis(REINIT_BACKOFF_MS));
            control.rebuild.store(true, Ordering::Release);
            true
        }
        err => {
            control.store_stop_reason(err);
            false
        }
    }
}

pub(crate) fn capture_loop(
    dda: Arc<RwLock<DdaCapture>>,
    staging_ring: Arc<StagingRing>,
    pending: Arc<PendingSlot>,
    control: Arc<Control>,
    adapter_index: u32,
    output_index: u32,
    crop: Arc<Mutex<CropCallback>>,
) {
    let _exit = CaptureExit {
        dda: &dda,
        staging_ring: &staging_ring,
        pending: &pending,
        control: &control,
    };
    let mut last_acquire: Option<Instant> = None;
    let mut was_paused = false;

    while !control.stopped.load(Ordering::Acquire) {
        if control.rebuild.swap(false, Ordering::AcqRel) {
            staging_ring.drop_ready();
            staging_ring.wait_idle(&control.stopped);
            pending.discard();
            if control.stopped.load(Ordering::Acquire) {
                break;
            }
            // Release the current duplication before a new DuplicateOutput. A process can have only one duplication on an output.
            let generation = {
                let mut dda_guard = dda.write();
                let next = dda_guard.geometry.generation.wrapping_add(1);
                dda_guard.duplication = None;
                next
            };
            let choose = crop.lock().clone();
            let new_dda = match DdaCapture::init(adapter_index, output_index, &*choose, generation, STAGING_RING_SIZE) {
                Ok(new_dda) => new_dda,
                Err(err) => {
                    if retry_after_access_lost(&control, err) {
                        continue;
                    }
                    break;
                }
            };
            // Do not restart the session threads. wait_idle makes sure that the converter holds no slot, so a swap under the write lock is sufficient.
            // Do not keep a crop-only reconfigure method. Crop size still needs new staging textures.
            // One init path covers crop and mode. Do not reuse the live device on crop rebuild. One init path is simpler, not cheaper.
            *dda.write() = new_dda;
            last_acquire = None;
            continue;
        }

        if control.pause.load(Ordering::Acquire) {
            if !was_paused {
                staging_ring.drop_ready();
                was_paused = true;
            }
            std::thread::sleep(PAUSE_POLL);
            continue;
        }
        was_paused = false;

        let fps = control.target_fps.load(Ordering::Relaxed);
        if fps > 0
            && let Some(last) = last_acquire
        {
            let interval = Duration::from_secs(1) / fps;
            let remain = interval.saturating_sub(last.elapsed());
            if !remain.is_zero() {
                std::thread::sleep(remain.min(PAUSE_POLL));
                continue;
            }
        }

        // Do not hold the read lock across the AccessLost wait. The lock covers the 16 ms acquire wait and the copy.
        let result = {
            let dda = dda.read();
            dda.acquire_next_to_staging(&staging_ring)
        };

        let acquired = match result {
            Ok(acquired) => acquired,
            Err(err) => {
                if retry_after_access_lost(&control, err) {
                    continue;
                }
                break;
            }
        };
        let Some((acquired_at, idx)) = acquired else {
            continue;
        };

        last_acquire = Some(acquired_at);
        staging_ring.mark_ready(idx, acquired_at);
    }
}

pub(crate) fn converter_loop(dda: Arc<RwLock<DdaCapture>>, staging_ring: Arc<StagingRing>, pending: Arc<PendingSlot>, control: Arc<Control>) {
    let mut frame_buf = {
        let dda = dda.read();
        Vec::with_capacity(dda.geometry.crop.width as usize * dda.geometry.crop.height as usize * 4)
    };

    while !control.stopped.load(Ordering::Acquire) {
        let Some((idx, acquired_at)) = staging_ring.take_newest(&control.stopped) else {
            break;
        };

        // Frame owns a Vec, so a CPU front still copies.
        let (geometry, mapped) = {
            let dda = dda.read();
            let geometry = dda.geometry;
            (geometry, map_staging_to_vec(&dda.context, &dda.staging[idx], geometry.crop.width, geometry.crop.height, &mut frame_buf))
        };
        match mapped {
            Ok(MapOutcome::Copied) => {}
            Ok(MapOutcome::Busy) => {
                staging_ring.free_slot(idx);
                continue;
            }
            Err(err) => {
                staging_ring.free_slot(idx);
                control.store_stop_reason(err);
                break;
            }
        }

        pending.push(&control, frame_buf, acquired_at, geometry);
        staging_ring.free_slot(idx);
        frame_buf = pending.take_recycle().unwrap_or_default();
    }

    control.set_stopped();
    pending.wake_waiters();
}
