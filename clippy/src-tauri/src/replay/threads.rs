//! Bounded waits on the replay threads.
//!
//! Every capture thread sits on calls into a driver (the encoder MFT, WGC,
//! WASAPI), and any of those can stop returning. Stopping such a thread used
//! to mean `join()`, which waits forever: one stalled encoder froze Stop,
//! and with it the window, since `replay_stop` runs on the main thread.
//!
//! A stop here waits a bounded time and then lets go of the thread. A thread
//! that never comes back keeps what it holds (its encoder, its capture
//! session) until the process exits. That is the lesser cost: the app stays
//! usable and the buffer can be started again.

use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// A capture thread asked to stop: audio, app channel, device set, focus
/// hook. These finish in milliseconds when healthy.
pub(crate) const STOP_LIMIT: Duration = Duration::from_secs(2);
/// A worker, which first drains its encoder and stops its own audio threads.
pub(crate) const WORKER_STOP_LIMIT: Duration = Duration::from_secs(4);
/// The coordinator, which stops its workers one after another.
pub(crate) const COORDINATOR_STOP_LIMIT: Duration = Duration::from_secs(6);
/// One audio track asked for a copy of its buffer. Short, so that a save
/// loses the track that is stuck and not the whole clip: the worker gathers
/// its tracks one after another inside [`WORKER_REPLY_LIMIT`].
pub(crate) const TRACK_REPLY_LIMIT: Duration = Duration::from_secs(2);
/// A worker asked for its video and every audio track.
pub(crate) const WORKER_REPLY_LIMIT: Duration = Duration::from_secs(12);
/// A capture thread opening its endpoint. Longer than the 5 s a process
/// loopback activation is itself allowed.
pub(crate) const INIT_LIMIT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Joined {
    Clean,
    Panicked,
    /// Still running when the limit passed. The handle is gone: the thread
    /// runs on, unowned, and exits on its own if it ever comes back.
    Abandoned,
}

/// Wait for `handle`'s thread to end, for `limit` at most.
pub(crate) fn join_within(handle: JoinHandle<()>, limit: Duration, what: &str) -> Joined {
    let deadline = Instant::now() + limit;
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            eprintln!(
                "[clippy] {what} did not stop within {:.1}s; leaving it behind",
                limit.as_secs_f32()
            );
            return Joined::Abandoned;
        }
        thread::sleep(Duration::from_millis(2));
    }
    match handle.join() {
        Ok(()) => Joined::Clean,
        Err(_) => Joined::Panicked,
    }
}

/// Queue `cmd` for a thread without waiting for room. A command channel
/// that is full belongs to a thread that has stopped reading it, and a
/// blocking `send` would wait on that thread forever.
pub(crate) fn offer<T>(tx: &mpsc::SyncSender<T>, cmd: T) -> Result<(), &'static str> {
    tx.try_send(cmd).map_err(|e| match e {
        mpsc::TrySendError::Full(_) => "not responding",
        mpsc::TrySendError::Disconnected(_) => "stopped",
    })
}

/// Wait for a thread's answer, for `limit` at most.
pub(crate) fn reply_within<T>(
    rx: &mpsc::Receiver<T>,
    limit: Duration,
    what: &str,
) -> Result<T, String> {
    rx.recv_timeout(limit).map_err(|e| match e {
        mpsc::RecvTimeoutError::Timeout => {
            format!("{what} did not answer within {}s", limit.as_secs())
        }
        mpsc::RecvTimeoutError::Disconnected => format!("{what} stopped"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thread_that_ends_is_joined() {
        let h = thread::spawn(|| thread::sleep(Duration::from_millis(20)));
        assert_eq!(join_within(h, Duration::from_secs(5), "t"), Joined::Clean);
    }

    #[test]
    fn a_thread_that_never_ends_is_left_behind() {
        let (tx, rx) = mpsc::channel::<()>();
        let h = thread::spawn(move || {
            let _ = rx.recv();
        });
        let t0 = Instant::now();
        assert_eq!(
            join_within(h, Duration::from_millis(60), "t"),
            Joined::Abandoned
        );
        // It gave up near the limit, not at some much later point.
        assert!(t0.elapsed() < Duration::from_secs(2));
        drop(tx);
    }

    #[test]
    fn a_panic_is_reported_as_one() {
        let h = thread::spawn(|| panic!("boom"));
        assert_eq!(
            join_within(h, Duration::from_secs(5), "t"),
            Joined::Panicked
        );
    }

    #[test]
    fn a_full_command_queue_does_not_block_the_sender() {
        let (tx, _rx) = mpsc::sync_channel::<u8>(1);
        assert_eq!(offer(&tx, 1), Ok(()));
        assert_eq!(offer(&tx, 2), Err("not responding"));
    }

    #[test]
    fn a_missing_answer_is_an_error_not_a_wait() {
        let (_tx, rx) = mpsc::sync_channel::<u8>(1);
        let err = reply_within(&rx, Duration::from_millis(30), "the worker").unwrap_err();
        assert!(err.starts_with("the worker did not answer"), "{err}");
        let (tx, rx) = mpsc::sync_channel::<u8>(1);
        drop(tx);
        assert_eq!(
            reply_within(&rx, Duration::from_secs(1), "the worker").unwrap_err(),
            "the worker stopped"
        );
    }
}
