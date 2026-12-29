use super::*;
use crate::media::{MediaKind, MediaSource};
use crate::pipeline::{self, AudioSource, H264Encoder, PipelineGuard, StreamConfig, VideoSource};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};

const LATE_START: PlaybackStart = PlaybackStart {
    seconds: 7.0,
    paused: false,
    volume: 1.0,
    muted: false,
    height: 0,
};

/// Waits up to four seconds for both counters to advance by `frames`,
/// failing on a pipeline error or a stall.
fn wait_for_both_tracks(
    counts: &[Arc<AtomicUsize>],
    frames: usize,
    pipelines: &[&gst::Pipeline],
    context: impl Fn() -> String,
) {
    let now = || {
        counts
            .iter()
            .map(|count| count.load(Ordering::Relaxed))
            .collect::<Vec<_>>()
    };
    let before = now();
    let deadline = Instant::now() + Duration::from_secs(4);
    while now()
        .iter()
        .zip(&before)
        .any(|(count, before)| *count < before + frames)
    {
        assert!(
            Instant::now() < deadline,
            "tracks stalled: before={before:?}, after={:?}, {}",
            now(),
            context()
        );
        for pipeline in pipelines {
            let error = pipeline
                .bus()
                .unwrap()
                .pop_filtered(&[gst::MessageType::Error]);
            assert!(error.is_none(), "{error:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Counts the buffers reaching the `video` and `audio` fakesinks.
fn count_handoffs(pipeline: &gst::Pipeline) -> Vec<Arc<AtomicUsize>> {
    ["video", "audio"]
        .iter()
        .map(|name| {
            let count = Arc::new(AtomicUsize::new(0));
            let observed = count.clone();
            pipeline
                .by_name(name)
                .unwrap()
                .connect("handoff", false, move |_| {
                    observed.fetch_add(1, Ordering::Relaxed);
                    None
                });
            count
        })
        .collect()
}

/// Freed while it runs, a pipeline takes the process with it.
#[test]
fn late_pause_leaves_the_film_stopped() {
    pipeline::init().unwrap();
    let film = gst::parse::launch(&format!(
        "videotestsrc is-live=true name={} ! fakesink",
        pipeline::FILE_DECODER_NAME
    ))
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    let control = FilePlaybackControl::default();
    control.attach(&film);
    film.set_state(gst::State::Playing).unwrap();
    film.state(gst::ClockTime::from_seconds(5)).0.unwrap();
    let (stops, stopping) = std::sync::mpsc::channel();
    film.bus().unwrap().set_sync_handler(move |_, message| {
        // The pipeline holds its state lock here, so the pause waits for it.
        if let gst::MessageView::StateChanged(change) = message.view()
            && change.old() == gst::State::Playing
            && stops.send(()).is_ok()
        {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        gst::BusSyncReply::Drop
    });
    let paused = std::thread::scope(|scope| {
        scope.spawn(|| pipeline::stop(&film));
        stopping.recv().unwrap();
        control.command(&MediaCommand::SetPaused(true))
    });
    let (_, state, _) = film.state(gst::ClockTime::ZERO);
    // Before the check: a pipeline freed running ends the test run.
    let _ = film.set_state(gst::State::Null);
    assert_eq!(state, gst::State::Null);
    assert!(paused.is_err());
}

/// Stop pressed before the film is prepared, its address silent.
#[tokio::test(flavor = "multi_thread")]
async fn early_stop_ends_the_preparation() {
    pipeline::init().unwrap();
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let film = VideoSource::Media {
        source: MediaSource::Url(format!("http://{}/film", silent.local_addr().unwrap())),
        kind: MediaKind::Video,
        title: "film".into(),
        subtitle: None,
    };
    let description = format!("{} ! fakesink", film.description());
    let guard = PipelineGuard::new(pipeline::build_pipeline(&description, 0).unwrap().0);
    let (stop, mut cancelled) = tokio::sync::watch::channel(false);
    stop.send(true).unwrap();
    let control = FilePlaybackControl::default();
    let preparing = control.attach_and_prepare(guard.pipeline(), Some(LATE_START), &mut cancelled);
    let ended = tokio::time::timeout(Duration::from_secs(5), preparing).await;
    assert!(matches!(ended, Ok(Ok(false))), "{ended:?}");
}

/// Mirroring falls back to HTTP, and Miracast tries the next encoder.
#[tokio::test]
async fn early_pause_follows_the_file() {
    pipeline::init().unwrap();
    let film = || {
        let film = gst::parse::launch(&format!(
            "videotestsrc is-live=true name={} ! fakesink",
            pipeline::FILE_DECODER_NAME
        ));
        let film = film.unwrap().downcast::<gst::Pipeline>().unwrap();
        film.set_state(gst::State::Playing).unwrap();
        film.state(gst::ClockTime::from_seconds(5)).0.unwrap();
        PipelineGuard::new(film)
    };
    let (first, second) = (film(), film());
    let control = FilePlaybackControl::default();
    control.attach_held(first.pipeline());
    control.command(&MediaCommand::SetPaused(true)).unwrap();
    control.attach_held(second.pipeline());
    assert_eq!(second.pipeline().current_state(), gst::State::Playing);
    control.release_hold().await.unwrap();
    settled(second.pipeline());
    assert_eq!(second.pipeline().current_state(), gst::State::Paused);
}

/// The resume comes before the pause that waited for the receiver is applied.
#[test]
fn resume_outlasts_the_held_pause() {
    pipeline::init().unwrap();
    let film = gst::parse::launch(&format!(
        "videotestsrc is-live=true name={} ! fakesink",
        pipeline::FILE_DECODER_NAME
    ));
    let guard = PipelineGuard::new(film.unwrap().downcast::<gst::Pipeline>().unwrap());
    let film = guard.pipeline();
    film.set_state(gst::State::Playing).unwrap();
    film.state(gst::ClockTime::from_seconds(5)).0.unwrap();
    let control = FilePlaybackControl::default();
    control.attach_held(film);
    control.command(&MediaCommand::SetPaused(true)).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let (free, busy) = std::sync::mpsc::channel::<()>();
        let worker = tokio::task::spawn_blocking(move || busy.recv());
        let released = control.release_hold();
        tokio::pin!(released);
        assert!(futures::poll!(&mut released).is_pending());
        control.command(&MediaCommand::SetPaused(false)).unwrap();
        free.send(()).unwrap();
        worker.await.unwrap().unwrap();
        released.await.unwrap();
    });
    settled(film);
    assert_eq!(film.current_state(), gst::State::Playing);
}

#[test]
fn sent_photo_has_begun() {
    let (path, _) = film("photo", 1);
    let photo = VideoSource::Media {
        source: MediaSource::File(path.clone()),
        kind: MediaKind::Photo,
        title: "photo".into(),
        subtitle: None,
    };
    let description = format!("{} ! fakesink", photo.description());
    let guard = PipelineGuard::new(pipeline::build_pipeline(&description, 0).unwrap().0);
    let control = FilePlaybackControl::default();
    control.attach(guard.pipeline());
    guard.pipeline().set_state(gst::State::Paused).unwrap();
    settled(guard.pipeline());
    assert!(control.began());
    std::fs::remove_file(path).unwrap();
}

#[test]
fn unseekable_stream_ignores_the_start() {
    pipeline::init().unwrap();
    let pipeline = gst::parse::launch(&format!(
        "fakesrc name={} ! fakesink",
        pipeline::FILE_DECODER_NAME
    ))
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    let _guard = PipelineGuard::new(pipeline.clone());
    let control = FilePlaybackControl::default();
    control.attach(&pipeline);
    assert!(
        control.command(&MediaCommand::TogglePause).is_err(),
        "nothing plays yet"
    );
    control.prepare(LATE_START).unwrap();
    settled(&pipeline);
    assert!(control.state().can_pause);
    assert!(control.command(&MediaCommand::SeekTo(1.0)).is_err());
    assert!(control.command(&MediaCommand::SeekRelative(1.0)).is_err());
}

/// The WFD sender for `source`, with its RTP packets pushed into the
/// receiver's `wire` appsrc instead of a UDP socket.
fn wfd_sender_into(
    receiver: &gst::Pipeline,
    source: &VideoSource,
    cfg: &StreamConfig,
) -> gst::Pipeline {
    use crate::pipeline::WfdTransport;
    let transport = WfdTransport::new("127.0.0.1".parse().unwrap(), 19000);
    let description = pipeline::wfd_pipeline_description(cfg, source, &transport)
        .replace(
            &format!(
                "udpsink name=rtpsink host=127.0.0.1 port=19000 bind-port={} sync=true async=false",
                transport.local_rtp_port
            ),
            "fakesink name=wire-out sync=true async=false signal-handoffs=true",
        )
        .replace(
            &format!(
                "udpsink host=127.0.0.1 port=19001 bind-port={} sync=false async=false",
                transport.local_rtp_port + 1
            ),
            "fakesink sync=false async=false",
        );
    assert!(!description.contains("udpsink"));
    let (sender, _) = pipeline::build_pipeline(&description, cfg.latency_ms()).unwrap();
    let appsrc = receiver.by_name("wire").unwrap();
    // Only packet bytes cross the bridge, as with UDP; no seek/flush events.
    sender
        .by_name("wire-out")
        .unwrap()
        .connect("handoff", false, move |values| {
            let mut packet = values[1].get::<gst::Buffer>().unwrap().copy();
            let packet_data = packet.make_mut();
            packet_data.set_pts(None);
            packet_data.set_dts(None);
            packet_data.set_duration(None);
            packet_data.unset_flags(gst::BufferFlags::DISCONT | gst::BufferFlags::RESYNC);
            let _ = appsrc.emit_by_name::<gst::FlowReturn>("push-buffer", &[&packet]);
            None
        });
    sender
}

/// A receiver for the WFD RTP stream, fed through the `wire` appsrc and
/// decoding into the `video` and `audio` fakesinks.
///
/// The sinks do not preroll: the jitter buffer releases nothing before
/// PLAYING, so a preroll that its first packets cannot complete would
/// hold the pipeline in PAUSED.
fn ts_receiver() -> gst::Pipeline {
    let receiver = gst::parse::launch(
        "appsrc name=wire is-live=true do-timestamp=true format=time \
         caps=\"application/x-rtp,media=video,clock-rate=90000,encoding-name=MP2T,payload=33\" \
         ! rtpjitterbuffer latency=30 ! rtpmp2tdepay ! tsdemux name=demux \
         queue name=video-input ! h264parse ! avdec_h264 max-threads=2 \
         ! fakesink name=video sync=false async=false signal-handoffs=true \
         queue name=audio-input ! aacparse ! avdec_aac \
         ! fakesink name=audio sync=false async=false signal-handoffs=true",
    )
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    let weak_receiver = receiver.downgrade();
    receiver
        .by_name("demux")
        .unwrap()
        .connect_pad_added(move |_, pad| {
            let Some(receiver) = weak_receiver.upgrade() else {
                return;
            };
            let name = if pad.name().starts_with("video") {
                "video-input"
            } else if pad.name().starts_with("audio") {
                "audio-input"
            } else {
                return;
            };
            let sink = receiver.by_name(name).unwrap().static_pad("sink").unwrap();
            // MPEG-TS updates its program map when the audio track joins.
            if let Some(previous) = sink.peer() {
                previous.unlink(&sink).unwrap();
            }
            pad.link(&sink).unwrap();
        });
    receiver
}

#[test]
fn volume_and_mute_change_samples() {
    pipeline::init().unwrap();
    let description = format!(
        "audiotestsrc is-live=true samplesperbuffer=480 ! audio/x-raw,rate=48000 ! identity name=filedec {} ! audio/x-raw,format=F32LE ! appsink name=measure sync=false max-buffers=1 drop=true",
        AudioSource::MediaFile { track: Some(0) }.description()
    );
    let pipeline = gst::parse::launch(&description)
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
    let _guard = PipelineGuard::new(pipeline.clone());
    let control = FilePlaybackControl::default();
    control.attach(&pipeline);
    pipeline.set_state(gst::State::Playing).unwrap();
    pipeline.state(gst::ClockTime::from_seconds(2)).0.unwrap();
    let sink = pipeline.by_name("measure").unwrap();
    let rms = || {
        let mut result = 0.0;
        // Discard frames already in flight when the command was applied.
        for _ in 0..8 {
            let sample = sink
                .emit_by_name::<Option<gst::Sample>>(
                    "try-pull-sample",
                    &[&gst::ClockTime::from_seconds(1)],
                )
                .expect("audio frame");
            let buffer = sample.buffer().unwrap().map_readable().unwrap();
            let samples: Vec<f64> = buffer
                .as_slice()
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f64::from(f32::from_le_bytes(*b)))
                .collect();
            result = (samples.iter().map(|v| v * v).sum::<f64>() / samples.len() as f64).sqrt();
        }
        result
    };
    // The mixer sends silence until the first sound arrives.
    assert!((0..50).any(|_| rms() > 0.1));
    let full = rms();
    control.command(&MediaCommand::SetVolume(0.25)).unwrap();
    assert!((rms() / full - 0.25).abs() < 0.02);
    assert!(control.command(&MediaCommand::SetVolume(f64::NAN)).is_err());
    control.command(&MediaCommand::SetMute(true)).unwrap();
    assert_eq!(rms(), 0.0);
    control.command(&MediaCommand::SetMute(false)).unwrap();
    assert!((rms() / full - 0.25).abs() < 0.02);
    assert_eq!(control.state().volume, Some(0.25));
    assert_eq!(control.state().muted, Some(false));
}

#[test]
fn seeking_clamps_and_rejects_invalid_positions() {
    assert_eq!(seek_target(3.0, -10.0, Some(60.0)), Some(0.0));
    assert_eq!(seek_target(57.0, 10.0, Some(60.0)), Some(60.0));
    assert_eq!(seek_target(57.0, 10.0, None), Some(67.0));
    assert_eq!(seek_target(f64::NAN, 10.0, None), None);
    assert_eq!(seek_target(0.0, f64::INFINITY, None), None);
}

/// A WebM film with a tone of `frames` pictures at 30 a second, a key
/// frame each second.
fn film(name: &str, frames: u32) -> (PathBuf, VideoSource) {
    pipeline::init().expect("GStreamer starts");
    let path = std::env::temp_dir().join(format!("bns-{name}-{}.mkv", std::process::id()));
    pipeline::write_test_media(&format!(
        "matroskamux name=mux ! filesink location=\"{}\" videotestsrc num-buffers={frames} ! video/x-raw,width=160,height=90,framerate=30/1 ! vp8enc deadline=1 keyframe-max-dist=30 ! mux. audiotestsrc num-buffers={} ! audio/x-raw,rate=48000 ! vorbisenc ! mux.",
        path.display(),
        // 48000 samples a second, 1024 a buffer.
        frames * 1600 / 1024
    ));
    let source = video_of(&path);
    (path, source)
}

fn video_of(path: &Path) -> VideoSource {
    VideoSource::Media {
        source: MediaSource::File(path.to_path_buf()),
        kind: MediaKind::Video,
        title: "test".into(),
        subtitle: None,
    }
}

/// Plays `source` into the counted `video` and `audio` fakesinks, once it
/// can be sought.
fn play_locally(source: &VideoSource) -> (PipelineGuard, FilePlaybackControl) {
    let description = format!(
        "{} ! fakesink name=video sync=true signal-handoffs=true {} ! fakesink name=audio sync=true signal-handoffs=true",
        source.description(),
        AudioSource::MediaFile { track: Some(0) }.description()
    );
    let (pipeline, _) = pipeline::build_pipeline(&description, 0).expect("it builds");
    let guard = PipelineGuard::new(pipeline.clone());
    pipeline.set_state(gst::State::Playing).expect("it plays");
    settled(&pipeline);
    let control = FilePlaybackControl::default();
    control.attach(&pipeline);
    // A loaded machine prerolls late: the file can be sought only then.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !control.state().can_seek || control.state().paused {
        assert!(Instant::now() < deadline, "{:?}", control.state());
        std::thread::sleep(Duration::from_millis(50));
    }
    (guard, control)
}

/// Waits for a state change under way to end.
fn settled(pipeline: &gst::Pipeline) {
    pipeline
        .state(gst::ClockTime::from_seconds(3))
        .0
        .expect("the state change ends");
}

#[test]
fn mirrored_transport_survives_pause_and_seek() {
    // The sender's latency follows the global profile.
    let _lock = crate::settings::tests::exclusive();
    let (path, source) = film("transport-playback", 600);
    let receiver = ts_receiver();
    let _receiver_guard = PipelineGuard::new(receiver.clone());
    let counts = count_handoffs(&receiver);
    receiver.set_state(gst::State::Playing).unwrap();
    let cfg = StreamConfig {
        width: 320,
        height: 240,
        fps: 30,
        encoder: H264Encoder::X264,
        audio: AudioSource::MediaFile { track: Some(0) },
        ..Default::default()
    };
    let sender = wfd_sender_into(&receiver, &source, &cfg);
    let guard = PipelineGuard::new(sender.clone());
    sender.set_state(gst::State::Playing).unwrap();
    settled(&sender);
    let control = FilePlaybackControl::default();
    control.attach(&sender);
    let flowing = || {
        wait_for_both_tracks(&counts, 4, &[&sender, &receiver], || {
            format!("playback={:?}", control.state())
        })
    };
    flowing();
    control.command(&MediaCommand::TogglePause).unwrap();
    settled(&sender);
    assert!(control.state().paused);
    control.command(&MediaCommand::SeekRelative(5.0)).unwrap();
    settled(&sender);
    control.command(&MediaCommand::TogglePause).unwrap();
    flowing();
    control.command(&MediaCommand::SeekRelative(-10.0)).unwrap();
    flowing();
    drop(guard);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn local_file_survives_pause_and_seek() {
    let (path, source) = film("playback", 360);
    let (guard, control) = play_locally(&source);
    let pipeline = guard.pipeline();
    let counts = count_handoffs(pipeline);
    wait_for_both_tracks(&counts, 1, &[pipeline], || "at the start".into());
    assert!(control.began());
    control.command(&MediaCommand::TogglePause).unwrap();
    settled(pipeline);
    assert!(control.state().paused);
    let before = control.state().seconds;
    control.command(&MediaCommand::SetPaused(true)).unwrap();
    settled(pipeline);
    assert!(control.state().paused, "explicit pause is idempotent");
    std::thread::sleep(Duration::from_millis(200));
    assert!((control.state().seconds - before).abs() < 0.1);
    for seek in [MediaCommand::SeekRelative(4.0), MediaCommand::SeekTo(4.0)] {
        control.command(&seek).unwrap();
        settled(pipeline);
        assert!(control.state().paused, "{seek:?} must preserve pause");
    }
    control.command(&MediaCommand::TogglePause).unwrap();
    settled(pipeline);
    wait_for_both_tracks(&counts, 1, &[pipeline], || {
        format!("playback={:?}", control.state())
    });
    assert!(control.state().seconds >= 3.0, "{:?}", control.state());
    control.command(&MediaCommand::SeekRelative(-10.0)).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        control.state().seconds < 3.0,
        "backward seek must reach start: {:?}",
        control.state()
    );
    drop(guard);
    assert!(!control.state().can_pause);
    std::fs::remove_file(path).unwrap();
}

/// A second flush reaching a pipeline on its way back to PLAYING leaves a
/// sink paused for good.
#[test]
fn playing_file_pauses_to_seek() {
    let (path, source) = film("seek-pause", 360);
    let (guard, control) = play_locally(&source);
    let pipeline = guard.pipeline();
    let sought_in = Arc::new(Mutex::new(Vec::new()));
    let seen = sought_in.clone();
    let watched = pipeline.downgrade();
    pipeline
        .by_name(pipeline::FILE_MIXER_NAME)
        .and_then(|mixer| mixer.static_pad("src"))
        .unwrap()
        .add_probe(gst::PadProbeType::EVENT_UPSTREAM, move |_, info| {
            if let Some(event) = info.event()
                && event.type_() == gst::EventType::Seek
                && let Some(pipeline) = watched.upgrade()
            {
                let (_, current, pending) = pipeline.state(gst::ClockTime::ZERO);
                let target = if pending == gst::State::VoidPending {
                    current
                } else {
                    pending
                };
                seen.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(target);
            }
            gst::PadProbeReturn::Ok
        });
    control.command(&MediaCommand::SeekTo(4.0)).unwrap();
    settled(pipeline);
    assert_eq!(pipeline.current_state(), gst::State::Playing);
    let sought_in = sought_in.lock().unwrap();
    assert_eq!(*sought_in, [gst::State::Paused]);
    drop(guard);
    std::fs::remove_file(path).unwrap();
}
