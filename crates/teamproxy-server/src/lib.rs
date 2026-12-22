//! Pure-Rust async proxy server for all 5 teamproxy pools (HTTP/1.1 + Cursor h2c +
//! control plane + BYOK surface + Tailscale remote access & relay).

pub mod auto_update_task;
pub mod cursor_h2;
pub mod cursor_lane;
pub mod dot_adapter;
pub mod dot_protocol;
pub mod lifecycle;
pub mod proxy;
pub mod remote;
pub mod upgrade_watcher;
pub mod warmup;

pub use proxy::{is_origin_form_target, start_proxy_server, ProxyHandle, TEAMPROXY_VERSION};

use std::future::Future;
use std::io;
use std::time::Duration;
use tokio::sync::watch;

const ACCEPT_BACKOFF_INITIAL: Duration = Duration::from_millis(5);
const ACCEPT_BACKOFF_MAX: Duration = Duration::from_millis(200);

/// How long a connection may go without a whole request head: one that never finishes its head, or
/// sits idle after an answer, is closed. Longer than the 90 s common HTTP clients keep an idle
/// connection, so it is the client that lets go of one it might still reuse.
const REQUEST_HEAD_TIMEOUT: Duration = Duration::from_secs(120);

/// The HTTP/1.1 connection settings of every listener (pool servers and the client-mode relay).
/// hyper applies its head timeout only when it is given a timer.
pub(crate) fn http1_server() -> hyper::server::conn::http1::Builder {
    let mut builder = hyper::server::conn::http1::Builder::new();
    builder
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(REQUEST_HEAD_TIMEOUT);
    builder
}

fn is_per_connection_accept_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::Interrupted
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::TimedOut
    )
}

/// Run an accept loop until `shut_rx` changes, dispatching each accepted item to `on_accept`.
///
/// Transient accept errors (per-connection resets/aborts, EINTR, or FD exhaustion such as
/// EMFILE/ENFILE) are logged and retried with bounded exponential backoff so a single OS error
/// can never leave the server alive as a zombie that stopped accepting connections.
pub(crate) async fn run_accept_loop<T, Accept, AcceptFut, OnAccept>(
    label: &'static str,
    mut shut_rx: watch::Receiver<bool>,
    mut accept: Accept,
    mut on_accept: OnAccept,
) where
    Accept: FnMut() -> AcceptFut,
    AcceptFut: Future<Output = io::Result<T>>,
    OnAccept: FnMut(T),
{
    if *shut_rx.borrow() {
        return;
    }
    let mut backoff = ACCEPT_BACKOFF_INITIAL;
    loop {
        tokio::select! {
            _ = shut_rx.changed() => break,
            res = accept() => {
                match res {
                    Ok(item) => {
                        backoff = ACCEPT_BACKOFF_INITIAL;
                        on_accept(item);
                    }
                    Err(err) if is_per_connection_accept_error(&err) => {
                        tracing::warn!("{label} accept transient error (continuing): {err}");
                    }
                    Err(err) => {
                        tracing::warn!(
                            "{label} accept error (retrying in {}ms): {err}",
                            backoff.as_millis()
                        );
                        tokio::select! {
                            _ = shut_rx.changed() => break,
                            _ = tokio::time::sleep(backoff) => {}
                        }
                        backoff = (backoff * 2).min(ACCEPT_BACKOFF_MAX);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use teamproxy_testkit::{wait_until, within};

    #[tokio::test(start_paused = true)]
    async fn accept_loop_survives_connection_aborted_and_reset_errors() {
        let events = Arc::new(Mutex::new(VecDeque::from([
            Err(io::Error::new(io::ErrorKind::ConnectionAborted, "aborted")),
            Err(io::Error::new(io::ErrorKind::ConnectionReset, "reset")),
            Err(io::Error::new(io::ErrorKind::Interrupted, "eintr")),
            Ok(1u32),
            Ok(2u32),
        ])));
        let accepted = Arc::new(Mutex::new(Vec::new()));
        let (shut_tx, shut_rx) = watch::channel(false);

        let ev = events.clone();
        let acc = accepted.clone();
        let task = tokio::spawn(async move {
            run_accept_loop(
                "test-transient",
                shut_rx,
                move || {
                    let next = ev.lock().unwrap().pop_front();
                    async move {
                        match next {
                            Some(res) => res,
                            None => std::future::pending().await,
                        }
                    }
                },
                move |item| {
                    acc.lock().unwrap().push(item);
                },
            )
            .await;
        });

        wait_until("accepted items after transient errors", || {
            accepted.lock().unwrap().len() == 2 || task.is_finished()
        })
        .await;
        assert!(!task.is_finished(), "accept loop exited prematurely on transient error");
        assert_eq!(*accepted.lock().unwrap(), vec![1, 2]);
        let _ = shut_tx.send(true);
        within("accept loop shutdown", task).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn accept_loop_survives_resource_exhaustion_with_backoff_and_accepts_next() {
        let events = Arc::new(Mutex::new(VecDeque::from([
            Err(io::Error::other("too many open files (EMFILE)")),
            Err(io::Error::other("file table overflow (ENFILE)")),
            Ok(42u32),
        ])));
        let accepted = Arc::new(Mutex::new(Vec::new()));
        let (shut_tx, shut_rx) = watch::channel(false);

        let ev = events.clone();
        let acc = accepted.clone();
        let task = tokio::spawn(async move {
            run_accept_loop(
                "test-emfile",
                shut_rx,
                move || {
                    let next = ev.lock().unwrap().pop_front();
                    async move {
                        match next {
                            Some(res) => res,
                            None => std::future::pending().await,
                        }
                    }
                },
                move |item| {
                    acc.lock().unwrap().push(item);
                },
            )
            .await;
        });

        wait_until("accepted item after EMFILE backoff", || {
            accepted.lock().unwrap().len() == 1 || task.is_finished()
        })
        .await;
        assert!(!task.is_finished(), "accept loop exited prematurely on EMFILE/ENFILE");
        assert_eq!(*accepted.lock().unwrap(), vec![42]);
        let _ = shut_tx.send(true);
        within("accept loop shutdown", task).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn accept_loop_stops_promptly_on_shutdown_during_error_backoff() {
        let saw_error = Arc::new(tokio::sync::Notify::new());
        let saw_error_in = saw_error.clone();
        let (shut_tx, shut_rx) = watch::channel(false);

        let task = tokio::spawn(async move {
            run_accept_loop::<u32, _, _, _>(
                "test-shutdown-during-backoff",
                shut_rx,
                move || {
                    saw_error_in.notify_one();
                    async { Err(io::Error::other("EMFILE")) }
                },
                |_| {},
            )
            .await;
        });

        within("first accept error", saw_error.notified()).await;
        let _ = shut_tx.send(true);
        within("shutdown interrupts error backoff", task).await.unwrap();
    }
}
