use super::content::Content;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub(super) const OFFER_LIFETIME: Duration = Duration::from_secs(60);
const READ_WAIT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Format {
    Text,
    Image,
}

pub(super) enum Completion {
    Ignored,
    Cached,
    Publish(Arc<Content>),
}

#[derive(Default)]
enum State {
    #[default]
    Idle,
    Requested {
        timed_out: bool,
    },
    Ready(Arc<Content>),
    Cancelled,
}

/// Bridges the OS clipboard callback and the network worker. A callback can
/// wait briefly for its format without holding a connection or clipboard lock.
#[derive(Clone)]
pub(super) struct Deferred(Arc<Inner>);

struct Inner {
    state: Mutex<State>,
    changed: Condvar,
    expires: Instant,
}

impl Deferred {
    pub(super) fn new(now: Instant) -> Self {
        Self(Arc::new(Inner {
            state: Mutex::new(State::Idle),
            changed: Condvar::new(),
            expires: now + OFFER_LIFETIME,
        }))
    }

    pub(super) fn read(&self) -> Option<Arc<Content>> {
        let mut state = self.0.state.lock().unwrap();
        self.begin_read(&mut state, Instant::now());
        let (mut state, _) = self
            .0
            .changed
            .wait_timeout_while(state, READ_WAIT, |state| {
                matches!(state, State::Requested { .. })
            })
            .unwrap();
        match &mut *state {
            State::Ready(data) => Some(data.clone()),
            State::Requested { timed_out } => {
                *timed_out = true;
                None
            }
            _ => None,
        }
    }

    fn begin_read(&self, state: &mut State, now: Instant) {
        if matches!(state, State::Idle) {
            *state = if now >= self.0.expires {
                State::Cancelled
            } else {
                State::Requested { timed_out: false }
            };
        }
    }

    pub(super) fn requested(&self) -> bool {
        matches!(*self.0.state.lock().unwrap(), State::Requested { .. })
    }

    pub(super) fn cancelled(&self) -> bool {
        matches!(*self.0.state.lock().unwrap(), State::Cancelled)
    }

    pub(super) fn fulfill(&self, content: Content) -> Completion {
        let mut state = self.0.state.lock().unwrap();
        let State::Requested { timed_out } = *state else {
            return Completion::Ignored;
        };
        let content = Arc::new(content);
        let completion = if timed_out {
            // AppKit can remember a failed delayed read. Once the data is
            // ready, publish it again so the next paste can see it.
            Completion::Publish(content.clone())
        } else {
            Completion::Cached
        };
        *state = State::Ready(content);
        self.0.changed.notify_all();
        completion
    }

    #[cfg(any(windows, test))]
    pub(super) fn cached(&self) -> Option<Arc<Content>> {
        match &*self.0.state.lock().unwrap() {
            State::Ready(data) => Some(data.clone()),
            _ => None,
        }
    }

    pub(super) fn cancel(&self) {
        let mut state = self.0.state.lock().unwrap();
        if !matches!(*state, State::Ready(_)) {
            *state = State::Cancelled;
            self.0.changed.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freshness_uses_local_elapsed_time_and_does_not_expire_a_completed_read() {
        let now = Instant::now();
        let expired = Deferred::new(now);
        expired.begin_read(&mut expired.0.state.lock().unwrap(), now + OFFER_LIFETIME);
        assert!(expired.cancelled());
        assert!(matches!(
            expired.fulfill(Content::Text("late".into())),
            Completion::Ignored
        ));

        let available = Deferred::new(now);
        available.begin_read(
            &mut available.0.state.lock().unwrap(),
            now + OFFER_LIFETIME / 2,
        );
        assert!(available.requested());
        let content = Content::Text("already fetched".into());
        assert!(matches!(
            available.fulfill(content.clone()),
            Completion::Cached
        ));
        available.begin_read(
            &mut available.0.state.lock().unwrap(),
            now + OFFER_LIFETIME * 2,
        );
        assert_eq!(available.read().as_deref(), Some(&content));
    }
}
