// SPDX-License-Identifier: GPL-3.0-or-later
//! The WeMacro rail over Bluetooth LE. The controller advertises as `HC-08`,
//! takes the same frames as over USB as writes without response on
//! characteristic `ffe1`, and reports its status as notifications on that
//! characteristic.

use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use focusforge_capture::sequencer::Rig;
use focusforge_capture::{CaptureError, ErrorKind};

use super::{Config, bad, connect, pump};
use crate::{DeviceList, FoundDevice, OpenError, devices};

const DEVICE_NAME: &str = "HC-08";

/// One GATT characteristic that frames are written to.
trait Gatt: Send {
    /// Writes one chunk; a write that does not complete in time is `TimedOut`.
    fn write_chunk(&mut self, chunk: &[u8]) -> io::Result<()>;

    fn connected(&self) -> bool;
}

/// A byte link over a [`Gatt`]: each `write` takes at most `max_write` bytes, so
/// `write_all` splits a frame into chunks the link accepts.
struct GattLink<G> {
    gatt: G,
    max_write: usize,
}

impl<G: Gatt> GattLink<G> {
    fn new(gatt: G, max_write: usize) -> Self {
        Self {
            gatt,
            max_write: max_write.max(1),
        }
    }
}

impl<G: Gatt> Write for GattLink<G> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let len = buf.len().min(self.max_write);
        if len > 0 {
            self.gatt.write_chunk(&buf[..len])?;
        }
        Ok(len)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.gatt.connected() {
            Ok(())
        } else {
            Err(io::ErrorKind::BrokenPipe.into())
        }
    }
}

/// The characteristic's notifications as a byte stream: a read that waits
/// 250 ms for nothing is `TimedOut`, and the end of the channel is the end of
/// the stream.
struct Notifications {
    rx: Receiver<Vec<u8>>,
    pending: Vec<u8>,
    at: usize,
}

impl Read for Notifications {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.at == self.pending.len() {
            match self.rx.recv_timeout(Duration::from_millis(250)) {
                Ok(bytes) => (self.pending, self.at) = (bytes, 0),
                Err(RecvTimeoutError::Timeout) => return Err(io::ErrorKind::TimedOut.into()),
                Err(RecvTimeoutError::Disconnected) => return Ok(0),
            }
        }
        let n = buf.len().min(self.pending.len() - self.at);
        buf[..n].copy_from_slice(&self.pending[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

/// Connects over `link` and reads the controller's statuses from `rx` on a
/// thread of their own.
fn connect_notified(
    link: Box<dyn Write + Send>,
    config: Config,
    rx: Receiver<Vec<u8>>,
) -> io::Result<Rig> {
    let reader = Notifications {
        rx,
        pending: Vec::new(),
        at: 0,
    };
    let (rig, feed) = connect(link, config);
    std::thread::Builder::new()
        .name("wemacro-status".into())
        .spawn(move || pump(reader, feed))?;
    Ok(rig)
}

/// A seen peripheral: address and local name.
type Found = (String, Option<String>);

/// The address of the controller among `found`, or `None` while it is not
/// among them. With `device`, that address; without, the one named `HC-08`.
fn pick_peripheral(device: Option<&str>, found: &[Found]) -> Result<Option<String>, OpenError> {
    if let Some(device) = device {
        return Ok(found
            .iter()
            .map(|(address, _)| address)
            .find(|address| address.eq_ignore_ascii_case(device))
            .cloned());
    }
    let mut named = found
        .iter()
        .filter(|(_, name)| name.as_deref() == Some(DEVICE_NAME))
        .map(|(address, _)| address.as_str());
    match (named.next(), named.next()) {
        (None, _) => Ok(None),
        (Some(only), None) => Ok(Some(only.to_string())),
        (Some(first), Some(second)) => {
            let all: Vec<_> = [first, second].into_iter().chain(named).collect();
            Err(bad(
                "device",
                format!(
                    "several controllers found ({}); set `device` to one of them",
                    all.join(", ")
                ),
            ))
        }
    }
}

/// Polls `list` until the controller is among the peripherals it returns or
/// `deadline` has passed. `list` paces the loop.
fn scan(
    device: Option<&str>,
    deadline: Duration,
    mut list: impl FnMut() -> Result<Vec<Found>, CaptureError>,
) -> Result<String, OpenError> {
    let began = Instant::now();
    loop {
        if let Some(address) = pick_peripheral(device, &list()?)? {
            return Ok(address);
        }
        if began.elapsed() >= deadline {
            return Err(not_found(deadline).into());
        }
    }
}

fn not_found(deadline: Duration) -> CaptureError {
    CaptureError::new(
        ErrorKind::NotConnected,
        format!(
            "no WeMacro controller found over Bluetooth within {} s; switch it on \
             and bring it in range, or set `device`",
            deadline.as_secs_f64()
        ),
    )
}

/// Polls `list` until `deadline` has passed or `stop` is set, and lists each
/// peripheral it returned once, under the name it showed last. The automatic
/// choice is the one `scan` would take without a `device`. A stop is no
/// error, and neither is a poll that fails after it. `list` paces the loop.
fn listing(
    deadline: Duration,
    stop: &AtomicBool,
    mut list: impl FnMut() -> Result<Vec<Found>, CaptureError>,
) -> Result<DeviceList, OpenError> {
    let began = Instant::now();
    let mut seen: Vec<Found> = Vec::new();
    let mut stopped = false;
    loop {
        if stop.load(Ordering::Relaxed) {
            stopped = true;
            break;
        }
        let found = match list() {
            Ok(found) => found,
            Err(_) if stop.load(Ordering::Relaxed) => {
                stopped = true;
                break;
            }
            Err(error) => return Err(error.into()),
        };
        for (address, name) in found {
            match seen.iter_mut().find(|(known, _)| *known == address) {
                Some(entry) => entry.1 = name,
                None => seen.push((address, name)),
            }
        }
        if began.elapsed() >= deadline {
            break;
        }
    }
    let (chosen, reason) = match pick_peripheral(None, &seen) {
        Ok(Some(address)) => (Some(address), None),
        Ok(None) if stopped => (
            None,
            Some("the search was stopped before a WeMacro controller showed up".to_string()),
        ),
        Ok(None) => (None, Some(not_found(deadline).detail)),
        Err(error) => (None, Some(devices::reason(&error))),
    };
    Ok(DeviceList {
        devices: seen
            .into_iter()
            .map(|(address, name)| FoundDevice {
                automatic: chosen.as_deref() == Some(address.as_str()),
                value: address,
                detail: name.unwrap_or_default(),
            })
            .collect(),
        reason,
    })
}

fn adapter_ready(adapters: usize, powered_off: bool) -> Result<(), CaptureError> {
    let problem = if adapters == 0 {
        "no Bluetooth adapter found; plug one in or enable it"
    } else if powered_off {
        "the Bluetooth adapter is off; switch it on and retry"
    } else {
        return Ok(());
    };
    Err(CaptureError::new(ErrorKind::NotConnected, problem))
}

pub(super) use ble::{list, open};

mod ble {
    use std::future::Future;
    use std::sync::mpsc;

    use btleplug::api::{
        Central, CentralState, Characteristic, Manager as _, Peripheral as _, ScanFilter, WriteType,
    };
    use btleplug::platform::{Adapter, Manager, Peripheral};
    use futures::StreamExt;
    use tokio::runtime::{Builder, Runtime};
    use tokio::time::{sleep, timeout};

    use super::*;

    const SCAN_TIMEOUT: Duration = Duration::from_secs(10);
    const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
    const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
    /// The chunk every link takes: the default ATT MTU of 23 less its 3-byte
    /// header.
    const MIN_WRITE: usize = 20;
    const POLL: Duration = Duration::from_millis(250);
    /// How often a stoppable wait reads its flag.
    const STOP_CHECK: Duration = Duration::from_millis(50);

    /// 0xFFE1 in the Bluetooth base UUID.
    const CHARACTERISTIC: u128 = 0x0000_ffe1_0000_1000_8000_0080_5f9b_34fb;

    /// The controller's characteristic; every call blocks on its own runtime.
    struct BleGatt {
        peripheral: Peripheral,
        characteristic: Characteristic,
        runtime: Runtime,
    }

    fn not_connected(what: &str, detail: impl std::fmt::Display) -> CaptureError {
        CaptureError::new(ErrorKind::NotConnected, format!("{what}: {detail}"))
    }

    fn io_error(error: btleplug::Error) -> io::Error {
        let kind = match error {
            btleplug::Error::TimedOut(_) => io::ErrorKind::TimedOut,
            btleplug::Error::NotConnected | btleplug::Error::DeviceNotFound => {
                io::ErrorKind::NotConnected
            }
            _ => io::ErrorKind::Other,
        };
        io::Error::new(kind, error)
    }

    impl Gatt for BleGatt {
        fn write_chunk(&mut self, chunk: &[u8]) -> io::Result<()> {
            let write =
                self.peripheral
                    .write(&self.characteristic, chunk, WriteType::WithoutResponse);
            match bounded(&self.runtime, WRITE_TIMEOUT, &NEVER, write) {
                Some(result) => result.map_err(io_error),
                None => Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("no completion within {} s", WRITE_TIMEOUT.as_secs()),
                )),
            }
        }

        fn connected(&self) -> bool {
            let state = bounded(
                &self.runtime,
                WRITE_TIMEOUT,
                &NEVER,
                self.peripheral.is_connected(),
            );
            matches!(state, Some(Ok(true)))
        }
    }

    /// A flag no one raises: the calls that are never stopped pass it.
    static NEVER: AtomicBool = AtomicBool::new(false);

    /// Blocks on `call` for at most `limit`, or until `stop` is raised, and
    /// gives `None` for either end. The flag is read about every
    /// [`STOP_CHECK`]; the call always gets that long first, so a closing call
    /// still runs after a stop. The timer is created inside the runtime:
    /// `timeout` reads the current runtime when it is built, which outside
    /// `block_on` panics.
    fn bounded<T>(
        runtime: &Runtime,
        limit: Duration,
        stop: &AtomicBool,
        call: impl Future<Output = T>,
    ) -> Option<T> {
        runtime.block_on(async {
            let began = Instant::now();
            let mut call = std::pin::pin!(call);
            loop {
                let left = limit.saturating_sub(began.elapsed());
                if let Ok(value) = timeout(left.min(STOP_CHECK), call.as_mut()).await {
                    return Some(value);
                }
                if left <= STOP_CHECK || stop.load(Ordering::Relaxed) {
                    return None;
                }
            }
        })
    }

    /// Runs `call` to completion within `limit` and before `stop` is raised; a
    /// failure, a timeout or a stop is NotConnected, prefixed by `what`.
    fn within<T>(
        runtime: &Runtime,
        limit: Duration,
        stop: &AtomicBool,
        what: &str,
        call: impl Future<Output = btleplug::Result<T>>,
    ) -> Result<T, CaptureError> {
        match bounded(runtime, limit, stop, call) {
            Some(result) => result.map_err(|e| not_connected(what, e)),
            None if stop.load(Ordering::Relaxed) => Err(not_connected(what, "stopped")),
            None => Err(not_connected(
                what,
                format!("no answer within {} s", limit.as_secs()),
            )),
        }
    }

    async fn list_peripherals(adapter: &Adapter) -> btleplug::Result<Vec<(Peripheral, Found)>> {
        let mut seen = Vec::new();
        for peripheral in adapter.peripherals().await? {
            if let Some(properties) = peripheral.properties().await? {
                let found = (properties.address.to_string(), properties.local_name);
                seen.push((peripheral, found));
            }
        }
        Ok(seen)
    }

    fn ready_adapter(runtime: &Runtime, stop: &AtomicBool) -> Result<Adapter, CaptureError> {
        let adapters = within(
            runtime,
            CONNECT_TIMEOUT,
            stop,
            "cannot reach the Bluetooth service",
            async { Manager::new().await?.adapters().await },
        )?;
        let powered_off = match adapters.first() {
            Some(adapter) => {
                within(
                    runtime,
                    CONNECT_TIMEOUT,
                    stop,
                    "cannot read the Bluetooth adapter's state",
                    adapter.adapter_state(),
                )? == CentralState::PoweredOff
            }
            None => false,
        };
        adapter_ready(adapters.len(), powered_off)?;
        Ok(adapters
            .into_iter()
            .next()
            .expect("adapter_ready accepts at least one adapter"))
    }

    /// A runtime and the ready adapter on it, scanning. A worker keeps the
    /// D-Bus connection and the notifications flowing while a command waits
    /// outside the runtime. A raised `stop` ends the set-up as an error.
    fn begin_scan(stop: &AtomicBool) -> Result<(Runtime, Adapter), CaptureError> {
        let runtime = Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(|e| not_connected("cannot start the Bluetooth runtime", e))?;
        let started = ready_adapter(&runtime, stop).and_then(|adapter| {
            within(
                &runtime,
                CONNECT_TIMEOUT,
                stop,
                "cannot start scanning",
                adapter.start_scan(ScanFilter::default()),
            )?;
            Ok(adapter)
        });
        match started {
            Ok(adapter) => Ok((runtime, adapter)),
            Err(error) => {
                runtime.shutdown_background();
                Err(error)
            }
        }
    }

    /// The peripherals the adapter has seen after one poll interval.
    fn poll(
        runtime: &Runtime,
        adapter: &Adapter,
        stop: &AtomicBool,
    ) -> Result<Vec<Found>, CaptureError> {
        let seen = within(
            runtime,
            CONNECT_TIMEOUT,
            stop,
            "cannot list the Bluetooth devices",
            async {
                sleep(POLL).await;
                list_peripherals(adapter).await
            },
        )?;
        Ok(seen.into_iter().map(|(_, found)| found).collect())
    }

    /// The peripherals in range over the scan time, or until `stop` is set.
    /// Connects to none of them. A stop ends every step, set-up and closing
    /// included, within one poll interval; the runtime is shut down without
    /// waiting for the Bluetooth service's tasks.
    pub(in crate::wemacro) fn list(stop: &AtomicBool) -> Result<DeviceList, OpenError> {
        let (runtime, adapter) = match begin_scan(stop) {
            Ok(scan) => scan,
            Err(_) if stop.load(Ordering::Relaxed) => {
                return listing(SCAN_TIMEOUT, stop, || Ok(Vec::new()));
            }
            Err(error) => return Err(error.into()),
        };
        let listed = listing(SCAN_TIMEOUT, stop, || poll(&runtime, &adapter, stop));
        // Scanning ends best-effort, as in `open`.
        let _ = bounded(&runtime, CONNECT_TIMEOUT, stop, adapter.stop_scan());
        drop(adapter);
        runtime.shutdown_background();
        listed
    }

    /// Opens the controller over Bluetooth LE, scanning for it by `device` or
    /// by name.
    pub(in crate::wemacro) fn open(device: Option<&str>, config: Config) -> Result<Rig, OpenError> {
        let (runtime, adapter) = begin_scan(&NEVER)?;
        let address = scan(device, SCAN_TIMEOUT, || poll(&runtime, &adapter, &NEVER))?;
        let peripheral = within(
            &runtime,
            CONNECT_TIMEOUT,
            &NEVER,
            "cannot list the Bluetooth devices",
            list_peripherals(&adapter),
        )?
        .into_iter()
        .find(|(_, (found, _))| *found == address)
        .map(|(peripheral, _)| peripheral)
        .ok_or_else(|| not_connected("the controller disappeared", &address))?;
        // Scanning ends best-effort; a refusal does not stop the connection.
        let _ = bounded(&runtime, CONNECT_TIMEOUT, &NEVER, adapter.stop_scan());
        let what = format!("cannot connect to the controller at {address}");
        within(&runtime, CONNECT_TIMEOUT, &NEVER, &what, async {
            peripheral.connect().await?;
            peripheral.discover_services().await
        })?;
        let characteristic = peripheral
            .characteristics()
            .into_iter()
            .find(|c| c.uuid.as_u128() == CHARACTERISTIC)
            .ok_or_else(|| {
                not_connected(
                    &what,
                    "it offers no characteristic 0000ffe1-0000-1000-8000-00805f9b34fb",
                )
            })?;
        let max_write = usize::from(peripheral.mtu())
            .saturating_sub(3)
            .max(MIN_WRITE);
        let mut stream = within(
            &runtime,
            CONNECT_TIMEOUT,
            &NEVER,
            "cannot subscribe to the controller's status",
            async {
                let stream = peripheral.notifications().await?;
                peripheral.subscribe(&characteristic).await?;
                Ok(stream)
            },
        )?;
        let (tx, rx) = mpsc::channel();
        let uuid = characteristic.uuid;
        // The task holds only the sender, so the rig, which owns the runtime,
        // is never dropped on one of the runtime's own threads.
        runtime.spawn(async move {
            while let Some(notification) = stream.next().await {
                if notification.uuid == uuid && tx.send(notification.value).is_err() {
                    break;
                }
            }
        });
        let gatt = BleGatt {
            peripheral,
            characteristic,
            runtime,
        };
        let link = Box::new(GattLink::new(gatt, max_write));
        connect_notified(link, config, rx)
            .map_err(|e| not_connected("cannot start reading the controller's status", e).into())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn runtimes() -> Vec<Runtime> {
            vec![
                Builder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .build()
                    .unwrap(),
                Builder::new_current_thread().enable_all().build().unwrap(),
            ]
        }

        #[test]
        fn a_call_that_answers_returns_its_value_on_any_runtime() {
            for runtime in runtimes() {
                let answer = within(&runtime, Duration::from_secs(5), &NEVER, "what", async {
                    Ok(1)
                });
                assert_eq!(answer.unwrap(), 1);
            }
        }

        #[test]
        fn a_call_that_never_answers_is_not_connected_naming_the_limit() {
            for runtime in runtimes() {
                let error = within(
                    &runtime,
                    Duration::from_millis(20),
                    &NEVER,
                    "cannot do it",
                    std::future::pending::<btleplug::Result<()>>(),
                )
                .unwrap_err();
                assert_eq!(error.kind, ErrorKind::NotConnected);
                assert_eq!(error.detail, "cannot do it: no answer within 0 s");
            }
        }

        #[test]
        fn stoppable_a_call_that_never_answers_ends_soon_after_the_flag_goes_up() {
            for runtime in runtimes() {
                let stop = AtomicBool::new(false);
                let limit = Duration::from_secs(5);
                let began = Instant::now();
                let error = std::thread::scope(|scope| {
                    scope.spawn(|| {
                        std::thread::sleep(Duration::from_millis(100));
                        stop.store(true, Ordering::Relaxed);
                    });
                    within(
                        &runtime,
                        limit,
                        &stop,
                        "cannot do it",
                        std::future::pending::<btleplug::Result<()>>(),
                    )
                })
                .unwrap_err();
                assert_eq!(error.kind, ErrorKind::NotConnected);
                assert_eq!(error.detail, "cannot do it: stopped");
                // Far short of the limit, which a wait that ignores the flag runs to.
                let waited = began.elapsed();
                assert!(waited * 4 < limit, "{waited:?}");
            }
        }

        #[test]
        fn stoppable_a_call_that_answers_first_returns_its_value() {
            for runtime in runtimes() {
                let stop = AtomicBool::new(false);
                let answer = bounded(&runtime, Duration::from_secs(5), &stop, async {
                    sleep(Duration::from_millis(120)).await;
                    7
                });
                assert_eq!(answer, Some(7));
            }
        }

        #[test]
        fn stoppable_a_call_that_never_answers_ends_at_its_limit_while_the_flag_stays_down() {
            for runtime in runtimes() {
                let stop = AtomicBool::new(false);
                let error = within(
                    &runtime,
                    Duration::from_secs(1),
                    &stop,
                    "cannot do it",
                    std::future::pending::<btleplug::Result<()>>(),
                )
                .unwrap_err();
                assert_eq!(error.detail, "cannot do it: no answer within 1 s");
            }
        }
    }
}

#[cfg(test)]
mod scripted {
    use std::io::{self, Write};
    use std::sync::mpsc::{self, Sender};
    use std::sync::{Arc, Mutex};

    use focusforge_capture::sequencer::Rig;

    use super::Gatt;
    use crate::wemacro::scripted::Rail;
    use crate::wemacro::{Config, connect};

    #[derive(Default)]
    struct Inner {
        chunks: Vec<Vec<u8>>,
        writes: usize,
        time_out_at: Option<usize>,
        drop_after: Option<usize>,
        lost: bool,
    }

    /// A GATT characteristic that records the chunks written to it, fails on
    /// demand and passes what it takes to its rail; clones share it.
    #[derive(Clone, Default)]
    pub(super) struct Script {
        inner: Arc<Mutex<Inner>>,
        rail: Rail,
    }

    impl Script {
        pub(super) fn link(&self, max_write: usize) -> Box<dyn Write + Send> {
            Box::new(super::GattLink::new(self.clone(), max_write))
        }

        /// A rig over this characteristic whose statuses come from its rail.
        pub(super) fn connect(&self, max_write: usize, config: Config) -> Rig {
            let (rig, feed) = connect(self.link(max_write), config);
            self.rail.attach(feed);
            rig
        }

        /// A rig over this characteristic with its rail left unattached: every
        /// status reaches it as a notification sent on the returned channel.
        pub(super) fn connect_notifying(
            &self,
            max_write: usize,
            config: Config,
        ) -> (Rig, Sender<Vec<u8>>) {
            let (tx, rx) = mpsc::channel();
            let rig = super::connect_notified(self.link(max_write), config, rx)
                .expect("the status thread starts");
            (rig, tx)
        }

        pub(super) fn chunks(&self) -> Vec<Vec<u8>> {
            self.inner.lock().unwrap().chunks.clone()
        }

        pub(super) fn bytes(&self) -> Vec<u8> {
            self.chunks().concat()
        }

        /// The `nth` chunk write (1-based) times out and records nothing.
        pub(super) fn time_out_write(&self, nth: usize) {
            self.inner.lock().unwrap().time_out_at = Some(nth);
        }

        /// The link is gone once `n` chunks have been written.
        pub(super) fn drop_after_writes(&self, n: usize) {
            self.inner.lock().unwrap().drop_after = Some(n);
        }
    }

    impl Gatt for Script {
        fn write_chunk(&mut self, chunk: &[u8]) -> io::Result<()> {
            {
                let mut inner = self.inner.lock().unwrap();
                inner.writes += 1;
                if inner.lost {
                    return Err(io::ErrorKind::NotConnected.into());
                }
                if inner.time_out_at == Some(inner.writes) {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                inner.chunks.push(chunk.to_vec());
                if inner.drop_after == Some(inner.chunks.len()) {
                    inner.lost = true;
                }
            }
            self.rail.written(chunk);
            Ok(())
        }

        fn connected(&self) -> bool {
            !self.inner.lock().unwrap().lost
        }
    }
}

#[cfg(test)]
mod same_bytes_as_usb {
    use std::sync::Arc;
    use std::time::Duration;

    use focusforge_capture::sequencer::{self, Event, Rig, RunControl, Settings};

    use super::scripted::Script;
    use crate::wemacro::Config;
    use crate::wemacro::scripted::{self, Wire};

    const MAX_WRITES: [usize; 4] = [1, 5, 12, 20];

    fn config() -> Config {
        scripted::config(1000.0)
    }

    /// Move 1 mm, fire, move back, fire, stop; the reported positions.
    fn session(rig: Rig) -> Vec<i64> {
        let mut reported = Vec::new();
        rig.axis.move_to(1_000_000).unwrap();
        reported.push(rig.axis.position().unwrap());
        rig.trigger.fire().unwrap();
        rig.axis.move_to(0).unwrap();
        reported.push(rig.axis.position().unwrap());
        rig.trigger.fire().unwrap();
        rig.axis.stop().unwrap();
        reported
    }

    /// A 5-target ascending run with its prerun and return; the shots.
    fn run(rig: Rig) -> Vec<(i64, i64)> {
        let out = tempfile::tempdir().unwrap();
        let settings = Settings {
            settle: Duration::ZERO,
            prerun_nm: 500_000,
            post_shot: Duration::ZERO,
            frame_timeout: Duration::ZERO,
        };
        let control = RunControl::new(Arc::clone(&rig.axis));
        let mut shots = Vec::new();
        sequencer::run(
            &rig,
            &[0, 100_000, 200_000, 300_000, 400_000],
            &settings,
            out.path(),
            false,
            &control,
            |e| {
                if let Event::Shot { record, .. } = e {
                    shots.push((record.target_nm, record.reported_nm));
                }
            },
        )
        .expect("the run completes");
        shots
    }

    fn assert_chunked(script: &Script, max_write: usize) {
        for chunk in script.chunks() {
            assert!(
                (1..=max_write).contains(&chunk.len()),
                "a {}-byte chunk at a maximum of {max_write}",
                chunk.len()
            );
        }
    }

    #[test]
    fn a_session_arrives_byte_identical_at_every_write_size() {
        let wire = Wire::default();
        let expected = session(wire.connect(config()));
        assert_eq!(wire.bytes().len(), 5 * 12);
        for max_write in MAX_WRITES {
            let script = Script::default();
            assert_eq!(
                session(script.connect(max_write, config())),
                expected,
                "{max_write}"
            );
            assert_eq!(script.bytes(), wire.bytes(), "{max_write}");
            assert_chunked(&script, max_write);
        }
    }

    #[test]
    fn a_five_target_run_arrives_byte_identical_at_every_write_size() {
        let wire = Wire::default();
        let expected = run(wire.connect(config()));
        assert_eq!(expected.len(), 5);
        for max_write in MAX_WRITES {
            let script = Script::default();
            assert_eq!(
                run(script.connect(max_write, config())),
                expected,
                "{max_write}"
            );
            assert_eq!(script.bytes(), wire.bytes(), "{max_write}");
            assert_chunked(&script, max_write);
        }
    }

    #[test]
    fn a_frame_splits_where_the_write_size_says() {
        for (max_write, per_frame) in [(1, 12), (5, 3), (12, 1), (20, 1)] {
            let script = Script::default();
            let rig = script.connect(max_write, config());
            rig.trigger.fire().unwrap();
            assert_eq!(script.chunks().len(), per_frame, "{max_write}");
        }
    }
}

#[cfg(test)]
mod link_errors {
    use std::io::Write;
    use std::time::{Duration, Instant};

    use focusforge_capture::{CaptureError, ErrorKind};

    use super::scripted::Script;
    use super::{adapter_ready, pick_peripheral, scan};
    use crate::OpenError;
    use crate::wemacro::scripted;

    fn rig(script: &Script) -> focusforge_capture::sequencer::Rig {
        script.connect(20, scripted::config(1000.0))
    }

    fn peripheral(address: &str, name: &str) -> (String, Option<String>) {
        (address.to_string(), Some(name.to_string()))
    }

    fn not_connected(error: &OpenError) -> &str {
        match error {
            OpenError::Device(e) if e.kind == ErrorKind::NotConnected => &e.detail,
            other => panic!("expected a NotConnected device error, found {other}"),
        }
    }

    #[test]
    fn a_link_dropped_after_the_move_frame_is_not_connected_and_fire_fails_the_same_way() {
        let script = Script::default();
        script.drop_after_writes(1);
        let rig = rig(&script);
        let err = rig.axis.move_to(1_000_000).unwrap_err();
        assert_eq!(err.kind, ErrorKind::NotConnected);
        assert!(err.detail.contains("link was lost"), "{err}");
        let err = rig.trigger.fire().unwrap_err();
        assert_eq!(err.kind, ErrorKind::NotConnected);
        assert!(err.detail.contains("link was lost"), "{err}");
    }

    #[test]
    fn a_chunk_write_that_times_out_is_a_timeout_and_leaves_the_position() {
        let script = Script::default();
        script.time_out_write(1);
        let rig = rig(&script);
        let err = rig.axis.move_to(1_000_000).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Timeout);
        assert_eq!(rig.axis.position().unwrap(), 0);
        assert!(script.bytes().is_empty());
    }

    #[test]
    fn a_link_dropped_mid_frame_stops_the_frame_with_a_named_error() {
        let script = Script::default();
        script.drop_after_writes(2);
        let mut link = script.link(5);
        let err = link.write_all(&[7; 12]).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotConnected);
        assert_eq!(
            link.flush().unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );
        assert_eq!(script.bytes().len(), 10);
    }

    #[test]
    fn no_adapter_and_an_adapter_that_is_off_are_named() {
        let err: OpenError = adapter_ready(0, false).unwrap_err().into();
        assert!(
            not_connected(&err).contains("no Bluetooth adapter"),
            "{err}"
        );
        let err: OpenError = adapter_ready(1, true).unwrap_err().into();
        assert!(
            not_connected(&err).contains("Bluetooth adapter is off"),
            "{err}"
        );
        adapter_ready(1, false).unwrap();
    }

    #[test]
    fn a_scan_with_nothing_in_range_ends_at_its_deadline_naming_the_timeout() {
        let began = Instant::now();
        let err = scan(None, Duration::from_millis(50), || {
            std::thread::sleep(Duration::from_millis(5));
            Ok(vec![peripheral("AA:00:00:00:00:01", "Headphones")])
        })
        .unwrap_err();
        assert!(began.elapsed() < Duration::from_secs(1));
        assert!(
            not_connected(&err)
                .contains("no WeMacro controller found over Bluetooth within 0.05 s"),
            "{err}"
        );
    }

    #[test]
    fn a_scan_picks_the_controller_once_it_shows_up() {
        let mut polls = 0;
        let found = scan(None, Duration::from_secs(5), || {
            polls += 1;
            Ok(if polls < 3 {
                vec![]
            } else {
                vec![peripheral("AA:00:00:00:00:02", "HC-08")]
            })
        })
        .unwrap();
        assert_eq!((found.as_str(), polls), ("AA:00:00:00:00:02", 3));
    }

    #[test]
    fn a_scan_whose_listing_fails_returns_that_error() {
        let err = scan(None, Duration::from_secs(5), || {
            Err(CaptureError::new(ErrorKind::NotConnected, "no BlueZ"))
        })
        .unwrap_err();
        assert!(not_connected(&err).contains("no BlueZ"), "{err}");
    }

    #[test]
    fn two_controllers_without_a_device_are_refused_under_device_naming_both() {
        let found = [
            peripheral("AA:00:00:00:00:01", "HC-08"),
            peripheral("AA:00:00:00:00:02", "HC-08"),
        ];
        let err = pick_peripheral(None, &found).unwrap_err();
        assert!(
            matches!(&err, OpenError::Settings { key, detail }
                if key == "device"
                    && detail.contains("AA:00:00:00:00:01")
                    && detail.contains("AA:00:00:00:00:02")),
            "{err}"
        );
    }

    #[test]
    fn a_device_picks_its_address_among_several_whatever_the_name_or_case() {
        let found = [
            peripheral("AA:00:00:00:00:01", "HC-08"),
            peripheral("AA:00:00:00:00:02", "HC-08"),
            (String::from("AA:00:00:00:00:0b"), None),
        ];
        for (device, picked) in [
            ("AA:00:00:00:00:02", Some("AA:00:00:00:00:02")),
            ("aa:00:00:00:00:0B", Some("AA:00:00:00:00:0b")),
            ("AA:00:00:00:00:09", None),
        ] {
            assert_eq!(
                pick_peripheral(Some(device), &found).unwrap().as_deref(),
                picked,
                "{device}"
            );
        }
    }

    #[test]
    fn a_foreign_peripheral_is_not_a_controller() {
        let found = [peripheral("AA:00:00:00:00:01", "Headphones")];
        assert_eq!(pick_peripheral(None, &found).unwrap(), None);
        assert_eq!(pick_peripheral(None, &[]).unwrap(), None);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use focusforge_capture::{CaptureError, ErrorKind};

    use super::{Found, listing};
    use crate::{DeviceList, OpenError};

    const A: &str = "AA:00:00:00:00:01";
    const B: &str = "AA:00:00:00:00:02";

    fn seen(address: &str, name: Option<&str>) -> Found {
        (address.to_string(), name.map(str::to_string))
    }

    /// A lister answering with `script` one poll after another and repeating
    /// the last answer. It sets `stop` once `stop_after` polls were made, and
    /// fails when the listing polls past any reasonable end.
    fn lister<'a>(
        script: Vec<Vec<Found>>,
        stop_after: Option<usize>,
        stop: &'a AtomicBool,
        polls: &'a std::cell::Cell<usize>,
    ) -> impl FnMut() -> Result<Vec<Found>, CaptureError> + 'a {
        move || {
            assert!(polls.get() < 100, "the listing ignored its end");
            let answer = script[polls.get().min(script.len() - 1)].clone();
            polls.set(polls.get() + 1);
            if stop_after == Some(polls.get()) {
                stop.store(true, Ordering::Relaxed);
            }
            Ok(answer)
        }
    }

    /// The listing after one poll: the deadline is already due.
    fn one_poll(answer: Vec<Found>) -> DeviceList {
        let (stop, polls) = (AtomicBool::new(false), std::cell::Cell::new(0));
        let list = listing(
            Duration::ZERO,
            &stop,
            lister(vec![answer], None, &stop, &polls),
        )
        .expect("a listing");
        assert_eq!(
            polls.get(),
            1,
            "a due deadline ends the search after a poll"
        );
        list
    }

    fn marked(list: &DeviceList) -> Vec<&str> {
        list.devices
            .iter()
            .filter(|d| d.automatic)
            .map(|d| d.value.as_str())
            .collect()
    }

    fn row(list: &DeviceList) -> Vec<(&str, &str)> {
        list.devices
            .iter()
            .map(|d| (d.value.as_str(), d.detail.as_str()))
            .collect()
    }

    #[test]
    fn listing_marks_the_one_hc08_and_lists_the_rest_unmarked() {
        let list = one_poll(vec![
            seen(A, Some("Headphones")),
            seen(B, Some("HC-08")),
            seen("AA:00:00:00:00:03", None),
        ]);
        assert_eq!(
            row(&list),
            [(A, "Headphones"), (B, "HC-08"), ("AA:00:00:00:00:03", "")]
        );
        assert_eq!(marked(&list), [B]);
        assert_eq!(list.reason, None);
    }

    #[test]
    fn listing_two_hc08_marks_neither_and_names_both_in_the_reason() {
        let list = one_poll(vec![seen(A, Some("HC-08")), seen(B, Some("HC-08"))]);
        assert_eq!(list.devices.len(), 2);
        assert!(marked(&list).is_empty());
        let reason = list.reason.expect("a reason");
        assert!(
            reason.starts_with("several controllers found ("),
            "{reason}"
        );
        assert!(reason.contains(A) && reason.contains(B), "{reason}");
    }

    #[test]
    fn listing_other_names_and_nameless_peripherals_give_the_not_found_reason() {
        for answer in [vec![], vec![seen(A, Some("Headphones")), seen(B, None)]] {
            let list = one_poll(answer.clone());
            assert_eq!(list.devices.len(), answer.len());
            assert!(marked(&list).is_empty());
            let reason = list.reason.expect("a reason");
            assert!(
                reason.starts_with("no WeMacro controller found over Bluetooth within 0 s; "),
                "{reason}"
            );
        }
    }

    #[test]
    fn listing_shows_a_peripheral_once_under_the_name_it_ended_with() {
        let (stop, polls) = (AtomicBool::new(false), std::cell::Cell::new(0));
        let script = vec![
            vec![seen(A, None)],
            vec![seen(A, Some("HC-08")), seen(B, Some("Headphones"))],
            vec![seen(B, Some("Speaker"))],
        ];
        let list = listing(
            Duration::from_secs(3600),
            &stop,
            lister(script, Some(3), &stop, &polls),
        )
        .expect("a listing");
        assert_eq!(polls.get(), 3);
        assert_eq!(row(&list), [(A, "HC-08"), (B, "Speaker")]);
        assert_eq!(marked(&list), [A]);
    }

    #[test]
    fn listing_a_stop_returns_what_was_found_so_far_and_says_it_was_stopped() {
        let (stop, polls) = (AtomicBool::new(false), std::cell::Cell::new(0));
        let script = vec![vec![seen(A, Some("Headphones"))], vec![seen(B, None)]];
        let list = listing(
            Duration::from_secs(3600),
            &stop,
            lister(script, Some(2), &stop, &polls),
        )
        .expect("a stop is no error");
        assert_eq!(polls.get(), 2);
        assert_eq!(row(&list), [(A, "Headphones"), (B, "")]);
        assert_eq!(
            list.reason.as_deref(),
            Some("the search was stopped before a WeMacro controller showed up")
        );
    }

    #[test]
    fn listing_a_stop_after_the_controller_showed_up_keeps_its_mark() {
        let (stop, polls) = (AtomicBool::new(false), std::cell::Cell::new(0));
        let list = listing(
            Duration::from_secs(3600),
            &stop,
            lister(vec![vec![seen(A, Some("HC-08"))]], Some(1), &stop, &polls),
        )
        .expect("a listing");
        assert_eq!(marked(&list), [A]);
        assert_eq!(list.reason, None);
    }

    #[test]
    fn listing_a_search_stopped_before_it_began_polls_nothing() {
        let stop = AtomicBool::new(true);
        let list = listing(Duration::from_secs(3600), &stop, || {
            panic!("a stopped search lists nothing")
        })
        .expect("a listing");
        assert!(list.devices.is_empty());
        assert!(list.reason.is_some_and(|r| r.contains("stopped")));
    }

    #[test]
    fn listing_an_error_after_a_stop_keeps_what_was_found() {
        let (stop, polls) = (AtomicBool::new(false), std::cell::Cell::new(0));
        let list = listing(Duration::from_secs(3600), &stop, || {
            polls.set(polls.get() + 1);
            if polls.get() == 1 {
                return Ok(vec![seen(A, Some("HC-08"))]);
            }
            stop.store(true, Ordering::Relaxed);
            Err(CaptureError::new(ErrorKind::NotConnected, "stopped"))
        })
        .expect("a failing poll after a stop is no error");
        assert_eq!(polls.get(), 2);
        assert_eq!(row(&list), [(A, "HC-08")]);
        assert_eq!(marked(&list), [A]);
        assert_eq!(list.reason, None);
    }

    #[test]
    fn listing_a_lister_error_is_returned_as_the_error() {
        let stop = AtomicBool::new(false);
        let err = listing(Duration::from_secs(3600), &stop, || {
            Err(CaptureError::new(ErrorKind::NotConnected, "no BlueZ"))
        })
        .unwrap_err();
        assert!(
            matches!(&err, OpenError::Device(e)
                if e.kind == ErrorKind::NotConnected && e.detail == "no BlueZ"),
            "{err}"
        );
    }
}

#[cfg(test)]
mod notifications {
    use std::io::{self, Read};
    use std::sync::mpsc::{self, Sender};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use focusforge_capture::ErrorKind;

    use super::Notifications;
    use super::scripted::Script;
    use crate::wemacro::Config;
    use crate::wemacro::scripted;

    const FORWARD_DONE: &[u8] = &[0x00, 0x5A, 0xA5, 0xF5];
    const SHOT_TAKEN: &[u8] = &[0x5A, 0xA5, 0xF7];
    const BACKWARD_DONE: &[u8] = &[0x5A, 0xA5, 0xF6];

    /// A 1 mm move has a watchdog of 6.25 s, so a command its status ends
    /// returns long before a timed-out one would.
    fn config() -> Config {
        Config {
            grace: Duration::from_millis(250),
            ..scripted::config(0.25)
        }
    }

    fn reader() -> (Notifications, Sender<Vec<u8>>) {
        let (tx, rx) = mpsc::channel();
        let reader = Notifications {
            rx,
            pending: Vec::new(),
            at: 0,
        };
        (reader, tx)
    }

    /// Once `frames` frames are written, sends `status` in notifications of
    /// `size` bytes and yields the moment the last one left.
    fn answer(
        script: &Script,
        tx: &Sender<Vec<u8>>,
        frames: usize,
        status: &'static [u8],
        size: usize,
    ) -> JoinHandle<Instant> {
        let (script, tx) = (script.clone(), tx.clone());
        thread::spawn(move || {
            while script.bytes().len() < 12 * frames {
                thread::sleep(Duration::from_millis(1));
            }
            for chunk in status.chunks(size) {
                tx.send(chunk.to_vec()).unwrap();
            }
            Instant::now()
        })
    }

    fn ends_on_its_status(
        command: impl FnOnce() -> Result<(), focusforge_capture::CaptureError>,
        answered: JoinHandle<Instant>,
    ) {
        command().unwrap();
        let returned = Instant::now();
        let sent = answered.join().unwrap();
        let after = returned.saturating_duration_since(sent);
        assert!(after < Duration::from_secs(1), "returned {after:?} after");
    }

    #[test]
    fn statuses_that_arrive_only_as_notifications_end_their_commands_however_they_are_cut() {
        // 20 bytes carries each status in one notification.
        for size in [1, 2, 20] {
            let script = Script::default();
            let (rig, tx) = script.connect_notifying(20, config());
            ends_on_its_status(
                || rig.axis.move_to(1_000_000),
                answer(&script, &tx, 1, FORWARD_DONE, size),
            );
            assert_eq!(rig.axis.position().unwrap(), 1_000_000, "size {size}");
            ends_on_its_status(
                || rig.trigger.fire(),
                answer(&script, &tx, 2, SHOT_TAKEN, size),
            );
            ends_on_its_status(
                || rig.axis.move_to(0),
                answer(&script, &tx, 3, BACKWARD_DONE, size),
            );
            assert_eq!(rig.axis.position().unwrap(), 0, "size {size}");
            rig.axis.stop().unwrap();
            ends_on_its_status(
                || rig.axis.move_to(1_000_000),
                answer(&script, &tx, 5, FORWARD_DONE, size),
            );
            assert_eq!(rig.axis.position().unwrap(), 1_000_000, "size {size}");
        }
    }

    #[test]
    fn the_notifications_closing_during_a_move_loses_the_link_for_it_and_the_next_fire() {
        let script = Script::default();
        let (rig, tx) = script.connect_notifying(20, config());
        let watcher = script.clone();
        thread::spawn(move || {
            while watcher.bytes().len() < 12 {
                thread::sleep(Duration::from_millis(1));
            }
            drop(tx);
        });
        let err = rig.axis.move_to(1_000_000).unwrap_err();
        assert_eq!(err.kind, ErrorKind::NotConnected);
        assert!(err.detail.contains("link was lost"), "{err}");
        let err = rig.trigger.fire().unwrap_err();
        assert_eq!(err.kind, ErrorKind::NotConnected);
        assert!(err.detail.contains("link was lost"), "{err}");
    }

    #[test]
    fn a_notification_longer_than_the_buffer_is_read_in_order_with_nothing_lost() {
        let (mut reader, tx) = reader();
        let sent: Vec<u8> = (0..100).collect();
        tx.send(sent.clone()).unwrap();
        let mut read = Vec::new();
        let mut buf = [0; 8];
        while read.len() < sent.len() {
            let n = reader.read(&mut buf).unwrap();
            assert!(n > 0);
            read.extend_from_slice(&buf[..n]);
        }
        assert_eq!(read, sent);
    }

    #[test]
    fn an_empty_notification_is_not_the_end_of_the_stream() {
        let (mut reader, tx) = reader();
        tx.send(Vec::new()).unwrap();
        tx.send(vec![0xF5]).unwrap();
        let mut buf = [0; 8];
        assert_eq!(reader.read(&mut buf).unwrap(), 1);
        assert_eq!(buf[0], 0xF5);
    }

    #[test]
    fn a_quiet_link_times_out_and_a_closed_one_ends_after_what_it_sent() {
        let (mut reader, tx) = reader();
        let mut buf = [0; 8];
        let err = reader.read(&mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        tx.send(vec![1, 2]).unwrap();
        drop(tx);
        assert_eq!(reader.read(&mut buf).unwrap(), 2);
        assert_eq!(reader.read(&mut buf).unwrap(), 0);
    }
}
