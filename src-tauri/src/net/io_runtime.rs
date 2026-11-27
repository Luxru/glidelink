//! One I/O driver shared by input and clipboard connections. Native workers
//! drive their futures on their own threads, keeping OS/disk calls off the driver.
use super::stream::FramedStream;
use std::future::{poll_fn, Future};
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::task::Poll;
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::{Builder, Handle, Runtime};

pub const CONTROL_CHECK: Duration = Duration::from_millis(10);

fn runtime() -> io::Result<&'static Runtime> {
    static RUNTIME: OnceLock<Result<Runtime, String>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            Builder::new_multi_thread()
                .worker_threads(1)
                .thread_name("rx-switch-io")
                .enable_all()
                .build()
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(|e| io::Error::other(e.clone()))
}

pub fn handle() -> io::Result<Handle> {
    Ok(runtime()?.handle().clone())
}

pub fn run<F: Future>(future: F) -> F::Output {
    runtime()
        .expect("network I/O runtime initialization failed")
        .block_on(future)
}

pub fn listener(listener: std::net::TcpListener) -> io::Result<TcpListener> {
    listener.set_nonblocking(true)?;
    let handle = handle()?;
    let _entered = handle.enter();
    TcpListener::from_std(listener)
}

/// Wake for actual socket readiness or a scheduled deadline. Accepts are
/// returned to the caller; merely waiting never consumes or drops a connection.
pub async fn wait_io<'a>(
    listener: Option<&TcpListener>,
    streams: impl IntoIterator<Item = &'a FramedStream>,
    delay: Duration,
) -> io::Result<Option<(TcpStream, SocketAddr)>> {
    let streams: Vec<_> = streams.into_iter().collect();
    let mut timer = std::pin::pin!(tokio::time::sleep(delay));
    poll_fn(|cx| {
        if let Some(listener) = listener {
            if let Poll::Ready(accepted) = listener.poll_accept(cx) {
                return Poll::Ready(accepted.map(Some));
            }
        }
        let mut ready = false;
        for stream in &streams {
            if stream.poll_ready(cx).is_ready() {
                ready = true;
            }
        }
        if ready || timer.as_mut().poll(cx).is_ready() {
            Poll::Ready(Ok(None))
        } else {
            Poll::Pending
        }
    })
    .await
}

pub async fn connect(
    address: SocketAddr,
    deadline: Instant,
    stop: &AtomicBool,
) -> io::Result<TcpStream> {
    let mut connect = std::pin::pin!(TcpStream::connect(address));
    loop {
        if stop.load(Ordering::Acquire) {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::from(io::ErrorKind::TimedOut));
        }
        if let Ok(result) =
            tokio::time::timeout(remaining.min(CONTROL_CHECK), connect.as_mut()).await
        {
            return result;
        }
    }
}

pub async fn pause_until(deadline: Instant, stop: &AtomicBool) {
    while !stop.load(Ordering::Acquire) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }
        tokio::time::sleep(remaining.min(CONTROL_CHECK)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn pending_connect_and_backoff_can_be_stopped() {
        run(async {
            let stop = Arc::new(AtomicBool::new(true));
            let error = connect(
                "127.0.0.1:1".parse().unwrap(),
                Instant::now() + Duration::from_secs(5),
                &stop,
            )
            .await
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Interrupted);
            stop.store(false, Ordering::Release);
            let stopping = stop.clone();
            let setter = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(25));
                stopping.store(true, Ordering::Release);
            });
            let started = Instant::now();
            pause_until(started + Duration::from_secs(5), &stop).await;
            assert!(started.elapsed() < Duration::from_millis(500));
            setter.join().unwrap();
        });
    }

    #[test]
    fn readiness_wait_returns_the_accepted_connection() {
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = socket.local_addr().unwrap();
        let listener = listener(socket).unwrap();
        let client = std::thread::spawn(move || std::net::TcpStream::connect(address).unwrap());
        let accepted = run(wait_io(Some(&listener), [], Duration::from_secs(2)))
            .unwrap()
            .unwrap();
        assert_eq!(
            accepted.0.peer_addr().unwrap(),
            client.join().unwrap().local_addr().unwrap()
        );
    }
}
