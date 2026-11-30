//! Clipboard data uses a separately authenticated TCP stream. Input traffic
//! never waits for clipboard I/O, directory traversal, or bulk transfer.
mod content;
mod native;

use crate::config::ConfigHandle;
use crate::net::io_runtime;
use crate::net::protocol::{Session, Side};
use crate::net::stream::FramedStream;
use crate::status::Status;
use content::{prepare, Manifest, Prepared, Sink, MAX_META};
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
const PROOF: &[u8] = b"rx-switch/clipboard/v2";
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

    pub fn listen(ip: IpAddr, context: Context, gate: Gate) -> Result<(Self, Offer), String> {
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
        )?;
        log::info!("clipboard listening on {address} via TCP");
        Ok((worker, offer))
    }

    pub fn connect(ip: IpAddr, offer: Offer, context: Context, gate: Gate) -> Result<Self, String> {
        io_runtime::handle().map_err(|e| e.to_string())?;
        Self::spawn(context, gate, Connection::Connect(ip, offer), Side::Agent)
    }

    fn spawn(
        context: Context,
        gate: Gate,
        connection: Connection,
        side: Side,
    ) -> Result<Self, String> {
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
                    sync(wire, cipher, side, &context, &gate, &stopping, backend).await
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

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
struct Version {
    clock: u64,
    side: u8,
}

#[derive(Deserialize, Serialize)]
struct Begin {
    epoch: u64,
    version: Version,
    metadata: usize,
    size: u64,
}

struct Outgoing {
    prepared: Prepared,
    meta_offset: usize,
    sent: u64,
}
struct Incoming {
    begin: Begin,
    metadata: Vec<u8>,
    sink: Option<Sink>,
    received: u64,
    started: Instant,
}

struct Publication {
    content: content::Content,
    directory: Option<TempDir>,
    size: u64,
    version: Version,
    revision: u64,
    retry_at: Instant,
    expires: Instant,
}

impl Incoming {
    fn new(begin: Begin) -> Result<Self, String> {
        if begin.metadata == 0 || begin.metadata > MAX_META || begin.size > content::MAX_BYTES {
            return Err("clipboard manifest exceeds limits".into());
        }
        Ok(Self {
            begin,
            metadata: Vec::new(),
            sink: None,
            received: 0,
            started: Instant::now(),
        })
    }
    fn metadata(&mut self, bytes: &[u8]) -> Result<(), String> {
        if self.sink.is_some() || self.metadata.len() + bytes.len() > self.begin.metadata {
            return Err("invalid clipboard metadata length".into());
        }
        self.metadata.extend_from_slice(bytes);
        if self.metadata.len() == self.begin.metadata {
            let manifest: Manifest =
                serde_json::from_slice(&self.metadata).map_err(|e| e.to_string())?;
            if manifest.size != self.begin.size {
                return Err("clipboard size mismatch".into());
            }
            self.sink = Some(Sink::new(manifest).map_err(|e| e.to_string())?);
        }
        Ok(())
    }
}

async fn sync(
    mut wire: FramedStream,
    mut cipher: Session,
    side: Side,
    context: &Context,
    gate: &Gate,
    stop: &AtomicBool,
    mut backend: impl Backend,
) -> Result<(), String> {
    let is_controller = side == Side::Controller;
    let side_id = if is_controller { 0 } else { 1 };
    let mut epoch = 0;
    let mut ready = false;
    let mut version = Version::default();
    let mut revision = backend.revision();
    let mut outgoing: Option<Outgoing> = None;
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
            incoming = None;
            publication = None;
            version = Version::default();
            revision = backend.revision();
            pending_initial = is_controller && epoch != 0;
            next_poll = Instant::now();
            if epoch != 0 {
                context.progress("waiting", 0, 0, None);
                wire.queue(cipher.encrypt_packet(READY, &epoch.to_be_bytes()))
                    .map_err(|e| e.to_string())?;
            } else {
                wire.queue(cipher.encrypt_packet(DISABLED, &[]))
                    .map_err(|e| e.to_string())?;
            }
        }
        for _ in 0..16 {
            let Some(packet) = wire.read_packet().map_err(|e| e.to_string())? else {
                break;
            };
            let (kind, payload) = cipher.decrypt_packet(&packet).map_err(|e| e.to_string())?;
            last_received = Instant::now();
            if kind == HEARTBEAT {
                continue;
            }
            if kind == DISABLED {
                ready = false;
                outgoing = None;
                incoming = None;
                publication = None;
                version = Version::default();
                revision = backend.revision();
                if epoch != 0 {
                    context.progress("waiting", 0, 0, None);
                }
                continue;
            }
            if kind == READY {
                if payload.len() == 8
                    && u64::from_be_bytes(payload[..].try_into().unwrap()) == epoch
                    && epoch != 0
                    && !ready
                {
                    ready = true;
                    version = Version::default();
                    revision = backend.revision();
                    next_poll = Instant::now();
                    // Acknowledge the selected epoch even if our READY was
                    // sent before the other side processed the input state.
                    wire.queue(cipher.encrypt_packet(READY, &epoch.to_be_bytes()))
                        .map_err(|e| e.to_string())?;
                    if is_controller {
                        pending_initial = true;
                    }
                }
                continue;
            }
            if epoch == 0 || selected != gate.epoch() || !context.enabled() {
                continue;
            }
            match kind {
                BEGIN => {
                    let begin: Begin =
                        serde_json::from_slice(&payload).map_err(|e| e.to_string())?;
                    if begin.epoch == epoch
                        && begin.version > version
                        && begin.version.side == 1 - side_id
                    {
                        version = begin.version;
                        outgoing = None;
                        publication = None;
                        incoming = Some(Incoming::new(begin)?);
                    } else {
                        incoming = None;
                    }
                }
                META => {
                    if let Some(transfer) = &mut incoming {
                        transfer.metadata(&payload)?;
                    }
                }
                DATA => {
                    if let Some(transfer) = &mut incoming {
                        let sink = transfer
                            .sink
                            .as_mut()
                            .ok_or("clipboard data before metadata")?;
                        sink.write(&payload).map_err(|e| e.to_string())?;
                        transfer.received += payload.len() as u64;
                        context.progress("receiving", transfer.received, transfer.begin.size, None);
                    }
                }
                END => {
                    if let Some(transfer) = incoming.take() {
                        let sink = transfer.sink.ok_or("incomplete clipboard metadata")?;
                        let (content, directory) = sink.finish().map_err(|e| e.to_string())?;
                        publication = Some(Publication {
                            content,
                            directory,
                            size: transfer.begin.size,
                            version: transfer.begin.version,
                            revision,
                            retry_at: Instant::now(),
                            expires: Instant::now() + PUBLISH_TIMEOUT,
                        });
                    }
                }
                CANCEL => {
                    incoming = None;
                    publication = None;
                }
                DONE => {
                    context.progress("synced", 0, 0, None);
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
                    backend.read().and_then(|content| {
                        if backend.revision() == current {
                            Ok(content)
                        } else {
                            Err("clipboard changed while reading; retrying".into())
                        }
                    })
                };
                // Do not consume the revision on an OS read failure. In
                // particular, OpenClipboard may be busy just after a copy.
                let prepared = snapshot.map(|content| {
                    pending_initial = false;
                    revision = current;
                    incoming = None;
                    outgoing = None;
                    publication = None;
                    content
                        .map(|c| {
                            prepare(c, || {
                                stop.load(Ordering::Acquire)
                                    || gate.epoch() != epoch
                                    || !context.enabled()
                            })
                            .map_err(|e| e.to_string())
                        })
                        .transpose()
                });
                if prepared.is_ok() {
                    wire.queue(cipher.encrypt_packet(CANCEL, &[]))
                        .map_err(|e| e.to_string())?;
                }
                match prepared.and_then(|result| result) {
                    Ok(Some(prepared)) => {
                        if stop.load(Ordering::Acquire) || gate.epoch() != epoch {
                            continue;
                        }
                        version = Version {
                            clock: version
                                .clock
                                .checked_add(1)
                                .ok_or("clipboard clock exhausted")?,
                            side: side_id,
                        };
                        let begin = Begin {
                            epoch,
                            version,
                            metadata: prepared.metadata.len(),
                            size: prepared.manifest.size,
                        };
                        wire.queue(cipher.encrypt_packet(
                            BEGIN,
                            &serde_json::to_vec(&begin).map_err(|e| e.to_string())?,
                        ))
                        .map_err(|e| e.to_string())?;
                        context.progress("sending", 0, prepared.manifest.size, None);
                        outgoing = Some(Outgoing {
                            prepared,
                            meta_offset: 0,
                            sent: 0,
                        });
                    }
                    Ok(None) => {}
                    Err(e) => {
                        if gate.epoch() == epoch
                            && context.enabled()
                            && !stop.load(Ordering::Acquire)
                        {
                            context.progress("error", 0, 0, Some(e));
                        }
                    }
                }
            }
        }
        if publication.as_ref().is_some_and(|p| now >= p.retry_at) {
            let mut pending = publication.take().unwrap();
            let lock = context.access.lock().unwrap_or_else(|e| e.into_inner());
            // A newer local copy or a different selected device always wins,
            // including while retrying a temporarily occupied clipboard.
            if gate.epoch() == epoch
                && context.enabled()
                && !stop.load(Ordering::Acquire)
                && version == pending.version
                && backend.revision() == pending.revision
            {
                match backend.write(&pending.content) {
                    Ok(()) => {
                        revision = backend.revision();
                        let previous = std::mem::replace(
                            &mut *context
                                .cache
                                .lock()
                                .map_err(|_| "clipboard cache lock poisoned")?,
                            pending.directory,
                        );
                        drop(lock);
                        drop(previous);
                        if gate.epoch() == epoch
                            && context.enabled()
                            && !stop.load(Ordering::Acquire)
                        {
                            context.progress("synced", pending.size, pending.size, None);
                            wire.queue(cipher.encrypt_packet(DONE, &[]))
                                .map_err(|e| e.to_string())?;
                        }
                    }
                    Err(error) => {
                        drop(lock);
                        if gate.epoch() == epoch
                            && context.enabled()
                            && !stop.load(Ordering::Acquire)
                        {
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
        // At most two queued bulk frames. Clipboard uses its own socket and
        // background thread; memory stays bounded even with a 1 GB batch.
        if wire.queue_depth() < 2 {
            if let Some(transfer) = &mut outgoing {
                if transfer.meta_offset < transfer.prepared.metadata.len() {
                    let end = (transfer.meta_offset + CHUNK).min(transfer.prepared.metadata.len());
                    wire.queue(cipher.encrypt_packet(
                        META,
                        &transfer.prepared.metadata[transfer.meta_offset..end],
                    ))
                    .map_err(|e| e.to_string())?;
                    transfer.meta_offset = end;
                } else {
                    let mut bytes = [0; CHUNK];
                    match transfer.prepared.source.read(&mut bytes) {
                        Ok(0) if transfer.sent == transfer.prepared.manifest.size => {
                            wire.queue(cipher.encrypt_packet(END, &[]))
                                .map_err(|e| e.to_string())?;
                            outgoing = None;
                        }
                        Ok(0) => return Err("source file changed during clipboard transfer".into()),
                        Ok(n) => {
                            transfer.sent += n as u64;
                            wire.queue(cipher.encrypt_packet(DATA, &bytes[..n]))
                                .map_err(|e| e.to_string())?;
                            context.progress(
                                "sending",
                                transfer.sent,
                                transfer.prepared.manifest.size,
                                None,
                            );
                        }
                        Err(e) => {
                            outgoing = None;
                            wire.queue(cipher.encrypt_packet(CANCEL, &[]))
                                .map_err(|e| e.to_string())?;
                            context.progress("error", 0, 0, Some(e.to_string()));
                        }
                    }
                }
            }
        }
        if incoming
            .as_ref()
            .is_some_and(|t| t.started.elapsed() > Duration::from_secs(600))
        {
            return Err("clipboard transfer timed out".into());
        }
        if now.duration_since(last_received) > Duration::from_secs(10) {
            return Err("clipboard connection timed out".into());
        }
        if now.duration_since(last_heartbeat) >= Duration::from_millis(500) {
            wire.queue(cipher.encrypt_packet(HEARTBEAT, &[]))
                .map_err(|e| e.to_string())?;
            last_heartbeat = now;
        }
        wire.flush().map_err(|e| e.to_string())?;
        let delay = if outgoing.is_some() && wire.queue_depth() < 2 {
            Duration::from_millis(2)
        } else {
            io_runtime::CONTROL_CHECK
        };
        wire.wait_ready(delay).await.map_err(|e| e.to_string())?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, SettingsPatch};
    use content::Content;
    use std::sync::atomic::AtomicU64;

    #[derive(Clone)]
    struct Memory {
        content: Arc<Mutex<Option<Content>>>,
        revision: Arc<AtomicU64>,
        writes: Arc<AtomicU64>,
        read_failures: Arc<AtomicU64>,
        write_failures: Arc<AtomicU64>,
    }

    impl Memory {
        fn new(text: &str) -> Self {
            Self {
                content: Arc::new(Mutex::new(Some(Content::Text(text.into())))),
                revision: Arc::new(AtomicU64::new(1)),
                writes: Arc::new(AtomicU64::new(0)),
                read_failures: Arc::new(AtomicU64::new(0)),
                write_failures: Arc::new(AtomicU64::new(0)),
            }
        }
        fn copy(&self, content: Content) {
            *self.content.lock().unwrap() = Some(content);
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
        fn content(&self) -> Option<Content> {
            self.content.lock().unwrap().clone()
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
            self.revision.load(Ordering::Acquire)
        }
        fn read(&mut self) -> Result<Option<Content>, String> {
            if Self::consume_failure(&self.read_failures) {
                return Err("clipboard temporarily occupied".into());
            }
            Ok(self.content())
        }
        fn write(&mut self, content: &Content) -> Result<(), String> {
            if Self::consume_failure(&self.write_failures) {
                return Err("clipboard temporarily occupied".into());
            }
            self.copy(content.clone());
            self.writes.fetch_add(1, Ordering::AcqRel);
            Ok(())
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
                        side,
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
                let _ = worker.join().unwrap();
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
        pair.assert_equal(Content::Text("被控端 → controller\n😀".into()));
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
        pair.a.copy(Content::Text("x".repeat(2 * 1024 * 1024)));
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
        wait(|| pair.contexts[1].status.snapshot().clipboard_bytes > 32 * 1024);
        pair.b.copy(Content::Text("new local copy".into()));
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
