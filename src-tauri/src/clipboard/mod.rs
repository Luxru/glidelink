//! Clipboard data uses a separately authenticated TCP stream. Input traffic
//! never waits for clipboard I/O, directory traversal, or bulk transfer.
mod content;
mod deferred;
mod native;

use crate::config::ConfigHandle;
use crate::layout::DeviceId;
use crate::net::io_runtime;
use crate::net::protocol::{Session, Side};
use crate::net::stream::FramedStream;
use crate::status::Status;
use content::{prepare, Kind, Manifest, Prepared, Sink, MAX_META};
use deferred::{Completion, Deferred, Format, OFFER_LIFETIME};
use native::{Backend, Native};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::io::Read;
#[cfg(test)]
use std::net::TcpStream;
use std::net::{IpAddr, SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const FRAME: usize = 60 * 1024;
const CHUNK: usize = 16 * 1024;
const HELLO: u8 = 40;
const ACK: u8 = 41;
const READY: u8 = 42;
const BEGIN: u8 = 43;
const META: u8 = 44;
const DATA: u8 = 45;
const END: u8 = 46;
const CANCEL: u8 = 47;
const HEARTBEAT: u8 = 48;
const DONE: u8 = 49;
const DISABLED: u8 = 50;
const FETCH: u8 = 51;
const UNAVAILABLE: u8 = 52;
const PROOF: &[u8] = b"rx-switch/clipboard/v3";
const DIRECT_LIMIT: u64 = 64 * 1024;
const NATIVE_RETRY: Duration = Duration::from_millis(100);
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(5);

pub type Cache = Arc<Mutex<Option<TempDir>>>;
pub type RetiredWorkers = Arc<Mutex<Vec<JoinHandle<()>>>>;

#[derive(Clone)]
pub struct Context {
    pub config: ConfigHandle,
    pub status: Status,
    pub cache: Cache,
    pub retired: RetiredWorkers,
    pub access: Arc<Mutex<()>>,
}

impl Context {
    fn enabled(&self) -> bool {
        self.config.snapshot().is_ok_and(|c| c.clipboard_sync)
    }

    fn progress(&self, state: &str, bytes: u64, total: u64, error: Option<String>) {
        let mut changed_error = None;
        self.status.update(|s| {
            if error.is_some() && s.clipboard_error != error {
                changed_error = error.clone();
            }
            s.clipboard_state = Some(state.into());
            s.clipboard_bytes = bytes;
            s.clipboard_total = total;
            s.clipboard_error = error;
        });
        if let Some(error) = changed_error {
            log::warn!("clipboard sync failed: {error}");
        }
    }
}

/// Input changes the activation token without waiting for clipboard I/O.
/// Publication and snapshots share a separate lock used only by clipboard workers.
#[derive(Clone, Default)]
pub struct Gate(Arc<AtomicU64>);

impl Gate {
    pub fn epoch(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }
    pub fn set(&self, epoch: u64) {
        self.0.store(epoch, Ordering::Release);
    }
    pub fn activate(&self, active: bool) -> Option<u64> {
        if (self.epoch() != 0) == active {
            return None;
        }
        let epoch = if active {
            rand::random::<u64>().max(1)
        } else {
            0
        };
        self.set(epoch);
        Some(epoch)
    }
}

#[derive(Clone)]
pub struct Offer {
    port: u16,
    sid: [u8; 8],
    c2a: [u8; 32],
    a2c: [u8; 32],
}

impl Offer {
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = self.port.to_be_bytes().to_vec();
        bytes.extend_from_slice(&self.sid);
        bytes.extend_from_slice(&self.c2a);
        bytes.extend_from_slice(&self.a2c);
        bytes
    }
    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() != 74 {
            return Err("invalid clipboard offer".into());
        }
        let port = u16::from_be_bytes(bytes[..2].try_into().unwrap());
        if port == 0 {
            return Err("invalid clipboard port".into());
        }
        Ok(Self {
            port,
            sid: bytes[2..10].try_into().unwrap(),
            c2a: bytes[10..42].try_into().unwrap(),
            a2c: bytes[42..74].try_into().unwrap(),
        })
    }
    fn cipher(&self, side: Side) -> Session {
        Session::from_keys(&self.c2a, &self.a2c, self.sid, side)
    }
}

pub struct Worker {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    retired: RetiredWorkers,
}

impl Worker {
    pub fn finished(&self) -> bool {
        self.join.as_ref().is_none_or(|j| j.is_finished())
    }

    pub fn listen(
        ip: IpAddr,
        context: Context,
        gate: Gate,
        remote: DeviceId,
    ) -> Result<(Self, Offer), String> {
        let listener = TcpListener::bind((ip, 0))
            .map_err(|e| format!("clipboard bind on {ip}:0 failed: {e}"))?;
        let address = listener.local_addr().map_err(|e| e.to_string())?;
        let mut offer = Offer {
            port: address.port(),
            sid: rand::random(),
            c2a: [0; 32],
            a2c: [0; 32],
        };
        rand::rngs::OsRng.fill_bytes(&mut offer.c2a);
        rand::rngs::OsRng.fill_bytes(&mut offer.a2c);
        let listener = io_runtime::listener(listener).map_err(|e| e.to_string())?;
        let worker = Self::spawn(
            context,
            gate,
            Connection::Listen(listener, offer.clone()),
            Side::Controller,
            remote,
        )?;
        log::info!("clipboard listening on {address} via TCP");
        Ok((worker, offer))
    }

    pub fn connect(
        ip: IpAddr,
        offer: Offer,
        context: Context,
        gate: Gate,
        remote: DeviceId,
    ) -> Result<Self, String> {
        io_runtime::handle().map_err(|e| e.to_string())?;
        Self::spawn(
            context,
            gate,
            Connection::Connect(ip, offer),
            Side::Agent,
            remote,
        )
    }

    fn spawn(
        context: Context,
        gate: Gate,
        connection: Connection,
        side: Side,
        remote: DeviceId,
    ) -> Result<Self, String> {
        let local = context.config.snapshot()?.device_id_bytes()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let retired = context.retired.clone();
        if let Ok(mut workers) = retired.lock() {
            let mut index = 0;
            while index < workers.len() {
                if workers[index].is_finished() {
                    let _ = workers.swap_remove(index).join();
                } else {
                    index += 1;
                }
            }
        }
        let join = thread::Builder::new()
            .name("rx-switch-clipboard".into())
            .spawn(move || {
                let result = io_runtime::run(async {
                    let (wire, cipher) = connection.authenticate(&context, &stopping).await?;
                    log::debug!("clipboard channel authenticated");
                    let backend = Native::new()?;
                    sync(
                        wire,
                        cipher,
                        Endpoints {
                            side,
                            local,
                            remote,
                        },
                        &context,
                        &gate,
                        &stopping,
                        backend,
                    )
                    .await
                });
                if let Err(e) = result {
                    if !stopping.load(Ordering::Acquire) && gate.epoch() != 0 {
                        context.progress("error", 0, 0, Some(e));
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            stop,
            join: Some(join),
            retired,
        })
    }
}

enum Connection {
    Listen(tokio::net::TcpListener, Offer),
    Connect(IpAddr, Offer),
}

impl Connection {
    async fn authenticate(
        self,
        context: &Context,
        stop: &AtomicBool,
    ) -> Result<(FramedStream, Session), String> {
        match self {
            Self::Listen(listener, credentials) => {
                let deadline = Instant::now() + Duration::from_secs(10);
                let mut candidates: Vec<(FramedStream, Session)> = Vec::new();
                while !stop.load(Ordering::Acquire) && Instant::now() < deadline {
                    let mut index = 0;
                    while index < candidates.len() {
                        match candidates[index].0.read_packet() {
                            Ok(Some(packet)) => {
                                let (mut wire, mut cipher) = candidates.swap_remove(index);
                                if cipher
                                    .decrypt_packet(&packet)
                                    .is_ok_and(|(kind, payload)| kind == HELLO && payload == PROOF)
                                {
                                    wire.queue(cipher.encrypt_packet(ACK, PROOF))
                                        .map_err(|e| e.to_string())?;
                                    wire.flush_until(deadline, stop)
                                        .await
                                        .map_err(|e| e.to_string())?;
                                    return Ok((wire, cipher));
                                }
                            }
                            Err(_) => {
                                candidates.swap_remove(index);
                            }
                            Ok(None) => {
                                index += 1;
                            }
                        }
                    }
                    let ready = io_runtime::wait_io(
                        Some(&listener),
                        candidates.iter().map(|(wire, _)| wire),
                        io_runtime::CONTROL_CHECK,
                    )
                    .await;
                    match ready {
                        Ok(Some((socket, _))) if candidates.len() < 8 => candidates.push((
                            FramedStream::from_async(socket, context.status.clone(), FRAME)
                                .map_err(|e| e.to_string())?,
                            credentials.cipher(Side::Controller),
                        )),
                        Ok(_) => {}
                        // A failed authentication candidate must not kill the
                        // listener; its next read removes just that candidate.
                        Err(e) => return Err(e.to_string()),
                    }
                }
                Err("clipboard authentication timed out".into())
            }
            Self::Connect(ip, offer) => {
                let address = SocketAddr::new(ip, offer.port);
                log::info!("clipboard connecting to {address} via TCP");
                let socket =
                    io_runtime::connect(address, Instant::now() + Duration::from_millis(500), stop)
                        .await
                        .map_err(|e| format!("clipboard TCP connect to {address} failed: {e}"))?;
                let mut wire = FramedStream::from_async(socket, context.status.clone(), FRAME)
                    .map_err(|e| e.to_string())?;
                let mut cipher = offer.cipher(Side::Agent);
                wire.queue(cipher.encrypt_packet(HELLO, PROOF))
                    .map_err(|e| e.to_string())?;
                let deadline = Instant::now() + Duration::from_secs(5);
                while !stop.load(Ordering::Acquire) && Instant::now() < deadline {
                    wire.flush().map_err(|e| e.to_string())?;
                    if let Some(packet) = wire.read_packet().map_err(|e| e.to_string())? {
                        let (kind, payload) =
                            cipher.decrypt_packet(&packet).map_err(|e| e.to_string())?;
                        if kind != ACK || payload != PROOF {
                            return Err("invalid clipboard authentication".into());
                        }
                        return Ok((wire, cipher));
                    }
                    wire.wait_ready(io_runtime::CONTROL_CHECK)
                        .await
                        .map_err(|e| e.to_string())?;
                }
                Err("clipboard authentication timed out".into())
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Network workers must not join clipboard I/O on the input thread.
        // Cancellation is checked between chunks and directory entries.
        if let Some(join) = self.join.take() {
            self.retired
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(join);
        }
    }
}

#[derive(Clone, Copy)]
struct Endpoints {
    side: Side,
    local: DeviceId,
    remote: DeviceId,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
struct Version {
    clock: u64,
    source: DeviceId,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct TransferId {
    epoch: u64,
    version: Version,
}

impl TransferId {
    const LEN: usize = 32;

    fn encode(self) -> [u8; Self::LEN] {
        let mut bytes = [0; Self::LEN];
        bytes[..8].copy_from_slice(&self.epoch.to_be_bytes());
        bytes[8..16].copy_from_slice(&self.version.clock.to_be_bytes());
        bytes[16..].copy_from_slice(&self.version.source);
        bytes
    }

    fn split(payload: &[u8]) -> Result<(Self, &[u8]), String> {
        let (id, body) = payload
            .split_at_checked(Self::LEN)
            .ok_or("invalid clipboard transfer ID")?;
        Ok((
            Self {
                epoch: u64::from_be_bytes(id[..8].try_into().unwrap()),
                version: Version {
                    clock: u64::from_be_bytes(id[8..16].try_into().unwrap()),
                    source: id[16..].try_into().unwrap(),
                },
            },
            body,
        ))
    }

    fn decode(payload: &[u8]) -> Result<Self, String> {
        let (id, trailing) = Self::split(payload)?;
        if !trailing.is_empty() {
            return Err("invalid clipboard control frame".into());
        }
        Ok(id)
    }
}

#[derive(Deserialize, Serialize)]
struct Begin {
    id: TransferId,
    metadata: usize,
    size: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Delivery {
    Push,
    OnRead(Format),
    Background,
}

fn delivery(manifest: &Manifest) -> Delivery {
    let format = match manifest.kind {
        Kind::Files { .. } => return Delivery::Background,
        Kind::Text => Format::Text,
        Kind::Image { .. } => Format::Image,
    };
    if manifest.size <= DIRECT_LIMIT {
        Delivery::Push
    } else {
        Delivery::OnRead(format)
    }
}

struct Outgoing {
    id: TransferId,
    prepared: Prepared,
    meta_offset: usize,
    sent: u64,
    allowed: bool,
    expires: Option<Instant>,
}

struct Incoming {
    begin: Begin,
    metadata: Vec<u8>,
    manifest: Option<Manifest>,
    sink: Option<Sink>,
    received: u64,
    started: Instant,
    revision: u64,
    delayed: Option<Deferred>,
    next_install: Instant,
}

impl Incoming {
    fn new(begin: Begin, revision: u64, now: Instant) -> Result<Self, String> {
        if begin.metadata == 0 || begin.metadata > MAX_META || begin.size > content::MAX_BYTES {
            return Err("clipboard manifest exceeds limits".into());
        }
        Ok(Self {
            begin,
            metadata: Vec::new(),
            manifest: None,
            sink: None,
            received: 0,
            started: now,
            revision,
            delayed: None,
            next_install: now,
        })
    }

    fn metadata(&mut self, bytes: &[u8]) -> Result<(), String> {
        if self.manifest.is_some() || self.metadata.len() + bytes.len() > self.begin.metadata {
            return Err("invalid clipboard metadata length".into());
        }
        self.metadata.extend_from_slice(bytes);
        if self.metadata.len() == self.begin.metadata {
            let manifest: Manifest =
                serde_json::from_slice(&self.metadata).map_err(|e| e.to_string())?;
            if manifest.size != self.begin.size {
                return Err("clipboard size mismatch".into());
            }
            manifest.validate().map_err(|e| e.to_string())?;
            if delivery(&manifest) == Delivery::Push {
                self.start(&manifest)?;
            }
            self.manifest = Some(manifest);
            self.metadata = Vec::new();
        }
        Ok(())
    }

    fn start(&mut self, manifest: &Manifest) -> Result<(), String> {
        self.sink = Some(Sink::new(manifest.clone()).map_err(|e| e.to_string())?);
        self.started = Instant::now();
        Ok(())
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        if let Some(data) = &self.delayed {
            data.cancel();
        }
    }
}

struct Publication {
    id: TransferId,
    content: Arc<content::Content>,
    directory: Option<TempDir>,
    size: u64,
    revision: u64,
    retry_at: Instant,
    expires: Instant,
}

struct Transport {
    wire: FramedStream,
    cipher: Session,
}

impl Transport {
    fn send(&mut self, kind: u8, payload: &[u8]) -> Result<(), String> {
        self.wire
            .queue(self.cipher.encrypt_packet(kind, payload))
            .map_err(|e| e.to_string())
    }

    fn control(&mut self, kind: u8, id: TransferId) -> Result<(), String> {
        self.send(kind, &id.encode())
    }

    fn chunk(&mut self, kind: u8, id: TransferId, body: &[u8]) -> Result<(), String> {
        let mut bytes = Vec::with_capacity(TransferId::LEN + body.len());
        bytes.extend_from_slice(&id.encode());
        bytes.extend_from_slice(body);
        self.send(kind, &bytes)
    }

    fn receive(&mut self) -> Result<Option<(u8, Vec<u8>)>, String> {
        self.wire
            .read_packet()
            .map_err(|e| e.to_string())?
            .map(|packet| {
                self.cipher
                    .decrypt_packet(&packet)
                    .map_err(|e| e.to_string())
            })
            .transpose()
    }
}

fn transfer_current(context: &Context, gate: &Gate, stop: &AtomicBool, epoch: u64) -> bool {
    gate.epoch() == epoch && context.enabled() && !stop.load(Ordering::Acquire)
}

async fn sync(
    wire: FramedStream,
    cipher: Session,
    endpoints: Endpoints,
    context: &Context,
    gate: &Gate,
    stop: &AtomicBool,
    mut backend: impl Backend,
) -> Result<(), String> {
    let mut stream = Transport { wire, cipher };
    let is_controller = endpoints.side == Side::Controller;
    let mut epoch = 0;
    let mut ready = false;
    let mut clock = 0;
    let mut version = Version::default();
    let mut revision = backend.revision();
    let mut outgoing: Option<Outgoing> = None;
    let mut last_sent = None;
    let mut incoming: Option<Incoming> = None;
    let mut publication: Option<Publication> = None;
    let mut next_poll = Instant::now();
    let mut last_received = Instant::now();
    let mut last_heartbeat = Instant::now();
    let mut pending_initial = false;
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        let selected = if context.enabled() { gate.epoch() } else { 0 };
        if selected != epoch {
            epoch = selected;
            ready = false;
            outgoing = None;
            last_sent = None;
            incoming = None;
            publication = None;
            version = Version::default();
            revision = backend.revision();
            pending_initial = is_controller && epoch != 0;
            next_poll = Instant::now();
            if epoch != 0 {
                context.progress("waiting", 0, 0, None);
                stream.send(READY, &epoch.to_be_bytes())?;
            } else {
                stream.send(DISABLED, &[])?;
            }
        }

        for _ in 0..16 {
            let Some((kind, payload)) = stream.receive()? else {
                break;
            };
            let now = Instant::now();
            last_received = now;
            if kind == HEARTBEAT {
                continue;
            }
            if kind == DISABLED {
                ready = false;
                outgoing = None;
                last_sent = None;
                incoming = None;
                publication = None;
                revision = backend.revision();
                if epoch != 0 {
                    context.progress("waiting", 0, 0, None);
                }
                continue;
            }
            if kind == READY {
                if payload.as_slice() == epoch.to_be_bytes() && epoch != 0 && !ready {
                    ready = true;
                    next_poll = now;
                    // The other side may have received our READY before selection.
                    stream.send(READY, &epoch.to_be_bytes())?;
                    pending_initial = is_controller;
                }
                continue;
            }
            if !ready || epoch == 0 || !transfer_current(context, gate, stop, epoch) {
                continue;
            }

            match kind {
                BEGIN => {
                    let begin: Begin =
                        serde_json::from_slice(&payload).map_err(|e| e.to_string())?;
                    let id = begin.id;
                    if id.epoch == epoch
                        && id.version.source == endpoints.remote
                        && id.version.clock != 0
                        && id.version.clock < u64::MAX
                        && id.version > version
                    {
                        clock = clock.max(id.version.clock);
                        version = id.version;
                        outgoing = None;
                        last_sent = None;
                        publication = None;
                        context.progress("waiting", 0, begin.size, None);
                        incoming = Some(Incoming::new(begin, revision, now)?);
                    }
                }
                META => {
                    let (id, bytes) = TransferId::split(&payload)?;
                    if let Some(transfer) =
                        incoming.as_mut().filter(|transfer| transfer.begin.id == id)
                    {
                        transfer.metadata(bytes)?;
                    }
                }
                FETCH => {
                    let requested = TransferId::decode(&payload)?;
                    match outgoing
                        .as_mut()
                        .filter(|transfer| transfer.id == requested)
                    {
                        Some(transfer) if transfer.allowed => {}
                        Some(transfer) if transfer.expires.is_none_or(|expires| now < expires) => {
                            transfer.allowed = true;
                            context.progress("sending", 0, transfer.prepared.manifest.size, None);
                        }
                        _ if requested.epoch == epoch => stream.control(UNAVAILABLE, requested)?,
                        _ => {}
                    }
                }
                DATA => {
                    let (id, body) = TransferId::split(&payload)?;
                    if let Some(transfer) =
                        incoming.as_mut().filter(|transfer| transfer.begin.id == id)
                    {
                        let sink = transfer
                            .sink
                            .as_mut()
                            .ok_or("clipboard data before request or metadata")?;
                        sink.write(body).map_err(|e| e.to_string())?;
                        transfer.received += body.len() as u64;
                        context.progress("receiving", transfer.received, transfer.begin.size, None);
                    }
                }
                END => {
                    let id = TransferId::decode(&payload)?;
                    if incoming
                        .as_ref()
                        .is_some_and(|transfer| transfer.begin.id == id)
                    {
                        let mut transfer = incoming.take().unwrap();
                        let sink = transfer
                            .sink
                            .take()
                            .ok_or("incomplete clipboard metadata")?;
                        let (content, directory) = sink.finish().map_err(|e| e.to_string())?;
                        let content = if let Some(data) = &transfer.delayed {
                            if backend.revision() != transfer.revision
                                || !transfer_current(context, gate, stop, epoch)
                            {
                                continue;
                            }
                            match data.fulfill(content) {
                                Completion::Cached => {
                                    context.progress(
                                        "synced",
                                        transfer.begin.size,
                                        transfer.begin.size,
                                        None,
                                    );
                                    stream.control(DONE, id)?;
                                    continue;
                                }
                                Completion::Publish(content) => content,
                                Completion::Ignored => continue,
                            }
                        } else {
                            Arc::new(content)
                        };
                        publication = Some(Publication {
                            id,
                            content,
                            directory,
                            size: transfer.begin.size,
                            revision: transfer.revision,
                            retry_at: now,
                            expires: now + PUBLISH_TIMEOUT,
                        });
                    }
                }
                CANCEL | UNAVAILABLE => {
                    let id = TransferId::decode(&payload)?;
                    if let Some(transfer) =
                        incoming.as_ref().filter(|transfer| transfer.begin.id == id)
                    {
                        if kind == UNAVAILABLE
                            && (transfer.sink.is_some()
                                || transfer.delayed.as_ref().is_some_and(Deferred::requested))
                        {
                            context.progress("error", 0, 0, Some("clipboard offer expired".into()));
                        } else {
                            context.progress("waiting", 0, 0, None);
                        }
                        incoming = None;
                    }
                    if publication.as_ref().is_some_and(|item| item.id == id) {
                        publication = None;
                    }
                    if outgoing.as_ref().is_some_and(|transfer| transfer.id == id) {
                        outgoing = None;
                        last_sent = None;
                    }
                }
                DONE => {
                    if last_sent == Some(TransferId::decode(&payload)?) {
                        context.progress("synced", 0, 0, None);
                        last_sent = None;
                    }
                }
                _ => return Err("unexpected clipboard message".into()),
            }
        }

        let now = Instant::now();
        if ready && epoch != 0 && now >= next_poll {
            next_poll = now + NATIVE_RETRY;
            let current = backend.revision();
            if pending_initial || current != revision {
                let snapshot = {
                    let _access = context.access.lock().unwrap_or_else(|e| e.into_inner());
                    if backend.is_remote() {
                        // Never read our own promised formats or re-export an
                        // imported clipboard to a different device.
                        Ok((true, None))
                    } else {
                        backend.read().and_then(|content| {
                            if backend.revision() == current {
                                Ok((false, content))
                            } else {
                                Err("clipboard changed while reading; retrying".into())
                            }
                        })
                    }
                };
                match snapshot {
                    Ok((is_remote, content)) => {
                        pending_initial = false;
                        revision = current;
                        if !is_remote {
                            if let Some(transfer) = incoming.take() {
                                stream.control(CANCEL, transfer.begin.id)?;
                            }
                            publication = None;
                            if let Some(id) = last_sent.take() {
                                stream.control(CANCEL, id)?;
                            }
                            outgoing = None;
                            if let Some(content) = content {
                                clock = clock.checked_add(1).ok_or("clipboard clock exhausted")?;
                                version = Version {
                                    clock,
                                    source: endpoints.local,
                                };
                                let id = TransferId { epoch, version };
                                match prepare(content, || {
                                    !transfer_current(context, gate, stop, epoch)
                                }) {
                                    Ok(prepared)
                                        if transfer_current(context, gate, stop, epoch) =>
                                    {
                                        let mode = delivery(&prepared.manifest);
                                        let size = prepared.manifest.size;
                                        let begin = Begin {
                                            id,
                                            metadata: prepared.metadata.len(),
                                            size,
                                        };
                                        stream.send(
                                            BEGIN,
                                            &serde_json::to_vec(&begin)
                                                .map_err(|e| e.to_string())?,
                                        )?;
                                        if mode == Delivery::Push {
                                            context.progress("sending", 0, size, None);
                                        } else {
                                            context.progress("waiting", 0, size, None);
                                        }
                                        last_sent = Some(id);
                                        outgoing = Some(Outgoing {
                                            id,
                                            prepared,
                                            allowed: mode == Delivery::Push,
                                            meta_offset: 0,
                                            sent: 0,
                                            expires: matches!(mode, Delivery::OnRead(_))
                                                .then_some(now + OFFER_LIFETIME),
                                        });
                                    }
                                    Err(error) if transfer_current(context, gate, stop, epoch) => {
                                        context.progress("error", 0, 0, Some(error.to_string()));
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    Err(error) if transfer_current(context, gate, stop, epoch) => {
                        // Keep the old revision so an occupied OS clipboard is retried.
                        context.progress("error", 0, 0, Some(error));
                    }
                    Err(_) => {}
                }
            }
        }

        if let Some(transfer) = &mut incoming {
            if backend.revision() != transfer.revision
                || transfer.delayed.as_ref().is_some_and(Deferred::cancelled)
            {
                stream.control(CANCEL, transfer.begin.id)?;
                incoming = None;
            } else if let Some(manifest) = transfer
                .manifest
                .as_ref()
                .filter(|_| transfer.sink.is_none())
            {
                let mode = delivery(manifest);
                if let Delivery::OnRead(format) = mode {
                    if transfer.delayed.is_none() && now >= transfer.next_install {
                        let _access = context.access.lock().unwrap_or_else(|e| e.into_inner());
                        if transfer_current(context, gate, stop, epoch) {
                            let data = Deferred::new(transfer.started);
                            match backend.install(format, data.clone(), transfer.revision) {
                                Ok(Some(new_revision)) => {
                                    revision = new_revision;
                                    transfer.revision = revision;
                                    transfer.delayed = Some(data);
                                }
                                Ok(None) => {}
                                Err(error) => {
                                    transfer.next_install = now + NATIVE_RETRY;
                                    context.progress("error", 0, transfer.begin.size, Some(error));
                                }
                            }
                        }
                    }
                }
                let should_fetch = mode == Delivery::Background
                    || transfer.delayed.as_ref().is_some_and(Deferred::requested);
                if should_fetch && transfer_current(context, gate, stop, epoch) {
                    let manifest = manifest.clone();
                    transfer.start(&manifest)?;
                    stream.control(FETCH, transfer.begin.id)?;
                    context.progress("receiving", 0, transfer.begin.size, None);
                } else if now.saturating_duration_since(transfer.started) >= OFFER_LIFETIME {
                    stream.control(CANCEL, transfer.begin.id)?;
                    incoming = None;
                }
            }
        }

        if publication.as_ref().is_some_and(|p| now >= p.retry_at) {
            let mut pending = publication.take().unwrap();
            let access = context.access.lock().unwrap_or_else(|e| e.into_inner());
            if transfer_current(context, gate, stop, epoch) && version == pending.id.version {
                match backend.write(&pending.content, pending.revision) {
                    Ok(Some(new_revision)) => {
                        revision = new_revision;
                        let previous = std::mem::replace(
                            &mut *context
                                .cache
                                .lock()
                                .map_err(|_| "clipboard cache lock poisoned")?,
                            pending.directory,
                        );
                        drop(access);
                        drop(previous);
                        if transfer_current(context, gate, stop, epoch) {
                            context.progress("synced", pending.size, pending.size, None);
                            stream.control(DONE, pending.id)?;
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        if transfer_current(context, gate, stop, epoch) {
                            context.progress("error", 0, pending.size, Some(error));
                        }
                        if now < pending.expires {
                            pending.retry_at = now + NATIVE_RETRY;
                            publication = Some(pending);
                        }
                    }
                }
            }
        }

        if outgoing.as_ref().is_some_and(|transfer| {
            !transfer.allowed && transfer.expires.is_some_and(|expires| now >= expires)
        }) {
            let expired = outgoing.take().unwrap();
            stream.control(UNAVAILABLE, expired.id)?;
            last_sent = None;
        }
        if stream.wire.queue_depth() < 2 {
            if let Some(transfer) = &mut outgoing {
                if transfer.meta_offset < transfer.prepared.metadata.len() {
                    let end = (transfer.meta_offset + CHUNK).min(transfer.prepared.metadata.len());
                    stream.chunk(
                        META,
                        transfer.id,
                        &transfer.prepared.metadata[transfer.meta_offset..end],
                    )?;
                    transfer.meta_offset = end;
                } else if transfer.allowed {
                    let mut bytes = [0; CHUNK];
                    match transfer.prepared.source.read(&mut bytes) {
                        Ok(0) if transfer.sent == transfer.prepared.manifest.size => {
                            stream.control(END, transfer.id)?;
                            outgoing = None;
                        }
                        Ok(0) => return Err("source file changed during clipboard transfer".into()),
                        Ok(n) => {
                            transfer.sent += n as u64;
                            stream.chunk(DATA, transfer.id, &bytes[..n])?;
                            context.progress(
                                "sending",
                                transfer.sent,
                                transfer.prepared.manifest.size,
                                None,
                            );
                        }
                        Err(error) => {
                            stream.control(CANCEL, transfer.id)?;
                            outgoing = None;
                            last_sent = None;
                            context.progress("error", 0, 0, Some(error.to_string()));
                        }
                    }
                }
            }
        }

        if incoming
            .as_ref()
            .is_some_and(|transfer| transfer.started.elapsed() > Duration::from_secs(600))
        {
            return Err("clipboard transfer timed out".into());
        }
        if now.saturating_duration_since(last_received) > Duration::from_secs(10) {
            return Err("clipboard connection timed out".into());
        }
        if now.saturating_duration_since(last_heartbeat) >= Duration::from_millis(500) {
            stream.send(HEARTBEAT, &[])?;
            last_heartbeat = now;
        }
        stream.wire.flush().map_err(|e| e.to_string())?;
        let sending = outgoing.as_ref().is_some_and(|transfer| {
            transfer.allowed || transfer.meta_offset < transfer.prepared.metadata.len()
        });
        let delay = if sending && stream.wire.queue_depth() < 2 {
            Duration::from_millis(2)
        } else {
            io_runtime::CONTROL_CHECK
        };
        stream
            .wire
            .wait_ready(delay)
            .await
            .map_err(|e| e.to_string())?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, SettingsPatch};
    use content::Content;
    use std::sync::atomic::AtomicU64;

    struct ClipboardState {
        content: Option<Content>,
        revision: u64,
        remote: bool,
        delayed: Option<(Format, Deferred)>,
    }

    #[derive(Clone)]
    struct Memory {
        state: Arc<Mutex<ClipboardState>>,
        writes: Arc<AtomicU64>,
        read_failures: Arc<AtomicU64>,
        write_failures: Arc<AtomicU64>,
    }

    impl Memory {
        fn new(text: &str) -> Self {
            Self {
                state: Arc::new(Mutex::new(ClipboardState {
                    content: Some(Content::Text(text.into())),
                    revision: 1,
                    remote: false,
                    delayed: None,
                })),
                writes: Arc::new(AtomicU64::new(0)),
                read_failures: Arc::new(AtomicU64::new(0)),
                write_failures: Arc::new(AtomicU64::new(0)),
            }
        }

        fn copy(&self, content: Content) {
            let mut state = self.state.lock().unwrap();
            if let Some((_, data)) = state.delayed.take() {
                data.cancel();
            }
            state.content = Some(content);
            state.revision += 1;
            state.remote = false;
        }

        fn content(&self) -> Option<Content> {
            let state = self.state.lock().unwrap();
            match &state.delayed {
                Some((_, data)) => data.cached().map(|content| (*content).clone()),
                None => state.content.clone(),
            }
        }

        fn provider(&self) -> Option<(Format, Deferred)> {
            self.state.lock().unwrap().delayed.clone()
        }

        fn consume_failure(counter: &AtomicU64) -> bool {
            let mut remaining = counter.load(Ordering::Acquire);
            while remaining != 0 {
                match counter.compare_exchange_weak(
                    remaining,
                    remaining - 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => return true,
                    Err(current) => remaining = current,
                }
            }
            false
        }
    }

    impl Backend for Memory {
        fn revision(&self) -> u64 {
            self.state.lock().unwrap().revision
        }

        fn is_remote(&self) -> bool {
            self.state.lock().unwrap().remote
        }

        fn read(&mut self) -> Result<Option<Content>, String> {
            assert!(
                self.provider().is_none(),
                "observing the clipboard must not fetch a remote promise"
            );
            if Self::consume_failure(&self.read_failures) {
                return Err("clipboard temporarily occupied".into());
            }
            Ok(self.content())
        }

        fn write(
            &mut self,
            content: &Content,
            expected_revision: u64,
        ) -> Result<Option<u64>, String> {
            let mut state = self.state.lock().unwrap();
            if state.revision != expected_revision {
                return Ok(None);
            }
            if Self::consume_failure(&self.write_failures) {
                return Err("clipboard temporarily occupied".into());
            }
            if let Some((_, data)) = state.delayed.take() {
                data.cancel();
            }
            state.content = Some(content.clone());
            state.remote = true;
            state.revision += 1;
            self.writes.fetch_add(1, Ordering::AcqRel);
            Ok(Some(state.revision))
        }

        fn install(
            &mut self,
            format: Format,
            data: Deferred,
            expected_revision: u64,
        ) -> Result<Option<u64>, String> {
            let mut state = self.state.lock().unwrap();
            if state.revision != expected_revision {
                return Ok(None);
            }
            if let Some((_, data)) = state.delayed.replace((format, data)) {
                data.cancel();
            }
            state.content = None;
            state.remote = true;
            state.revision += 1;
            Ok(Some(state.revision))
        }
    }

    fn wait(mut predicate: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !predicate() {
            assert!(Instant::now() < deadline, "clipboard operation timed out");
            thread::sleep(Duration::from_millis(5));
        }
    }

    struct Pair {
        a: Memory,
        b: Memory,
        contexts: [Context; 2],
        gates: [Gate; 2],
        stop: Arc<AtomicBool>,
        workers: Vec<JoinHandle<Result<(), String>>>,
        _directory: TempDir,
    }

    impl Pair {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let contexts = std::array::from_fn(|i| Context {
                config: ConfigHandle::new(
                    directory.path().join(format!("{i}.json")),
                    AppConfig::default(),
                ),
                status: Status::default(),
                cache: Default::default(),
                retired: Default::default(),
                access: Default::default(),
            });
            let gates = [Gate::default(), Gate::default()];
            let a = Memory::new("控制端\ntext");
            let b = Memory::new("keep local until activation");
            let stop = Arc::new(AtomicBool::new(false));
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (server, _) = listener.accept().unwrap();
            let offer = Offer {
                port: 1,
                sid: rand::random(),
                c2a: rand::random(),
                a2c: rand::random(),
            };
            let mut workers = Vec::new();
            for (i, socket, backend, side) in [
                (0, server, a.clone(), Side::Controller),
                (1, client, b.clone(), Side::Agent),
            ] {
                let context = contexts[i].clone();
                let gate = gates[i].clone();
                let stopping = stop.clone();
                let cipher = offer.cipher(side);
                workers.push(thread::spawn(move || {
                    io_runtime::run(sync(
                        FramedStream::with_max_frame(socket, context.status.clone(), FRAME)
                            .unwrap(),
                        cipher,
                        Endpoints {
                            side,
                            local: [i as u8 + 1; 16],
                            remote: [2 - i as u8; 16],
                        },
                        &context,
                        &gate,
                        &stopping,
                        backend,
                    ))
                }));
            }
            Self {
                a,
                b,
                contexts,
                gates,
                stop,
                workers,
                _directory: directory,
            }
        }
        fn select(&self, epoch: u64) {
            for gate in &self.gates {
                gate.set(epoch);
            }
        }
        fn assert_equal(&self, content: Content) {
            wait(|| {
                self.a.content() == Some(content.clone())
                    && self.b.content() == Some(content.clone())
            });
        }
    }

    impl Drop for Pair {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            for worker in self.workers.drain(..) {
                match worker.join().unwrap() {
                    Ok(()) => {}
                    Err(error)
                        if matches!(error.as_str(), "unexpected end of file" | "early eof") => {}
                    Err(error) if !thread::panicking() => {
                        panic!("clipboard worker failed: {error}")
                    }
                    Err(_) => {}
                }
            }
        }
    }

    #[test]
    fn encrypted_bidirectional_text_does_not_echo_or_sync_inactive_devices() {
        let pair = Pair::new();
        thread::sleep(Duration::from_millis(150));
        assert_eq!(pair.b.writes.load(Ordering::Acquire), 0);
        pair.select(100);
        pair.assert_equal(Content::Text("控制端\ntext".into()));
        pair.b.copy(Content::Text("被控端 → controller\n😀".into()));
        pair.assert_equal(Content::Text("被控端 → controller\n😀".into()));
        let counts = (
            pair.a.writes.load(Ordering::Acquire),
            pair.b.writes.load(Ordering::Acquire),
        );
        thread::sleep(Duration::from_millis(350));
        assert_eq!(
            counts,
            (
                pair.a.writes.load(Ordering::Acquire),
                pair.b.writes.load(Ordering::Acquire)
            )
        );
        pair.select(0);
        pair.b.copy(Content::Text("inactive copy".into()));
        thread::sleep(Duration::from_millis(150));
        assert_ne!(pair.a.content(), pair.b.content());
        pair.select(101);
        pair.a.copy(Content::Text("fresh controller copy".into()));
        pair.assert_equal(Content::Text("fresh controller copy".into()));
    }

    #[test]
    fn stale_duplicate_and_foreign_frames_cannot_replace_the_current_transfer() {
        let directory = tempfile::tempdir().unwrap();
        let context = Context {
            config: ConfigHandle::new(directory.path().join("settings.json"), AppConfig::default()),
            status: Status::default(),
            cache: Default::default(),
            retired: Default::default(),
            access: Default::default(),
        };
        let local = [1; 16];
        let remote = [2; 16];
        let gate = Gate::default();
        let epoch = 116;
        gate.set(epoch);
        let backend = Memory::new("keep local");
        let stop = Arc::new(AtomicBool::new(false));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (socket, _) = listener.accept().unwrap();
        let offer = Offer {
            port: 1,
            sid: rand::random(),
            c2a: rand::random(),
            a2c: rand::random(),
        };
        let peer_cipher = offer.cipher(Side::Controller);
        let agent_cipher = offer.cipher(Side::Agent);
        let agent_wire =
            FramedStream::with_max_frame(socket, context.status.clone(), FRAME).unwrap();
        let agent = {
            let gate = gate.clone();
            let context = context.clone();
            let stop = stop.clone();
            let backend = backend.clone();
            thread::spawn(move || {
                io_runtime::run(sync(
                    agent_wire,
                    agent_cipher,
                    Endpoints {
                        side: Side::Agent,
                        local,
                        remote,
                    },
                    &context,
                    &gate,
                    &stop,
                    backend,
                ))
            })
        };
        let mut peer = Transport {
            wire: FramedStream::with_max_frame(peer, Status::default(), FRAME).unwrap(),
            cipher: peer_cipher,
        };

        fn next_kind(peer: &mut Transport, expected: u8) -> Vec<u8> {
            let mut payload = None;
            wait(|| {
                while let Some((kind, bytes)) = peer.receive().unwrap() {
                    if kind == expected {
                        payload = Some(bytes);
                        return true;
                    }
                }
                false
            });
            payload.unwrap()
        }

        fn announce(peer: &mut Transport, id: TransferId, prepared: &Prepared) {
            let begin = Begin {
                id,
                metadata: prepared.metadata.len(),
                size: prepared.manifest.size,
            };
            peer.send(BEGIN, &serde_json::to_vec(&begin).unwrap())
                .unwrap();
        }

        assert_eq!(next_kind(&mut peer, READY), epoch.to_be_bytes());
        peer.send(READY, &epoch.to_be_bytes()).unwrap();
        let content = Content::Text("valid remote version".into());
        let prepared = prepare(content.clone(), || false).unwrap();
        let valid = TransferId {
            epoch,
            version: Version {
                clock: 17,
                source: remote,
            },
        };
        let stale_epoch = TransferId {
            epoch: epoch - 1,
            version: Version {
                clock: 500,
                source: remote,
            },
        };
        let foreign = TransferId {
            epoch,
            version: Version {
                clock: 900,
                source: [9; 16],
            },
        };
        announce(&mut peer, valid, &prepared);
        peer.chunk(META, valid, &prepared.metadata).unwrap();
        announce(&mut peer, valid, &prepared);
        for stale in [stale_epoch, foreign] {
            announce(&mut peer, stale, &prepared);
            peer.chunk(META, stale, &prepared.metadata).unwrap();
            peer.chunk(DATA, stale, b"unrelated payload").unwrap();
            peer.control(CANCEL, stale).unwrap();
            peer.control(END, stale).unwrap();
        }
        peer.chunk(DATA, valid, b"valid remote version").unwrap();
        peer.control(END, valid).unwrap();
        peer.wire.flush().unwrap();
        assert_eq!(
            TransferId::decode(&next_kind(&mut peer, DONE)).unwrap(),
            valid
        );
        assert_eq!(backend.content(), Some(content));

        backend.copy(Content::Text("subsequent local copy".into()));
        let local_copy: Begin = serde_json::from_slice(&next_kind(&mut peer, BEGIN)).unwrap();
        assert_eq!(
            local_copy.id,
            TransferId {
                epoch,
                version: Version {
                    clock: 18,
                    source: local
                }
            }
        );
        stop.store(true, Ordering::Release);
        agent.join().unwrap().unwrap();
    }

    #[test]
    fn direct_limit_is_inclusive_and_larger_content_waits_for_a_read() {
        let pair = Pair::new();
        pair.select(110);
        pair.assert_equal(Content::Text("控制端\ntext".into()));

        let direct = Content::Text("x".repeat(DIRECT_LIMIT as usize));
        pair.a.copy(direct.clone());
        pair.assert_equal(direct);
        assert!(pair.b.provider().is_none());

        let large = Content::Text("x".repeat(DIRECT_LIMIT as usize + 1));
        pair.a.copy(large.clone());
        wait(|| pair.b.provider().is_some());
        let (format, provider) = pair.b.provider().unwrap();
        assert_eq!(format, Format::Text);
        thread::sleep(Duration::from_millis(160));
        assert!(!provider.requested());
        assert!(pair.b.content().is_none());
        assert_eq!(pair.contexts[1].status.snapshot().clipboard_bytes, 0);
        assert_eq!(provider.read().as_deref(), Some(&large));
        assert_eq!(provider.read().as_deref(), Some(&large));
        pair.assert_equal(large);
    }

    #[test]
    fn an_unread_image_is_cancelled_on_device_switch_and_reconnect() {
        let pair = Pair::new();
        pair.select(111);
        pair.assert_equal(Content::Text("控制端\ntext".into()));
        let image = Content::Image {
            width: 129,
            height: 129,
            rgba: vec![42; 129 * 129 * 4],
        };
        pair.a.copy(image.clone());
        wait(|| pair.b.provider().is_some());
        let (format, old) = pair.b.provider().unwrap();
        assert_eq!(format, Format::Image);

        pair.select(0);
        wait(|| old.cancelled());
        assert!(old.read().is_none());
        pair.select(112);
        wait(|| pair.b.provider().is_some_and(|(_, data)| !data.cancelled()));
        let (_, fresh) = pair.b.provider().unwrap();
        assert_eq!(fresh.read().as_deref(), Some(&image));
        assert!(old.read().is_none());
    }

    #[test]
    fn a_new_local_copy_replaces_a_not_yet_requested_offer() {
        let pair = Pair::new();
        pair.select(113);
        pair.assert_equal(Content::Text("控制端\ntext".into()));
        pair.a
            .copy(Content::Text("x".repeat(DIRECT_LIMIT as usize + 1)));
        wait(|| pair.b.provider().is_some());
        let (_, provider) = pair.b.provider().unwrap();
        pair.b.copy(Content::Text("local or Handoff copy".into()));
        assert!(provider.read().is_none());
        pair.assert_equal(Content::Text("local or Handoff copy".into()));
    }

    #[test]
    fn imported_content_is_not_read_or_forwarded_after_selection_changes() {
        let pair = Pair::new();
        pair.select(114);
        pair.assert_equal(Content::Text("控制端\ntext".into()));
        let large = Content::Text("x".repeat(DIRECT_LIMIT as usize + 1));
        pair.b.copy(large.clone());
        wait(|| pair.a.provider().is_some());

        pair.select(0);
        let (_, old) = pair.a.provider().unwrap();
        wait(|| old.cancelled());
        pair.b.copy(Content::Text("other target clipboard".into()));
        pair.select(115);
        thread::sleep(Duration::from_millis(200));
        assert_eq!(
            pair.b.content(),
            Some(Content::Text("other target clipboard".into()))
        );
        assert!(old.read().is_none());
    }

    #[test]
    fn transfers_images_and_real_files_in_both_directions() {
        let pair = Pair::new();
        pair.select(1);
        pair.assert_equal(Content::Text("控制端\ntext".into()));
        let image = Content::Image {
            width: 2,
            height: 1,
            rgba: vec![255, 0, 0, 255, 0, 255, 0, 128],
        };
        pair.a.copy(image.clone());
        pair.assert_equal(image);
        let source = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(source.path().join("目录/空文件夹")).unwrap();
        std::fs::write(source.path().join("目录/test.txt"), "actual contents").unwrap();
        pair.b
            .copy(Content::Files(vec![source.path().join("目录")]));
        wait(|| matches!(pair.a.content(), Some(Content::Files(_))));
        let Some(Content::Files(paths)) = pair.a.content() else {
            panic!()
        };
        assert_eq!(
            std::fs::read_to_string(paths[0].join("test.txt")).unwrap(),
            "actual contents"
        );
        assert!(paths[0].join("空文件夹").is_dir());
        assert!(pair.contexts[0].cache.lock().unwrap().is_some());
    }

    #[test]
    fn disabling_either_end_cancels_and_reenabling_resynchronizes() {
        let pair = Pair::new();
        pair.select(10);
        pair.assert_equal(Content::Text("控制端\ntext".into()));
        pair.contexts[1]
            .config
            .update(|c| {
                c.apply_patch(&SettingsPatch {
                    clipboard_sync: Some(false),
                    ..SettingsPatch::default()
                })
            })
            .unwrap();
        thread::sleep(Duration::from_millis(100));
        pair.a.copy(Content::Text("after disable".into()));
        thread::sleep(Duration::from_millis(200));
        assert_ne!(pair.a.content(), pair.b.content());
        pair.contexts[1]
            .config
            .update(|c| {
                c.clipboard_sync = true;
                Ok(())
            })
            .unwrap();
        pair.assert_equal(Content::Text("after disable".into()));
        pair.contexts[0]
            .config
            .update(|c| {
                c.clipboard_sync = false;
                Ok(())
            })
            .unwrap();
        thread::sleep(Duration::from_millis(100));
        pair.a.copy(Content::Text("controller re-enabled".into()));
        pair.contexts[0]
            .config
            .update(|c| {
                c.clipboard_sync = true;
                Ok(())
            })
            .unwrap();
        pair.assert_equal(Content::Text("controller re-enabled".into()));
    }

    #[test]
    fn switch_discards_partial_transfer_and_rejects_oversized_files() {
        let pair = Pair::new();
        pair.select(20);
        pair.assert_equal(Content::Text("控制端\ntext".into()));
        let source = tempfile::tempdir().unwrap();
        let path = source.path().join("pending.bin");
        std::fs::write(&path, vec![7; 2 * 1024 * 1024]).unwrap();
        pair.a.copy(Content::Files(vec![path]));
        wait(|| pair.contexts[1].status.snapshot().clipboard_bytes > 32 * 1024);
        pair.select(0);
        thread::sleep(Duration::from_millis(100));
        assert_eq!(pair.b.content(), Some(Content::Text("控制端\ntext".into())));
        pair.a.copy(Content::Text("new selection".into()));
        pair.select(21);
        pair.assert_equal(Content::Text("new selection".into()));
        let source = tempfile::NamedTempFile::new().unwrap();
        source.as_file().set_len(content::MAX_BYTES + 1).unwrap();
        pair.a
            .copy(Content::Files(vec![source.path().to_path_buf()]));
        wait(|| {
            pair.contexts[0]
                .status
                .snapshot()
                .clipboard_state
                .as_deref()
                == Some("error")
        });
        assert_eq!(
            pair.b.content(),
            Some(Content::Text("new selection".into()))
        );
    }

    #[test]
    fn offers_are_bounded_and_wrong_keys_cannot_authenticate() {
        assert!(Offer::decode(&[]).is_err());
        assert!(Offer::decode(&[0; 74]).is_err());
        let offer = Offer {
            port: 42,
            sid: rand::random(),
            c2a: rand::random(),
            a2c: rand::random(),
        };
        let decoded = Offer::decode(&offer.encode()).unwrap();
        let packet = decoded.cipher(Side::Agent).encrypt_packet(HELLO, PROOF);
        assert_eq!(
            offer
                .cipher(Side::Controller)
                .decrypt_packet(&packet)
                .unwrap(),
            (HELLO, PROOF.to_vec())
        );
        let wrong = Offer {
            c2a: [0; 32],
            a2c: [0; 32],
            ..offer
        };
        assert!(wrong
            .cipher(Side::Controller)
            .decrypt_packet(&packet)
            .is_err());
    }

    #[test]
    fn async_clipboard_authentication_rejects_a_bad_candidate_and_accepts_the_peer() {
        let directory = tempfile::tempdir().unwrap();
        let context = Context {
            config: ConfigHandle::new(directory.path().join("settings.json"), AppConfig::default()),
            status: Status::default(),
            cache: Default::default(),
            retired: Default::default(),
            access: Default::default(),
        };
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = socket.local_addr().unwrap();
        let offer = Offer {
            port: address.port(),
            sid: rand::random(),
            c2a: rand::random(),
            a2c: rand::random(),
        };
        let listener = io_runtime::listener(socket).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let server_context = context.clone();
        let stopping = stop.clone();
        let credentials = offer.clone();
        let server = thread::spawn(move || {
            io_runtime::run(
                Connection::Listen(listener, credentials).authenticate(&server_context, &stopping),
            )
        });
        let bad = Offer {
            c2a: [0; 32],
            a2c: [0; 32],
            ..offer.clone()
        };
        let mut rejected = FramedStream::with_max_frame(
            TcpStream::connect(address).unwrap(),
            context.status.clone(),
            FRAME,
        )
        .unwrap();
        rejected
            .queue(bad.cipher(Side::Agent).encrypt_packet(HELLO, PROOF))
            .unwrap();
        io_runtime::run(rejected.flush_until(Instant::now() + Duration::from_secs(1), &stop))
            .unwrap();
        drop(rejected);
        let (mut client, mut outgoing) =
            io_runtime::run(Connection::Connect(address.ip(), offer).authenticate(&context, &stop))
                .unwrap();
        let (mut receiver, mut incoming) = server.join().unwrap().unwrap();
        client
            .queue(outgoing.encrypt_packet(DATA, b"Tokio clipboard"))
            .unwrap();
        io_runtime::run(async {
            client
                .flush_until(Instant::now() + Duration::from_secs(1), &stop)
                .await
                .unwrap();
            loop {
                if let Some(packet) = receiver.read_packet().unwrap() {
                    assert_eq!(
                        incoming.decrypt_packet(&packet).unwrap(),
                        (DATA, b"Tokio clipboard".to_vec())
                    );
                    break;
                }
                receiver.wait_ready(Duration::from_secs(1)).await.unwrap();
            }
        });
    }

    #[test]
    fn a_new_local_copy_wins_over_a_partial_remote_transfer() {
        let pair = Pair::new();
        pair.select(30);
        pair.assert_equal(Content::Text("控制端\ntext".into()));
        pair.a.copy(Content::Text("x".repeat(2 * 1024 * 1024)));
        wait(|| pair.b.provider().is_some());
        let (_, provider) = pair.b.provider().unwrap();
        let paste = thread::spawn(move || provider.read());
        wait(|| pair.contexts[1].status.snapshot().clipboard_bytes > 32 * 1024);
        pair.b.copy(Content::Text("new local copy".into()));
        assert!(paste.join().unwrap().is_none());
        pair.assert_equal(Content::Text("new local copy".into()));
    }

    #[test]
    fn temporary_native_read_failure_retries_the_same_copy() {
        let pair = Pair::new();
        pair.select(40);
        pair.assert_equal(Content::Text("控制端\ntext".into()));
        pair.b.read_failures.store(2, Ordering::Release);
        pair.b
            .copy(Content::Text("copy once while clipboard is busy".into()));
        pair.assert_equal(Content::Text("copy once while clipboard is busy".into()));
    }

    #[test]
    fn temporary_native_write_failure_retries_without_reconnecting() {
        let pair = Pair::new();
        pair.select(41);
        pair.assert_equal(Content::Text("控制端\ntext".into()));
        pair.b.write_failures.store(2, Ordering::Release);
        pair.a.copy(Content::Text(
            "publish after clipboard becomes available".into(),
        ));
        pair.assert_equal(Content::Text(
            "publish after clipboard becomes available".into(),
        ));
        pair.b
            .copy(Content::Text("same connection still works".into()));
        pair.assert_equal(Content::Text("same connection still works".into()));
    }

    #[test]
    fn a_new_local_copy_supersedes_a_remote_write_waiting_for_the_clipboard() {
        let pair = Pair::new();
        pair.select(42);
        pair.assert_equal(Content::Text("控制端\ntext".into()));
        pair.b.write_failures.store(100, Ordering::Release);
        pair.a
            .copy(Content::Text("remote copy waiting to publish".into()));
        wait(|| {
            pair.contexts[1]
                .status
                .snapshot()
                .clipboard_state
                .as_deref()
                == Some("error")
        });
        pair.b.copy(Content::Text("newer local copy wins".into()));
        pair.assert_equal(Content::Text("newer local copy wins".into()));
        pair.b.write_failures.store(0, Ordering::Release);
        thread::sleep(Duration::from_millis(150));
        pair.assert_equal(Content::Text("newer local copy wins".into()));
    }

    #[test]
    fn files_survive_a_temporary_native_write_failure_and_cancel_on_selection_change() {
        let pair = Pair::new();
        pair.select(43);
        pair.assert_equal(Content::Text("控制端\ntext".into()));
        let source = tempfile::tempdir().unwrap();
        let path = source.path().join("retry.txt");
        std::fs::write(&path, "complete file contents").unwrap();
        pair.b.write_failures.store(2, Ordering::Release);
        pair.a.copy(Content::Files(vec![path.clone()]));
        wait(|| {
            pair.contexts[1].cache.lock().unwrap().is_some()
                && pair.contexts[1]
                    .status
                    .snapshot()
                    .clipboard_state
                    .as_deref()
                    == Some("synced")
        });
        let Some(Content::Files(paths)) = pair.b.content() else {
            panic!()
        };
        assert_eq!(
            std::fs::read_to_string(&paths[0]).unwrap(),
            "complete file contents"
        );

        pair.b.write_failures.store(100, Ordering::Release);
        std::fs::write(&path, "new version that must be cancelled").unwrap();
        pair.a.copy(Content::Files(vec![path]));
        wait(|| {
            pair.contexts[1]
                .status
                .snapshot()
                .clipboard_state
                .as_deref()
                == Some("error")
        });
        pair.select(0);
        thread::sleep(Duration::from_millis(100));
        pair.b.write_failures.store(0, Ordering::Release);
        thread::sleep(Duration::from_millis(150));
        assert_eq!(
            std::fs::read_to_string(&paths[0]).unwrap(),
            "complete file contents"
        );
        assert_eq!(pair.b.content(), Some(Content::Files(paths)));
    }
}
