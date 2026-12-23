// SPDX-License-Identifier: GPL-3.0-only

//! The upload/readback half of the packed-`u32` storage-buffer path
//! (`pack.rs` is the arithmetic half).
//!
//! **Alignment.** `wgpu::COPY_BYTES_PER_ROW_ALIGNMENT` (256 bytes) governs
//! buffer<->texture copies only; it does not apply here. `map_async` /
//! `get_mapped_range` panic (`map_async`) or return an error
//! (`get_mapped_range`) unless the mapped slice starts at an offset
//! aligned to `wgpu::MAP_ALIGNMENT` (8 bytes) and its length is a multiple
//! of 4 bytes. Mapping the whole buffer from offset 0 satisfies the first
//! unconditionally; packing to `u32` words satisfies the second by
//! construction, including the odd-sample-count tail (`pack.rs`: 5 samples
//! -> 3 words -> 12 bytes, a multiple of 4, not of 8, and legal).

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use focusforge_core::tile::Tile;
use focusforge_core::timing::{TimingCounter, gpu_tile_stage, measurement_scope, record_timing};

use crate::device::{GpuError, await_loss};
#[cfg(not(target_endian = "little"))]
use crate::pack::pack_samples;
use crate::pack::packed_len;

/// Incremented once per [`download_buffer`] or [`collect_staging`] call -- the counter
/// `warp_to_fusion_never_reads_back` reads through [`readback_count`]
/// to prove a whole warped tile costs exactly 2 readbacks (composite +
/// Z-Map), not one per frame.
static READBACK_COUNT: AtomicU64 = AtomicU64::new(0);

/// The number of [`download_buffer`] calls made so far, process-wide. Not
/// reset between calls: a test that needs a delta reads this before and
/// after the operation it measures.
pub fn readback_count() -> u64 {
    READBACK_COUNT.load(Ordering::SeqCst)
}

/// Creates a `STORAGE | COPY_DST | COPY_SRC` buffer of exactly `byte_len`
/// bytes, labelled `label`, with the same usage flags as [`upload_tile`].
/// The device zero-initialises a fresh buffer before its first use, so a
/// caller that needs zeros takes a new buffer and writes none; a buffer that
/// is reused is not zeroed again.
pub fn create_storage_buffer(device: &wgpu::Device, byte_len: u64, label: &str) -> wgpu::Buffer {
    record_timing(TimingCounter::BufferCreations, 1);
    #[cfg(feature = "gpu-tests")]
    let byte_len = crate::harness::refused_buffer_size(device, byte_len);
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: byte_len,
        usage: wgpu::BufferUsages::STORAGE
            | wgpu::BufferUsages::COPY_DST
            | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    })
}

/// Creates a [`create_storage_buffer`] buffer of `byte_len` bytes, fills it
/// through `write` and counts the bytes as uploaded. Every host-to-device
/// buffer write of a tile goes through here or [`crate::pipeline::upload_params`].
fn upload_into_new<E>(
    device: &wgpu::Device,
    byte_len: usize,
    label: &str,
    write: impl FnOnce(&wgpu::Buffer) -> Result<(), E>,
) -> Result<wgpu::Buffer, E> {
    let _stage = gpu_tile_stage(TimingCounter::GpuTileUploadNs);
    let buffer = create_storage_buffer(device, byte_len as u64, label);
    #[cfg(feature = "gpu-tests")]
    crate::harness::forced_upload_loss();
    write(&buffer)?;
    record_timing(TimingCounter::UploadBytes, byte_len as u64);
    Ok(buffer)
}

/// Writes `bytes` into a new [`create_storage_buffer`] buffer via
/// `queue.write_buffer` and counts them as uploaded.
pub(crate) fn upload_storage(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    bytes: &[u8],
    label: &str,
) -> wgpu::Buffer {
    let Ok(buffer) =
        upload_into_new::<std::convert::Infallible>(device, bytes.len(), label, |buffer| {
            queue.write_buffer(buffer, 0, bytes);
            Ok(())
        });
    buffer
}

/// Writes `bytes`, a non-empty multiple of 4 bytes, to the start of `buffer`
/// through `queue.write_buffer_with`: `fill` writes them straight into the
/// staging view, so no host buffer holds them first.
///
/// `GpuError::DeviceOutOfMemory` when the device refuses the staging view.
pub(crate) fn write_with(
    queue: &wgpu::Queue,
    buffer: &wgpu::Buffer,
    byte_len: usize,
    fill: impl FnOnce(wgpu::WriteOnly<'_, [u8]>),
) -> Result<(), GpuError> {
    let Some(size) = wgpu::BufferSize::new(byte_len as u64) else {
        return Ok(());
    };
    let view = queue.write_buffer_with(buffer, 0, size);
    #[cfg(feature = "gpu-tests")]
    let view = view.filter(|_| !crate::harness::refused_upload());
    let Some(mut view) = view else {
        return Err(GpuError::DeviceOutOfMemory {
            detail: format!("the device refused a {byte_len}-byte upload staging view"),
        });
    };
    fill(view.slice(..));
    Ok(())
}

/// Writes `samples` to the start of `buffer` as little-endian `u32` words, two
/// samples per word, low half first (`crate::pack`), the last word's high half
/// zero for an odd count. The buffer holds `packed_len(samples.len())` bytes
/// at least. On a little-endian host the sample slice is copied into the
/// staging view as it is; a big-endian host packs it first.
pub(crate) fn write_samples(
    queue: &wgpu::Queue,
    buffer: &wgpu::Buffer,
    samples: &[u16],
) -> Result<(), GpuError> {
    let byte_len = packed_len(samples.len());
    #[cfg(target_endian = "little")]
    return write_with(queue, buffer, byte_len, |mut view| {
        let even = samples.len() & !1;
        let head: &[u8] = bytemuck::cast_slice(&samples[..even]);
        match samples.get(even) {
            None => view.copy_from_slice(head),
            Some(&last) => {
                let (mut body, mut tail) = view.split_at(head.len());
                body.copy_from_slice(head);
                tail.copy_from_slice(&u32::from(last).to_le_bytes());
            }
        }
    });
    #[cfg(not(target_endian = "little"))]
    {
        let packed = pack_samples(samples);
        record_timing(TimingCounter::PackedBytes, packed.len() as u64);
        write_with(queue, buffer, byte_len, |mut view| {
            view.copy_from_slice(&packed);
        })
    }
}

/// Writes `bytes` to the start of `buffer` via `queue.write_buffer` and counts
/// them as uploaded. The write lands before the next submission's commands, so
/// two passes of one submission that need different bytes need different buffers.
///
/// `GpuError::DeviceOutOfMemory` when a refusal is forced; the queue write
/// itself reports a real refusal through the caller's error scope.
pub(crate) fn write_counted(
    queue: &wgpu::Queue,
    buffer: &wgpu::Buffer,
    bytes: &[u8],
) -> Result<(), GpuError> {
    let _stage = gpu_tile_stage(TimingCounter::GpuTileUploadNs);
    #[cfg(feature = "gpu-tests")]
    if crate::harness::refused_upload() {
        return Err(GpuError::DeviceOutOfMemory {
            detail: format!("the device refused a {}-byte upload", bytes.len()),
        });
    }
    queue.write_buffer(buffer, 0, bytes);
    record_timing(TimingCounter::UploadBytes, bytes.len() as u64);
    Ok(())
}

/// Uploads `data` into a new [`create_storage_buffer`] buffer as
/// little-endian `f32` words. A little-endian host copies the slice into the
/// staging view as it is; a big-endian host converts each value first.
/// Pyramid levels stay `f32` on both sides: packing them to `u16` would lose
/// the working precision parity rests on.
pub fn upload_f32(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    data: &[f32],
) -> Result<wgpu::Buffer, GpuError> {
    let label = "focusforge-gpu-fuse-f32-upload";
    #[cfg(target_endian = "little")]
    return upload_into_new(device, data.len() * 4, label, |buffer| {
        write_with(queue, buffer, data.len() * 4, |mut view| {
            view.copy_from_slice(bytemuck::cast_slice(data));
        })
    });
    #[cfg(not(target_endian = "little"))]
    {
        let bytes: Vec<u8> = data.iter().flat_map(|value| value.to_le_bytes()).collect();
        record_timing(TimingCounter::PackedBytes, bytes.len() as u64);
        Ok(upload_storage(device, queue, &bytes, label))
    }
}

/// The `f32` counterpart of [`download_buffer`]: reads back exactly `len`
/// `f32`s from `src` through a `COPY_DST | MAP_READ` staging buffer,
/// decoded with explicit `f32::from_le_bytes`.
pub fn download_f32(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    src: &wgpu::Buffer,
    len: usize,
) -> Result<Vec<f32>, GpuError> {
    let byte_len = (len * 4) as u64;
    let bytes = download_buffer(device, queue, src, byte_len)?;
    Ok(bytes
        .chunks_exact(4)
        .map(|word| {
            f32::from_le_bytes(
                word.try_into()
                    .expect("chunks_exact(4) always yields 4 bytes"),
            )
        })
        .collect())
}

/// Uploads `tile`'s packed samples into a new `STORAGE | COPY_DST | COPY_SRC`
/// buffer, via `create_buffer` + `queue.write_buffer_with` (never
/// `mapped_at_creation`, so the same path works with a tile of any size).
pub fn upload_tile(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    tile: &Tile,
) -> Result<wgpu::Buffer, GpuError> {
    upload_samples(device, queue, &tile.samples, "focusforge-gpu-tile-upload")
}

/// [`upload_tile`] of a bare sample slice, packed as [`write_samples`] writes it.
pub fn upload_samples(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    samples: &[u16],
    label: &str,
) -> Result<wgpu::Buffer, GpuError> {
    upload_into_new(device, packed_len(samples.len()), label, |buffer| {
        write_samples(queue, buffer, samples)
    })
}

/// The longest a wait on one submission blocks.
pub(crate) const WAIT_TIMEOUT: Duration = Duration::from_secs(60);

/// Blocks until the device has finished the submission `index`, which frees
/// the staging and deferred buffer drops of everything submitted up to it.
/// `Err(GpuError::Readback)` if the wait fails or times out.
pub(crate) fn wait_for_submission(
    device: &wgpu::Device,
    index: wgpu::SubmissionIndex,
) -> Result<(), GpuError> {
    let _stage = gpu_tile_stage(TimingCounter::GpuTileWaitNs);
    device
        .poll(wgpu::PollType::Wait {
            submission_index: Some(index),
            timeout: Some(WAIT_TIMEOUT),
        })
        .map(drop)
        .map_err(|err| GpuError::Readback {
            detail: format!("device.poll failed while waiting for a submission: {err}"),
        })
}

/// Copies `byte_len` bytes of `src` back to the host through a
/// `COPY_DST | MAP_READ` staging buffer. `Err(GpuError::Readback)` if
/// `device.poll` fails, the `map_async` callback never fires, the mapping it
/// delivers is an error, or the device is lost before the mapped range is read.
pub fn download_buffer(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    src: &wgpu::Buffer,
    byte_len: u64,
) -> Result<Vec<u8>, GpuError> {
    let staging = create_staging_buffer(device, byte_len, "focusforge-gpu-readback-staging");
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("focusforge-gpu-readback-encoder"),
    });
    encoder.copy_buffer_to_buffer(src, 0, &staging, 0, byte_len);
    let submission = queue.submit(Some(encoder.finish()));
    collect_staging(device, &staging, byte_len, submission, WAIT_TIMEOUT)
}

/// A `COPY_DST | MAP_READ` buffer of `byte_len` bytes for a readback.
pub(crate) fn create_staging_buffer(
    device: &wgpu::Device,
    byte_len: u64,
    label: &str,
) -> wgpu::Buffer {
    record_timing(TimingCounter::BufferCreations, 1);
    #[cfg(feature = "gpu-tests")]
    let byte_len = crate::harness::refused_buffer_size(device, byte_len);
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: byte_len,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    })
}

/// [`download_buffer`] without the staging copy: maps the first `byte_len`
/// bytes of `staging`, which `submission` has already been given a copy into,
/// waits for it (at most `bound`) and returns them.
/// On `Err` the buffer may still hold a pending map; a caller that retains it
/// drops it.
pub(crate) fn collect_staging(
    device: &wgpu::Device,
    staging: &wgpu::Buffer,
    byte_len: u64,
    submission: wgpu::SubmissionIndex,
    bound: Duration,
) -> Result<Vec<u8>, GpuError> {
    READBACK_COUNT.fetch_add(1, Ordering::SeqCst);
    let slice = staging.slice(..byte_len);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |result| {
        let _ = tx.send(result);
    });
    {
        let _wait = measurement_scope("gpu_readback_wait");
        let _stage = gpu_tile_stage(TimingCounter::GpuTileWaitNs);
        device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(bound),
            })
            .map_err(|err| GpuError::Readback {
                detail: format!("device.poll failed while waiting for readback map: {err}"),
            })?;
    }
    rx.recv_timeout(bound)
        .map_err(|_| GpuError::Readback {
            detail: "map_async callback never fired".to_string(),
        })?
        .map_err(|err| GpuError::Readback {
            detail: format!("failed to map readback staging buffer: {err}"),
        })?;

    #[cfg(feature = "gpu-tests")]
    crate::harness::forced_readback_loss();

    let data = read_mapped(device, || {
        let data = slice.get_mapped_range().map(|view| view.to_vec());
        staging.unmap();
        data
    })?;
    record_timing(TimingCounter::ReadbackBytes, byte_len);
    Ok(data)
}

/// Runs `run`, a device call. wgpu panics inside such a call, with no error
/// form, when the device is lost: reading a mapped range, or writing to the
/// queue. Once [`await_loss`] confirms `device` lost, the panic becomes
/// `Err(on_loss())`, its report dropped; on a healthy device the report is
/// printed and recorded, and the panic re-raised. The panic hook runs before
/// the unwind with wgpu's locks held and only holds the report back, so it
/// cannot tell a loss from any other panic.
pub(crate) fn contain_device_loss<T>(
    device: &wgpu::Device,
    on_loss: impl FnOnce() -> GpuError,
    run: impl FnOnce() -> T,
) -> Result<T, GpuError> {
    focusforge_core::gpu::catch_device_call_panic(run).map_err(|panic| {
        if await_loss(device) {
            on_loss()
        } else {
            panic.resume()
        }
    })
}

/// Runs `read`, a read of a mapped buffer's range, under
/// [`contain_device_loss`]; a `MapRangeError` it returns becomes
/// `Err(GpuError::Readback)`.
pub(crate) fn read_mapped<T>(
    device: &wgpu::Device,
    read: impl FnOnce() -> Result<T, wgpu::MapRangeError>,
) -> Result<T, GpuError> {
    contain_device_loss(device, readback_lost, read)?.map_err(|err| GpuError::Readback {
        detail: format!("failed to read the mapped readback buffer: {err}"),
    })
}

/// The error of a mapped read whose buffer the device loss destroyed.
pub(crate) fn readback_lost() -> GpuError {
    GpuError::Readback {
        detail: "the readback buffer was destroyed when the graphics device was lost".to_string(),
    }
}

/// The error of a tile, alignment or blend operation whose device call
/// panicked on a lost device.
pub(crate) fn operation_lost() -> GpuError {
    GpuError::DeviceLost {
        detail: "a device call failed when the graphics device was lost".to_string(),
    }
}

#[cfg(all(test, feature = "gpu-tests"))]
mod tests {
    use std::panic::PanicHookInfo;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex, PoisonError};

    use super::*;

    /// Held by the tests that poll the shared device: the probe in
    /// `the_panic_hook_does_not_poll_the_device` fires on any thread's poll.
    static DEVICE_POLLS: Mutex<()> = Mutex::new(());
    /// A `MapRangeError` from the read (here: the buffer is not mapped) comes
    /// back as `GpuError::Readback`, not as a panic.
    #[test]
    fn a_map_range_error_becomes_a_readback_error() {
        let Some(shared) = crate::device::shared_device_or_skip() else {
            return;
        };
        let device = shared.device();
        let unmapped = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("unmapped readback buffer"),
            size: 16,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let outcome = read_mapped(device, || {
            unmapped
                .slice(..)
                .get_mapped_range()
                .map(|view| view.to_vec())
        });
        match outcome {
            Err(GpuError::Readback { detail }) => assert!(
                detail.contains("failed to read the mapped readback buffer"),
                "unexpected detail: {detail}"
            ),
            other => panic!("expected GpuError::Readback, got {other:?}"),
        }
    }

    /// A panic in the read while the device is healthy is not a device loss:
    /// it propagates with its own payload, after the report the hook held back
    /// has run, on the shared device and on a device with no handlers.
    #[test]
    fn a_panic_on_a_healthy_device_is_reraised() {
        let Some(shared) = crate::device::shared_device_or_skip() else {
            return;
        };
        let (spare, _queue) = crate::device::spare_device().expect("the shared device is up");
        let _serial = DEVICE_POLLS.lock().unwrap_or_else(PoisonError::into_inner);
        for device in [shared.device(), &spare] {
            let reported = Arc::new(AtomicBool::new(false));
            let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = contain_device_loss(device, readback_lost, || {
                    let reported = Arc::clone(&reported);
                    focusforge_core::gpu::defer_panic_report(Box::new(move || {
                        reported.store(true, Ordering::SeqCst);
                    }));
                    panic!("healthy read failed")
                });
            }))
            .expect_err("the panic must reach the caller");
            assert_eq!(caught.downcast_ref::<&str>(), Some(&"healthy read failed"));
            assert!(
                reported.load(Ordering::SeqCst),
                "a panic that is no device loss is reported"
            );
        }
    }

    /// A panic hook runs before the panicking thread unwinds, so it still
    /// holds the wgpu locks the panic was raised under, while a device poll
    /// waits for locks that other threads hold until they get those: what the
    /// hook does inside a device call must not poll the device.
    #[test]
    fn the_panic_hook_does_not_poll_the_device() {
        let Some(shared) = crate::device::shared_device_or_skip() else {
            return;
        };
        let _serial = DEVICE_POLLS.lock().unwrap_or_else(PoisonError::into_inner);
        // wgpu runs this from the first device poll after it is queued.
        let polled = Arc::new(AtomicBool::new(false));
        let probe = Arc::clone(&polled);
        shared
            .queue()
            .on_submitted_work_done(move || probe.store(true, Ordering::SeqCst));

        let polled_in_hook = Arc::new(AtomicBool::new(false));
        let previous: Arc<dyn Fn(&PanicHookInfo<'_>) + Send + Sync> =
            Arc::from(std::panic::take_hook());
        let test_thread = std::thread::current().id();
        std::panic::set_hook({
            let previous = Arc::clone(&previous);
            let polled = Arc::clone(&polled);
            let polled_in_hook = Arc::clone(&polled_in_hook);
            Box::new(move |info| {
                if std::thread::current().id() == test_thread {
                    if focusforge_core::gpu::in_device_call() {
                        focusforge_core::gpu::defer_panic_report(Box::new(|| {}));
                    }
                    polled_in_hook.store(polled.load(Ordering::SeqCst), Ordering::SeqCst);
                } else {
                    previous(info);
                }
            })
        });
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = contain_device_loss(shared.device(), operation_lost, || {
                panic!("healthy write failed")
            });
        }));
        std::panic::set_hook(Box::new(move |info| previous(info)));

        assert!(caught.is_err(), "a healthy-device panic is re-raised");
        assert!(
            polled.load(Ordering::SeqCst),
            "the probe fires from a device poll"
        );
        assert!(
            !polled_in_hook.load(Ordering::SeqCst),
            "the panic hook polled the device"
        );
    }
}
