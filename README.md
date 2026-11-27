# windows-dda-capture

Low-latency [DXGI Desktop Duplication](https://learn.microsoft.com/en-us/windows/win32/direct3ddxgi/desktop-dup-api) for Windows. Packed BGRA frames for vision, AI, and bot pipelines.

Acquire and GPU copy run on one thread. Map-to-CPU runs on another. A staging ring lets capture stay one frame ahead of the converter.

## Quick start

```rust
use windows_dda_capture::Capture;

let capture = Capture::start()?;

while let Ok(frame) = capture.next_frame() {
    let pixels = frame.bgra(); // crop.width * crop.height * 4
    let _latency = frame.acquired_at.elapsed();
}

use windows_dda_capture::{CaptureBuilder, Crop};

let capture = CaptureBuilder::new()
    .adapter(0)
    .output(0)
    .crop(move |_, _| Some(Crop { x: 0, y: 0, width: 640, height: 480 }))
    .start()?;
```

### Pause

```rust
use windows_dda_capture::CaptureBuilder;

let capture = CaptureBuilder::new().start()?;

capture.set_paused(true);
capture.set_paused(false);
```

### GPU priority

```rust
use windows_dda_capture::{CaptureBuilder, GpuPriority};

// Sets the GPU scheduling class of the whole process. Off by default.
// Use when a foreground app keeps the GPU at full load and frame copies wait.
let capture = CaptureBuilder::new().gpu_priority(GpuPriority::Realtime).start()?;
```

### Crop from mode size

```rust
use windows_dda_capture::{CaptureBuilder, Crop};

let capture = CaptureBuilder::new()
    .crop(|mode_w, mode_h| {
        if mode_w >= 640 && mode_h >= 480 {
            Some(Crop { x: (mode_w - 640) / 2, y: (mode_h - 480) / 2, width: 640, height: 480 })
        } else {
            None // full mode
        }
    })
    .start()?;
```

### Rebuild crop

```rust
use windows_dda_capture::{Capture, Crop};

let capture = Capture::start()?;

capture.set_crop(move |_, _| Some(Crop { x: 80, y: 40, width: 640, height: 480 }));

while let Ok(frame) = capture.next_frame() {
    let _ = frame.geometry.generation;
}

capture.request_rebuild();
```
