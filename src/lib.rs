//! Low-latency DXGI Desktop Duplication for Windows.
//!
//! Grab the desktop (or a crop) as packed BGRA CPU buffers for vision, AI, and
//! bot pipelines. The crate needs Direct3D 11 and DXGI Desktop Duplication.
//!
//! Streaming capture uses two background threads: one acquires and copies into a
//! two-slot GPU staging ring, the other maps the newest ready slot into a
//! recycled CPU Vec of u8. You always get the latest mapped frame; an unread
//! pending frame gets replaced.
//!
//! For a single grab with no background threads, use Screenshot.
//!
//! Pixels are packed BGRA (Crop.width times Crop.height times 4). Frame.geometry
//! matches that buffer, including after a rebuild. Capture.geometry is the live
//! session before a frame arrives. Compare Geometry.generation to detect a crop
//! or mode change. wait_frame returns on a timeout so the caller can apply pause,
//! fps, rebuild, and shutdown. set_paused drops a frame queued before pause.
//!
//! # Examples
//!
//! ```no_run
//! use windows_dda_capture::Capture;
//!
//! let capture = Capture::start()?;
//! while let Ok(frame) = capture.next_frame() {
//!     let pixels = frame.bgra();
//!     let _ = (pixels.len(), frame.geometry, frame.acquired_at.elapsed());
//! }
//! # Ok::<(), windows_dda_capture::Error>(())
//! ```
//!
//! ```no_run
//! use windows_dda_capture::{CaptureBuilder, Crop};
//!
//! let capture = CaptureBuilder::new()
//!     .adapter(0)
//!     .output(1)
//!     .crop(move |_, _| Some(Crop { x: 0, y: 0, width: 640, height: 480 }))
//!     .start()?;
//! while let Ok(frame) = capture.next_frame() {
//!     let _ = frame.bgra();
//! }
//! # Ok::<(), windows_dda_capture::Error>(())
//! ```
//!
//! ```no_run
//! use windows_dda_capture::Screenshot;
//!
//! let shot = Screenshot::grab()?;
//! let _ = shot.bgra();
//! # Ok::<(), windows_dda_capture::Error>(())
//! ```

mod capture;
mod dda;
mod pipeline;
mod screenshot;
mod slot_state;

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    DeviceGone,
    InvalidCrop,
    AccessLost,
    Stopped,
    Other(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DeviceGone => f.write_str("GPU removed, hung, reset, or duplication unsupported"),
            Self::InvalidCrop => f.write_str("crop does not fit the mode"),
            Self::AccessLost => f.write_str("duplication access lost"),
            Self::Stopped => f.write_str("capture stopped"),
            Self::Other(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for Error {}

pub use crate::capture::{Capture, CaptureBuilder, Crop, Frame, Geometry, GpuPriority};
pub use crate::screenshot::Screenshot;
