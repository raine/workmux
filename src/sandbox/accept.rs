//! Error handling and connection limits for the sandbox TCP accept loops.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use tracing::warn;

/// Delay before calling `accept()` again after a transient error.
const RETRY_DELAY: Duration = Duration::from_millis(100);

/// Minimum interval between repeated accept error warnings.
const WARN_INTERVAL: Duration = Duration::from_secs(10);

/// Tracks `accept()` failures for one listener.
pub(crate) struct AcceptErrors {
    listener: &'static str,
    last_warned: Option<Instant>,
    suppressed: u64,
}

impl AcceptErrors {
    pub(crate) fn new(listener: &'static str) -> Self {
        Self {
            listener,
            last_warned: None,
            suppressed: 0,
        }
    }

    /// Log an accept error and wait before the next attempt.
    ///
    /// Returns `false` when the listener is unusable and the accept loop
    /// should stop. Transient errors such as `EMFILE` return `true`.
    pub(crate) fn backoff(&mut self, error: &io::Error) -> bool {
        if is_fatal(error) {
            warn!(listener = self.listener, %error, "accept failed, shutting down");
            return false;
        }

        let now = Instant::now();
        if self
            .last_warned
            .is_none_or(|last| now.duration_since(last) >= WARN_INTERVAL)
        {
            warn!(
                listener = self.listener,
                %error,
                suppressed = self.suppressed,
                "accept failed, retrying"
            );
            self.last_warned = Some(now);
            self.suppressed = 0;
        } else {
            self.suppressed += 1;
        }

        thread::sleep(RETRY_DELAY);
        true
    }
}

/// Whether an `accept()` error means the listening socket itself is broken.
fn is_fatal(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EBADF | libc::EFAULT | libc::EINVAL | libc::ENOTSOCK)
    )
}

/// Caps the connections one listener serves at a time.
pub(crate) struct ConnectionLimit {
    active: AtomicUsize,
    max: usize,
}

/// One slot of a [`ConnectionLimit`], released on drop.
pub(crate) struct ConnectionPermit {
    limit: Arc<ConnectionLimit>,
}

impl ConnectionLimit {
    pub(crate) fn new(max: usize) -> Arc<Self> {
        Arc::new(Self {
            active: AtomicUsize::new(0),
            max,
        })
    }

    /// Take a slot, or return the number in use when none is free.
    pub(crate) fn try_acquire(self: &Arc<Self>) -> Result<ConnectionPermit, usize> {
        let mut active = self.active.load(Ordering::Relaxed);
        loop {
            if active >= self.max {
                return Err(active);
            }
            match self.active.compare_exchange_weak(
                active,
                active + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    return Ok(ConnectionPermit {
                        limit: Arc::clone(self),
                    });
                }
                Err(current) => active = current,
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn active(&self) -> usize {
        self.active.load(Ordering::Relaxed)
    }
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.limit.active.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_exhaustion_is_not_fatal() {
        for errno in [
            libc::EMFILE,
            libc::ENFILE,
            libc::ENOBUFS,
            libc::ENOMEM,
            libc::ECONNABORTED,
            libc::EINTR,
            libc::EAGAIN,
            libc::EPROTO,
            libc::EOPNOTSUPP,
            libc::EPERM,
        ] {
            assert!(!is_fatal(&io::Error::from_raw_os_error(errno)), "{errno}");
        }
    }

    #[test]
    fn broken_listener_is_fatal() {
        for errno in [libc::EBADF, libc::EINVAL, libc::ENOTSOCK] {
            assert!(is_fatal(&io::Error::from_raw_os_error(errno)), "{errno}");
        }
    }

    #[test]
    fn backoff_retries_transient_errors_and_suppresses_repeat_warnings() {
        let mut errors = AcceptErrors::new("test");
        let emfile = io::Error::from_raw_os_error(libc::EMFILE);

        assert!(errors.backoff(&emfile));
        assert!(errors.last_warned.is_some());
        assert_eq!(errors.suppressed, 0);

        assert!(errors.backoff(&emfile));
        assert_eq!(errors.suppressed, 1);

        errors.last_warned = Some(Instant::now() - WARN_INTERVAL);
        assert!(errors.backoff(&emfile));
        assert_eq!(errors.suppressed, 0);
    }

    #[test]
    fn backoff_stops_on_fatal_error() {
        let mut errors = AcceptErrors::new("test");
        assert!(!errors.backoff(&io::Error::from_raw_os_error(libc::EBADF)));
    }

    #[test]
    fn connection_limit_rejects_zero_capacity() {
        let limit = ConnectionLimit::new(0);
        assert!(matches!(limit.try_acquire(), Err(0)));
        assert_eq!(limit.active(), 0);
    }

    #[test]
    fn connection_limit_is_preserved_under_contention() {
        let limit = ConnectionLimit::new(4);
        let barrier = Arc::new(std::sync::Barrier::new(16));
        let handles: Vec<_> = (0..16)
            .map(|_| {
                let limit = Arc::clone(&limit);
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    barrier.wait();
                    let permit = limit.try_acquire().ok();
                    barrier.wait();
                    permit
                })
            })
            .collect();
        let permits: Vec<_> = handles
            .into_iter()
            .filter_map(|handle| handle.join().unwrap())
            .collect();
        assert_eq!(permits.len(), 4);
        assert_eq!(limit.active(), 4);
        drop(permits);
        assert_eq!(limit.active(), 0);
        assert!(limit.try_acquire().is_ok());
    }

    #[test]
    fn connection_permit_is_released_after_panic() {
        let limit = ConnectionLimit::new(1);
        let permit = limit.try_acquire().unwrap();
        let handle = thread::spawn(move || {
            let _permit = permit;
            panic!("test panic");
        });
        assert!(handle.join().is_err());
        assert_eq!(limit.active(), 0);
        assert!(limit.try_acquire().is_ok());
    }
}
