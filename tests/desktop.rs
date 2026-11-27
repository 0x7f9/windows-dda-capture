use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use windows::Wdk::Graphics::Direct3D::{D3DKMT_SCHEDULINGPRIORITYCLASS, D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH, D3DKMT_SCHEDULINGPRIORITYCLASS_REALTIME, D3DKMTGetProcessSchedulingPriorityClass};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows_dda_capture::{Capture, CaptureBuilder, Crop, Error, GpuPriority, Screenshot};

const LIMIT: Duration = Duration::from_secs(10);

// A process can have only one duplication on an output. Each test takes this lock so that the tests do not run at the same time.
static OUTPUT: Mutex<()> = Mutex::new(());

fn output_lock() -> MutexGuard<'static, ()> {
    OUTPUT.lock().unwrap_or_else(|e| e.into_inner())
}

// A regression must fail the test, not hang the suite. The helper thread leaks if f never returns.
fn within<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(LIMIT) {
        Ok(value) => value,
        Err(RecvTimeoutError::Timeout) => panic!("{what} did not finish within {LIMIT:?}"),
        Err(RecvTimeoutError::Disconnected) => panic!("{what} panicked"),
    }
}

fn assert_desktop_pixels(pixels: &[u8], crop: Crop) {
    assert_eq!(pixels.len(), crop.width as usize * crop.height as usize * 4);
    assert!(pixels.chunks_exact(4).all(|px| px[3] == 255), "desktop pixels have alpha 255, an empty surface has alpha 0");
}

fn gpu_class() -> D3DKMT_SCHEDULINGPRIORITYCLASS {
    let mut class = D3DKMT_SCHEDULINGPRIORITYCLASS::default();
    let status = unsafe { D3DKMTGetProcessSchedulingPriorityClass(GetCurrentProcess(), &mut class) };
    assert!(status.0 >= 0, "D3DKMTGetProcessSchedulingPriorityClass returned 0x{:08X}", status.0 as u32);
    class
}

fn start_then_panic_in_crop() -> Arc<Capture> {
    let capture = Arc::new(Capture::start().unwrap());
    capture.set_crop(|_, _| panic!("crop callback panic from test"));
    let session = Arc::clone(&capture);
    let err = within("next_frame after crop panic", move || {
        loop {
            if let Err(err) = session.next_frame() {
                return err;
            }
        }
    });
    assert_eq!(err, Error::Other("capture thread panicked".into()));
    capture
}

#[test]
#[ignore = "needs a Windows desktop session and a GPU"]
fn screenshot_full_returns_desktop_image() {
    let _output = output_lock();
    let shot = within("Screenshot::grab", Screenshot::grab).unwrap();
    let geometry = shot.geometry;
    let full = Crop {
        x: 0,
        y: 0,
        width: geometry.output_width,
        height: geometry.output_height,
    };
    assert_eq!(geometry.crop, full);
    assert_desktop_pixels(shot.bgra(), full);
}

#[test]
#[ignore = "needs a Windows desktop session and a GPU"]
fn screenshot_crop_returns_desktop_image() {
    let _output = output_lock();
    let crop = Crop { x: 10, y: 20, width: 333, height: 77 };
    let shot = within("Screenshot::grab_with", move || Screenshot::grab_with(0, 0, Some(crop))).unwrap();
    assert_eq!(shot.geometry.crop, crop);
    assert_desktop_pixels(shot.bgra(), crop);
}

#[test]
#[ignore = "needs a Windows desktop session and a GPU"]
fn crop_panic_on_rebuild_then_stop_and_drop() {
    let _output = output_lock();
    let capture = start_then_panic_in_crop();
    let session = Arc::clone(&capture);
    within("stop after crop panic", move || session.stop());
    within("drop after crop panic", move || drop(capture));
}

#[test]
#[ignore = "needs a Windows desktop session and a GPU"]
fn crop_panic_on_rebuild_releases_output_and_drops() {
    let _output = output_lock();
    let capture = start_then_panic_in_crop();
    let second = Capture::start().expect("a new session on the same output after the capture thread panicked");
    drop(second);
    within("drop after crop panic", move || drop(capture));
}

#[test]
#[ignore = "needs a Windows desktop session and a GPU"]
fn stop_ends_session_with_stopped() {
    let _output = output_lock();
    let capture = Arc::new(Capture::start().unwrap());
    capture.wait_frame(Duration::from_millis(200)).unwrap();
    let session = Arc::clone(&capture);
    within("stop", move || session.stop());
    let session = Arc::clone(&capture);
    assert_eq!(within("next_frame after stop", move || session.next_frame().err()), Some(Error::Stopped));
    within("drop", move || drop(capture));
}

// The class belongs to the process and stays after a session. Each test compares against its own reads, so test order does not matter.
#[test]
#[ignore = "needs a Windows desktop session and a GPU"]
fn default_start_keeps_gpu_class() {
    let _output = output_lock();
    let before = gpu_class();
    let capture = Capture::start().unwrap();
    capture.wait_frame(Duration::from_millis(200)).unwrap();
    assert_eq!(gpu_class(), before);
    within("drop", move || drop(capture));
}

#[test]
#[ignore = "needs a Windows desktop session and a GPU"]
fn gpu_priority_sets_class_and_streams() {
    let _output = output_lock();
    for (priority, class) in [(GpuPriority::High, D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH), (GpuPriority::Realtime, D3DKMT_SCHEDULINGPRIORITYCLASS_REALTIME)] {
        let capture = Arc::new(CaptureBuilder::new().gpu_priority(priority).start().unwrap());
        assert_eq!(gpu_class(), class);
        capture.wait_frame(Duration::from_millis(200)).unwrap();
        let session = Arc::clone(&capture);
        within("stop", move || session.stop());
        within("drop", move || drop(capture));
    }
}

#[test]
#[ignore = "needs a Windows desktop session and a GPU"]
fn stop_releases_output_for_new_session() {
    let _output = output_lock();
    let first = Arc::new(Capture::start().unwrap());
    let session = Arc::clone(&first);
    within("stop", move || session.stop());

    let second = Capture::start().expect("a new session on the same output while the stopped handle is alive");
    second.wait_frame(Duration::from_millis(200)).unwrap();
    let geometry = first.geometry();
    assert_eq!(geometry.generation, 1);
    assert!(geometry.crop.width > 0 && geometry.crop.height > 0);

    drop(second);
    within("drop", move || drop(first));
}
