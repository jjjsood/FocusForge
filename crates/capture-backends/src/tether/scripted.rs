// SPDX-License-Identifier: GPL-3.0-or-later
//! A scripted camera behind the [`Camera`] seam. A fire, or a cable shot,
//! makes the camera write a new file and report it. A download writes that
//! file's bytes. Faults, a slow fire and a slow download are injected on demand.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use super::{Camera, CameraFault, CameraFile};

pub(super) struct Inner {
    /// File name stem and the RAW extension of each shot; numbered from 1.
    pub prefix: String,
    pub raw_ext: String,
    /// The extension of the JPEG a RAW+JPEG body adds to every shot.
    pub jpeg_ext: Option<String>,
    /// Time a fire takes before the camera reports its files.
    pub fire_delay: Duration,
    /// Time a download takes; half the bytes land before it passes.
    pub download_delay: Duration,
    /// The nth `trigger` call (1-based) fails with the fault.
    pub trigger_fault: Option<(usize, CameraFault)>,
    /// The nth `download` call (1-based) fails with the fault.
    pub download_fault: Option<(usize, CameraFault)>,
    shots: usize,
    triggers: usize,
    downloads: usize,
    usb_fires: usize,
    events: VecDeque<CameraFile>,
    files: BTreeMap<String, Vec<u8>>,
}

#[derive(Clone)]
pub(super) struct Controller(Arc<Mutex<Inner>>);

impl Controller {
    /// A Canon-style body: `IMG_0001.CR3`, `IMG_0002.CR3`, …
    pub(super) fn canon() -> Self {
        Self::named("IMG_", "CR3")
    }

    pub(super) fn named(prefix: &str, raw_ext: &str) -> Self {
        Self(Arc::new(Mutex::new(Inner {
            prefix: prefix.to_string(),
            raw_ext: raw_ext.to_string(),
            jpeg_ext: None,
            fire_delay: Duration::ZERO,
            download_delay: Duration::ZERO,
            trigger_fault: None,
            download_fault: None,
            shots: 0,
            triggers: 0,
            downloads: 0,
            usb_fires: 0,
            events: VecDeque::new(),
            files: BTreeMap::new(),
        })))
    }

    pub(super) fn set(&self, change: impl FnOnce(&mut Inner)) {
        change(&mut self.lock());
    }

    pub(super) fn camera(&self) -> ScriptedCamera {
        ScriptedCamera(self.clone())
    }

    /// The camera takes a shot without a fire: the cable did it.
    pub(super) fn cable_shot(&self) {
        self.lock().shoot();
    }

    /// Fires that came over USB and finished.
    pub(super) fn usb_fires(&self) -> usize {
        self.lock().usb_fires
    }

    /// The bytes the camera holds under `name`.
    pub(super) fn bytes(&self, name: &str) -> Vec<u8> {
        self.lock()
            .files
            .get(name)
            .unwrap_or_else(|| panic!("the camera holds no {name}"))
            .clone()
    }

    /// The name of the RAW file of shot `n` (1-based).
    pub(super) fn raw_name(&self, n: usize) -> String {
        let inner = self.lock();
        format!("{}{n:04}.{}", inner.prefix, inner.raw_ext)
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0
            .lock()
            .expect("the scripted camera is never poisoned")
    }
}

impl Inner {
    /// Writes the files of one more shot, the RAW first and then its JPEG, and
    /// reports them.
    fn shoot(&mut self) {
        self.shots += 1;
        let n = self.shots;
        let mut names = vec![format!("{}{n:04}.{}", self.prefix, self.raw_ext)];
        if let Some(ext) = &self.jpeg_ext {
            names.push(format!("{}{n:04}.{ext}", self.prefix));
        }
        for name in names {
            let bytes = format!("{name} shot {n} ").repeat(8).into_bytes();
            self.files.insert(name.clone(), bytes);
            self.events.push_back(CameraFile {
                folder: FOLDER.to_string(),
                name,
            });
        }
    }
}

const FOLDER: &str = "/store_00010001/DCIM/100CANON";

pub(super) struct ScriptedCamera(Controller);

impl Camera for ScriptedCamera {
    fn trigger(&mut self) -> Result<(), CameraFault> {
        let delay = {
            let mut inner = self.0.lock();
            inner.triggers += 1;
            if let Some((nth, fault)) = &inner.trigger_fault
                && *nth == inner.triggers
            {
                return Err(fault.clone());
            }
            inner.fire_delay
        };
        thread::sleep(delay);
        let mut inner = self.0.lock();
        inner.usb_fires += 1;
        inner.shoot();
        Ok(())
    }

    fn wait_event(&mut self, slice: Duration) -> Result<Option<CameraFile>, CameraFault> {
        if let Some(file) = self.0.lock().events.pop_front() {
            return Ok(Some(file));
        }
        thread::sleep(slice.min(Duration::from_millis(5)));
        Ok(None)
    }

    fn download(&mut self, file: &CameraFile, dest: &Path) -> Result<(), CameraFault> {
        if file.folder.is_empty() {
            return Err(CameraFault::Other("the file has no folder".to_string()));
        }
        let (bytes, delay, fault) = {
            let mut inner = self.0.lock();
            inner.downloads += 1;
            let fault = match &inner.download_fault {
                Some((nth, fault)) if *nth == inner.downloads => Some(fault.clone()),
                _ => None,
            };
            let bytes = inner
                .files
                .get(&file.name)
                .cloned()
                .ok_or_else(|| CameraFault::Other(format!("no file {}", file.name)))?;
            (bytes, inner.download_delay, fault)
        };
        let io = |e: std::io::Error| CameraFault::Other(e.to_string());
        let mut out = fs::File::create(dest).map_err(io)?;
        let (first, rest) = bytes.split_at(bytes.len() / 2);
        out.write_all(first).map_err(io)?;
        out.flush().map_err(io)?;
        thread::sleep(delay);
        if let Some(fault) = fault {
            return Err(fault);
        }
        out.write_all(rest).map_err(io)
    }
}
