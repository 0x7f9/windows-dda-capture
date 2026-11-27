use std::time::{Duration, Instant};

use windows::Win32::Foundation::{E_ACCESSDENIED, HMODULE};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_FLAG, D3D11_MAP_FLAG_DO_NOT_WAIT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_MODE_CHANGE_IN_PROGRESS, DXGI_ERROR_NOT_CURRENTLY_AVAILABLE,
    DXGI_ERROR_SESSION_DISCONNECTED, DXGI_ERROR_UNSUPPORTED, DXGI_ERROR_WAIT_TIMEOUT, DXGI_ERROR_WAS_STILL_DRAWING, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1,
    IDXGIOutputDuplication, IDXGIResource,
};
use windows::core::Interface;

use crate::Error;
use crate::capture::{Crop, Geometry};
use crate::slot_state::StagingRing;

pub(crate) struct DdaCapture {
    pub(crate) duplication: Option<IDXGIOutputDuplication>,
    pub(crate) context: ID3D11DeviceContext,
    pub(crate) staging: Vec<ID3D11Texture2D>,
    pub(crate) geometry: Geometry,
}

impl DdaCapture {
    pub(crate) fn init(adapter_index: u32, output_index: u32, choose_crop: impl FnOnce(u32, u32) -> Option<Crop>, generation: u64, staging_count: usize) -> Result<Self, Error> {
        // Do not call CoInitializeEx before this init. The DXGI and D3D11 create functions do not need COM initialization. Only CoCreateInstance needs it.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
        let adapter: IDXGIAdapter1 = unsafe { factory.EnumAdapters1(adapter_index)? };
        let output1: IDXGIOutput1 = unsafe { adapter.EnumOutputs(output_index)? }.cast()?;

        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_FLAG(0),
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
        }

        let (Some(device), Some(context)) = (device, context) else {
            return Err(Error::Other("D3D11CreateDevice returned no device".into()));
        };
        // Do not skip SetMultithreadProtected for Screenshot. One init path is simpler.
        let multithread: ID3D11Multithread = context.cast()?;
        unsafe {
            let _ = multithread.SetMultithreadProtected(true);
        }

        let output_desc = unsafe { output1.GetDesc()? };
        let duplication: IDXGIOutputDuplication = unsafe { output1.DuplicateOutput(&device)? };
        let dupl_desc = unsafe { duplication.GetDesc() };
        let output_width = dupl_desc.ModeDesc.Width;
        let output_height = dupl_desc.ModeDesc.Height;
        let crop = Self::resolve_crop(output_width, output_height, choose_crop(output_width, output_height))?;
        let mut staging = Vec::with_capacity(staging_count);
        for _ in 0..staging_count {
            staging.push(Self::create_staging_texture(&device, crop.width, crop.height)?);
        }

        Ok(Self {
            duplication: Some(duplication),
            context,
            staging,
            geometry: Geometry {
                output_width,
                output_height,
                crop,
                output_x: output_desc.DesktopCoordinates.left,
                output_y: output_desc.DesktopCoordinates.top,
                generation,
            },
        })
    }

    pub(crate) fn acquire_next_to_staging(&self, staging_ring: &StagingRing) -> Result<Option<(Instant, usize)>, Error> {
        const STREAM_ACQUIRE_WAIT_MS: u32 = 16;
        let dupl = self.duplication.as_ref().expect("duplication is released only during rebuild");
        let Some((_acquired, info, texture)) = Self::acquire_desktop(dupl, STREAM_ACQUIRE_WAIT_MS)? else {
            return Ok(None);
        };
        // Do not treat LastPresentTime 0 as a new frame. DXGI can return success when only the cursor changes. Do not stamp last_acquire from this path.
        if info.LastPresentTime == 0 {
            return Ok(None);
        }

        let acquired_at = Instant::now();
        // Do not call reserve before AcquireNextFrame. A call with no frame keeps that slot in use. The converter cannot map a copied frame.
        let staging_idx = staging_ring.reserve_slot();
        copy_crop_to_staging(&self.context, &self.staging[staging_idx], &texture, self.geometry.crop);
        Ok(Some((acquired_at, staging_idx)))
    }

    pub(crate) fn capture_bgra(&self) -> Result<Vec<u8>, Error> {
        const TIMEOUT: Duration = Duration::from_secs(5);
        // Do not call the stream acquire. That path needs the staging ring, and its 16 ms wait is for a stream loop.
        let dupl = self.duplication.as_ref().expect("duplication is released only during rebuild");
        let deadline = Instant::now() + TIMEOUT;
        let (_acquired, texture) = loop {
            let remain = deadline.saturating_duration_since(Instant::now());
            if remain.is_zero() {
                return Err(Error::Other("screenshot acquire timed out".into()));
            }
            let Some((acquired, info, texture)) = Self::acquire_desktop(dupl, remain.as_millis() as u32)? else {
                return Err(Error::Other("screenshot acquire timed out".into()));
            };
            // Do not accept LastPresentTime 0. The first frame after DuplicateOutput can hold only the pointer shape, and its desktop surface is empty.
            // Do not check pixel values instead. A black desktop is a valid image. The skipped frame is released before the next acquire.
            if info.LastPresentTime != 0 {
                break (acquired, texture);
            }
        };
        let crop = self.geometry.crop;
        copy_crop_to_staging(&self.context, &self.staging[0], &texture, crop);

        let mut pixels = Vec::new();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { self.context.Map(&self.staging[0], 0, D3D11_MAP_READ, 0, Some(&mut mapped))? };
        let _mapped = MappedTex {
            context: &self.context,
            tex: &self.staging[0],
        };
        copy_mapped_to_vec(&mapped, crop.width, crop.height, &mut pixels)?;
        Ok(pixels)
    }

    fn resolve_crop(output_width: u32, output_height: u32, crop: Option<Crop>) -> Result<Crop, Error> {
        let Some(crop) = crop else {
            return Ok(Crop {
                x: 0,
                y: 0,
                width: output_width,
                height: output_height,
            });
        };
        if crop.width == 0 || crop.height == 0 || crop.x > output_width || crop.y > output_height || crop.width > output_width - crop.x || crop.height > output_height - crop.y {
            return Err(Error::InvalidCrop);
        }
        Ok(crop)
    }

    fn create_staging_texture(device: &ID3D11Device, width: u32, height: u32) -> Result<ID3D11Texture2D, Error> {
        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&tex_desc, None, Some(&mut tex))? };
        tex.ok_or_else(|| Error::Other("staging texture creation returned no texture".into()))
    }

    fn acquire_desktop(dupl: &IDXGIOutputDuplication, wait_ms: u32) -> Result<Option<(AcquiredFrame<'_>, DXGI_OUTDUPL_FRAME_INFO, ID3D11Texture2D)>, Error> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut slot: Option<IDXGIResource> = None;
        if let Err(e) = unsafe { dupl.AcquireNextFrame(wait_ms, &mut info, &mut slot) } {
            if e.code() == DXGI_ERROR_WAIT_TIMEOUT {
                return Ok(None);
            }
            return Err(e.into());
        }
        let acquired = AcquiredFrame { dupl };
        let Some(resource) = slot else {
            return Err(Error::Other("acquire returned no resource".into()));
        };
        let texture = resource.cast()?;
        Ok(Some((acquired, info, texture)))
    }
}

struct AcquiredFrame<'a> {
    dupl: &'a IDXGIOutputDuplication,
}

impl Drop for AcquiredFrame<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = self.dupl.ReleaseFrame();
        }
    }
}

struct MappedTex<'a> {
    context: &'a ID3D11DeviceContext,
    tex: &'a ID3D11Texture2D,
}

impl Drop for MappedTex<'_> {
    fn drop(&mut self) {
        unsafe { self.context.Unmap(self.tex, 0) };
    }
}

pub(crate) enum MapOutcome {
    Copied,
    Busy,
}

pub(crate) fn map_staging_to_vec(context: &ID3D11DeviceContext, tex: &ID3D11Texture2D, width: u32, height: u32, out_buf: &mut Vec<u8>) -> Result<MapOutcome, Error> {
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    const MAP_SPIN_TRIES: u32 = 16;
    const MAP_RETRY: Duration = Duration::from_micros(500);
    const MAP_DEADLINE: Duration = Duration::from_millis(100);
    let deadline = Instant::now() + MAP_DEADLINE;
    // Do not use a blocking Map. Capture copies the other slot on this context. A blocking Map holds the multithread lock until the GPU copy of this slot ends.
    // Do not retry Map without a deadline. The converter holds an InUse slot. Rebuild wait_idle waits on that.
    // Do not use thread sleep for the first Map retries. Windows thread sleep waits about 500 microseconds and creates a timer for each call.
    // Do not spin until the deadline. A spin for the full deadline keeps the converter core busy.
    let mut spins = 0u32;
    loop {
        let Err(e) = (unsafe { context.Map(tex, 0, D3D11_MAP_READ, D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32, Some(&mut mapped)) }) else {
            break;
        };
        if e.code() != DXGI_ERROR_WAS_STILL_DRAWING {
            return Err(e.into());
        }
        if Instant::now() >= deadline {
            return Ok(MapOutcome::Busy);
        }
        if spins < MAP_SPIN_TRIES {
            spins += 1;
            std::hint::spin_loop();
            continue;
        }
        std::thread::sleep(MAP_RETRY);
    }
    let _mapped = MappedTex { context, tex };
    copy_mapped_to_vec(&mapped, width, height, out_buf)?;
    Ok(MapOutcome::Copied)
}

fn copy_crop_to_staging(context: &ID3D11DeviceContext, dst: &ID3D11Texture2D, src: &ID3D11Texture2D, crop: Crop) {
    // Do not patch dirty rectangles into a slot. The converter can skip a snapshot.
    // Do not call CopyResource for a full mode. CopySubresourceRegion with this box copies the same pixels.
    let region = D3D11_BOX {
        left: crop.x,
        top: crop.y,
        front: 0,
        right: crop.x + crop.width,
        bottom: crop.y + crop.height,
        back: 1,
    };
    unsafe {
        context.CopySubresourceRegion(dst, 0, 0, 0, 0, src, 0, Some(&region));
    }
}

fn copy_mapped_to_vec(mapped: &D3D11_MAPPED_SUBRESOURCE, width: u32, height: u32, out_buf: &mut Vec<u8>) -> Result<(), Error> {
    let row_bytes = width as usize * 4;
    let height = height as usize;
    let total_bytes = row_bytes * height;
    out_buf.clear();
    out_buf.reserve(total_bytes);

    let row_pitch = mapped.RowPitch as usize;
    if row_pitch < row_bytes {
        return Err(Error::Other(format!("RowPitch {row_pitch} < row_bytes {row_bytes}")));
    }

    let dst_ptr = out_buf.as_mut_ptr();
    let base_ptr = mapped.pData as *const u8;
    if row_pitch == row_bytes {
        unsafe { std::ptr::copy_nonoverlapping(base_ptr, dst_ptr, total_bytes) };
    } else {
        for y in 0..height {
            unsafe {
                std::ptr::copy_nonoverlapping(base_ptr.add(y * row_pitch), dst_ptr.add(y * row_bytes), row_bytes);
            }
        }
    }
    unsafe { out_buf.set_len(total_bytes) };

    Ok(())
}

impl From<windows::core::Error> for Error {
    fn from(e: windows::core::Error) -> Self {
        let code = e.code();
        if code == DXGI_ERROR_ACCESS_LOST
            || code == DXGI_ERROR_MODE_CHANGE_IN_PROGRESS
            || code == DXGI_ERROR_NOT_CURRENTLY_AVAILABLE
            || code == DXGI_ERROR_SESSION_DISCONNECTED
            || code == E_ACCESSDENIED
        {
            return Error::AccessLost;
        }
        if code == DXGI_ERROR_DEVICE_REMOVED || code == DXGI_ERROR_DEVICE_HUNG || code == DXGI_ERROR_DEVICE_RESET || code == DXGI_ERROR_UNSUPPORTED {
            return Error::DeviceGone;
        }
        Error::Other(format!("0x{:08X}", code.0 as u32))
    }
}
