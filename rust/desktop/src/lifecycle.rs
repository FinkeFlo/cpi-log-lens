//! Leaving the app: one path for every way of quitting (closing the window, the Quit menu item, Cmd+Q, a signal),
//! asking first when a fetch is running, and stopping the server so that the database is checkpointed and closed.

use std::future::Future;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;
use tokio::sync::oneshot;

/// How long the server gets to finish: running requests, the stop of a fetch, the checkpoint of the database. The
/// same as Docker gives the container.
pub const STOP_LIMIT: Duration = Duration::from_secs(60);

pub const QUIT_TITLE: &str = "Quit CPI Log Lens?";
pub const QUIT_MESSAGE: &str = "A fetch is still running. If you quit now it is stopped at the next file and recorded as interrupted; \
     the entries imported so far are kept.";
pub const QUIT_BUTTON: &str = "Stop and quit";
pub const STAY_BUTTON: &str = "Keep running";

/// How stopping the server ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Stopped {
    /// The server finished: the database is closed.
    Clean,
    /// The server ended with an error (its message).
    Failed(String),
    /// The server did not finish within the limit; the app leaves anyway (the next start recovers the database).
    TimedOut,
}

/// Asks the server to stop (`trigger` completes its shutdown signal) and waits for it to finish, at most `limit`.
pub async fn stop_server(
    trigger: oneshot::Sender<()>,
    server: impl Future<Output = Result<(), String>>,
    limit: Duration,
) -> Stopped {
    // A server that is gone already has nobody to tell: the receiver is dropped, which is fine.
    let _ = trigger.send(());
    match tokio::time::timeout(limit, server).await {
        Ok(Ok(())) => Stopped::Clean,
        Ok(Err(message)) => Stopped::Failed(message),
        Err(_) => Stopped::TimedOut,
    }
}

/// Where the quit sequence is. Closing the window twice, or a signal while the question is open, must not start a
/// second sequence.
#[derive(Debug, Default)]
pub struct Quit(AtomicU8);

const IDLE: u8 = 0;
const ASKING: u8 = 1;
const STOPPING: u8 = 2;

impl Quit {
    /// Takes the sequence: `true` for the caller that may go on, `false` if one is under way already.
    pub fn begin(&self) -> bool {
        self.0.compare_exchange(IDLE, ASKING, Ordering::SeqCst, Ordering::SeqCst).is_ok()
    }

    /// The user chose to stay: the app is back to normal.
    pub fn cancel(&self) {
        let _ = self.0.compare_exchange(ASKING, IDLE, Ordering::SeqCst, Ordering::SeqCst);
    }

    /// The server is being stopped; there is no way back.
    pub fn stopping(&self) {
        self.0.store(STOPPING, Ordering::SeqCst);
    }

    pub fn is_stopping(&self) -> bool {
        self.0.load(Ordering::SeqCst) == STOPPING
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_server_is_told_to_stop_and_waited_for() {
        let (trigger, told) = oneshot::channel();
        let server = async move {
            told.await.map_err(|e| e.to_string())?;
            Ok(())
        };
        assert_eq!(stop_server(trigger, server, Duration::from_secs(5)).await, Stopped::Clean);
    }

    #[tokio::test]
    async fn an_error_of_the_server_is_passed_on() {
        let (trigger, _told) = oneshot::channel();
        let server = async { Err("database is gone".to_owned()) };
        assert_eq!(
            stop_server(trigger, server, Duration::from_secs(5)).await,
            Stopped::Failed("database is gone".into())
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_that_does_not_finish_is_given_up_on_after_the_limit() {
        let (trigger, _told) = oneshot::channel();
        let started = tokio::time::Instant::now();
        let stuck = std::future::pending::<Result<(), String>>();
        assert_eq!(stop_server(trigger, stuck, STOP_LIMIT).await, Stopped::TimedOut);
        assert_eq!(started.elapsed(), STOP_LIMIT);
    }

    #[tokio::test]
    async fn a_server_that_ended_before_is_not_a_problem() {
        let (trigger, told) = oneshot::channel::<()>();
        drop(told);
        assert_eq!(stop_server(trigger, async { Ok(()) }, Duration::from_secs(5)).await, Stopped::Clean);
    }

    #[test]
    fn the_stop_limit_is_the_one_of_docker() {
        assert_eq!(STOP_LIMIT, Duration::from_secs(60));
    }

    #[test]
    fn only_one_quit_sequence_runs_at_a_time() {
        let quit = Quit::default();
        assert!(quit.begin());
        assert!(!quit.begin(), "a second close while the question is open");
        quit.stopping();
        assert!(quit.is_stopping());
        assert!(!quit.begin());
    }

    #[test]
    fn staying_makes_the_next_quit_possible() {
        let quit = Quit::default();
        assert!(quit.begin());
        quit.cancel();
        assert!(!quit.is_stopping());
        assert!(quit.begin());
    }

    #[test]
    fn cancel_does_not_undo_a_stop_that_has_begun() {
        let quit = Quit::default();
        assert!(quit.begin());
        quit.stopping();
        quit.cancel();
        assert!(quit.is_stopping());
    }
}
