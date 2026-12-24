// SPDX-License-Identifier: GPL-3.0-only
//! The WeMacro rail over Bluetooth LE. The controller advertises as `HC-08`,
//! takes the same frames as over USB as writes without response on
//! characteristic `ffe1`, and reports its status as notifications on that
//! characteristic.

use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Mutex, MutexGuard, PoisonError};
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

    /// Ends the Bluetooth link. A call the system does not answer returns
    /// after a fixed limit.
    fn close(&mut self);
}

/// Held while a link is being closed; a search takes it before it starts, so
/// it begins only after every close under way has ended.
static CLOSE_GATE: Mutex<()> = Mutex::new(());

fn close_gate() -> MutexGuard<'static, ()> {
    CLOSE_GATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A byte link over a [`Gatt`]: each `write` takes at most `max_write` bytes, so
/// `write_all` splits a frame into chunks the link accepts. The last holder
/// letting go ends the Bluetooth link.
struct GattLink<G: Gatt> {
    gatt: G,
    max_write: usize,
}

impl<G: Gatt> Drop for GattLink<G> {
    fn drop(&mut self) {
        let _gate = close_gate();
        self.gatt.close();
    }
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

/// A peripheral the adapter lists. `heard` is whether the running search
/// received it, `connected` whether this computer holds a link to it.
#[derive(Clone)]
struct Found {
    address: String,
    name: Option<String>,
    heard: bool,
    connected: bool,
}

impl Found {
    /// Listed rather than only remembered.
    fn present(&self) -> bool {
        self.heard || self.connected
    }

    /// The controller `device` names, or without it the one named `HC-08`.
    fn is_controller(&self, device: Option<&str>) -> bool {
        match device {
            Some(device) => self.address.eq_ignore_ascii_case(device),
            None => self.name.as_deref() == Some(DEVICE_NAME),
        }
    }
}

/// Whether a peripheral with signal strength `rssi` was received by the
/// running search. Where the system lists devices it remembers, one that is
/// not announcing itself has no signal strength; elsewhere the list holds only
/// what this program found, and a missing strength says nothing.
fn heard(rssi: Option<i16>, keeps_remembered: bool) -> bool {
    rssi.is_some() || !keeps_remembered
}

/// The address of the controller among `found`, or `None` while it is not
/// among them. With `device`, that address; without, the one named `HC-08`.
fn pick_peripheral(device: Option<&str>, found: &[Found]) -> Result<Option<String>, OpenError> {
    if let Some(device) = device {
        return Ok(found
            .iter()
            .map(|f| &f.address)
            .find(|address| address.eq_ignore_ascii_case(device))
            .cloned());
    }
    let mut named = found
        .iter()
        .filter(|f| f.is_controller(None))
        .map(|f| f.address.as_str());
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

/// Ends the link of every connected peripheral that is the controller, so
/// that it announces itself to the search that follows. `disconnect` ends one
/// by address and says whether it did.
fn release_connected(
    device: Option<&str>,
    found: &[Found],
    mut disconnect: impl FnMut(&str) -> bool,
) -> Result<(), CaptureError> {
    for held in found
        .iter()
        .filter(|f| f.connected && f.is_controller(device))
    {
        if !disconnect(&held.address) {
            return Err(CaptureError::new(
                ErrorKind::NotConnected,
                format!(
                    "the WeMacro controller at {} is still connected to this computer; \
                     switch it off and on, or disconnect it in the system's Bluetooth settings",
                    held.address
                ),
            ));
        }
    }
    Ok(())
}

/// Polls `list` until the controller is among the peripherals it received or
/// `deadline` has passed. `list` paces the loop.
fn scan(
    device: Option<&str>,
    deadline: Duration,
    mut list: impl FnMut() -> Result<Vec<Found>, CaptureError>,
) -> Result<String, OpenError> {
    let began = Instant::now();
    loop {
        let heard: Vec<Found> = list()?.into_iter().filter(|f| f.heard).collect();
        if let Some(address) = pick_peripheral(device, &heard)? {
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
/// peripheral it received or holds a link to once, under the name it showed
/// last. The automatic choice is the one `pick_peripheral` takes without a
/// `device` among those listed, a connected one that is not announcing itself
/// included; `scan` takes only a received one. A stop is no error, and neither
/// is a poll that fails after it. `list` paces the loop.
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
        for found in found.into_iter().filter(Found::present) {
            match seen.iter_mut().find(|known| known.address == found.address) {
                Some(entry) => *entry = found,
                None => seen.push(found),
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
            .map(|found| FoundDevice {
                automatic: chosen.as_deref() == Some(found.address.as_str()),
                value: found.address,
                detail: found.name.unwrap_or_default(),
            })
            .collect(),
        reason,
    })
}

/// Opens the rig over `gatt`. `attach` makes the connection and finishes the
/// set-up, giving the status notifications and the chunk size; `gatt` is
/// closed once whenever `attach` or what follows it fails, and the original
/// error is returned.
fn open_over<G: Gatt + 'static>(
    gatt: G,
    config: Config,
    attach: impl FnOnce(&mut G) -> Result<(Receiver<Vec<u8>>, usize), CaptureError>,
) -> Result<Rig, CaptureError> {
    let mut link = GattLink::new(gatt, 1);
    let (rx, max_write) = attach(&mut link.gatt)?;
    link.max_write = max_write.max(1);
    connect_notified(Box::new(link), config, rx)
        .map_err(|e| not_connected("cannot start reading the controller's status", e))
}

fn not_connected(what: &str, detail: impl std::fmt::Display) -> CaptureError {
    CaptureError::new(ErrorKind::NotConnected, format!("{what}: {detail}"))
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
    /// The HC-08 took 1.8 to 2.6 s to answer a disconnect.
    const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
    /// The chunk every link takes: the default ATT MTU of 23 less its 3-byte
    /// header.
    const MIN_WRITE: usize = 20;
    const POLL: Duration = Duration::from_millis(250);
    /// How often a stoppable wait reads its flag.
    const STOP_CHECK: Duration = Duration::from_millis(50);

    /// 0xFFE1 in the Bluetooth base UUID.
    const CHARACTERISTIC: u128 = 0x0000_ffe1_0000_1000_8000_0080_5f9b_34fb;

    /// The controller's characteristic; every call blocks on its own runtime.
    /// The characteristic is found once the connection is made.
    struct BleGatt {
        peripheral: Peripheral,
        characteristic: Option<Characteristic>,
        runtime: Runtime,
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
            let characteristic = self
                .characteristic
                .as_ref()
                .expect("the characteristic is found before the first write");
            let write = self
                .peripheral
                .write(characteristic, chunk, WriteType::WithoutResponse);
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

        fn close(&mut self) {
            disconnected(&self.runtime, CLOSE_TIMEOUT, self.peripheral.disconnect());
        }
    }

    /// The controller's characteristic among `offered`; `what` prefixes the
    /// error when there is none.
    fn find_characteristic(
        offered: impl IntoIterator<Item = Characteristic>,
        what: &str,
    ) -> Result<Characteristic, CaptureError> {
        offered
            .into_iter()
            .find(|c| c.uuid.as_u128() == CHARACTERISTIC)
            .ok_or_else(|| {
                not_connected(
                    what,
                    "it offers no characteristic 0000ffe1-0000-1000-8000-00805f9b34fb",
                )
            })
    }

    /// Runs the closing `call` for at most `limit`; true when it answered
    /// with success.
    fn disconnected(
        runtime: &Runtime,
        limit: Duration,
        call: impl Future<Output = btleplug::Result<()>>,
    ) -> bool {
        matches!(bounded(runtime, limit, &NEVER, call), Some(Ok(())))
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
                let found = Found {
                    address: properties.address.to_string(),
                    name: properties.local_name,
                    heard: heard(properties.rssi, cfg!(target_os = "linux")),
                    connected: peripheral.is_connected().await.unwrap_or(false),
                };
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
    /// outside the runtime. It starts after every close under way has ended;
    /// a raised `stop` ends the set-up as an error.
    fn begin_scan(stop: &AtomicBool) -> Result<(Runtime, Adapter), CaptureError> {
        drop(close_gate());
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
    /// by name. A matching controller this computer is still connected to is
    /// disconnected first, and a link made here ends on every failure after
    /// it.
    pub(in crate::wemacro) fn open(device: Option<&str>, config: Config) -> Result<Rig, OpenError> {
        let (runtime, adapter) = begin_scan(&NEVER)?;
        let listed = within(
            &runtime,
            CONNECT_TIMEOUT,
            &NEVER,
            "cannot list the Bluetooth devices",
            list_peripherals(&adapter),
        )?;
        let found: Vec<Found> = listed.iter().map(|(_, found)| found.clone()).collect();
        release_connected(device, &found, |address| {
            listed
                .iter()
                .find(|(_, found)| found.address == address)
                .is_some_and(|(peripheral, _)| {
                    let _gate = close_gate();
                    disconnected(&runtime, CLOSE_TIMEOUT, peripheral.disconnect())
                })
        })?;
        let address = scan(device, SCAN_TIMEOUT, || poll(&runtime, &adapter, &NEVER))?;
        let peripheral = within(
            &runtime,
            CONNECT_TIMEOUT,
            &NEVER,
            "cannot list the Bluetooth devices",
            list_peripherals(&adapter),
        )?
        .into_iter()
        .find(|(_, found)| found.address == address)
        .map(|(peripheral, _)| peripheral)
        .ok_or_else(|| not_connected("the controller disappeared", &address))?;
        // Scanning ends best-effort; a refusal does not stop the connection.
        let _ = bounded(&runtime, CONNECT_TIMEOUT, &NEVER, adapter.stop_scan());
        let what = format!("cannot connect to the controller at {address}");
        let gatt = BleGatt {
            peripheral,
            characteristic: None,
            runtime,
        };
        Ok(open_over(gatt, config, |gatt| {
            within(&gatt.runtime, CONNECT_TIMEOUT, &NEVER, &what, async {
                gatt.peripheral.connect().await?;
                gatt.peripheral.discover_services().await
            })?;
            let characteristic = &*gatt.characteristic.insert(find_characteristic(
                gatt.peripheral.characteristics(),
                &what,
            )?);
            let max_write = usize::from(gatt.peripheral.mtu())
                .saturating_sub(3)
                .max(MIN_WRITE);
            let mut stream = within(
                &gatt.runtime,
                CONNECT_TIMEOUT,
                &NEVER,
                "cannot subscribe to the controller's status",
                async {
                    let stream = gatt.peripheral.notifications().await?;
                    gatt.peripheral.subscribe(characteristic).await?;
                    Ok(stream)
                },
            )?;
            let (tx, rx) = mpsc::channel();
            let uuid = characteristic.uuid;
            // The task holds only the sender, so the rig, which owns the
            // runtime, is never dropped on one of the runtime's own threads.
            gatt.runtime.spawn(async move {
                while let Some(notification) = stream.next().await {
                    if notification.uuid == uuid && tx.send(notification.value).is_err() {
                        break;
                    }
                }
            });
            Ok((rx, max_write))
        })?)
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

        fn characteristic(short: u16) -> Characteristic {
            Characteristic {
                uuid: btleplug::api::bleuuid::uuid_from_u16(short),
                service_uuid: btleplug::api::bleuuid::uuid_from_u16(0xffe0),
                properties: Default::default(),
                descriptors: Default::default(),
            }
        }

        #[test]
        fn characteristic_the_controller_s_is_found_among_others() {
            let found = find_characteristic(
                [characteristic(0x2a00), characteristic(0xffe1)],
                "cannot connect",
            )
            .unwrap();
            assert_eq!(found.uuid.as_u128(), CHARACTERISTIC);
        }

        #[test]
        fn characteristic_a_controller_that_offers_none_is_not_connected_naming_it() {
            for offered in [vec![], vec![characteristic(0x2a00), characteristic(0xffe2)]] {
                let error = find_characteristic(offered, "cannot connect to the controller at AA")
                    .unwrap_err();
                assert_eq!(error.kind, ErrorKind::NotConnected);
                assert_eq!(
                    error.detail,
                    "cannot connect to the controller at AA: it offers no characteristic \
                     0000ffe1-0000-1000-8000-00805f9b34fb"
                );
            }
        }

        #[test]
        fn closing_a_call_that_never_answers_ends_at_its_limit_and_is_not_a_disconnect() {
            for runtime in runtimes() {
                let limit = Duration::from_millis(60);
                let began = Instant::now();
                let ended = disconnected(
                    &runtime,
                    limit,
                    std::future::pending::<btleplug::Result<()>>(),
                );
                assert!(!ended);
                assert!(began.elapsed() >= limit, "{:?}", began.elapsed());
            }
        }

        #[test]
        fn closing_a_call_counts_as_a_disconnect_only_when_it_succeeds() {
            for runtime in runtimes() {
                let limit = Duration::from_secs(5);
                assert!(disconnected(&runtime, limit, async { Ok(()) }));
                assert!(!disconnected(&runtime, limit, async {
                    Err(btleplug::Error::NotConnected)
                }));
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
    use std::time::Duration;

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
        closes: usize,
        close_begun: bool,
        close_takes: Duration,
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

        /// How often the link was closed.
        pub(super) fn closes(&self) -> usize {
            self.inner.lock().unwrap().closes
        }

        /// Whether a close has started, ended or not.
        pub(super) fn close_begun(&self) -> bool {
            self.inner.lock().unwrap().close_begun
        }

        /// A close takes `time` before it ends.
        pub(super) fn close_takes(&self, time: Duration) {
            self.inner.lock().unwrap().close_takes = time;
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

        fn close(&mut self) {
            let takes = {
                let mut inner = self.inner.lock().unwrap();
                inner.close_begun = true;
                inner.close_takes
            };
            std::thread::sleep(takes);
            self.inner.lock().unwrap().closes += 1;
        }
    }
}

#[cfg(test)]
mod closing {
    use std::sync::Arc;
    use std::sync::mpsc;
    use std::time::Duration;

    use focusforge_capture::sequencer::Rig;
    use focusforge_capture::{CaptureError, ErrorKind};

    use super::scripted::Script;
    use super::{close_gate, open_over};
    use crate::wemacro::scripted;

    const SIZES: [usize; 2] = [1, 20];

    fn rig(script: &Script, max_write: usize) -> Rig {
        script.connect(max_write, scripted::config(1000.0))
    }

    #[test]
    fn a_rig_closes_its_link_once_when_the_last_holder_lets_go() {
        for max_write in SIZES {
            for case in ["used", "idle", "lost"] {
                let script = Script::default();
                if case == "lost" {
                    script.drop_after_writes(1);
                }
                let rig = rig(&script, max_write);
                if case != "idle" {
                    let _ = rig.axis.move_to(1_000_000);
                }
                let (axis, trigger) = (Arc::clone(&rig.axis), Arc::clone(&rig.trigger));
                drop(rig);
                drop(axis);
                assert_eq!(
                    script.closes(),
                    0,
                    "{case} at {max_write}: a holder is left"
                );
                drop(trigger);
                assert_eq!(script.closes(), 1, "{case} at {max_write}");
            }
        }
    }

    #[test]
    fn an_open_that_fails_once_the_link_exists_closes_it_and_reports_the_original_error() {
        let script = Script::default();
        let failed = CaptureError::new(
            ErrorKind::NotConnected,
            "cannot subscribe to the controller's status: refused",
        );
        let err = open_over(script.clone(), scripted::config(1000.0), |_| {
            Err(failed.clone())
        })
        .err()
        .expect("the step failed");
        assert_eq!(err.kind, failed.kind);
        assert_eq!(err.detail, failed.detail);
        assert_eq!(script.closes(), 1);
    }

    #[test]
    fn an_open_that_succeeds_closes_nothing_until_the_rig_drops() {
        for max_write in SIZES {
            let script = Script::default();
            let rig = open_over(script.clone(), scripted::config(1000.0), |_| {
                let (_tx, rx) = mpsc::channel();
                Ok((rx, max_write))
            })
            .expect("the rig opens");
            assert_eq!(script.closes(), 0, "{max_write}");
            drop(rig);
            assert_eq!(script.closes(), 1, "{max_write}");
        }
    }

    #[test]
    fn a_search_starts_only_after_a_close_on_another_thread_has_ended() {
        let script = Script::default();
        script.close_takes(Duration::from_millis(200));
        let rig = rig(&script, 20);
        let closing = std::thread::spawn(move || drop(rig));
        while !script.close_begun() {
            std::thread::yield_now();
        }
        drop(close_gate());
        assert_eq!(script.closes(), 1, "the search did not wait for the close");
        closing.join().unwrap();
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
    use super::{Found, adapter_ready, heard, pick_peripheral, release_connected, scan};
    use crate::OpenError;
    use crate::wemacro::scripted;

    fn rig(script: &Script) -> focusforge_capture::sequencer::Rig {
        script.connect(20, scripted::config(1000.0))
    }

    fn peripheral(address: &str, name: &str) -> Found {
        Found {
            address: address.to_string(),
            name: Some(name.to_string()),
            heard: true,
            connected: false,
        }
    }

    /// A peripheral the system lists without it announcing itself.
    fn remembered(address: &str, name: &str) -> Found {
        Found {
            heard: false,
            ..peripheral(address, name)
        }
    }

    fn connected(address: &str, name: &str) -> Found {
        Found {
            connected: true,
            ..remembered(address, name)
        }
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
            Found {
                name: None,
                ..peripheral("AA:00:00:00:00:0b", "")
            },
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

    const REMEMBERED: &str = "AA:00:00:00:00:07";

    /// Every way a search can name the controller: by its name, by its
    /// address, by its address in other letter case.
    const WAYS: [Option<&str>; 3] = [None, Some(REMEMBERED), Some("aa:00:00:00:00:07")];

    #[test]
    fn a_remembered_controller_is_never_picked_and_the_search_runs_to_its_deadline() {
        for device in WAYS {
            let mut polls = 0;
            let err = scan(device, Duration::from_millis(500), || {
                polls += 1;
                std::thread::sleep(Duration::from_millis(5));
                Ok(vec![
                    remembered(REMEMBERED, "HC-08"),
                    peripheral("AA:00:00:00:00:01", "Headphones"),
                ])
            })
            .unwrap_err();
            assert!(
                polls > 1,
                "{device:?}: the search stopped after {polls} poll"
            );
            assert!(
                not_connected(&err)
                    .contains("no WeMacro controller found over Bluetooth within 0.5 s"),
                "{device:?}: {err}"
            );
        }
    }

    #[test]
    fn a_remembered_controller_that_starts_to_announce_itself_is_picked_at_that_poll() {
        for device in WAYS {
            let mut polls = 0;
            let found = scan(device, Duration::from_secs(5), || {
                polls += 1;
                Ok(vec![if polls < 3 {
                    remembered(REMEMBERED, "HC-08")
                } else {
                    peripheral(REMEMBERED, "HC-08")
                }])
            })
            .unwrap();
            assert_eq!((found.as_str(), polls), (REMEMBERED, 3), "{device:?}");
        }
    }

    #[test]
    fn heard_needs_a_signal_only_where_the_system_remembers_devices() {
        assert!(!heard(None, true));
        assert!(heard(None, false));
        assert!(heard(Some(-70), true));
        assert!(heard(Some(-70), false));
    }

    /// The addresses `release_connected` asked to end, in order.
    fn released(device: Option<&str>, found: &[Found]) -> Vec<String> {
        let mut ended = Vec::new();
        release_connected(device, found, |address| {
            ended.push(address.to_string());
            true
        })
        .unwrap();
        ended
    }

    #[test]
    fn release_connected_ends_only_the_matching_connected_controller() {
        let found = [
            connected("AA:00:00:00:00:01", "Headphones"),
            connected(REMEMBERED, "HC-08"),
            peripheral("AA:00:00:00:00:02", "HC-08"),
            remembered("AA:00:00:00:00:03", "HC-08"),
        ];
        assert_eq!(released(None, &found), [REMEMBERED]);
        assert_eq!(released(Some("aa:00:00:00:00:07"), &found), [REMEMBERED]);
        assert!(released(Some("AA:00:00:00:00:01"), &found[1..]).is_empty());
        assert_eq!(
            released(Some("AA:00:00:00:00:01"), &found),
            ["AA:00:00:00:00:01"]
        );
        assert!(released(None, &found[2..]).is_empty());
    }

    #[test]
    fn release_connected_names_the_address_when_the_link_cannot_be_ended() {
        let found = [connected(REMEMBERED, "HC-08")];
        let err = release_connected(None, &found, |_| false).unwrap_err();
        assert_eq!(err.kind, ErrorKind::NotConnected);
        assert!(
            err.detail.contains(REMEMBERED) && err.detail.contains("still connected"),
            "{err}"
        );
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
        Found {
            address: address.to_string(),
            name: name.map(str::to_string),
            heard: true,
            connected: false,
        }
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
    fn listing_a_remembered_controller_is_neither_listed_nor_marked() {
        let list = one_poll(vec![
            Found {
                heard: false,
                ..seen(A, Some("HC-08"))
            },
            seen(B, Some("Headphones")),
        ]);
        assert_eq!(row(&list), [(B, "Headphones")]);
        assert!(marked(&list).is_empty());
        assert!(
            list.reason
                .is_some_and(|r| r.starts_with("no WeMacro controller"))
        );
    }

    #[test]
    fn listing_a_connected_controller_that_is_not_heard_is_listed_and_marked() {
        let list = one_poll(vec![Found {
            heard: false,
            connected: true,
            ..seen(A, Some("HC-08"))
        }]);
        assert_eq!(row(&list), [(A, "HC-08")]);
        assert_eq!(marked(&list), [A]);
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
