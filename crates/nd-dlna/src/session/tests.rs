use std::sync::{Arc, OnceLock};

use super::*;
use nd_core::capture::MediaPlayback;
use nd_core::media::{MediaCommand, PlaybackStart};
use nd_core::stream_server::MediaType;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use crate::fake_renderer::{answer, next_request, read_request};
use crate::upnp::{Endpoint, tag_text};

/// The fake renderer's `AVTransport`, announced in a later version than the
/// actions were defined in, as Philips televisions do.
fn av_transport(listener: &TcpListener) -> Service {
    Service::from_parts(
        &format!("http://{}/control", listener.local_addr().unwrap()),
        "urn:schemas-upnp-org:service:AVTransport:3",
        avtransport::SERVICE,
    )
    .unwrap()
}

async fn server_of(media: MediaType) -> StreamServer {
    nd_core::test_support::use_plain_settings();
    StreamServer::bind(std::net::Ipv4Addr::LOCALHOST.into(), media)
        .await
        .unwrap()
}

fn live_pattern() -> gst::Pipeline {
    pipeline::init().unwrap();
    gst::parse::launch(&format!(
        "videotestsrc is-live=true ! fakesink name={TS_HTTP_SINK_NAME}"
    ))
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap()
}

/// The stream a screen is sent as, of a pattern in its place.
fn screen_pattern(
    cfg: &StreamConfig,
    size: (u32, u32),
) -> (PipelineGuard, pipeline::PipelineEvents) {
    let desc = pipeline::ts_http_pipeline_description(
        cfg,
        &pipeline::VideoSource::Test,
        pipeline::VideoTarget::Exact(size),
        Some(cfg.scaled_bitrate_kbps().saturating_mul(1_000)),
    );
    let (built, events) = pipeline::build_pipeline(&desc, cfg.latency_ms()).unwrap();
    (PipelineGuard::new(built), events)
}

/// A film and a fake renderer to play it on.
struct Screening {
    listener: TcpListener,
    control: Service,
    film: std::path::PathBuf,
}

impl Screening {
    async fn of(name: &str, seconds: u32) -> Self {
        let film = std::env::temp_dir().join(format!("bns-dlna-{name}-{}.mkv", std::process::id()));
        nd_core::test_support::film(&film, seconds, seconds);
        nd_core::test_support::use_plain_settings();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        Self {
            control: av_transport(&listener),
            listener,
            film,
        }
    }

    /// Transmits the film until the session ends, beside `renderer`, and
    /// returns how it ended and what that one saw.
    async fn transmit<T>(
        &self,
        watched: Option<(FilePlaybackControl, PlaybackStart)>,
        status: &SinkStatus,
        cancelled: tokio::sync::watch::Receiver<bool>,
        renderer: impl Future<Output = T>,
    ) -> (Result<()>, T) {
        let (control, start) = watched.unzip();
        let media = MediaPlayback {
            control,
            start,
            source: nd_core::media::MediaSource::File(self.film.clone()),
            kind: nd_core::media::MediaKind::Video,
            title: "DLNA test".into(),
            tracks: nd_core::media::TrackChoice::default(),
        };
        // The 16:9 frame `tv_frame` gives this 4:3 film at its own size.
        let source = CaptureSource::media_file(media, (426, 240));
        let receiver = self.control.endpoint.addr.ip();
        let session = Box::pin(stream(receiver, &self.control, &source, status, cancelled));
        tokio::time::timeout(Duration::from_secs(40), async {
            tokio::join!(session, renderer)
        })
        .await
        .expect("the session must end")
    }

    /// [`Self::transmit`] for a session that ends without an error.
    async fn show<T>(
        &self,
        watched: Option<(FilePlaybackControl, PlaybackStart)>,
        status: &SinkStatus,
        cancelled: tokio::sync::watch::Receiver<bool>,
        renderer: impl Future<Output = T>,
    ) -> T {
        let (outcome, seen) = self.transmit(watched, status, cancelled, renderer).await;
        outcome.unwrap();
        seen
    }

    /// Transmits a film `playback` controls for as long as `renderer` runs.
    async fn show_during(
        &self,
        playback: &FilePlaybackControl,
        renderer: impl Future<Output = ()>,
    ) {
        let (_cancel, cancelled) = tokio::sync::watch::channel(false);
        let watched = Some((playback.clone(), playing_from(0.0)));
        let status = SinkStatus::new();
        let session = self.transmit(watched, &status, cancelled, std::future::pending::<()>());
        tokio::select! {
            _ = session => unreachable!("its renderer never finishes"),
            () = renderer => {}
        }
    }

    /// [`Self::show`] for a film nobody controls from here.
    async fn show_alone<T>(&self, renderer: impl Future<Output = T>) -> T {
        let (_cancel, cancelled) = tokio::sync::watch::channel(false);
        self.show(None, &SinkStatus::new(), cancelled, renderer)
            .await
    }
}

impl Drop for Screening {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.film);
    }
}

fn playing_from(seconds: f64) -> PlaybackStart {
    PlaybackStart {
        seconds,
        paused: false,
        volume: 1.0,
        muted: false,
        height: 0,
    }
}

/// Opens the stream a `SetAVTransportURI` hands over and returns it past the
/// response headers.
async fn fetch(set_uri: &str) -> BufReader<TcpStream> {
    let endpoint = Endpoint::parse(&tag_text(set_uri, "CurrentURI").unwrap()).unwrap();
    let mut client = TcpStream::connect(endpoint.addr).await.unwrap();
    client
        .write_all(
            format!(
                "GET {} HTTP/1.1\r\nHost: {}\r\n\r\n",
                endpoint.path, endpoint.authority
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut client = BufReader::new(client);
    loop {
        let mut line = String::new();
        assert!(client.read_line(&mut line).await.unwrap() > 0);
        if line == "\r\n" {
            break client;
        }
    }
}

/// Reads the stream to its end, as a television showing it does, and notes
/// when that came.
fn watch(mut client: BufReader<TcpStream>) -> Arc<OnceLock<Instant>> {
    let ended = Arc::new(OnceLock::new());
    let end = ended.clone();
    tokio::spawn(async move {
        let mut buffer = vec![0; 65536];
        while matches!(client.read(&mut buffer).await, Ok(n) if n > 0) {}
        end.set(Instant::now()).unwrap();
    });
    ended
}

async fn read_ts_packet(client: &mut BufReader<TcpStream>) {
    let mut packet = [0; 188];
    client.read_exact(&mut packet).await.unwrap();
    assert_eq!(packet[0], 0x47, "receiver must get MPEG-TS");
}

/// The AVTransport action a request names in its `SOAPAction`.
fn action(headers: &str) -> &str {
    let (_, action) = headers.split_once('#').unwrap();
    action.split_once('"').unwrap().0
}

fn transport_state(state: &str) -> String {
    format!(
        "<s:Envelope><s:Body><u:GetTransportInfoResponse>\
         <CurrentTransportState>{state}</CurrentTransportState>\
         </u:GetTransportInfoResponse></s:Body></s:Envelope>"
    )
}

#[tokio::test]
async fn abandoned_start_is_handed_over_again() {
    // Into the second hand-over, before it is stopped from the remote.
    const WATCHED: Duration = Duration::from_secs(4);
    let screening = Screening::of("restart", 40).await;
    let renderer = async {
        let mut handed_over = 0;
        let mut watching = None;
        loop {
            let (mut socket, headers, body) = next_request(&screening.listener).await;
            let stopped = watching.is_some_and(|since: Instant| since.elapsed() >= WATCHED);
            let mut reply = String::new();
            match action(&headers) {
                "SetAVTransportURI" => {
                    handed_over += 1;
                    let mut client = fetch(&body).await;
                    read_ts_packet(&mut client).await;
                    // The first time it is dropped at once: the start failed.
                    if handed_over == 2 {
                        watch(client);
                        watching = Some(Instant::now());
                    }
                }
                // Still "playing" the stream it gave up on, as the Panasonic
                // reports for half a minute.
                "GetTransportInfo" => {
                    reply = transport_state(if stopped { "STOPPED" } else { "PLAYING" });
                }
                _ => {}
            }
            answer(&mut socket, "200 OK", &reply).await;
            if stopped && action(&headers) == "Stop" {
                break handed_over;
            }
        }
    };
    assert_eq!(
        screening.show_alone(renderer).await,
        2,
        "handed over once more after the failed start, and not after the real stop"
    );
}

#[tokio::test]
async fn repeated_abandoned_starts_end_the_session() {
    let screening = Screening::of("abandoned", 25).await;
    let (_cancel, cancelled) = tokio::sync::watch::channel(false);
    let renderer = async {
        let mut hand_overs = Vec::new();
        loop {
            let (mut socket, headers, body) = next_request(&screening.listener).await;
            let action = action(&headers);
            if action == "SetAVTransportURI" {
                hand_overs.push(Instant::now());
                drop(fetch(&body).await);
            }
            answer(&mut socket, "200 OK", &transport_state("STOPPED")).await;
            // Each hand-over starts with a Stop; one more ends the session.
            let given_up = hand_overs
                .last()
                .is_some_and(|last| last.elapsed() >= START_GRACE);
            if action == "Stop" && given_up && hand_overs.len() == 3 {
                break hand_overs[0].elapsed();
            }
        }
    };
    let status = SinkStatus::new();
    let (outcome, lasted) = screening.transmit(None, &status, cancelled, renderer).await;
    assert!(matches!(outcome, Err(NdError::Protocol(_))), "{outcome:?}");
    assert!(lasted < Duration::from_secs(25), "ended after {lasted:?}");
}

/// A set may close its connection to a film paused in its first seconds, and
/// take longer to resume it than a request is waited for.
#[tokio::test]
async fn paused_start_is_left_alone() {
    let screening = Screening::of("start-paused", 25).await;
    let set = &screening.listener;
    let playback = FilePlaybackControl::default();
    let judged = START_GRACE + ABANDONED_START;
    let renderer = async {
        let client = take_hand_over(set, "TRANSITIONING").await;
        playback.command(&MediaCommand::SetPaused(true)).unwrap();
        let (mut pause, headers, _) = next_command(set, "TRANSITIONING").await;
        assert_eq!(action(&headers), "Pause");
        drop(client);
        answer(&mut pause, "200 OK", "").await;
        only_polled(set, judged, "PAUSED_PLAYBACK").await;

        playback.command(&MediaCommand::SetPaused(false)).unwrap();
        let (_unanswered, headers, _) = next_command(set, "PAUSED_PLAYBACK").await;
        assert_eq!(action(&headers), "Play");
        // The request is given up after 8 s, and the grace starts over.
        only_polled(set, Duration::from_secs(10), "TRANSITIONING").await;
    };
    screening.show_during(&playback, renderer).await;
}

/// A film paused from the remote during its start is not handed over again,
/// and the pause takes none of its attempts.
#[tokio::test]
async fn remote_pause_during_start_is_kept() {
    let screening = Screening::of("remote-paused", 30).await;
    let set = &screening.listener;
    let (_cancel, cancelled) = tokio::sync::watch::channel(false);
    let renderer = async {
        drop(take_hand_over(set, "TRANSITIONING").await);
        only_polled(set, REMOTE_PAUSE, "PAUSED_PLAYBACK").await;
        // Not paused any more, it is one that gave up.
        for _ in 1..START_ATTEMPTS {
            drop(take_hand_over(set, "PLAYING").await);
        }
        let (mut stop, headers, _) = next_command(set, "PLAYING").await;
        assert_eq!(action(&headers), "Stop");
        answer(&mut stop, "200 OK", "").await;
    };
    let status = SinkStatus::new();
    let (outcome, ()) = screening.transmit(None, &status, cancelled, renderer).await;
    assert!(matches!(outcome, Err(NdError::Protocol(_))), "{outcome:?}");
}

/// A set that fetches the stream again while it is asked whether it gave up
/// keeps that connection.
#[tokio::test]
async fn returning_renderer_is_left_alone() {
    let screening = Screening::of("returning", 30).await;
    let set = &screening.listener;
    let playback = FilePlaybackControl::default();
    let renderer = async {
        let mut set_uri = String::new();
        for wanted in ["Stop", "SetAVTransportURI", "Play"] {
            let (mut socket, headers, body) = next_command(set, "TRANSITIONING").await;
            assert_eq!(action(&headers), wanted);
            if wanted == "SetAVTransportURI" {
                drop(fetch(&body).await);
                set_uri = body;
            }
            answer(&mut socket, "200 OK", "").await;
        }
        let handed_over = Instant::now();
        // With a poll held back, the next request asks about the start.
        let mut poll = loop {
            let (mut socket, headers, _) = next_request(set).await;
            assert_eq!(action(&headers), "GetTransportInfo");
            if handed_over.elapsed() >= ABANDONED_START {
                break socket;
            }
            answer(&mut socket, "200 OK", &transport_state("TRANSITIONING")).await;
        };
        let (mut judged, headers, _) = next_request(set).await;
        assert_eq!(action(&headers), "GetTransportInfo");
        assert!(handed_over.elapsed() >= START_GRACE);
        watch(fetch(&set_uri).await);
        answer(&mut poll, "200 OK", &transport_state("PLAYING")).await;
        answer(&mut judged, "200 OK", &transport_state("PLAYING")).await;
        only_polled(set, REMOTE_PAUSE, "PLAYING").await;
    };
    screening.show_during(&playback, renderer).await;
}

/// The set may be paused between the poll that saw it play and the next.
#[tokio::test]
async fn remote_pause_between_polls_is_kept() {
    let screening = Screening::of("between-polls", 15).await;
    let set = &screening.listener;
    let playback = FilePlaybackControl::default();
    let renderer = async {
        drop(take_hand_over(set, "TRANSITIONING").await);
        answer_until(set, "GetTransportInfo", "PLAYING").await;
        only_polled(set, REMOTE_PAUSE, "PAUSED_PLAYBACK").await;
        assert!(playback.state().paused);
    };
    screening.show_during(&playback, renderer).await;
}

/// Long enough for an abandoned start to be handed over again.
const REMOTE_PAUSE: Duration = Duration::from_secs(8);

/// Takes a whole hand-over, and returns the stream it was given.
async fn take_hand_over(listener: &TcpListener, state: &str) -> BufReader<TcpStream> {
    let mut client = None;
    for wanted in ["Stop", "SetAVTransportURI", "Play"] {
        let (mut socket, headers, body) = next_command(listener, state).await;
        assert_eq!(action(&headers), wanted);
        if wanted == "SetAVTransportURI" {
            client = Some(fetch(&body).await);
        }
        answer(&mut socket, "200 OK", "").await;
    }
    client.unwrap()
}

#[tokio::test]
async fn remote_pause_holds_the_file() {
    poll_a_file(&[
        (Some("PLAYING"), false),
        (Some("PAUSED_PLAYBACK"), false),
        (Some("PAUSED_PLAYBACK"), true),
        (Some("PLAYING"), true),
        (Some("STOPPED"), false),
        (Some("STOPPED"), false),
    ])
    .await;
}

/// One lost poll says nothing; a set that answers none was switched off.
#[tokio::test]
async fn unanswered_polls_end_the_session() {
    poll_a_file(&[
        (Some("PLAYING"), false),
        (None, false),
        (Some("PLAYING"), false),
        (None, false),
        (None, false),
    ])
    .await;
}

/// Plays a file on a set until exactly these `polls` have ended the session:
/// what the set answers each, if anything, and whether the previous answer must
/// have left the file paused.
async fn poll_a_file(polls: &[(Option<&str>, bool)]) {
    let file = live_pattern();
    let _guard = PipelineGuard::new(file.clone());
    file.set_state(gst::State::Playing).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let control = av_transport(&listener);
    let server = server_of(DLNA_FILE_MEDIA).await;
    let status = SinkStatus::new();
    let transmission = Transmission::new(&server, &file, &control, &status).unwrap();
    transmission.flags.commanding.store(false, Ordering::SeqCst);
    let renderer = async {
        for (poll, &(state, held)) in polls.iter().enumerate() {
            let (mut socket, ..) = next_request(&listener).await;
            assert_eq!(heading_for_pause(&file), held, "before answer {poll}");
            assert_eq!(transmission.flags.paused.load(Ordering::SeqCst), held);
            if let Some(state) = state {
                answer(&mut socket, "200 OK", &transport_state(state)).await;
            }
        }
    };
    let polling = transmission.until_renderer_stops(Duration::from_millis(50));
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(polling, renderer)
    })
    .await
    .expect("two idle answers after playing must end the session");
}

/// A screen's picture flows before the set is told of it, and cannot be held:
/// paused from its remote, the set ends the session.
#[tokio::test]
async fn screen_plays_first_and_ends_at_a_pause() {
    let server = server_of(DLNA_MEDIA).await;
    let cfg = StreamConfig {
        width: 320,
        height: 240,
        ..Default::default()
    };
    let (guard, mut events) = screen_pattern(&cfg, (320, 240));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let control = av_transport(&listener);
    let status = SinkStatus::new();
    let transmission = Transmission::new(&server, guard.pipeline(), &control, &status).unwrap();
    let (_cancel, mut cancelled) = tokio::sync::watch::channel(false);
    let renderer = async {
        answer_until(&listener, "Stop", "").await;
        let playing = guard.pipeline().current_state();
        assert_eq!(playing, gst::State::Playing, "before the hand-over");
        let (mut handing_over, _, body) = next_command(&listener, "").await;
        let mut client = fetch(&body).await;
        read_ts_packet(&mut client).await;
        watch(client);
        answer(&mut handing_over, "200 OK", "").await;
        answer_until(&listener, "Play", "").await;
        assert_eq!(status.state(), SinkState::Streaming);
        answer_until(&listener, "GetTransportInfo", "PLAYING").await;
        let judged = STATE_POLL_INTERVAL * (IDLE_POLLS_BEFORE_ENDING + 2);
        only_polled(&listener, judged, "PAUSED_PLAYBACK").await;
    };
    tokio::select! {
        outcome = Box::pin(transmission.run(&mut events, &mut cancelled, None, cfg)) => {
            outcome.unwrap();
        }
        () = renderer => panic!("a paused screen must end the session"),
    }
}

/// A set that takes every command and never asks for the stream.
#[tokio::test]
async fn unread_stream_ends_the_session() {
    let screening = Screening::of("unread-start", 1).await;
    let set = &screening.listener;
    let renderer = async {
        for wanted in ["Stop", "SetAVTransportURI", "Play"] {
            let (mut socket, headers, _) = next_command(set, "STOPPED").await;
            assert_eq!(action(&headers), wanted);
            answer(&mut socket, "200 OK", "").await;
        }
        // Lets the session read the answer before its time runs out.
        answer_until(set, "GetTransportInfo", "STOPPED").await;
        tokio::time::pause();
        tokio::time::advance(FIRST_CLIENT_TIMEOUT).await;
        tokio::time::resume();
        let (mut stop, headers, _) = next_command(set, "STOPPED").await;
        assert_eq!(action(&headers), "Stop");
        answer(&mut stop, "200 OK", "").await;
    };
    let status = SinkStatus::new();
    let (_cancel, cancelled) = tokio::sync::watch::channel(false);
    let (outcome, ()) = screening.transmit(None, &status, cancelled, renderer).await;
    assert!(
        matches!(&outcome, Err(NdError::Protocol(reason)) if reason.contains("never fetched")),
        "{outcome:?}"
    );
    assert_eq!(status.state(), SinkState::WaitStreaming);
}

/// A poll sent before the resume and the next one may say that the film is
/// still paused. Paused from its remote after that, the set holds the film.
#[tokio::test]
async fn lagging_resume_keeps_the_film_playing() {
    /// What the set answers the polls sent after the resume.
    const LAGGING: [&str; 4] = [
        "PAUSED_PLAYBACK",
        "TRANSITIONING",
        "TRANSITIONING",
        "PAUSED_PLAYBACK",
    ];
    let screening = Screening::of("lagging", 30).await;
    let set = &screening.listener;
    let playback = FilePlaybackControl::default();
    let renderer = async {
        // The film is paused once the set has said that it plays.
        answer_until(set, "GetTransportInfo", "PLAYING").await;
        playback.command(&MediaCommand::SetPaused(true)).unwrap();
        answer_until(set, "Pause", "").await;
        let (mut in_flight, headers, _) = next_request(set).await;
        assert_eq!(action(&headers), "GetTransportInfo");
        playback.command(&MediaCommand::SetPaused(false)).unwrap();
        answer_until(set, "Play", "").await;
        // Late enough for the session to have read the answer to `Play`.
        tokio::time::sleep(Duration::from_millis(500)).await;
        answer(
            &mut in_flight,
            "200 OK",
            &transport_state("PAUSED_PLAYBACK"),
        )
        .await;
        for (poll, state) in LAGGING.into_iter().enumerate() {
            let (mut socket, headers, _) = next_request(set).await;
            assert_eq!(action(&headers), "GetTransportInfo");
            assert!(!playback.state().paused, "before poll {poll}, {state}");
            answer(&mut socket, "200 OK", &transport_state(state)).await;
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            while !playback.state().paused {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("a pause from the remote must hold the film");
    };
    screening.show_during(&playback, renderer).await;
}

/// The app may pause the film again before a poll has seen the set take its
/// resume: the film was then last paused by the app, not from the remote.
#[tokio::test]
async fn late_playing_keeps_the_app_pause() {
    let screening = Screening::of("paused-again", 20).await;
    let set = &screening.listener;
    let playback = FilePlaybackControl::default();
    let renderer = async {
        answer_until(set, "GetTransportInfo", "PLAYING").await;
        answer_until(set, "GetTransportInfo", "PAUSED_PLAYBACK").await;
        for (paused, wanted) in [(false, "Play"), (true, "Pause")] {
            // The session has read the answer before.
            tokio::time::sleep(Duration::from_millis(500)).await;
            playback.command(&MediaCommand::SetPaused(paused)).unwrap();
            let (mut socket, headers, _) = next_command(set, "PLAYING").await;
            assert_eq!(action(&headers), wanted);
            answer(&mut socket, "200 OK", "").await;
        }
        answer_until(set, "GetTransportInfo", "PLAYING").await;
        let (_, headers, _) = next_request(set).await;
        assert_eq!(action(&headers), "GetTransportInfo");
        assert!(playback.state().paused);
    };
    screening.show_during(&playback, renderer).await;
}

/// A set may serve one connection at a time and read no command before the
/// poll it is answering is over.
#[tokio::test]
async fn poll_never_blocks_a_command() {
    let screening = Screening::of("one-at-a-time", 12).await;
    let set = &screening.listener;
    let playback = FilePlaybackControl::default();
    let renderer = async {
        answer_until(set, "GetTransportInfo", "PLAYING").await;
        let (mut poll, headers, _) = next_request(set).await;
        assert_eq!(action(&headers), "GetTransportInfo");
        playback.command(&MediaCommand::SetPaused(true)).unwrap();
        // The session sends the pause while the poll waits for its answer.
        tokio::time::sleep(PAUSE_POLL_INTERVAL * 2).await;
        answer(&mut poll, "200 OK", &transport_state("PLAYING")).await;
        let closed = tokio::time::timeout(Duration::from_secs(4), poll.read_u8()).await;
        assert!(closed.expect("the poll must end").is_err());
        let (mut pause, headers, _) = next_request(set).await;
        assert_eq!(action(&headers), "Pause");
        answer(&mut pause, "200 OK", "").await;
    };
    screening.show_during(&playback, renderer).await;
}

/// A set that gave up on the paused film says it is stopped until it has
/// loaded the film it is handed again.
#[tokio::test]
async fn session_survives_a_reloading_resume() {
    let screening = Screening::of("reloading", 25).await;
    let set = &screening.listener;
    let playback = FilePlaybackControl::default();
    let renderer = async {
        answer_until(set, "GetTransportInfo", "PLAYING").await;
        playback.command(&MediaCommand::SetPaused(true)).unwrap();
        answer_until(set, "Pause", "").await;
        answer_until(set, "GetTransportInfo", "STOPPED").await;
        let (mut in_flight, headers, _) = next_request(set).await;
        assert_eq!(action(&headers), "GetTransportInfo");
        playback.command(&MediaCommand::SetPaused(false)).unwrap();
        let (mut play, headers, _) = next_command(set, "STOPPED").await;
        assert_eq!(action(&headers), "Play");
        answer(&mut in_flight, "200 OK", &transport_state("STOPPED")).await;
        answer(&mut play, "500 Internal Server Error", "").await;
        let (mut set_uri, headers, body) = next_command(set, "STOPPED").await;
        assert_eq!(action(&headers), "SetAVTransportURI");
        watch(fetch(&body).await);
        let reloading = STATE_POLL_INTERVAL + Duration::from_secs(1);
        let polled = tokio::time::timeout(reloading, next_request(set)).await;
        assert!(polled.is_err(), "asked before the resume was over");
        answer(&mut set_uri, "200 OK", "").await;
        let (mut play, headers, _) = next_command(set, "STOPPED").await;
        assert_eq!(action(&headers), "Play");
        answer(&mut play, "200 OK", "").await;
        for state in ["STOPPED", "PLAYING", "PLAYING"] {
            let (mut socket, headers, _) = next_request(set).await;
            assert_eq!(action(&headers), "GetTransportInfo", "before {state}");
            answer(&mut socket, "200 OK", &transport_state(state)).await;
        }
    };
    screening.show_during(&playback, renderer).await;
}

/// The next request that is not a poll, unanswered; each poll before it is
/// answered with `state`.
async fn next_command(
    listener: &TcpListener,
    state: &str,
) -> (BufReader<TcpStream>, String, String) {
    loop {
        let (mut socket, headers, body) = next_request(listener).await;
        if action(&headers) != "GetTransportInfo" {
            return (socket, headers, body);
        }
        answer(&mut socket, "200 OK", &transport_state(state)).await;
    }
}

/// Answers polls with `state` for `period`, in which nothing else may be asked.
async fn only_polled(listener: &TcpListener, period: Duration, state: &str) {
    if let Ok((_, headers, _)) = tokio::time::timeout(period, next_command(listener, state)).await {
        panic!("asked for {} while {state}", action(&headers));
    }
}

/// Answers what the set is asked, fetching a film it is handed, up to and
/// including the next `wanted` action, whose answer says `state`.
async fn answer_until(listener: &TcpListener, wanted: &str, state: &str) {
    loop {
        let (mut socket, headers, body) = next_request(listener).await;
        let action = action(&headers);
        if action == "SetAVTransportURI" {
            watch(fetch(&body).await);
        }
        let reported = if action == wanted { state } else { "PLAYING" };
        answer(&mut socket, "200 OK", &transport_state(reported)).await;
        if action == wanted {
            return;
        }
    }
}

#[tokio::test]
async fn delayed_get_reports_actual_pixels() {
    let screening = Screening::of("delayed", 12).await;
    let playback = FilePlaybackControl::default();
    let start = PlaybackStart {
        seconds: 1.0,
        paused: false,
        volume: 0.25,
        muted: true,
        height: 0,
    };
    let status = SinkStatus::new();
    let (cancel, cancelled) = tokio::sync::watch::channel(false);
    let renderer = async {
        let mut asked = Vec::new();
        let mut client = None;
        loop {
            let (mut socket, headers, body) = next_request(&screening.listener).await;
            let action = action(&headers);
            asked.push(action.to_string());
            if action == "SetAVTransportURI" {
                assert!(!body.contains("resolution="));
                client = Some(fetch_late(&body).await);
            }
            // The resume is refused once, as by a renderer that gave up
            // on the silent stream during the pause.
            let plays = asked.iter().filter(|asked| *asked == "Play").count();
            let refused = plays == 2 && action == "Play";
            let outcome = ["200 OK", "500 Internal Server Error"][usize::from(refused)];
            answer(&mut socket, outcome, "").await;
            match (action, plays) {
                ("Play", 1) => {
                    check_shown_size(&status).await;
                    check_file_control(&playback);
                    playback.command(&MediaCommand::SetPaused(true)).unwrap();
                }
                ("Pause", _) => playback.command(&MediaCommand::SetPaused(false)).unwrap(),
                ("Play", 3) => cancel.send(true).unwrap(),
                ("Stop", 3) => break,
                _ => {}
            }
        }
        drop(client);
        asked.retain(|action| action != "GetTransportInfo");
        asked
    };
    let watched = Some((playback.clone(), start));
    let asked = screening.show(watched, &status, cancelled, renderer).await;
    // The refused resume hands the stream over again.
    let hand_over = ["SetAVTransportURI", "Play"];
    let expected = [
        &["Stop"],
        &hand_over[..],
        &["Pause", "Play"],
        &hand_over,
        &["Stop"],
    ];
    assert_eq!(asked, expected.concat());
}

/// The person may pause a resumed film before the renderer fetches it.
#[tokio::test]
async fn early_pause_reaches_the_renderer() {
    let screening = Screening::of("early", 8).await;
    let playback = FilePlaybackControl::default();
    let start = playing_from(1.0);
    let (cancel, cancelled) = tokio::sync::watch::channel(false);
    let renderer = async {
        let mut asked = Vec::new();
        while asked.len() < 2 || asked.last().is_some_and(|last| last != "Stop") {
            let (mut socket, headers, body) = next_request(&screening.listener).await;
            let action = action(&headers);
            match action {
                "SetAVTransportURI" => {
                    playback.command(&MediaCommand::SetPaused(false)).unwrap();
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    assert_eq!(playback.state().seconds, 1.0, "nobody reads it yet");
                    playback.command(&MediaCommand::SetPaused(true)).unwrap();
                    watch(fetch(&body).await);
                }
                "Pause" => cancel.send(true).unwrap(),
                _ => {}
            }
            answer(&mut socket, "200 OK", "").await;
            if action != "GetTransportInfo" {
                asked.push(action.to_string());
            }
        }
        asked
    };
    let watched = Some((playback.clone(), start));
    let status = SinkStatus::new();
    let asked = screening.show(watched, &status, cancelled, renderer).await;
    assert_eq!(
        asked,
        ["Stop", "SetAVTransportURI", "Play", "Pause", "Stop"]
    );
}

/// Fetches inside `SetAVTransportURI`, more than two seconds in: the caps must
/// still be measured once it starts.
async fn fetch_late(set_uri: &str) -> BufReader<TcpStream> {
    tokio::time::sleep(Duration::from_millis(2100)).await;
    let mut client = fetch(set_uri).await;
    read_ts_packet(&mut client).await;
    client
}

/// A file must reach the television in the frame it was given.
async fn check_shown_size(status: &SinkStatus) {
    let link = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(link) = status.link() {
                break link;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("caps must be reported after the late GET");
    assert_eq!((link.width, link.height), (426, 240));
    assert_eq!(status.state(), SinkState::Streaming);
}

/// The film started where, as loud and as muted as it was asked to, and
/// follows later changes.
fn check_file_control(playback: &FilePlaybackControl) {
    assert!(playback.state().can_pause);
    assert!((playback.state().volume.unwrap() - 0.25).abs() < 0.000_001);
    assert_eq!(playback.state().muted, Some(true));
    assert!(playback.state().seconds >= 0.9);
    playback.command(&MediaCommand::SetVolume(0.37)).unwrap();
    playback.command(&MediaCommand::SetMute(false)).unwrap();
    assert!((playback.state().volume.unwrap() - 0.37).abs() < 0.000_001);
    assert_eq!(playback.state().muted, Some(false));
}

/// The state change is held a second by a bus sync handler, as `pipewiresrc`
/// holds it while it connects; a timer on the same single worker must still fire.
#[tokio::test(flavor = "current_thread")]
async fn picture_start_leaves_worker_free() {
    let starting = live_pattern();
    let held = std::sync::atomic::AtomicBool::new(false);
    starting.bus().unwrap().set_sync_handler(move |_, _| {
        if !held.swap(true, std::sync::atomic::Ordering::SeqCst) {
            // Runs on the thread changing state, not on the runtime: the stall
            // this test proves the worker survives.
            std::thread::sleep(Duration::from_secs(1)); // NOSONAR
        }
        gst::BusSyncReply::Drop
    });
    let (cancel_sender, mut cancel) = tokio::sync::watch::channel(false);
    let begun = std::time::Instant::now();
    let timer = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel_sender.send(true).unwrap();
        begun.elapsed()
    };
    let (fired_after, started) = tokio::join!(timer, start_picture(&starting, &mut cancel));
    starting.set_state(gst::State::Null).unwrap();
    assert!(!started.unwrap(), "cancelled while starting");
    assert!(fired_after < Duration::from_millis(900), "{fired_after:?}");
}

#[tokio::test]
async fn downscale_retunes_backlog_bound() {
    // Started for 1080p, the stream turns out to be 320x240.
    let cfg = StreamConfig {
        width: 1920,
        height: 1080,
        ..Default::default()
    };
    let started_at = cfg.scaled_bitrate_kbps().saturating_mul(1_000);
    let server = server_of(DLNA_FILE_MEDIA).await;
    let (guard, _events) = screen_pattern(&cfg, (320, 240));
    let gst_pipeline = guard.pipeline().clone();
    gst_pipeline.set_state(gst::State::Playing).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let control = av_transport(&listener);
    let status = SinkStatus::new();
    let transmission = Transmission::new(&server, &gst_pipeline, &control, &status).unwrap();
    transmission.flags.started.store(true, Ordering::SeqCst);
    let adopted = transmission.adopt_negotiated_size(cfg);
    tokio::time::timeout(Duration::from_secs(10), adopted)
        .await
        .expect("the picture size must be negotiated");

    let mux_bitrate = gst_pipeline
        .by_name(pipeline::MUX_NAME)
        .unwrap()
        .property::<u64>("bitrate");
    assert!(mux_bitrate < u64::from(started_at), "{mux_bitrate} bit/s");
    let units_max = gst_pipeline
        .by_name(TS_HTTP_SINK_NAME)
        .unwrap()
        .property::<i64>("units-max");
    assert_eq!(units_max, pipeline::dlna_backlog_bytes(mux_bitrate));
}

/// A set that holds two seconds of the film when the last byte arrives shows
/// them before it is told to stop.
#[tokio::test]
async fn film_plays_out_before_stop() {
    let held = Duration::from_secs(2);
    let waited = play_whole_film("end", held, false).await;
    assert!(waited >= held, "stopped {waited:?} after the last byte");
}

/// A set may keep a second connection it never reads: the sender cannot tell
/// that it has nothing left to write there.
#[tokio::test]
async fn unread_connection_ends_with_the_film() {
    let waited = play_whole_film("unread", Duration::ZERO, true).await;
    assert!(
        waited + PLAY_OUT_POLL_INTERVAL < PLAY_OUT_LIMIT,
        "waited {waited:?}"
    );
}

/// Plays a film on a set that shows it until `held` after its last byte, and
/// returns how long after that byte the set was told to stop.
async fn play_whole_film(name: &str, held: Duration, unread_connection: bool) -> Duration {
    let screening = Screening::of(name, 6).await;
    let renderer = async {
        let mut unread = None;
        let mut last_byte = None;
        loop {
            let (mut socket, headers, body) = next_request(&screening.listener).await;
            let mut reply = String::new();
            match action(&headers) {
                "SetAVTransportURI" => {
                    assert!(last_byte.is_none(), "handed over once");
                    if unread_connection {
                        unread = Some(fetch(&body).await);
                    }
                    last_byte = Some(watch(fetch(&body).await));
                }
                "GetTransportInfo" => {
                    let ended = last_byte.as_ref().and_then(|at| at.get());
                    let shown = ended.is_some_and(|at| at.elapsed() >= held);
                    reply = transport_state(if shown { "STOPPED" } else { "PLAYING" });
                }
                _ => {}
            }
            answer(&mut socket, "200 OK", &reply).await;
            if let ("Stop", Some(last_byte)) = (action(&headers), &last_byte) {
                drop(unread);
                break last_byte.get().expect("the whole film").elapsed();
            }
        }
    };
    screening.show_alone(renderer).await
}

/// The set still shows the end of a film sent whole: a pause holds it for
/// longer than a set that says nothing is waited for.
#[tokio::test]
async fn pause_holds_the_films_end() {
    let asked = pause_at_the_end("end-paused", false).await;
    assert_eq!(asked, ["Stop", "Play", "Pause", "Play", "Stop"]);
}

/// Switched off while paused, the set ends the session all the same.
#[tokio::test]
async fn silent_set_ends_a_paused_film() {
    let asked = pause_at_the_end("end-silent", true).await;
    assert_eq!(asked, ["Stop", "Play", "Pause", "Stop"]);
}

/// Pauses a film whose last byte was sent on a set that then holds it or,
/// `silent`, answers nothing more, and returns what the set was asked.
async fn pause_at_the_end(name: &str, silent: bool) -> Vec<String> {
    let screening = Screening::of(name, 3).await;
    let playback = FilePlaybackControl::default();
    let start = playing_from(0.0);
    let renderer = async {
        let mut last_byte = None;
        let mut asked = Vec::new();
        let mut paused_at: Option<Instant> = None;
        loop {
            let (mut socket, headers, body) = next_request(&screening.listener).await;
            let action = action(&headers);
            let resumed = asked.ends_with(&["Pause".to_string(), "Play".to_string()]);
            let held = asked.last().is_some_and(|last| last == "Pause");
            let mut reply = String::new();
            match action {
                "SetAVTransportURI" => last_byte = Some(watch(fetch(&body).await)),
                "GetTransportInfo" => {
                    let sent = last_byte.as_ref().is_some_and(|at| at.get().is_some());
                    if sent && paused_at.is_none() {
                        playback.command(&MediaCommand::SetPaused(true)).unwrap();
                        paused_at = Some(Instant::now());
                    }
                    if held
                        && paused_at.unwrap().elapsed()
                            > PLAY_OUT_LIMIT + PLAY_OUT_POLL_INTERVAL * 2
                    {
                        playback.command(&MediaCommand::SetPaused(false)).unwrap();
                    }
                    reply = transport_state(match (resumed, held) {
                        (true, _) => "STOPPED",
                        (_, true) => "PAUSED_PLAYBACK",
                        _ => "PLAYING",
                    });
                }
                _ => asked.push(action.to_string()),
            }
            if silent && held && action == "GetTransportInfo" {
                continue;
            }
            answer(&mut socket, "200 OK", &reply).await;
            if action == "Stop" && last_byte.is_some() {
                break asked;
            }
        }
    };
    let (_cancel, cancelled) = tokio::sync::watch::channel(false);
    let watched = Some((playback.clone(), start));
    screening
        .show(watched, &SinkStatus::new(), cancelled, renderer)
        .await
}

/// A set that fetches a one second clip at once and answers the hand-over
/// long after its end is still told to play it.
#[tokio::test]
async fn clip_shorter_than_the_handshake_plays() {
    let actions = play_clip("200 OK", None).await;
    assert!(actions.iter().any(|action| action == "Play"), "{actions:?}");
}

/// A set that asks for the ended clip again, and gets nothing, refuses the
/// hand-over: the queue goes on to the next item.
#[tokio::test]
async fn refused_ended_clip_is_passed_over() {
    let actions = play_clip("500 Internal Server Error", None).await;
    assert!(actions.iter().all(|action| action != "Play"), "{actions:?}");
}

/// A set may say `STOPPED` while it loads the clip it holds whole.
#[tokio::test]
async fn clip_still_loading_is_shown() {
    let loading = Duration::from_millis(1500);
    let actions = play_clip("200 OK", Some(loading)).await;
    let at = |wanted| actions.iter().rposition(|action| action == wanted);
    assert!(at("PLAYING").is_some(), "{actions:?}");
    assert!(at("PLAYING") < at("Stop"), "{actions:?}");
}

/// Plays a one second clip on a set that fetches it at once and answers
/// `SetAVTransportURI` with `answer_to_uri` after its end, and returns what the set
/// was asked, with `PLAYING` where it said so: once, `loading` after it was told
/// to play.
async fn play_clip(answer_to_uri: &'static str, loading: Option<Duration>) -> Vec<String> {
    let name = format!("clip-{}-{}", &answer_to_uri[..3], loading.is_some());
    let screening = Screening::of(&name, 1).await;
    let told = OnceLock::new();
    let shown = std::cell::Cell::new(false);
    let respond = async |mut socket: BufReader<TcpStream>| {
        let (headers, body) = read_request(&mut socket).await;
        let (mut outcome, mut reply) = ("200 OK", String::new());
        match action(&headers) {
            "SetAVTransportURI" => {
                watch(fetch(&body).await);
                tokio::time::sleep(Duration::from_secs(4)).await;
                outcome = answer_to_uri;
            }
            "Play" => {
                let _ = told.set(Instant::now());
            }
            "GetTransportInfo" => {
                let loaded = told
                    .get()
                    .zip(loading)
                    .is_some_and(|(told, loading): (&Instant, _)| told.elapsed() >= loading);
                if loaded && !shown.replace(true) {
                    answer(&mut socket, outcome, &transport_state("PLAYING")).await;
                    return "PLAYING".to_string();
                }
                reply = transport_state("STOPPED");
            }
            _ => {}
        }
        answer(&mut socket, outcome, &reply).await;
        action(&headers).to_string()
    };
    let renderer = async {
        let mut asked: Vec<String> = Vec::new();
        let mut answers = futures::stream::FuturesUnordered::new();
        // One Stop clears the set, the other ends the session.
        while asked.iter().filter(|action| *action == "Stop").count() < 2 {
            tokio::select! {
                accepted = screening.listener.accept() => {
                    answers.push(respond(BufReader::new(accepted.unwrap().0)));
                }
                Some(action) = futures::StreamExt::next(&mut answers) => asked.push(action),
            }
        }
        asked
    };
    screening.show_alone(renderer).await
}
