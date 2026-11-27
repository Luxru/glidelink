//! Bounded TCP framing over Tokio readiness. A partial frame is never discarded.
use super::protocol::HEADER_LEN;
use crate::status::Status;
use std::collections::VecDeque;
use std::io::{self, ErrorKind};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;

pub const MAX_FRAME: usize = 1024;
const MAX_QUEUED_FRAMES: usize = 128;
const MAX_QUEUE_AGE: Duration = Duration::from_secs(1);

struct PendingWrite {
    bytes: Vec<u8>,
    offset: usize,
    queued: Instant,
}

pub struct FramedStream {
    socket: TcpStream,
    header: [u8; 2],
    header_read: usize,
    body: Vec<u8>,
    body_read: usize,
    writes: VecDeque<PendingWrite>,
    status: Status,
    max_frame: usize,
    max_queue_age: Duration,
}

impl FramedStream {
    #[cfg(test)]
    pub fn new(socket: std::net::TcpStream, status: Status) -> io::Result<Self> {
        Self::with_max_frame(socket, status, MAX_FRAME)
    }

    #[cfg(test)]
    pub(crate) fn with_max_frame(
        socket: std::net::TcpStream,
        status: Status,
        max_frame: usize,
    ) -> io::Result<Self> {
        socket.set_nonblocking(true)?;
        let handle = super::io_runtime::handle()?;
        let _entered = handle.enter();
        Self::from_async(TcpStream::from_std(socket)?, status, max_frame)
    }

    pub(crate) fn from_async(
        socket: TcpStream,
        status: Status,
        max_frame: usize,
    ) -> io::Result<Self> {
        socket.set_nodelay(true)?;
        Ok(Self {
            socket,
            header: [0; 2],
            header_read: 0,
            body: Vec::new(),
            body_read: 0,
            writes: VecDeque::new(),
            status,
            max_frame,
            max_queue_age: if max_frame > MAX_FRAME {
                Duration::from_secs(30)
            } else {
                MAX_QUEUE_AGE
            },
        })
    }

    pub fn queue(&mut self, packet: Vec<u8>) -> io::Result<()> {
        if !(HEADER_LEN..=self.max_frame).contains(&packet.len()) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "invalid frame length",
            ));
        }
        if self.writes.len() >= MAX_QUEUED_FRAMES {
            return Err(io::Error::new(
                ErrorKind::OutOfMemory,
                "input send queue full",
            ));
        }
        let mut bytes = Vec::with_capacity(packet.len() + 2);
        bytes.extend_from_slice(&(packet.len() as u16).to_be_bytes());
        bytes.extend_from_slice(&packet);
        self.writes.push_back(PendingWrite {
            bytes,
            offset: 0,
            queued: Instant::now(),
        });
        Ok(())
    }

    pub fn queue_depth(&self) -> usize {
        self.writes.len()
    }

    pub(crate) fn local_ip(&self) -> io::Result<std::net::IpAddr> {
        self.socket.local_addr().map(|address| address.ip())
    }

    pub fn queue_age(&self) -> Duration {
        self.writes
            .front()
            .map(|f| f.queued.elapsed())
            .unwrap_or_default()
    }

    pub fn flush(&mut self) -> io::Result<()> {
        if self.queue_age() >= self.max_queue_age {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "input send queue stalled",
            ));
        }
        while let Some(frame) = self.writes.front_mut() {
            match self.socket.try_write(&frame.bytes[frame.offset..]) {
                Ok(0) => return Err(io::Error::from(ErrorKind::WriteZero)),
                Ok(n) => {
                    frame.offset += n;
                    if frame.offset == frame.bytes.len() {
                        self.status.add_sent(frame.bytes.len());
                        self.writes.pop_front();
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Returns one complete packet, retaining incomplete headers/bodies until
    /// the next poll. Read at most the current frame, so memory stays bounded.
    pub fn read_packet(&mut self) -> io::Result<Option<Vec<u8>>> {
        loop {
            let target = if self.header_read < 2 {
                &mut self.header[self.header_read..]
            } else {
                &mut self.body[self.body_read..]
            };
            match self.socket.try_read(target) {
                Ok(0) => return Err(io::Error::from(ErrorKind::UnexpectedEof)),
                Ok(n) if self.header_read < 2 => {
                    self.header_read += n;
                    if self.header_read == 2 {
                        let len = u16::from_be_bytes(self.header) as usize;
                        if !(HEADER_LEN..=self.max_frame).contains(&len) {
                            return Err(io::Error::new(
                                ErrorKind::InvalidData,
                                "invalid frame length",
                            ));
                        }
                        self.body.resize(len, 0);
                    }
                }
                Ok(n) => {
                    self.body_read += n;
                    if self.body_read == self.body.len() {
                        self.status.add_received(self.body.len() + 2);
                        self.header_read = 0;
                        self.body_read = 0;
                        return Ok(Some(std::mem::take(&mut self.body)));
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(None),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }

    pub(crate) fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let readable = self.socket.poll_read_ready(cx);
        let writable = if self.writes.is_empty() {
            Poll::Pending
        } else {
            self.socket.poll_write_ready(cx)
        };
        match (readable, writable) {
            (Poll::Ready(Err(e)), _) | (_, Poll::Ready(Err(e))) => Poll::Ready(Err(e)),
            (Poll::Ready(Ok(())), _) | (_, Poll::Ready(Ok(()))) => Poll::Ready(Ok(())),
            _ => Poll::Pending,
        }
    }

    pub(crate) async fn wait_ready(&self, delay: Duration) -> io::Result<()> {
        super::io_runtime::wait_io(None, [self], delay)
            .await
            .map(|_| ())
    }

    pub(crate) async fn flush_until(
        &mut self,
        deadline: Instant,
        stop: &std::sync::atomic::AtomicBool,
    ) -> io::Result<()> {
        while !self.writes.is_empty() {
            if stop.load(std::sync::atomic::Ordering::Acquire) {
                return Err(io::Error::from(ErrorKind::Interrupted));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::from(ErrorKind::TimedOut));
            }
            self.flush()?;
            if !self.writes.is_empty() {
                self.wait_ready(remaining.min(super::io_runtime::CONTROL_CHECK))
                    .await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};

    fn pair() -> (TcpStream, FramedStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        (
            client,
            FramedStream::new(server, Status::default()).unwrap(),
        )
    }

    fn read(stream: &mut FramedStream) -> Vec<u8> {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            if let Some(packet) = stream.read_packet().unwrap() {
                return packet;
            }
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
    }

    fn read_error(stream: &mut FramedStream) -> ErrorKind {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            match stream.read_packet() {
                Err(error) => return error.kind(),
                Ok(None) => {}
                Ok(Some(_)) => panic!("invalid frame was accepted"),
            }
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
    }

    #[test]
    fn split_header_body_and_joined_frames() {
        let (mut sender, mut receiver) = pair();
        let packet = vec![42; HEADER_LEN];
        sender.write_all(&[0]).unwrap();
        assert!(receiver.read_packet().unwrap().is_none());
        sender.write_all(&[HEADER_LEN as u8]).unwrap();
        sender.write_all(&packet[..3]).unwrap();
        assert!(receiver.read_packet().unwrap().is_none());
        let mut rest = packet[3..].to_vec();
        rest.extend_from_slice(&(HEADER_LEN as u16).to_be_bytes());
        rest.extend_from_slice(&packet);
        sender.write_all(&rest).unwrap();
        assert_eq!(read(&mut receiver), packet);
        assert_eq!(read(&mut receiver), packet);
    }

    #[test]
    fn oversized_frame_and_mid_frame_disconnect_fail() {
        let (mut sender, mut receiver) = pair();
        sender
            .write_all(&((MAX_FRAME + 1) as u16).to_be_bytes())
            .unwrap();
        assert_eq!(read_error(&mut receiver), ErrorKind::InvalidData);

        let (mut sender, mut receiver) = pair();
        sender
            .write_all(&(HEADER_LEN as u16).to_be_bytes())
            .unwrap();
        sender.write_all(&[1, 2]).unwrap();
        drop(sender);
        assert_eq!(read_error(&mut receiver), ErrorKind::UnexpectedEof);
    }

    #[test]
    fn backpressure_is_bounded_and_stalls_fail_closed() {
        let (_sender, mut stream) = pair();
        for _ in 0..MAX_QUEUED_FRAMES {
            stream.queue(vec![0; HEADER_LEN]).unwrap();
        }
        assert!(stream.queue(vec![0; HEADER_LEN]).is_err());
        stream.writes.front_mut().unwrap().queued = Instant::now() - MAX_QUEUE_AGE;
        assert_eq!(stream.flush().unwrap_err().kind(), ErrorKind::TimedOut);
    }

    #[test]
    fn async_readiness_wakes_for_data_and_retains_a_partial_frame() {
        let (mut sender, mut receiver) = pair();
        sender.write_all(&[0]).unwrap();
        super::super::io_runtime::run(async {
            receiver.wait_ready(Duration::from_secs(1)).await.unwrap();
            assert!(receiver.read_packet().unwrap().is_none());
            let started = Instant::now();
            receiver
                .wait_ready(Duration::from_millis(25))
                .await
                .unwrap();
            // An empty read queue must not wake merely because it is writable.
            assert!(started.elapsed() >= Duration::from_millis(15));
            let packet = vec![42; HEADER_LEN];
            let sending = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(25));
                sender.write_all(&[HEADER_LEN as u8]).unwrap();
                sender.write_all(&packet).unwrap();
            });
            let started = Instant::now();
            receiver.wait_ready(Duration::from_secs(2)).await.unwrap();
            assert_eq!(read(&mut receiver), vec![42; HEADER_LEN]);
            assert!(started.elapsed() < Duration::from_secs(1));
            sending.join().unwrap();
        });
    }
}
