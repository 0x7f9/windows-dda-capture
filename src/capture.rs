use std::fmt;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use windows::Wdk::Graphics::Direct3D::{D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH, D3DKMT_SCHEDULINGPRIORITYCLASS_REALTIME, D3DKMTSetProcessSchedulingPriorityClass};
use windows::Win32::System::Threading::GetCurrentProcess;

use crate::Error;
use crate::dda::DdaCapture;
use crate::pipeline::{Control, PendingSlot, capture_loop, converter_loop};
use crate::slot_state::{STAGING_RING_SIZE, StagingRing};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Crop {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

pub(crate) type CropCallback = Arc<dyn Fn(u32, u32) -> Option<Crop> + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub output_width: u32,
    pub output_height: u32,
    pub crop: Crop,
    pub output_x: i32,
    pub output_y: i32,
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuPriority {
    High,
    Realtime,
}

/// Builder for a streaming Capture session.
///
/// Defaults: adapter 0, output 0, 120 fps, full desktop, no GPU priority change.
///
/// # Examples
///
/// ```no_run
/// use windows_dda_capture::{CaptureBuilder, Crop};
///
/// let capture = CaptureBuilder::new()
///     .adapter(0)
///     .output(1)
///     .crop(move |_, _| Some(Crop { x: 0, y: 0, width: 640, height: 480 }))
///     .start()?;
/// # Ok::<(), windows_dda_capture::Error>(())
/// ```
pub struct CaptureBuilder {
    target_fps: u32,
    adapter_index: u32,
    output_index: u32,
    crop: CropCallback,
    gpu_priority: Option<GpuPriority>,
}

impl CaptureBuilder {
    pub fn new() -> Self {
        Self {
            target_fps: 120,
            adapter_index: 0,
            output_index: 0,
            crop: Arc::new(|_, _| None),
            gpu_priority: None,
        }
    }

    pub fn fps(mut self, target_fps: u32) -> Self {
        self.target_fps = target_fps;
        self
    }

    pub fn adapter(mut self, adapter_index: u32) -> Self {
        self.adapter_index = adapter_index;
        self
    }

    pub fn output(mut self, output_index: u32) -> Self {
        self.output_index = output_index;
        self
    }

    /// Return None for the full mode. Return a Crop to crop.
    /// If the rectangle does not fit, start and rebuild fail with InvalidCrop.
    /// The crate runs this callback at session start and on each rebuild.
    /// Start runs the callback on the caller thread. A panic in the callback goes to the caller of start.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use windows_dda_capture::{CaptureBuilder, Crop};
    ///
    /// let capture = CaptureBuilder::new()
    ///     .crop(|mode_w, mode_h| {
    ///         if mode_w >= 640 && mode_h >= 480 {
    ///             Some(Crop { x: (mode_w - 640) / 2, y: (mode_h - 480) / 2, width: 640, height: 480 })
    ///         } else {
    ///             None
    ///         }
    ///     })
    ///     .start()?;
    /// # Ok::<(), windows_dda_capture::Error>(())
    /// ```
    pub fn crop<F>(mut self, f: F) -> Self
    where
        F: Fn(u32, u32) -> Option<Crop> + Send + Sync + 'static,
    {
        self.crop = Arc::new(f);
        self
    }

    /// Set the GPU scheduling priority class of the process at start. Without this call, the crate makes no change.
    /// The class applies to the full process, so other GPU work of the process also gets it. The class stays after the session stops.
    /// Use it when a foreground app keeps the GPU at full load. Without it, each frame copy can wait for a GPU time slice of about 30 ms.
    /// If Windows rejects the class, start fails with Error::Other. The crate does not try a different class.
    ///
    /// One measurement used Windows 11 with hardware GPU scheduling and an NVIDIA GPU. There, Realtime removed the wait without administrator rights.
    /// High had no effect there. Other GPUs, drivers, and schedulers have no measurement.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use windows_dda_capture::{CaptureBuilder, GpuPriority};
    ///
    /// let capture = CaptureBuilder::new().gpu_priority(GpuPriority::Realtime).start()?;
    /// # Ok::<(), windows_dda_capture::Error>(())
    /// ```
    pub fn gpu_priority(mut self, priority: GpuPriority) -> Self {
        self.gpu_priority = Some(priority);
        self
    }

    pub fn start(self) -> Result<Capture, Error> {
        let Self {
            target_fps,
            adapter_index,
            output_index,
            crop,
            gpu_priority,
        } = self;
        let dda = Arc::new(RwLock::new(DdaCapture::init(adapter_index, output_index, &*crop, 1, STAGING_RING_SIZE)?));
        // Do not set the class again on rebuild. The class belongs to the process, and a new device gets the same class.
        if let Some(priority) = gpu_priority {
            let class = match priority {
                GpuPriority::High => D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH,
                GpuPriority::Realtime => D3DKMT_SCHEDULINGPRIORITYCLASS_REALTIME,
            };
            let status = unsafe { D3DKMTSetProcessSchedulingPriorityClass(GetCurrentProcess(), class) };
            if status.0 < 0 {
                return Err(Error::Other(format!("D3DKMTSetProcessSchedulingPriorityClass returned 0x{:08X}", status.0 as u32)));
            }
        }
        let crop = Arc::new(Mutex::new(crop));
        let control = Arc::new(Control::new(target_fps));
        let staging = Arc::new(StagingRing::new());
        let pending = Arc::new(PendingSlot::new());

        let capture_thread = std::thread::spawn({
            let dda = Arc::clone(&dda);
            let crop = Arc::clone(&crop);
            let staging = Arc::clone(&staging);
            let pending = Arc::clone(&pending);
            let control = Arc::clone(&control);
            move || capture_loop(dda, staging, pending, control, adapter_index, output_index, crop)
        });

        let converter_thread = std::thread::spawn({
            let dda = Arc::clone(&dda);
            let staging = Arc::clone(&staging);
            let pending = Arc::clone(&pending);
            let control = Arc::clone(&control);
            move || converter_loop(dda, staging, pending, control)
        });
        Ok(Capture {
            crop,
            pending,
            dda,
            threads: Mutex::new(Some((converter_thread, capture_thread))),
            control,
        })
    }
}

pub struct Frame {
    pub geometry: Geometry,
    pub acquired_at: Instant,
    pixels: Vec<u8>,
    pending: Arc<PendingSlot>,
}

impl Frame {
    pub fn bgra(&self) -> &[u8] {
        &self.pixels
    }

    /// Swap the pooled buffer with replacement.
    /// The swap copies no pixels.
    /// The replacement must already have capacity for this crop.
    /// Drop returns the buffer that remains to the capture spare.
    #[inline]
    pub fn exchange_pixels(&mut self, replacement: Vec<u8>) -> Vec<u8> {
        // Do not remove this swap. The caller takes the filled buffer to another thread and leaves a sized spare. An empty return makes the converter allocate.
        // Do not grow or reject replacement. Grow allocates on the caller thread. Reject needs an error path this swap does not have.
        std::mem::replace(&mut self.pixels, replacement)
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        let buf = std::mem::take(&mut self.pixels);
        self.pending.give_back(buf);
    }
}

impl fmt::Debug for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Frame")
            .field("geometry", &self.geometry)
            .field("acquired_at", &self.acquired_at)
            .field("bgra_len", &self.pixels.len())
            .finish_non_exhaustive()
    }
}

pub struct Capture {
    crop: Arc<Mutex<CropCallback>>,
    pending: Arc<PendingSlot>,
    dda: Arc<RwLock<DdaCapture>>,
    threads: Mutex<Option<(JoinHandle<()>, JoinHandle<()>)>>,
    control: Arc<Control>,
}

impl Capture {
    pub fn start() -> Result<Self, Error> {
        CaptureBuilder::new().start()
    }

    pub fn set_fps(&self, fps: u32) {
        self.control.target_fps.store(fps, Ordering::Relaxed);
    }

    pub fn set_paused(&self, paused: bool) {
        self.control.pause.store(paused, Ordering::Release);
        if paused {
            self.pending.discard();
        }
    }

    // Do not drop geometry. The crop callback sees the mode size. It does not see the monitor origin. A caller can need that origin before any frame.
    pub fn geometry(&self) -> Geometry {
        self.dda.read().geometry
    }

    /// Replace the crop callback. None from the callback is the full output.
    /// The crate runs the callback at each rebuild. Rebuild fails with InvalidCrop
    /// if the rectangle does not fit.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use windows_dda_capture::{Capture, Crop};
    ///
    /// let capture = Capture::start()?;
    /// capture.set_crop(move |_, _| Some(Crop { x: 80, y: 40, width: 640, height: 480 }));
    /// let frame = capture.next_frame()?;
    /// let _ = frame.geometry;
    /// # Ok::<(), windows_dda_capture::Error>(())
    /// ```
    pub fn set_crop<F>(&self, f: F)
    where
        F: Fn(u32, u32) -> Option<Crop> + Send + Sync + 'static,
    {
        *self.crop.lock() = Arc::new(f);
        self.request_rebuild();
    }

    /// Run the current crop callback again.
    /// The callback can read live config. set_crop replaces the callback.
    pub fn request_rebuild(&self) {
        self.control.rebuild.store(true, Ordering::Release);
    }

    /// Blocks until a frame arrives or the session stops.
    pub fn next_frame(&self) -> Result<Frame, Error> {
        let (pixels, acquired_at, geometry) = self.pending.pop(&self.control)?;
        Ok(Frame {
            pixels,
            geometry,
            acquired_at,
            pending: Arc::clone(&self.pending),
        })
    }

    pub fn wait_frame(&self, timeout: Duration) -> Result<Option<Frame>, Error> {
        let Some((pixels, acquired_at, geometry)) = self.pending.pop_timeout(&self.control, timeout)? else {
            return Ok(None);
        };
        Ok(Some(Frame {
            pixels,
            geometry,
            acquired_at,
            pending: Arc::clone(&self.pending),
        }))
    }

    pub fn stop(&self) {
        self.control.store_stop_reason(Error::Stopped);
        self.control.set_stopped();

        let Some((converter_thread, capture_thread)) = self.threads.lock().take() else {
            return;
        };
        self.pending.wake_waiters();
        let _ = converter_thread.join();
        let _ = capture_thread.join();
        self.pending.discard();
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop();
    }
}
