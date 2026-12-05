// SPDX-License-Identifier: GPL-3.0-or-later
//! A scripted camera answering the camera control calls over HTTP or HTTPS on
//! a local port. A fire, or a cable shot, adds a file the next event poll
//! lists; faults, delays and a dropped network are injected on demand. Every
//! request is recorded with its method and target.

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use serde_json::{Value, json};

pub(super) const CAMERA_A_CERT: &[u8] = include_bytes!("testdata/camera-a.cert.der");
pub(super) const CAMERA_A_KEY: &[u8] = include_bytes!("testdata/camera-a.key.der");
pub(super) const CAMERA_B_CERT: &[u8] = include_bytes!("testdata/camera-b.cert.der");
pub(super) const CAMERA_B_KEY: &[u8] = include_bytes!("testdata/camera-b.key.der");

pub(super) const SHUTTER: &str = "/ccapi/ver100/shooting/control/shutterbutton";

#[derive(Debug, Clone)]
pub(super) struct Request {
    pub method: String,
    pub target: String,
    pub range: bool,
}

pub(super) struct Inner {
    /// File name stem and the RAW extension of each shot; numbered from 1.
    pub prefix: String,
    pub raw_ext: String,
    /// The extension of the JPEG a RAW+JPEG body adds to every shot.
    pub jpeg_ext: Option<String>,
    /// The folder every new file is announced under.
    pub folder: String,
    /// The size of every new file; absent, a short text naming it.
    pub file_size: Option<usize>,
    pub tv: String,
    pub drive: String,
    /// The version the event poll answers under; any other is a 404.
    pub polling_version: String,
    /// The answer to the API list request; absent, a 404.
    pub api_list: Option<Value>,
    /// Time a fire takes before the camera answers it.
    pub fire_delay: Duration,
    /// The nth shutter request (1-based) is answered busy.
    pub busy_fire: Option<usize>,
    /// The nth shutter request takes the camera off the network for good.
    pub drop_at_fire: Option<usize>,
    /// The first download sends half its body, then the camera is gone.
    pub drop_mid_download: bool,
    /// Event polls answered 503 "Already started" before a normal answer.
    pub already_started: usize,
    /// Downloads whose body stops halfway.
    pub cut_short: usize,
    /// Added to the size a file's info reports.
    pub info_size_error: i64,
    /// Time a download takes; half the bytes land before it passes.
    pub download_delay: Duration,
    pub login_required: bool,
    pub not_a_camera: bool,
    offline_until: Option<Instant>,
    fire_answered: Option<Instant>,
    shots: usize,
    fires: usize,
    polled: bool,
    settings_changed: bool,
    added: VecDeque<String>,
    files: BTreeMap<String, Vec<u8>>,
    requests: Vec<Request>,
}

#[derive(Clone)]
pub(super) struct Controller {
    inner: Arc<Mutex<Inner>>,
    pub port: u16,
}

impl Controller {
    /// A Canon-style body over HTTP: `IMG_0001.CR3`, `IMG_0002.CR3`, …
    pub(super) fn http() -> Self {
        Self::serve("IMG_", "CR3", None)
    }

    pub(super) fn http_named(prefix: &str, raw_ext: &str) -> Self {
        Self::serve(prefix, raw_ext, None)
    }

    /// A body over HTTPS presenting `cert` and signing with `key`.
    pub(super) fn https(cert: &[u8], key: &[u8]) -> Self {
        Self::serve("IMG_", "CR3", Some(server_config(cert, key)))
    }

    fn serve(prefix: &str, raw_ext: &str, tls: Option<Arc<ServerConfig>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a local port is free");
        let port = listener.local_addr().expect("a bound listener").port();
        let ctl = Self {
            inner: Arc::new(Mutex::new(Inner {
                prefix: prefix.to_string(),
                raw_ext: raw_ext.to_string(),
                jpeg_ext: None,
                folder: "/ccapi/ver140/contents/card2/DCIM/100EOSR5".to_string(),
                file_size: None,
                tv: "1/125".to_string(),
                drive: "single".to_string(),
                polling_version: "ver110".to_string(),
                api_list: None,
                fire_delay: Duration::ZERO,
                busy_fire: None,
                drop_at_fire: None,
                drop_mid_download: false,
                already_started: 0,
                cut_short: 0,
                info_size_error: 0,
                download_delay: Duration::ZERO,
                login_required: false,
                not_a_camera: false,
                offline_until: None,
                fire_answered: None,
                shots: 0,
                fires: 0,
                polled: false,
                settings_changed: false,
                added: VecDeque::new(),
                files: BTreeMap::new(),
                requests: Vec::new(),
            })),
            port,
        };
        let server = ctl.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let ctl = server.clone();
                let tls = tls.clone();
                thread::spawn(move || ctl.connection(stream, tls));
            }
        });
        ctl
    }

    pub(super) fn set(&self, change: impl FnOnce(&mut Inner)) {
        change(&mut self.lock());
    }

    /// A shutter time change the next event poll reports.
    pub(super) fn set_tv(&self, tv: &str) {
        let mut inner = self.lock();
        inner.tv = tv.to_string();
        inner.settings_changed = true;
    }

    /// The camera takes `n` shots without a request: the cable did it. One
    /// event poll lists them all.
    pub(super) fn cable_shots(&self, n: usize) {
        let mut inner = self.lock();
        for _ in 0..n {
            inner.shoot();
        }
    }

    /// The camera leaves the network for `span`.
    pub(super) fn offline_for(&self, span: Duration) {
        self.lock().offline_until = Some(Instant::now() + span);
    }

    /// When the last shutter request was answered.
    pub(super) fn fire_answered(&self) -> Instant {
        self.lock()
            .fire_answered
            .expect("a shutter request was answered")
    }

    pub(super) fn requests(&self) -> Vec<Request> {
        self.lock().requests.clone()
    }

    /// Requests with exactly this method and target.
    pub(super) fn count(&self, method: &str, target: &str) -> usize {
        self.lock()
            .requests
            .iter()
            .filter(|r| r.method == method && r.target == target)
            .count()
    }

    /// The bytes the camera holds under `name`.
    pub(super) fn bytes(&self, name: &str) -> Vec<u8> {
        self.lock()
            .files
            .iter()
            .find(|(path, _)| path.rsplit('/').next() == Some(name))
            .unwrap_or_else(|| panic!("the camera holds no {name}"))
            .1
            .clone()
    }

    /// The server path of `name`.
    pub(super) fn path(&self, name: &str) -> String {
        let inner = self.lock();
        format!("{}/{name}", inner.folder)
    }

    /// The name of the RAW file of shot `n` (1-based).
    pub(super) fn raw_name(&self, n: usize) -> String {
        let inner = self.lock();
        format!("{}{n:04}.{}", inner.prefix, inner.raw_ext)
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .expect("the scripted camera is never poisoned")
    }

    fn offline(&self) -> bool {
        self.lock()
            .offline_until
            .is_some_and(|until| Instant::now() < until)
    }

    fn connection(&self, stream: TcpStream, tls: Option<Arc<ServerConfig>>) {
        if self.offline() {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        match tls {
            None => {
                let mut stream = stream;
                self.exchange(&mut stream);
            }
            Some(config) => {
                let conn = ServerConnection::new(config).expect("a server session starts");
                let mut stream = StreamOwned::new(conn, stream);
                if self.exchange(&mut stream) {
                    stream.conn.send_close_notify();
                    let _ = stream.flush();
                }
            }
        }
    }

    /// Reads one request and answers it; false when the answer was cut off.
    fn exchange(&self, stream: &mut (impl Read + Write)) -> bool {
        let Some((method, target, range)) = read_request(stream) else {
            return false;
        };
        self.lock().requests.push(Request {
            method: method.clone(),
            target: target.clone(),
            range,
        });
        self.answer(stream, &method, &target)
    }

    fn answer(&self, stream: &mut impl Write, method: &str, target: &str) -> bool {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let mut inner = self.lock();
        if inner.not_a_camera {
            return reply(stream, 404, &json!({"message": "Not Found"}));
        }
        if inner.login_required {
            return reply(stream, 401, &json!({"message": "Unauthorized"}));
        }
        if query.contains("continue") {
            return reply(stream, 400, &json!({"message": "Illegal query parameter"}));
        }
        let polling = format!("/ccapi/{}/event/polling", inner.polling_version);
        match (method, path) {
            ("GET", "/ccapi/ver100/deviceinformation") => reply(
                stream,
                200,
                &json!({"manufacturer": "Canon Inc.", "productname": "Canon EOS R5m2"}),
            ),
            ("GET", "/ccapi/ver100/topurlfordev") => match &inner.api_list {
                Some(list) => reply(stream, 200, list),
                None => reply(stream, 404, &json!({"message": "Not Found"})),
            },
            ("POST", SHUTTER) => {
                inner.fires += 1;
                let n = inner.fires;
                if inner.drop_at_fire == Some(n) {
                    inner.offline_until = Some(Instant::now() + Duration::from_secs(3600));
                    return false;
                }
                if inner.busy_fire == Some(n) {
                    return reply(stream, 503, &json!({"message": "Device busy"}));
                }
                let delay = inner.fire_delay;
                drop(inner);
                thread::sleep(delay);
                let mut inner = self.lock();
                inner.shoot();
                inner.fire_answered = Some(Instant::now());
                reply(stream, 200, &json!({}))
            }
            ("DELETE", p) if p == polling => reply(stream, 200, &json!({})),
            ("GET", p) if p == polling => {
                if inner.already_started > 0 {
                    inner.already_started -= 1;
                    return reply(stream, 503, &json!({"message": "Already started"}));
                }
                let mut answer = serde_json::Map::new();
                if !inner.polled || inner.settings_changed {
                    inner.polled = true;
                    inner.settings_changed = false;
                    answer.insert("tv".into(), json!({"value": inner.tv}));
                    answer.insert("drive".into(), json!({"value": inner.drive}));
                }
                if !inner.added.is_empty() {
                    let added: Vec<String> = inner.added.drain(..).collect();
                    answer.insert("addedcontents".into(), json!(added));
                }
                reply(stream, 200, &Value::Object(answer))
            }
            ("GET", p) if inner.files.contains_key(p) => {
                let bytes = inner.files[p].clone();
                match query {
                    "kind=info" => {
                        let size = bytes.len() as i64 + inner.info_size_error;
                        reply(stream, 200, &json!({"filesize": size}))
                    }
                    "" => {
                        let cut = inner.cut_short > 0 || inner.drop_mid_download;
                        inner.cut_short = inner.cut_short.saturating_sub(1);
                        if inner.drop_mid_download {
                            inner.offline_until = Some(Instant::now() + Duration::from_secs(3600));
                        }
                        let delay = inner.download_delay;
                        drop(inner);
                        send_file(stream, &bytes, cut, delay)
                    }
                    _ => reply(stream, 400, &json!({"message": "Invalid parameter"})),
                }
            }
            _ => reply(stream, 404, &json!({"message": "Not Found"})),
        }
    }
}

impl Inner {
    /// Adds the files of one more shot: the RAW first, then its JPEG.
    fn shoot(&mut self) {
        self.shots += 1;
        let n = self.shots;
        let mut names = vec![format!("{}{n:04}.{}", self.prefix, self.raw_ext)];
        if let Some(ext) = &self.jpeg_ext {
            names.push(format!("{}{n:04}.{ext}", self.prefix));
        }
        for name in names {
            let bytes = match self.file_size {
                Some(size) => (0..size).map(|i| (i * 31 + n) as u8).collect(),
                None => format!("{name} shot {n} ").repeat(8).into_bytes(),
            };
            let path = format!("{}/{name}", self.folder);
            self.files.insert(path.clone(), bytes);
            self.added.push_back(path);
        }
    }
}

/// Method, target and whether a `Range` header came; the body is read and
/// dropped.
fn read_request(stream: &mut impl Read) -> Option<(String, String, bool)> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let (mut body_len, mut range) = (0, false);
    loop {
        line.clear();
        reader.read_line(&mut line).ok()?;
        let header = line.trim_end();
        if header.is_empty() {
            break;
        }
        let (name, value) = header.split_once(':')?;
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => body_len = value.trim().parse().ok()?,
            "range" => range = true,
            _ => {}
        }
    }
    let mut body = vec![0; body_len];
    reader.read_exact(&mut body).ok()?;
    Some((method, target, range))
}

fn head(stream: &mut impl Write, status: u16, kind: &str, len: usize) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status} X\r\nContent-Type: {kind}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
    )
}

fn reply(stream: &mut impl Write, status: u16, body: &Value) -> bool {
    let body = body.to_string();
    head(stream, status, "application/json", body.len())
        .and_then(|()| stream.write_all(body.as_bytes()))
        .and_then(|()| stream.flush())
        .is_ok()
}

fn send_file(stream: &mut impl Write, bytes: &[u8], cut: bool, delay: Duration) -> bool {
    let (first, rest) = bytes.split_at(bytes.len() / 2);
    let sent = head(stream, 200, "application/octet-stream", bytes.len())
        .and_then(|()| stream.write_all(first))
        .and_then(|()| stream.flush());
    if sent.is_err() || cut {
        return false;
    }
    thread::sleep(delay);
    stream.write_all(rest).and_then(|()| stream.flush()).is_ok()
}

#[derive(Debug)]
struct Fixed(Arc<CertifiedKey>);

impl ResolvesServerCert for Fixed {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(Arc::clone(&self.0))
    }
}

/// A server presenting `cert` and signing with `key`, whether or not they
/// belong together.
fn server_config(cert: &[u8], key: &[u8]) -> Arc<ServerConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let signer = provider
        .key_provider
        .load_private_key(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.to_vec())))
        .expect("the test key loads");
    let certified = CertifiedKey::new(vec![CertificateDer::from(cert.to_vec())], signer);
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("the ring provider supports the default TLS versions")
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(Fixed(Arc::new(certified))));
    Arc::new(config)
}
