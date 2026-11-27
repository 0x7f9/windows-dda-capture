use std::fmt;

use crate::Error;
use crate::capture::{Crop, Geometry};
use crate::dda::DdaCapture;

pub struct Screenshot {
    pub geometry: Geometry,
    pixels: Vec<u8>,
}

impl Screenshot {
    pub fn grab() -> Result<Self, Error> {
        Self::grab_with(0, 0, None)
    }

    /// Crop is in output pixels. None is the full mode.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use windows_dda_capture::{Crop, Screenshot};
    ///
    /// let shot = Screenshot::grab_with(0, 1, Some(Crop { x: 0, y: 0, width: 640, height: 480 }))?;
    /// # Ok::<(), windows_dda_capture::Error>(())
    /// ```
    pub fn grab_with(adapter_index: u32, output_index: u32, crop: Option<Crop>) -> Result<Self, Error> {
        let dda = DdaCapture::init(adapter_index, output_index, |_, _| crop, 0, 1)?;
        let pixels = dda.capture_bgra()?;
        Ok(Screenshot { geometry: dda.geometry, pixels })
    }

    pub fn bgra(&self) -> &[u8] {
        &self.pixels
    }
}

impl fmt::Debug for Screenshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Screenshot")
            .field("geometry", &self.geometry)
            .field("bgra_len", &self.pixels.len())
            .finish_non_exhaustive()
    }
}
