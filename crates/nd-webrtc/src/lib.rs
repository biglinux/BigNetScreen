//! Publishing the screen to any web browser on the network.
//!
//! A TV, a phone or a laptop opens a short address, types the four-digit PIN
//! shown on this computer and sees the picture, with no app installed. OBS gets
//! it the same way through a *Browser Source*.
//!
//! The picture travels by WebRTC with WHEP signaling. `whepserversink`, from
//! the system's gst-plugins-rs `rswebrtc` plugin, encodes it, adapts the
//! bitrate to the network and retransmits what is lost. It listens on the
//! loopback interface only.
//!
//! - `server` stands in front of it, serving the page and checking the PIN.
//! - `net` holds the addresses, ports and secrets of a session.
//! - `page` is the document a receiver opens.

mod net;
mod page;
mod server;

use std::sync::{Mutex, OnceLock};

use async_trait::async_trait;
use futures::StreamExt;
use gstreamer::{self as gst, prelude::*};
use nd_core::capture::CaptureSource;
use nd_core::pipeline::{
    self, GpuDriver, H264Encoder, PipelineEvent, PipelineGuard, SCALE_CAPS, VideoTarget,
};
use nd_core::sink::{
    SessionSlot, Sink, SinkAccess, SinkInfo, SinkKind, SinkState, SinkStatus, StreamLink,
};
use nd_core::{NdError, Result};
use tokio::sync::watch;

pub use page::PageText;

/// The publisher's stable identifier in the receiver list.
pub const ID: &str = "local:webrtc-publisher";

/// The name the element carries in every description.
const SINK_NAME: &str = "web-output";

/// Whether publishing is possible: `whepserversink` (package
/// `gst-plugin-rswebrtc`) and the `webrtcbin`, DTLS-SRTP and payloader
/// elements it builds on are all installed.
pub fn available() -> bool {
    pipeline::init().is_ok()
        && [
            "whepserversink",
            "webrtcbin",
            "dtlssrtpenc",
            "nicesink",
            "rtph264pay",
            "opusenc",
        ]
        .iter()
        .all(|name| gst::ElementFactory::find(name).is_some())
}

/// Makes the order of `nd_core::pipeline::encoder_candidates` the ranks
/// `webrtcsink` picks its encoder by, once per process. The element reads them
/// when the first one is created, so this runs before the first pipeline.
fn apply_encoder_policy(driver: GpuDriver) {
    static APPLIED: OnceLock<()> = OnceLock::new();
    APPLIED.get_or_init(|| {
        let candidates = pipeline::encoder_candidates(driver, pipeline::Acceleration::preferred());
        for encoder in H264Encoder::ALL {
            let Some(factory) = gst::ElementFactory::find(encoder.element()) else {
                continue;
            };
            let rank = match candidates.iter().position(|c| *c == encoder) {
                // Above PRIMARY (256) so nothing the distribution ships beats
                // the policy; spaced so the order survives.
                Some(index) => gst::Rank::from(300 + 8 * (candidates.len() - index) as i32),
                None => gst::Rank::NONE,
            };
            tracing::debug!(
                element = encoder.element(),
                rank = i32::from(rank),
                "encoder rank for WebRTC"
            );
            factory.set_rank(rank);
        }
    });
}

/// Bitrate targets for the encoder, in bits per second: about 0.08 bit per
/// pixel per frame keeps text readable (1080p60 lands near 10 Mbit/s), with
/// room above for the adaptive controller and a floor below.
fn bitrates(size: (u32, u32), fps: u32) -> (u32, u32, u32) {
    let pixels_per_second = u64::from(size.0) * u64::from(size.1) * u64::from(fps.max(1));
    let start = (pixels_per_second * 8 / 100).clamp(1_000_000, 20_000_000) as u32;
    let max = (start * 2).min(30_000_000);
    let min = 800_000;
    (min, start, max)
}

/// The pipeline: the capture scaled and paced, and sound if any, into the
/// element, which converts the pixel format for its encoder. Without square
/// pixels a picture of another shape would be stretched.
fn description(
    video: &pipeline::VideoSource,
    audio: Option<pipeline::AudioSource>,
    target: VideoTarget,
    fps: u32,
) -> String {
    let mut description = format!(
        "whepserversink name={SINK_NAME} \
         {} ! videorate ! videoscale add-borders=true ! \
         capsfilter name={SCALE_CAPS} \
         caps=\"video/x-raw,{},pixel-aspect-ratio=1/1,framerate={}/1\" ! \
         queue max-size-buffers=2 max-size-bytes=0 max-size-time=0 leaky=downstream ! {SINK_NAME}.",
        video.description(),
        target.caps_dimensions(),
        fps
    );
    if let Some(audio) = audio {
        description.push_str(&format!(
            " {} ! audioconvert ! audioresample ! audio/x-raw,rate=48000,channels=2 ! \
             queue max-size-buffers=0 max-size-bytes=0 max-size-time=200000000 ! {SINK_NAME}.",
            audio.description()
        ));
    }
    description
}

/// Publishes the screen to browsers on the local network.
pub struct WebRtcPublisher {
    name: String,
    driver: GpuDriver,
    text: PageText,
    status: SinkStatus,
    access: Mutex<Option<SinkAccess>>,
    session: SessionSlot,
}

impl WebRtcPublisher {
    /// `name` is how this computer introduces itself on the page; `text` is
    /// what the page says, in the application's language.
    pub fn new(name: String, driver: GpuDriver, text: PageText) -> Self {
        Self {
            name,
            driver,
            text,
            status: SinkStatus::new(),
            access: Mutex::new(None),
            session: SessionSlot::default(),
        }
    }

    /// Reports what `session` sends and to how many, until it is cancelled or
    /// its pipeline ends.
    async fn follow(
        &self,
        session: &mut Session,
        fps: u32,
        mut cancelled: watch::Receiver<bool>,
    ) -> Result<()> {
        let mut receivers = session.receivers_watch();
        let mut announced = false;
        loop {
            tokio::select! {
                _ = cancelled.changed() => return Ok(()),
                size = pipeline::measured_video_size(session.guard.pipeline()), if !announced => {
                    announced = true;
                    session.rate_for(size, fps);
                    self.status.set_link(StreamLink {
                        width: size.0,
                        height: size.1,
                        fps,
                        endpoint: None,
                        receivers: Some(session.receivers()),
                        without_sound: false,
                    });
                }
                // The session holds the sender, so the count cannot close first.
                Ok(()) = receivers.changed() => {
                    self.status.set_receivers(*receivers.borrow_and_update());
                }
                event = session.events.next() => match event {
                    Some(PipelineEvent::Error { message, .. }) => return Err(NdError::Gst(message)),
                    Some(PipelineEvent::Eos) | None => return Ok(()),
                }
            }
        }
    }

    async fn publish(&self, source: CaptureSource, cancelled: watch::Receiver<bool>) -> Result<()> {
        let _radio = nd_core::radio::quiet();
        let preferences = nd_core::settings::current();
        let audio = match source.audio_source() {
            pipeline::AudioSource::Silence => None,
            audio => Some(audio),
        };
        let mut session = Session::start(
            &source.video_source(),
            audio,
            source.target_within(preferences.resolution_limit()),
            preferences.fps,
            self.driver,
            &self.text,
        )
        .await?;

        tracing::info!(url = %session.access.url, "publishing to web browsers");
        *self
            .access
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(session.access.clone());
        self.status.set(SinkState::Streaming);

        let outcome = self.follow(&mut session, preferences.fps, cancelled).await;
        self.access
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        session.close().await;
        drop(source);
        outcome
    }
}

/// A running publication: the pipeline, the front door and the secrets.
/// Dropping it takes the pipeline to `Null` and closes the door.
pub struct Session {
    guard: PipelineGuard,
    sink: gst::Element,
    events: pipeline::PipelineEvents,
    _door: server::FrontDoor,
    access: SinkAccess,
    connected: watch::Sender<u32>,
}

impl Session {
    /// How many receivers are connected right now.
    pub fn receivers(&self) -> u32 {
        *self.connected.borrow()
    }

    /// The receiver count, notified each time a receiver joins or leaves.
    pub fn receivers_watch(&self) -> watch::Receiver<u32> {
        self.connected.subscribe()
    }

    /// Where receivers come to, and the PIN that lets them in.
    pub fn access(&self) -> &SinkAccess {
        &self.access
    }

    /// Rates the encoders of the receivers still to come for `size`.
    fn rate_for(&self, size: (u32, u32), fps: u32) {
        set_bitrates(&self.sink, size, fps);
    }

    /// The pipeline's errors and end of stream.
    pub fn events(&mut self) -> &mut pipeline::PipelineEvents {
        &mut self.events
    }

    /// Takes everything down, on a blocking thread: `webrtcsink` cannot be set
    /// to `Null` from inside the async runtime.
    pub async fn close(self) {
        if let Err(err) = tokio::task::spawn_blocking(move || drop(self)).await {
            tracing::error!(%err, "the WebRTC publication failed to shut down");
        }
    }

    /// Starts publishing `video` (and `audio`, if any) at `target` and `fps`.
    ///
    /// # Errors
    ///
    /// [`NdError::Unsupported`] when a plugin is missing, [`NdError::Network`]
    /// when this computer has no address or port to serve on, and
    /// [`NdError::Gst`] when the pipeline does not start.
    pub async fn start(
        video: &pipeline::VideoSource,
        audio: Option<pipeline::AudioSource>,
        target: VideoTarget,
        fps: u32,
        driver: GpuDriver,
        text: &PageText,
    ) -> Result<Self> {
        if !available() {
            return Err(NdError::Unsupported(
                "WebRTC publishing needs GStreamer's webrtcbin, DTLS-SRTP and the RTP payloaders"
                    .into(),
            ));
        }
        let listener = net::bind_front_door(net::lan_ip().await?).await?;
        Self::start_at(listener, video, audio, target, fps, driver, text).await
    }

    /// [`Self::start`] for receivers that come to `listener`.
    async fn start_at(
        listener: tokio::net::TcpListener,
        video: &pipeline::VideoSource,
        audio: Option<pipeline::AudioSource>,
        target: VideoTarget,
        fps: u32,
        driver: GpuDriver,
        text: &PageText,
    ) -> Result<Self> {
        apply_encoder_policy(driver);

        let whep_port = net::free_loopback_port()?;
        let token = nd_core::secret::random_token()?;
        let pin = net::random_pin()?;
        let door = server::serve(
            listener,
            server::FrontDoorConfig {
                pin: pin.clone(),
                token,
                whep_port,
                page: page::render(text),
            },
        )?;
        let url = format!("http://{}", door.local_addr());

        let (pipeline, events) = pipeline::build_configured_pipeline(
            &description(video, audio, target, fps),
            0,
            |pipeline| configure_sink(pipeline, target, fps, whep_port),
        )?;
        let guard = PipelineGuard::new(pipeline.clone());
        let sink = pipeline
            .by_name(SINK_NAME)
            .ok_or_else(|| NdError::Gst("WebRTC sink missing".into()))?;
        let session = Self {
            guard,
            sink: sink.clone(),
            events,
            _door: door,
            access: SinkAccess { url, pin },
            connected: count_consumers(&sink),
        };
        if let Err(err) = pipeline::play(&pipeline).await {
            session.close().await;
            return Err(NdError::Gst(format!("WebRTC startup failed: {err}")));
        }
        Ok(session)
    }
}

/// Sets the element up for the local network before it starts.
fn configure_sink(
    pipeline: &gst::Pipeline,
    target: VideoTarget,
    fps: u32,
    whep_port: u16,
) -> Result<()> {
    let sink = pipeline
        .by_name(SINK_NAME)
        .ok_or_else(|| NdError::Gst("WebRTC sink missing".into()))?;
    let (VideoTarget::Exact(size) | VideoTarget::UpTo(size)) = target;
    set_bitrates(&sink, size, fps);
    // Local network only: no STUN round trip, no outside address, no port
    // opened on the router.
    sink.set_property("stun-server", None::<String>);
    sink.connect("consumer-added", false, |values| {
        let webrtcbin = values[2].get::<gst::Element>();
        keep_off_the_router(&webrtcbin.expect("the element that serves the viewer"));
        None
    });
    sink.set_property("do-retransmission", true);
    // H.264 first: hardware encoders and every TV decode it. VP8 stays as the
    // fallback for a browser that offers nothing else.
    sink.set_property(
        "video-caps",
        gst::Caps::builder_full()
            .structure(gst::Structure::new_empty("video/x-h264"))
            .structure(gst::Structure::new_empty("video/x-vp8"))
            .build(),
    );
    let signaller = sink.property::<gst::glib::Object>("signaller");
    signaller.set_property("host-addr", format!("http://127.0.0.1:{whep_port}"));
    Ok(())
}

/// Without this, the ICE agent asks the router by UPnP to open a port to the
/// Internet for each address of this computer.
fn keep_off_the_router(webrtcbin: &gst::Element) {
    webrtcbin
        .property::<gst::glib::Object>("ice-agent")
        .property::<gst::glib::Object>("agent")
        .set_property("upnp", false);
}

fn set_bitrates(sink: &gst::Element, size: (u32, u32), fps: u32) {
    let (min, start, max) = bitrates(size, fps);
    sink.set_property("min-bitrate", min);
    sink.set_property("start-bitrate", start);
    sink.set_property("max-bitrate", max);
}

/// The number of receivers connected to `sink`, kept by its own signals.
fn count_consumers(sink: &gst::Element) -> watch::Sender<u32> {
    let connected = watch::Sender::new(0u32);
    for (signal, joining) in [("consumer-added", true), ("consumer-removed", false)] {
        let connected = connected.clone();
        sink.connect(signal, false, move |_| {
            connected.send_modify(|n| {
                *n = if joining {
                    n.saturating_add(1)
                } else {
                    n.saturating_sub(1)
                };
            });
            None
        });
    }
    connected
}

#[async_trait]
impl Sink for WebRtcPublisher {
    fn info(&self) -> SinkInfo {
        SinkInfo {
            id: ID.into(),
            display_name: self.name.clone(),
            kind: SinkKind::WebRtc,
            address: None,
        }
    }
    fn state(&self) -> SinkState {
        self.status.state()
    }
    fn error_message(&self) -> Option<String> {
        self.status.message()
    }
    fn link(&self) -> Option<StreamLink> {
        self.status.link()
    }
    fn access(&self) -> Option<SinkAccess> {
        self.access
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
    async fn start_stream(&self, source: CaptureSource) -> Result<()> {
        self.session
            .run(&self.status, |cancelled| {
                self.status.set(SinkState::WaitStreaming);
                self.publish(source, cancelled)
            })
            .await
    }
    async fn stop_stream(&self) -> Result<()> {
        self.session.stop();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    #[test]
    fn the_publishing_elements_are_installed() {
        assert!(available());
    }

    #[test]
    fn bitrates_follow_the_picture() {
        let (min, start, max) = bitrates((1920, 1080), 60);
        assert!((9_000_000..=11_000_000).contains(&start), "{start}");
        assert_eq!(max, start * 2);
        assert_eq!(min, 800_000);
        assert_eq!(bitrates((320, 240), 10).1, 1_000_000, "the floor holds");
        assert_eq!(
            bitrates((7680, 4320), 60).1,
            20_000_000,
            "the ceiling holds"
        );
    }

    #[test]
    fn consumer_signals_notify_the_count() {
        gst::init().unwrap();
        let sink = gst::ElementFactory::make("whepserversink").build().unwrap();
        let connected = count_consumers(&sink);
        let mut count = connected.subscribe();
        let webrtcbin = gst::ElementFactory::make("webrtcbin").build().unwrap();
        for (signal, expected) in [
            ("consumer-added", 1),
            ("consumer-added", 2),
            ("consumer-removed", 1),
        ] {
            sink.emit_by_name::<()>(signal, &[&"peer", &webrtcbin]);
            assert!(count.has_changed().unwrap(), "{signal} notified nobody");
            assert_eq!(*count.borrow_and_update(), expected, "after {signal}");
        }
    }

    /// The publishing element, behind port 8123.
    fn configured_sink() -> gst::Element {
        let target = VideoTarget::UpTo((640, 360));
        let desc = description(&pipeline::VideoSource::Test, None, target, 30);
        gst::init().unwrap();
        let built = gst::parse::launch(&desc).unwrap().downcast().unwrap();
        configure_sink(&built, target, 30, 8123).unwrap();
        built.by_name(SINK_NAME).unwrap()
    }

    /// Reached from elsewhere, the element would hand out the stream without
    /// the PIN.
    #[test]
    fn element_listens_on_this_computer_only() {
        let sink = configured_sink();
        let signaller = sink.property::<gst::glib::Object>("signaller");
        assert_eq!(
            signaller
                .property::<String>("host-addr")
                .trim_end_matches('/'),
            "http://127.0.0.1:8123"
        );
        assert_eq!(sink.property::<Option<String>>("stun-server"), None);
    }

    fn text() -> PageText {
        PageText {
            lang: "en".into(),
            title: "Test".into(),
            prompt: "PIN".into(),
            join: "Join".into(),
            wrong_pin: "Wrong".into(),
            locked: "Locked".into(),
            connecting: "Connecting".into(),
            failed: "Failed".into(),
            ended: "Ended".into(),
            fullscreen_hint: "Full screen".into(),
        }
    }

    /// The encoders `session` sets up from here on.
    fn watch_encoders(session: &Session) -> Arc<Mutex<Vec<gst::Element>>> {
        let encoders = Arc::new(Mutex::new(Vec::new()));
        let set_up = encoders.clone();
        session.sink.connect("encoder-setup", false, move |values| {
            let encoder = values[3].get::<gst::Element>().unwrap();
            set_up.lock().unwrap().push(encoder);
            Some(false.into())
        });
        encoders
    }

    async fn measured_picture(session: &Session) -> (u32, u32) {
        let picture = pipeline::measured_video_size(session.guard.pipeline());
        tokio::time::timeout(Duration::from_secs(30), picture)
            .await
            .expect("the capture has a picture size")
    }

    /// The token the PIN buys, asked for like the page does.
    async fn token_for_pin(access: &SinkAccess) -> String {
        let address = access.url.trim_start_matches("http://");
        let stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let (mut sender, connection) =
            hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
                .await
                .unwrap();
        tokio::spawn(connection);
        let request = http::Request::builder()
            .method("POST")
            .uri("/pin")
            .header("host", "x")
            .header("content-type", "text/plain")
            .body(http_body_util::Full::new(bytes::Bytes::from(
                access.pin.clone(),
            )))
            .unwrap();
        let response = sender.send_request(request).await.unwrap();
        assert_eq!(response.status(), 200);
        let body = http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap();
        String::from_utf8(body.to_bytes().to_vec()).unwrap()
    }

    /// Has `webrtcbin` connect over the loopback, which it leaves out of the
    /// addresses it finds, so that the test needs no network.
    fn stay_on_this_computer(webrtcbin: &gst::Element) {
        let ice = webrtcbin.property::<gst::glib::Object>("ice-agent");
        assert!(ice.emit_by_name::<bool>("add-local-ip-address", &[&"127.0.0.1"]));
    }

    /// Whether each viewer's element was still to look for addresses, and
    /// whether it was to ask the router for ports.
    fn watch_viewers(session: &Session) -> Arc<Mutex<Vec<(bool, bool)>>> {
        let viewers = Arc::new(Mutex::new(Vec::new()));
        let added = viewers.clone();
        session
            .sink
            .connect("consumer-added", false, move |values| {
                let webrtcbin = values[2].get::<gst::Element>().unwrap();
                stay_on_this_computer(&webrtcbin);
                let state = webrtcbin.property_value("ice-gathering-state");
                let untouched = state.transform::<i32>().unwrap().get::<i32>() == Ok(0);
                let agent = webrtcbin
                    .property::<gst::glib::Object>("ice-agent")
                    .property::<gst::glib::Object>("agent");
                let upnp = agent.property::<bool>("upnp");
                added.lock().unwrap().push((untouched, upnp));
                None
            });
        viewers
    }

    /// A receiver playing `endpoint`, and the count of frames it decoded.
    fn play_endpoint(endpoint: &str) -> (PipelineGuard, Arc<AtomicUsize>) {
        let receiver = gst::parse::launch(
            "whepclientsrc name=client ! queue ! fakesink name=out sync=false signal-handoffs=true",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let client = receiver.by_name("client").unwrap();
        client.set_property("stun-server", None::<String>);
        client
            .property::<gst::glib::Object>("signaller")
            .set_property("whep-endpoint", endpoint);
        let frames = Arc::new(AtomicUsize::new(0));
        let counted = frames.clone();
        let sink = receiver.by_name("out").unwrap();
        sink.connect("handoff", false, move |_| {
            counted.fetch_add(1, Ordering::Relaxed);
            None
        });
        receiver.connect_deep_element_added(|_, _, element| {
            if element
                .factory()
                .is_some_and(|made| made.name() == "webrtcbin")
            {
                keep_off_the_router(element);
                stay_on_this_computer(element);
            }
        });
        let guard = PipelineGuard::new(receiver);
        guard.pipeline().set_state(gst::State::Playing).unwrap();
        (guard, frames)
    }

    /// Waits a while for ten frames; the count the receiver got to.
    async fn ten_frames(receiver: &gst::Pipeline, frames: &AtomicUsize) -> usize {
        let deadline = Instant::now() + Duration::from_secs(20);
        while frames.load(Ordering::Relaxed) < 10 && Instant::now() < deadline {
            let bus = receiver.bus().unwrap();
            if let Some(error) = bus.pop_filtered(&[gst::MessageType::Error]) {
                panic!("receiver failed: {error:?}");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        frames.load(Ordering::Relaxed)
    }

    /// A real receiver (`whepclientsrc`, from the same plugin) joins
    /// through the front door with the PIN and gets decoded video.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn receiver_with_pin_gets_video() {
        let session = Session::start_at(
            tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
            &pipeline::VideoSource::Test,
            None,
            VideoTarget::UpTo((3840, 2160)),
            30,
            GpuDriver::Unknown,
            &text(),
        )
        .await
        .expect("the publication starts");
        session.rate_for(measured_picture(&session).await, 30);
        // After the encoders the element tries out on its own.
        let encoders = watch_encoders(&session);
        let viewers = watch_viewers(&session);

        let token = token_for_pin(&session.access).await;
        let endpoint = format!("{}/whep?token={token}", session.access.url);
        let (receiver, frames) = play_endpoint(&endpoint);
        let received = ten_frames(receiver.pipeline(), &frames).await;
        let receivers = session.receivers();
        let rates: Vec<_> = encoders
            .lock()
            .unwrap()
            .iter()
            .filter(|encoder| encoder.find_property("bitrate").is_some())
            .map(|encoder| encoder.property::<u32>("bitrate"))
            .collect();
        eprintln!("WebRTC loopback: {received} frames, {receivers} receiver(s)");
        let _ = tokio::task::spawn_blocking(move || drop(receiver)).await;
        session.close().await;
        assert!(received >= 10, "decoded frames received: {received}");
        assert_eq!(receivers, 1, "the publisher counts its receiver");
        assert_eq!(
            *viewers.lock().unwrap(),
            [(true, false)],
            "the router is left alone from before the first address"
        );
        // The rate of a 320x240 picture, in kbit/s or bit/s as the element
        // counts; a 4K ceiling would start at 20 Mbit/s.
        assert!(!rates.is_empty());
        assert!(
            rates
                .iter()
                .all(|rate| *rate <= 2_000 || (100_000..=2_000_000).contains(rate)),
            "{rates:?}"
        );
    }

    #[test]
    fn picture_keeps_its_size_and_shape() {
        assert!(available());
        let ceiling = VideoTarget::UpTo((1280, 720));
        let frame = VideoTarget::Exact((640, 360));
        // A picture of 320x240, in pixels as wide as given, and its shape.
        for (pixel, target, size, shape) in [
            ("1/1", ceiling, Some((320, 240)), (4, 3)),
            ("4/3", ceiling, None, (16, 9)),
            ("4/3", frame, Some((640, 360)), (16, 9)),
        ] {
            let source = format!(
                "videotestsrc is-live=true ! \
                 video/x-raw,width=320,height=240,pixel-aspect-ratio={pixel}"
            );
            let desc = description(&pipeline::VideoSource::Test, None, target, 30)
                .replace("whepserversink", "fakesink")
                .replace("videotestsrc is-live=true", &source);
            let built = gst::parse::launch(&desc).expect(&desc);
            let guard = PipelineGuard::new(built.downcast().unwrap());
            let running = guard.pipeline();
            running.set_state(gst::State::Playing).unwrap();
            let (started, ..) = running.state(gst::ClockTime::from_seconds(10));
            started.expect("the picture flows");
            let sent = pipeline::negotiated_video_size(running).unwrap();
            assert!(size.is_none_or(|size| size == sent), "{sent:?}");
            assert!(
                (sent.0 * shape.1).abs_diff(sent.1 * shape.0) < 32,
                "{sent:?}"
            );
            let scaled = running.by_name(SCALE_CAPS).unwrap().static_pad("src");
            let caps = scaled.unwrap().current_caps().unwrap();
            assert_eq!(
                caps.structure(0).unwrap().get("pixel-aspect-ratio"),
                Ok(gst::Fraction::new(1, 1)),
                "a stretched picture: {caps}"
            );
        }
    }

    #[test]
    fn description_audio_is_optional() {
        assert!(available());
        for audio in [None, Some(pipeline::AudioSource::Silence)] {
            let desc = description(
                &pipeline::VideoSource::Test,
                audio,
                VideoTarget::UpTo((1280, 720)),
                30,
            );
            assert_eq!(desc.contains("audioconvert"), audio.is_some(), "{desc}");
            let element = gst::parse::launch(&desc).expect(&desc);
            let _ = element.set_state(gst::State::Null);
        }
    }
}
