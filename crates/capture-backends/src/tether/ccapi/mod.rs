// SPDX-License-Identifier: GPL-3.0-only
//! A camera over Canon's Camera Control API (CCAPI), the HTTP or HTTPS
//! interface a camera serves on its own network. A fire posts the shutter
//! button; new files come from the event poll's added contents and are
//! fetched at exactly the server path the camera reports.

#[cfg(test)]
mod scripted;
#[cfg(test)]
mod tests;
mod tls;

use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use focusforge_capture::{CaptureError, ErrorKind};
use serde_json::Value;
use ureq::Body;
use ureq::http::Response;
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{Connector, TcpConnector};

use super::{CameraFault, DEFAULT_FIRE_TIMEOUT, fire_timeout_row, session};
use crate::rows::parse::{bad, flag_by_value, seconds, text};
use crate::rows::{self, KindSettings};
use crate::{OpenContext, OpenError, PartDevices};
use tls::{Fingerprint, PinnedTls, Refusal};

/// How long a poll or a download keeps retrying a lost connection.
const RECONNECT_WINDOW: Duration = Duration::from_secs(20);
const RETRY_PAUSE: Duration = Duration::from_millis(50);
/// Whole-file fetches after the first while the byte count differs.
const DOWNLOAD_RETRIES: usize = 3;
const POLL_RESET: &str = "Already started";

#[derive(Debug, Clone, PartialEq, Eq)]
struct CcapiConfig {
    host: String,
    https: bool,
    port: u16,
    /// The pinned certificate; HTTPS only.
    certificate: Option<Fingerprint>,
    fire_timeout: Duration,
    reconnect: Duration,
}

const DEFAULT_HTTPS: bool = true;
const HTTPS_PORT: u16 = 443;
const HTTP_PORT: u16 = 8080;

fn default_port(https: bool) -> u16 {
    if https { HTTPS_PORT } else { HTTP_PORT }
}

/// The CCAPI rows; the port default and the certificate row follow `https`
/// in `current`.
pub(crate) fn settings(current: &toml::Table) -> KindSettings {
    let https = current
        .get("https")
        .and_then(toml::Value::as_bool)
        .unwrap_or(DEFAULT_HTTPS);
    let mut kind = KindSettings::new("Canon CCAPI");
    kind.settings = vec![
        rows::text(
            "host",
            "Camera address",
            "The camera's network address.",
            true,
            "",
        ),
        rows::flag(
            "https",
            "HTTPS",
            "Whether the camera is reached over HTTPS.",
            DEFAULT_HTTPS,
        ),
        rows::whole(
            "port",
            "Port",
            "The camera's network port.",
            (1, i64::from(u16::MAX)),
            i64::from(default_port(https)),
        ),
    ];
    if https {
        kind.settings.push(rows::advanced(rows::text(
            "certificate",
            "Certificate fingerprint",
            "The fingerprint of the camera's certificate to pin.",
            false,
            "",
        )));
    }
    kind.shared.push(fire_timeout_row());
    kind
}

pub(crate) fn check_settings(settings: &toml::Table) -> Result<(), OpenError> {
    parse_settings(settings).map(drop)
}

fn parse_settings(settings: &toml::Table) -> Result<CcapiConfig, OpenError> {
    let (mut host, mut https, mut port, mut certificate) = (None, DEFAULT_HTTPS, None, None);
    let mut fire_timeout = DEFAULT_FIRE_TIMEOUT;
    for (key, value) in settings {
        match key.as_str() {
            "host" => host = Some(text(key, value)?.to_string()),
            "https" => https = flag_by_value(key, value)?,
            "port" => {
                port = Some(
                    value
                        .as_integer()
                        .and_then(|p| u16::try_from(p).ok())
                        .filter(|p| *p > 0)
                        .ok_or_else(|| bad(key, "expected a whole number from 1 to 65535"))?,
                );
            }
            "certificate" => {
                certificate = Some(text(key, value)?.parse().map_err(|e| bad(key, e))?);
            }
            "fire_timeout_s" => fire_timeout = seconds(key, value)?,
            _ => {
                return Err(bad(
                    key,
                    "unknown setting; known: host, https, port, certificate, fire_timeout_s",
                ));
            }
        }
    }
    let host = host
        .filter(|h| !h.is_empty())
        .ok_or_else(|| bad("host", "required: the camera's network address"))?;
    if !https && certificate.is_some() {
        return Err(bad(
            "certificate",
            "a certificate is pinned only with https",
        ));
    }
    Ok(CcapiConfig {
        host,
        https,
        port: port.unwrap_or(default_port(https)),
        certificate,
        fire_timeout,
        reconnect: RECONNECT_WINDOW,
    })
}

/// Connects the camera the settings name and starts its session.
pub(crate) fn open(settings: &toml::Table, ctx: &OpenContext) -> Result<PartDevices, OpenError> {
    connect(&parse_settings(settings)?, ctx.out_dir)
}

fn connect(config: &CcapiConfig, out_dir: &Path) -> Result<PartDevices, OpenError> {
    let camera = CcapiCamera::connect(config)?;
    let (trigger, frames) = session(camera, config.fire_timeout, out_dir);
    Ok((Some(trigger), frames))
}

/// The server path of each call; versions differ per call and per body.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Endpoints {
    device: String,
    shutter: String,
    polling: String,
}

impl Default for Endpoints {
    /// The versions an EOS R5 Mark II answers under.
    fn default() -> Self {
        Self {
            device: "/ccapi/ver100/deviceinformation".to_string(),
            shutter: "/ccapi/ver100/shooting/control/shutterbutton".to_string(),
            polling: "/ccapi/ver110/event/polling".to_string(),
        }
    }
}

impl Endpoints {
    /// Takes each call from the camera's API list, a JSON object of `verNNN`
    /// keys each listing objects with a `path` or `url`; the highest version
    /// listing a call wins. Calls the list does not name keep their path.
    fn advertised(mut self, list: &Value) -> Self {
        let Some(versions) = list.as_object() else {
            return self;
        };
        let mut versions: Vec<_> = versions
            .iter()
            .filter(|(version, _)| version.starts_with("ver"))
            .collect();
        versions.sort_by_key(|(version, _)| version.as_str());
        let paths = versions
            .into_iter()
            .filter_map(|(_, entries)| entries.as_array())
            .flatten()
            .filter_map(|entry| entry.get("path").or_else(|| entry.get("url"))?.as_str())
            .filter_map(|url| url.find("/ccapi/").map(|at| &url[at..]));
        for path in paths {
            for slot in [&mut self.device, &mut self.shutter, &mut self.polling] {
                if call_name(slot) == call_name(path) {
                    *slot = path.to_string();
                }
            }
        }
        self
    }
}

/// A server path without its `/ccapi/verNNN/` prefix.
fn call_name(path: &str) -> &str {
    path.strip_prefix("/ccapi/")
        .and_then(|rest| rest.split_once('/'))
        .map_or(path, |(_, call)| call)
}

/// A request that got no answer: the network failed, or the camera's
/// certificate was refused.
enum Unanswered {
    Down(String),
    Refused(String),
}

impl Unanswered {
    fn detail(self) -> String {
        match self {
            Self::Down(detail) | Self::Refused(detail) => detail,
        }
    }
}

type Answer = Result<Response<Body>, ureq::Error>;

/// The connected camera. Only the session thread calls it.
pub(super) struct CcapiCamera {
    client: ureq::Agent,
    base: String,
    endpoints: Endpoints,
    refusal: Refusal,
    reconnect: Duration,
    added: VecDeque<String>,
    tv: Duration,
    self_timer: Duration,
    /// Set once the event poll was reset, until a poll is answered again.
    poll_reset: bool,
}

impl CcapiCamera {
    /// Checks that a CCAPI camera answers, reads its API list and opens its
    /// event poll.
    fn connect(config: &CcapiConfig) -> Result<Self, CaptureError> {
        let refusal = Refusal::default();
        let connector = ()
            .chain(TcpConnector::default())
            .chain(PinnedTls::new(config.certificate, refusal.clone()));
        let client_config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(None)
            .timeout_connect(Some(Duration::from_secs(5)))
            .timeout_recv_response(Some(Duration::from_secs(15)))
            .timeout_recv_body(Some(Duration::from_secs(120)))
            .build();
        let scheme = if config.https { "https" } else { "http" };
        let mut camera = Self {
            client: ureq::Agent::with_parts(client_config, connector, DefaultResolver::default()),
            base: format!("{scheme}://{}:{}", config.host, config.port),
            endpoints: Endpoints::default(),
            refusal,
            reconnect: config.reconnect,
            added: VecDeque::new(),
            tv: Duration::ZERO,
            self_timer: Duration::ZERO,
            poll_reset: false,
        };
        let not_connected = |detail: String| CaptureError::new(ErrorKind::NotConnected, detail);
        let at = format!("{}:{}", config.host, config.port);
        let unanswered = |failure: Unanswered| match failure {
            Unanswered::Down(detail) => not_connected(format!("nothing answers at {at}: {detail}")),
            Unanswered::Refused(why) => not_connected(why),
        };
        let device = camera.url(&camera.endpoints.device);
        let mut answer = camera
            .send(|client| client.get(&device).call())
            .map_err(unanswered)?;
        match answer.status().as_u16() {
            401 => {
                return Err(not_connected(format!(
                    "the camera at {at} demands a login; turn user authentication off in its \
                     network settings"
                )));
            }
            200 if json(&mut answer).is_some_and(|v| v.is_object()) => {}
            status => {
                return Err(not_connected(format!(
                    "{at} answers HTTP {status} but not as a camera; enable Camera Control \
                     API on the camera and check the address and port"
                )));
            }
        }
        let list = camera.url("/ccapi/ver100/topurlfordev");
        let mut answer = camera
            .send(|client| client.get(&list).call())
            .map_err(unanswered)?;
        if answer.status() == 200
            && let Some(list) = json(&mut answer)
        {
            camera.endpoints = camera.endpoints.advertised(&list);
        }
        let primed = camera.poll().map_err(|fault| match fault {
            CameraFault::Gone(detail) | CameraFault::Busy(detail) | CameraFault::Other(detail) => {
                not_connected(detail)
            }
        })?;
        camera.take(&primed);
        Ok(camera)
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// One attempt at `request`.
    fn send(&self, request: impl Fn(&ureq::Agent) -> Answer) -> Result<Response<Body>, Unanswered> {
        self.refusal.take();
        request(&self.client).map_err(|e| match self.refusal.take() {
            Some(why) => Unanswered::Refused(why),
            None => Unanswered::Down(e.to_string()),
        })
    }

    /// `request`, retried while the network is down for up to the reconnect
    /// window; the camera is gone after it.
    fn call(
        &self,
        request: impl Fn(&ureq::Agent) -> Answer,
    ) -> Result<Response<Body>, CameraFault> {
        let started = Instant::now();
        loop {
            match self.send(&request) {
                Ok(answer) => return Ok(answer),
                Err(Unanswered::Down(_)) if started.elapsed() < self.reconnect => {
                    thread::sleep(RETRY_PAUSE);
                }
                Err(failure) => return Err(CameraFault::Gone(failure.detail())),
            }
        }
    }

    /// One event poll that returns at once. A poll session another
    /// connection left open is reset with one `DELETE`; still held after it,
    /// the camera is lost to this session. A poll answered again allows the
    /// next reset.
    fn poll(&mut self) -> Result<Value, CameraFault> {
        let url = self.url(&format!("{}?timeout=immediately", self.endpoints.polling));
        loop {
            let mut answer = self.call(|client| client.get(&url).call())?;
            let status = answer.status().as_u16();
            if status == 200 {
                self.poll_reset = false;
                return Ok(json(&mut answer).unwrap_or(Value::Null));
            }
            let body = answer.body_mut().read_to_string().unwrap_or_default();
            match (status, body.contains(POLL_RESET)) {
                (503, true) if !self.poll_reset => {
                    self.poll_reset = true;
                    let polling = self.url(&self.endpoints.polling);
                    self.call(|client| client.delete(&polling).call())?;
                }
                (503, true) => {
                    return Err(CameraFault::Gone(
                        "another client holds the camera's event session; close it, or \
                         switch the camera's network off and on"
                            .to_string(),
                    ));
                }
                _ => {
                    return Err(CameraFault::Other(format!(
                        "the event poll answered HTTP {status}: {body}"
                    )));
                }
            }
        }
    }

    /// Queues the added contents of a poll answer and keeps its shutter time
    /// and drive mode.
    fn take(&mut self, answer: &Value) {
        let added = answer["addedcontents"].as_array().into_iter().flatten();
        self.added
            .extend(added.filter_map(Value::as_str).map(str::to_string));
        if let Some(tv) = answer["tv"]["value"].as_str() {
            self.tv = shutter_time(tv);
        }
        if let Some(drive) = answer["drive"]["value"].as_str() {
            self.self_timer = self_timer(drive);
        }
    }

    pub(super) fn trigger(&mut self) -> Result<(), CameraFault> {
        let url = self.url(&self.endpoints.shutter);
        let mut answer = self
            .send(|client| {
                client
                    .post(&url)
                    .header("Content-Type", "application/json")
                    .send(r#"{"af":false}"#)
            })
            .map_err(|failure| CameraFault::Gone(failure.detail()))?;
        let status = answer.status().as_u16();
        if status == 200 {
            return Ok(());
        }
        let body = answer.body_mut().read_to_string().unwrap_or_default();
        match status {
            503 => Err(CameraFault::Busy(body)),
            _ => Err(CameraFault::Other(format!(
                "the shutter answered HTTP {status}: {body}"
            ))),
        }
    }

    /// The path of the next file the camera reports within `slice`, if any.
    pub(super) fn wait_event(&mut self, slice: Duration) -> Result<Option<String>, CameraFault> {
        if self.added.is_empty() {
            let answer = self.poll()?;
            self.take(&answer);
        }
        let Some(path) = self.added.pop_front() else {
            thread::sleep(slice);
            return Ok(None);
        };
        Ok(Some(path))
    }

    /// Writes the camera's copy of `path` to `dest`. Fetches the whole file
    /// again while the byte count differs from the size the camera reports
    /// for it; never a byte range.
    pub(super) fn download(&mut self, path: &str, dest: &Path) -> Result<(), CameraFault> {
        // A path without a `/` is requested from the server root.
        let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
        let path = format!("{folder}/{name}");
        let info = self.url(&format!("{path}?kind=info"));
        let mut answer = self.call(|client| client.get(&info).call())?;
        let status = answer.status().as_u16();
        let size = (status == 200)
            .then(|| json(&mut answer))
            .flatten()
            .and_then(|info| info["filesize"].as_u64())
            .ok_or_else(|| CameraFault::Other(format!("no size for {path} (HTTP {status})")))?;
        let url = self.url(&path);
        let mut got = 0;
        for _ in 0..=DOWNLOAD_RETRIES {
            let mut answer = self.call(|client| client.get(&url).call())?;
            let status = answer.status().as_u16();
            if status != 200 {
                return Err(CameraFault::Other(format!("{path} answered HTTP {status}")));
            }
            got = copy_into(answer.body_mut().as_reader(), dest)?;
            if got == size {
                return Ok(());
            }
        }
        Err(CameraFault::Other(format!(
            "expected {size} bytes, the camera sent {got}"
        )))
    }

    /// How long a shot the camera just accepted takes before it is over.
    pub(super) fn exposure_time(&self) -> Duration {
        self.tv + self.self_timer
    }
}

fn json(answer: &mut Response<Body>) -> Option<Value> {
    serde_json::from_str(&answer.body_mut().read_to_string().ok()?).ok()
}

/// Writes `body` to `dest` and counts the bytes; a body cut short shows as a
/// short count.
fn copy_into(mut body: impl Read, dest: &Path) -> Result<u64, CameraFault> {
    let io = |e: std::io::Error| CameraFault::Other(format!("{}: {e}", dest.display()));
    let mut out = File::create(dest).map_err(io)?;
    let mut buffer = vec![0; 1 << 16];
    let mut got = 0;
    loop {
        match body.read(&mut buffer) {
            Ok(0) | Err(_) => return Ok(got),
            Ok(n) => {
                out.write_all(&buffer[..n]).map_err(io)?;
                got += n as u64;
            }
        }
    }
}

/// A shutter time as the camera writes it: `15"`, `3"2`, `0"5` or `1/8000`.
/// Anything else, `bulb` included, is zero.
fn shutter_time(tv: &str) -> Duration {
    let seconds = match (tv.split_once('/'), tv.split_once('"')) {
        (Some((n, d)), _) => n
            .parse::<f64>()
            .ok()
            .zip(d.parse::<f64>().ok())
            .map(|(n, d)| n / d),
        (None, Some((whole, tenths))) if !whole.is_empty() => {
            let tenths = if tenths.is_empty() { "0" } else { tenths };
            format!("{whole}.{tenths}").parse().ok()
        }
        _ => None,
    };
    seconds
        .filter(|s| s.is_finite() && *s > 0.0)
        .and_then(|s| Duration::try_from_secs_f64(s).ok())
        .unwrap_or_default()
}

/// The self-timer delay of a drive mode.
fn self_timer(drive: &str) -> Duration {
    match drive {
        "self_2sec" => Duration::from_secs(2),
        "self_10sec" | "self_continuous" => Duration::from_secs(10),
        _ => Duration::ZERO,
    }
}

#[cfg(test)]
mod settings_description {
    use super::*;
    use crate::rows;

    #[test]
    fn defaults_are_the_parsers_starting_values() {
        for https in [true, false] {
            let current: toml::Table = format!("https = {https}").parse().unwrap();
            rows::assert_defaults_match(&settings(&current), &current, parse_settings);
        }
    }
}
