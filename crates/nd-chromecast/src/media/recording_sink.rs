//! A sink standing in for a receiver in the queue tests: it records what it
//! was asked to play and plays until told to stop, by the queue or by the
//! test.

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use tokio::sync::watch;

use nd_core::capture::CaptureSource;
use nd_core::media::{MediaSource, PlaybackStart};
use nd_core::sink::Sink;
use nd_core::{NdError, Result};

pub(super) struct RecordingSink {
    pub(super) started: Mutex<Vec<PathBuf>>,
    pub(super) initial: Mutex<Vec<Option<PlaybackStart>>>,
    cancel: watch::Sender<bool>,
    pub(super) ready: tokio::sync::Notify,
    /// The viewer stops the item on the receiver.
    pub(super) stop_on_receiver: tokio::sync::Notify,
    /// The item reaches its end.
    pub(super) play_out: tokio::sync::Notify,
    /// How the next item fails, and how long it plays before that.
    pub(super) failure: Mutex<Option<(NdError, Duration)>>,
}

#[async_trait::async_trait]
impl Sink for RecordingSink {
    fn info(&self) -> nd_core::sink::SinkInfo {
        nd_core::sink::SinkInfo {
            id: "test".into(),
            display_name: "test".into(),
            kind: nd_core::sink::SinkKind::WfdP2p,
            address: None,
        }
    }
    fn state(&self) -> nd_core::sink::SinkState {
        nd_core::sink::SinkState::Streaming
    }
    async fn start_stream(&self, source: CaptureSource) -> Result<()> {
        self.cancel.send_replace(false);
        let mut cancelled = self.cancel.subscribe();
        let media = source.media.unwrap();
        self.initial.lock().unwrap().push(media.start);
        let MediaSource::File(path) = media.source else {
            panic!("expected a local test file");
        };
        self.started.lock().unwrap().push(path);
        self.ready.notify_one();
        let failure = self.failure.lock().unwrap().take();
        if let Some((error, played_for)) = failure {
            if !played_for.is_zero() {
                let _playing = playing_film(&media.control.unwrap());
                tokio::time::sleep(played_for).await;
            }
            return Err(error);
        }
        tokio::select! {
            changed = cancelled.changed() => {
                changed.unwrap();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            () = self.stop_on_receiver.notified() => {}
            () = self.play_out.notified() => {
                let control = media.control.unwrap();
                tokio::task::spawn_blocking(move || run_to_end(&control)).await.unwrap();
            }
        }
        Ok(())
    }
    async fn stop_stream(&self) -> Result<()> {
        self.cancel.send_replace(true);
        Ok(())
    }
}

impl RecordingSink {
    pub(super) fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            started: Mutex::new(Vec::new()),
            initial: Mutex::new(Vec::new()),
            cancel: watch::channel(false).0,
            ready: tokio::sync::Notify::new(),
            stop_on_receiver: tokio::sync::Notify::new(),
            play_out: tokio::sync::Notify::new(),
            failure: Mutex::new(None),
        })
    }
}

/// A film playing under `control` until the guard is dropped.
pub(super) fn playing_film(
    control: &nd_core::media::FilePlaybackControl,
) -> nd_core::pipeline::PipelineGuard {
    use gstreamer::{self as gst, prelude::*};
    let film = gst::parse::launch(&format!(
        "videotestsrc name={} num-buffers=600 ! identity name=file-video-sync sync=true ! fakesink \
         audiotestsrc ! volume name={} ! fakesink sync=true",
        nd_core::pipeline::FILE_DECODER_NAME,
        nd_core::pipeline::FILE_VOLUME_NAME
    ))
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    let guard = nd_core::pipeline::PipelineGuard::new(film.clone());
    control.attach(&film);
    film.set_state(gst::State::Playing).unwrap();
    film.state(gst::ClockTime::from_seconds(5)).0.unwrap();
    guard
}

/// Runs a pipeline under `control` until its end of stream, as a protocol
/// does with a file.
fn run_to_end(control: &nd_core::media::FilePlaybackControl) {
    use gstreamer::{self as gst, prelude::*};
    let pipeline = gst::parse::launch("fakesrc num-buffers=1 ! fakesink")
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
    let guard = nd_core::pipeline::PipelineGuard::new(pipeline.clone());
    control.attach(&pipeline);
    pipeline.set_state(gst::State::Playing).unwrap();
    pipeline
        .bus()
        .unwrap()
        .timed_pop_filtered(gst::ClockTime::from_seconds(5), &[gst::MessageType::Eos])
        .unwrap();
    drop(guard);
}

/// Reads one HTTP request: its head and its body.
pub(super) async fn read_request(socket: &mut tokio::net::TcpStream) -> (String, String) {
    use tokio::io::AsyncReadExt;
    let mut data = Vec::new();
    let mut chunk = [0; 4096];
    let head_end = loop {
        let read = socket.read(&mut chunk).await.unwrap();
        assert!(read > 0, "request ended early");
        data.extend_from_slice(&chunk[..read]);
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break end + 4;
        }
    };
    let head = String::from_utf8_lossy(&data[..head_end]).to_string();
    let length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0);
    while data.len() < head_end + length {
        let read = socket.read(&mut chunk).await.unwrap();
        data.extend_from_slice(&chunk[..read]);
    }
    let body = String::from_utf8_lossy(&data[head_end..head_end + length]).to_string();
    (head, body)
}
