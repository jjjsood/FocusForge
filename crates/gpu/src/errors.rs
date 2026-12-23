// SPDX-License-Identifier: GPL-3.0-only

//! Error handlers for two devices -- the render device a caller hands in,
//! and the headless compute device this crate owns -- and the state each
//! leaves behind.
//!
//! With no matching error scope and no installed handler, wgpu routes an
//! error into `default_error_handler`, which panics. [`install_handlers`]
//! replaces that with a log record, so a diagnosable failure never takes
//! the process down.
//!
//! Error scopes and the dispatch label are both **thread-local**: wgpu keys
//! scopes by `ThreadId` and routes an error to the innermost matching scope
//! of the raising thread, so [`with_validation_scope`] and
//! [`record_dispatch`] have to run on the same thread as the dispatch they
//! describe -- which they do, since a tile's whole GPU pipeline runs on the
//! one worker that owns it.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use crate::device::GpuError;

/// Set by the render device's device-lost callback and never cleared: a lost
/// device stays lost for the life of the process, and no new device is
/// created. The render device is Slint's own -- [`install_handlers`], called
/// once from the GUI's rendering-setup notifier.
static DEVICE_LOST: AtomicBool = AtomicBool::new(false);

/// Set by the headless compute device's device-lost callback -- the second,
/// process-wide device [`crate::device::shared_device`] creates. Its own
/// flag, so a compute loss (finish the remaining tiles on the host) never
/// trips whatever a caller does with [`device_lost`] for the render device.
static COMPUTE_DEVICE_LOST: AtomicBool = AtomicBool::new(false);

/// What the compute device's device-lost callback reported, set before
/// [`COMPUTE_DEVICE_LOST`] so a reader of the flag finds it.
static COMPUTE_LOSS_DETAIL: OnceLock<String> = OnceLock::new();

/// `true` while the render device's allocations are being refused: set by the
/// first out-of-memory refusal of an episode, cleared by the next scoped call
/// that succeeds.
static RENDER_REFUSING: AtomicBool = AtomicBool::new(false);

/// Set with [`RENDER_REFUSING`] when an episode starts, cleared by
/// [`take_out_of_memory_notice`].
static OUT_OF_MEMORY_NOTICE: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// The label of the last kernel dispatched on this thread, reused in
    /// place so a dispatch costs no allocation.
    static LAST_DISPATCH: RefCell<String> = const { RefCell::new(String::new()) };
}

/// Installs `device`'s uncaptured-error handler and its device-lost
/// callback, the latter storing into `lost_flag` and, when given, the loss's
/// reason and message into `loss_detail`.
fn install_handlers_on(
    device: &wgpu::Device,
    lost_flag: &'static AtomicBool,
    loss_detail: Option<&'static OnceLock<String>>,
) {
    device.on_uncaptured_error(Arc::new(|error: wgpu::Error| {
        tracing::error!(
            kind = error_kind(&error),
            detail = %error,
            "graphics error outside every error scope"
        );
    }));
    device.set_device_lost_callback(move |reason, message| {
        if let Some(detail) = loss_detail {
            let text = if message.is_empty() {
                format!("{reason:?}")
            } else {
                format!("{reason:?}: {message}")
            };
            let _ = detail.set(text);
        }
        lost_flag.store(true, Ordering::SeqCst);
        tracing::error!(
            reason = ?reason,
            detail = %message,
            "graphics device lost; the tiles still to do run on the host"
        );
    });
}

/// Installs the render device's error handlers, latching [`DEVICE_LOST`] on
/// loss. Called once, from the GUI's own rendering-setup notifier.
pub fn install_handlers(device: &wgpu::Device) {
    install_handlers_on(device, &DEVICE_LOST, None);
}

/// Installs the headless compute device's error handlers, latching
/// [`COMPUTE_DEVICE_LOST`] on loss. Called once, from
/// [`crate::device::shared_device`]'s own initialiser.
pub(crate) fn install_compute_handlers(device: &wgpu::Device) {
    install_handlers_on(device, &COMPUTE_DEVICE_LOST, Some(&COMPUTE_LOSS_DETAIL));
}

fn error_kind(error: &wgpu::Error) -> &'static str {
    match error {
        wgpu::Error::OutOfMemory { .. } => "out-of-memory",
        wgpu::Error::Validation { .. } => "validation",
        wgpu::Error::Internal { .. } => "internal",
    }
}

/// `true` once the render device's device-lost callback has fired. wgpu
/// queues that callback and runs it from a later `Device::poll`, so a caller
/// that wants the freshest answer polls first; this bare read is for a
/// caller on a hot path (a redraw) that must not poll on every call and
/// relies on something else keeping the flag fresh.
pub fn device_lost() -> bool {
    DEVICE_LOST.load(Ordering::SeqCst)
}

/// `true` once the headless compute device's device-lost callback has fired.
/// [`crate::device::SharedDevice::lost`] polls first for the freshest answer
/// before reading this.
pub(crate) fn compute_device_lost() -> bool {
    COMPUTE_DEVICE_LOST.load(Ordering::SeqCst)
}

/// The reason and message the compute device's device-lost callback gave;
/// `None` until it has fired.
pub(crate) fn compute_device_lost_detail() -> Option<&'static str> {
    COMPUTE_LOSS_DETAIL.get().map(String::as_str)
}

/// Records `label` as the kernel this thread is dispatching, for a
/// validation error raised while [`with_validation_scope`] is open.
pub(crate) fn record_dispatch(label: &str) {
    LAST_DISPATCH.with_borrow_mut(|last| {
        last.clear();
        last.push_str(label);
    });
}

/// Runs `f` inside a `Validation` error scope. A captured error is logged and
/// returned as [`GpuError::KernelValidation`]: `f`'s value came from buffers a
/// failed dispatch never wrote, so it is discarded.
///
/// The `kernel` field names the dispatch in flight, which is the dispatch
/// that raised the error for every validation failure wgpu reports from
/// inside a compute pass. A validation error raised by a plain buffer
/// allocation between two passes is attributed to the pass before it.
pub fn with_validation_scope<T>(
    device: &wgpu::Device,
    f: impl FnOnce() -> T,
) -> Result<T, GpuError> {
    validation_scope(device, f, false)
}

/// [`with_validation_scope`] for the headless compute device: an error popped
/// once that device's loss is confirmed is returned the same way but logged
/// at DEBUG, since the loss line already told the story and tile operations
/// still in flight on the lost device each raise one.
pub(crate) fn with_compute_validation_scope<T>(
    device: &wgpu::Device,
    f: impl FnOnce() -> T,
) -> Result<T, GpuError> {
    validation_scope(device, f, true)
}

fn validation_scope<T>(
    device: &wgpu::Device,
    f: impl FnOnce() -> T,
    compute: bool,
) -> Result<T, GpuError> {
    let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let value = f();
    let Some(error) = crate::device::block_on(scope.pop()) else {
        return Ok(value);
    };
    let kernel = LAST_DISPATCH.with_borrow(|kernel| kernel.clone());
    let detail = error.to_string();
    // The loss callback runs from a poll, so poll before reading its flag.
    let device_lost = compute && {
        let _ = device.poll(wgpu::PollType::Poll);
        compute_device_lost()
    };
    log_validation_error(&kernel, &detail, device_lost);
    Err(GpuError::KernelValidation { kernel, detail })
}

/// Runs `f` on `device` inside an out-of-memory scope (outer) and a validation
/// scope (inner), with device-loss containment inside; a value built under a
/// caught error is discarded. `compute` names the headless compute device; any
/// other `device` is the render device, whose refusals feed
/// [`take_out_of_memory_notice`].
pub(crate) fn scoped_device_call<T>(
    device: &wgpu::Device,
    compute: bool,
    f: impl FnOnce() -> Result<T, GpuError>,
) -> Result<T, GpuError> {
    let refusal = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let inner = validation_scope(
        device,
        || crate::transfer::contain_device_loss(device, crate::transfer::operation_lost, f),
        compute,
    );
    let refused = crate::device::block_on(refusal.pop());
    let result = match refused {
        Some(err) => Err(GpuError::DeviceOutOfMemory {
            detail: err.to_string(),
        }),
        None => inner.and_then(|value| value).and_then(|value| value),
    };
    if !compute {
        match &result {
            Ok(_) => RENDER_REFUSING.store(false, Ordering::SeqCst),
            Err(GpuError::DeviceOutOfMemory { .. }) => {
                if !RENDER_REFUSING.swap(true, Ordering::SeqCst) {
                    OUT_OF_MEMORY_NOTICE.store(true, Ordering::SeqCst);
                }
            }
            Err(_) => {}
        }
    }
    result
}

/// `true` once per episode of render-device out-of-memory refusals, then
/// `false` until a scoped render-device call has succeeded and a later one is
/// refused again. A validation error raises no notice.
pub fn take_out_of_memory_notice() -> bool {
    OUT_OF_MEMORY_NOTICE.swap(false, Ordering::SeqCst)
}

fn log_validation_error(kernel: &str, detail: &str, device_lost: bool) {
    if device_lost {
        tracing::debug!(kernel = %kernel, detail = %detail, "graphics kernel failed validation");
    } else {
        tracing::error!(kernel = %kernel, detail = %detail, "graphics kernel failed validation");
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use super::log_validation_error;

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// The log lines `log_validation_error` writes at every level.
    fn logged(device_lost: bool) -> Vec<String> {
        let sink = Sink::default();
        let writer = sink.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            log_validation_error(
                "focusforge-gpu-test-pass",
                "a buffer is invalid",
                device_lost,
            );
        });
        let text = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        text.lines().map(str::to_owned).collect()
    }

    #[test]
    fn a_validation_error_logs_at_error_on_a_healthy_device() {
        let lines = logged(false);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("ERROR"), "{lines:?}");
        assert!(
            lines[0].contains("graphics kernel failed validation"),
            "{lines:?}"
        );
        assert!(lines[0].contains("focusforge-gpu-test-pass"), "{lines:?}");
    }

    #[test]
    fn a_validation_error_after_a_confirmed_loss_logs_at_debug_only() {
        let lines = logged(true);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("DEBUG"), "{lines:?}");
        assert!(
            !lines.iter().any(|line| line.contains("ERROR")),
            "{lines:?}"
        );
        assert!(lines[0].contains("a buffer is invalid"), "{lines:?}");
    }
}
