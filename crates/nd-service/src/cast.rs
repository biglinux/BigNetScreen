//! Running one cast, from opening the capture to the session ending.

use std::sync::Arc;

use tokio::sync::watch;

use nd_capture::Requester;
use nd_core::NdError;
use nd_core::capture::SourceType;
use nd_core::sink::{Sink, SinkKind};

/// How a cast ended.
pub struct Outcome {
    pub error: Option<String>,
    /// NDI was asked for and its runtime is not installed. Separate from
    /// `error` because it is the one failure a client can offer to repair.
    pub ndi_runtime_unavailable: bool,
}

impl Outcome {
    pub fn ok() -> Self {
        Self {
            error: None,
            ndi_runtime_unavailable: false,
        }
    }

    pub fn failed(error: String) -> Self {
        Self {
            error: Some(error),
            ndi_runtime_unavailable: false,
        }
    }
}

pub async fn run(
    sink: Arc<dyn Sink>,
    source_type: SourceType,
    screen: Option<String>,
    requester: Requester,
    mut cancel: watch::Receiver<bool>,
) -> Outcome {
    if sink.info().kind == SinkKind::Ndi {
        match ndi_ready(&mut cancel).await {
            Ok(true) => {}
            Ok(false) => return Outcome::ok(),
            Err(outcome) => return outcome,
        }
    }
    if *cancel.borrow() {
        return Outcome::ok();
    }

    // The card may be gone since the switch was turned on: the sound server
    // restarted, or the switch dates from an earlier run. Without it the cast
    // ends, because the whole computer's sound could carry a private call.
    let settings = nd_core::settings::current();
    if settings.system_audio
        && settings.virtual_audio
        && let Err(err) = nd_core::virtual_sink::ensure().await
    {
        return Outcome::failed(format!(
            "the virtual sound card could not be created, and sending the \
                 computer's whole output instead is not what was asked for: {err}"
        ));
    }

    let selected =
        nd_capture::select_backend_for(source_type, sink.max_source_size(), screen, requester);
    let backend = tokio::select! {
        backend = selected => backend,
        _ = cancel.changed() => return Outcome::ok(),
    };
    let result = async {
        let source = tokio::select! {
            result = backend.start(source_type) => match result {
                Ok(source) => source,
                // The person closed the desktop's dialog.
                Err(NdError::Cancelled) => return Ok(()),
                Err(err) => return Err(err.to_string()),
            },
            _ = cancel.changed() => return Ok(()),
        };
        stream_until_cancelled(&sink, source, &mut cancel).await
    }
    .await;
    if let Err(err) = backend.stop().await {
        tracing::warn!(%err, "the capture session did not close");
    }
    match result {
        Ok(()) => Outcome::ok(),
        Err(error) => Outcome::failed(error),
    }
}

/// `Ok(true)` to go ahead, `Ok(false)` if it was cancelled meanwhile.
async fn ndi_ready(cancel: &mut watch::Receiver<bool>) -> Result<bool, Outcome> {
    let check = tokio::select! {
        result = tokio::task::spawn_blocking(nd_ndi::runtime_check) => result.ok(),
        _ = cancel.changed() => return Ok(false),
    };
    if *cancel.borrow() {
        return Ok(false);
    }
    match check {
        Some(nd_ndi::RuntimeCheck::Ready { .. }) => Ok(true),
        // Installing it again would change nothing, so this is a plain failure
        // rather than the offer to install.
        Some(nd_ndi::RuntimeCheck::CpuUnsupported { .. }) => Err(Outcome::failed(
            crate::wire::Refusal::NdiCpuUnsupported.into(),
        )),
        Some(nd_ndi::RuntimeCheck::Missing) | None => Err(Outcome {
            error: None,
            ndi_runtime_unavailable: true,
        }),
    }
}

async fn stream_until_cancelled(
    sink: &Arc<dyn Sink>,
    source: nd_core::capture::CaptureSource,
    cancel: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    if *cancel.borrow() {
        return Ok(());
    }
    let playing = sink.start_stream(source);
    tokio::pin!(playing);
    tokio::select! {
        biased;
        result = &mut playing => return result.map_err(|e| e.to_string()),
        _ = cancel.changed() => {}
    }
    // Reported: the receiver still holds the old session, so it refuses the
    // next one.
    if let Err(err) = sink.stop_stream().await {
        tracing::warn!(%err, "the receiver did not confirm the session ended");
    }
    playing.await.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use nd_core::capture::CaptureSource;
    use nd_core::settings::Settings;
    use nd_core::sink::{SinkInfo, SinkState};
    use nd_core::test_support::ran_alone;

    use super::*;

    /// A receiver whose session ends only once it is told to stop.
    #[derive(Default)]
    struct Receiver {
        started: AtomicBool,
        stop: tokio::sync::Notify,
        ended: AtomicBool,
    }

    #[async_trait::async_trait]
    impl Sink for Receiver {
        fn info(&self) -> SinkInfo {
            SinkInfo {
                id: "tv".into(),
                display_name: "TV".into(),
                kind: SinkKind::Dummy,
                address: None,
            }
        }

        fn state(&self) -> SinkState {
            SinkState::Disconnected
        }

        async fn start_stream(&self, _: CaptureSource) -> nd_core::Result<()> {
            self.started.store(true, Ordering::SeqCst);
            self.stop.notified().await;
            self.ended.store(true, Ordering::SeqCst);
            Ok(())
        }

        async fn stop_stream(&self) -> nd_core::Result<()> {
            self.stop.notify_one();
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_cast_stops_the_receiver() {
        let receiver = Arc::new(Receiver::default());
        let sink: Arc<dyn Sink> = receiver.clone();
        let source = CaptureSource {
            pipewire_fd: None,
            node_id: 0,
            pipewire_serial: None,
            source_type: SourceType::Monitor,
            size: None,
            media: None,
            min_buffers: None,
        };
        let (cancel, mut cancelled) = watch::channel(false);
        let person = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(receiver.started.load(Ordering::SeqCst));
            cancel.send_replace(true);
        };
        let casting = stream_until_cancelled(&sink, source, &mut cancelled);
        let both = async { tokio::join!(casting, person) };
        let (ended, ()) = tokio::time::timeout(Duration::from_secs(60), both)
            .await
            .expect("the receiver must be told to stop");
        assert_eq!(ended, Ok(()));
        assert!(receiver.ended.load(Ordering::SeqCst));
    }

    /// The computer's whole sound, a private call included, is not what the
    /// person chose to send. No bus either, so nothing asks for a screen.
    #[tokio::test]
    async fn no_virtual_sound_card_no_cast() {
        let bare = [
            ("PATH", "/nonexistent"),
            ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent"),
        ];
        if ran_alone("cast::tests::no_virtual_sound_card_no_cast", &bare) {
            return;
        }
        nd_core::settings::set_in_memory(&Settings {
            system_audio: true,
            virtual_audio: true,
            ..Default::default()
        });
        let receiver = Arc::new(Receiver::default());
        let (_cancel, cancelled) = watch::channel(false);
        let requester = Requester::Other;
        let outcome = run(
            receiver.clone(),
            SourceType::Monitor,
            None,
            requester,
            cancelled,
        )
        .await;
        let error = outcome.error.expect("the cast must fail");
        assert!(error.starts_with("the virtual sound card"), "{error}");
        assert!(!receiver.started.load(Ordering::SeqCst));
    }
}
