//! A session run from a terminal: ended by a deadline or Ctrl-C, its state
//! printed along the way.

use std::sync::Arc;
use std::time::Duration;

use nd_chromecast::session::SessionHandle;
use nd_core::sink::{SinkState, SinkStatus};

/// Ends the session after `secs` or on Ctrl-C, so that the app on the TV is
/// shut down rather than left stuck.
pub fn stop_later(handle: SessionHandle, secs: u64) {
    tokio::spawn(async move {
        tokio::select! {
            () = tokio::time::sleep(Duration::from_secs(secs)) => {
                eprintln!("\n>>> deadline reached; closing the session…");
            }
            _ = tokio::signal::ctrl_c() => eprintln!("\n>>> interrupted; closing the session…"),
        }
        handle.stop();
    });
}

/// Prints each state `status` goes through until the task is aborted.
pub fn print_states(status: Arc<SinkStatus>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut last: Option<SinkState> = None;
        loop {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let state = status.state();
            if last != Some(state) {
                eprintln!("    state: {state:?}");
                last = Some(state);
            }
        }
    })
}

/// Says how the session ended, with the detail `status` carries of a failure.
pub fn print_end(
    result: nd_core::Result<()>,
    status: &SinkStatus,
) -> Result<(), Box<dyn std::error::Error>> {
    match result {
        Ok(()) => {
            eprintln!("session ended normally.");
            Ok(())
        }
        Err(err) => {
            eprintln!("failed: {err}");
            if let Some(detail) = status.message() {
                eprintln!("detail: {detail}");
            }
            Err(err.into())
        }
    }
}
