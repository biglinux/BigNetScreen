//! A renderer driven as a player: handed a file, it plays it itself.
//!
//! [`crate::session`] sends a renderer a live stream of our own making; this
//! is the other way, for what a television plays as it is (music, first of
//! all). It needs three of the renderer's services: `AVTransport` to load and
//! drive the item ([`crate::avtransport`]), `ConnectionManager` to ask which
//! formats it accepts, and `RenderingControl` for its volume.

#![cfg_attr(
    not(test),
    deny(
        clippy::arithmetic_side_effects,
        clippy::cast_possible_truncation,
        clippy::indexing_slicing,
        clippy::string_slice
    )
)]

use nd_core::media::{AvcFilm, AvcProfile, FilmAudio};
use nd_core::sink::{UpnpRenderer, UpnpService};
use nd_core::{NdError, Result};
use tokio::sync::OnceCell;

use crate::upnp::{self, Service};

/// The standard service that lists the formats a renderer accepts.
pub const CONNECTION_MANAGER: &str = "ConnectionManager";
/// The standard service that holds a renderer's volume.
pub const RENDERING_CONTROL: &str = "RenderingControl";
/// The loudest level of a renderer that does not say its own.
const USUAL_VOLUME_MAXIMUM: u16 = 100;

pub struct Renderer {
    pub av_transport: Service,
    rendering_control: Option<Service>,
    connection_manager: Option<Service>,
    volume_maximum: OnceCell<u16>,
}

impl Renderer {
    /// # Errors
    ///
    /// [`NdError::Protocol`] when the AVTransport control address is unusable.
    pub fn new(renderer: &UpnpRenderer) -> Result<Self> {
        let service = |service: &UpnpService, name| {
            let mut usable =
                Service::from_parts(&service.control_url, &service.service_type, name)?;
            usable.description = service
                .description_url
                .as_ref()
                .and_then(|url| usable.endpoint.resolve(url));
            Some(usable)
        };
        Ok(Self {
            av_transport: service(&renderer.av_transport, crate::avtransport::SERVICE).ok_or_else(
                || NdError::Protocol("the renderer has no usable AVTransport".into()),
            )?,
            rendering_control: renderer
                .rendering_control
                .as_ref()
                .and_then(|s| service(s, RENDERING_CONTROL)),
            connection_manager: renderer
                .connection_manager
                .as_ref()
                .and_then(|s| service(s, CONNECTION_MANAGER)),
            volume_maximum: OnceCell::new(),
        })
    }

    /// The formats the renderer lists as ones it plays. Empty when it does
    /// not say: that is no answer, not "nothing".
    ///
    /// # Errors
    ///
    /// The renderer was not reached or refused the question.
    pub async fn accepted_formats(&self) -> Result<Vec<Accepted>> {
        let Some(control) = &self.connection_manager else {
            return Ok(Vec::new());
        };
        let response = upnp::soap(control, "GetProtocolInfo", "").await?;
        Ok(parse_sink_formats(
            &upnp::tag_text(&response, "Sink").unwrap_or_default(),
        ))
    }

    /// 0 to 1, and whether it is muted, when the renderer reports them.
    pub async fn volume(&self) -> Option<(f64, bool)> {
        let control = self.rendering_control.as_ref()?;
        let arguments = "<InstanceID>0</InstanceID><Channel>Master</Channel>";
        let volume = upnp::soap(control, "GetVolume", arguments).await.ok()?;
        let maximum = self.volume_maximum(control).await;
        let level = volume_level(&upnp::tag_text(&volume, "CurrentVolume")?, maximum)?;
        let mute = upnp::soap(control, "GetMute", arguments)
            .await
            .ok()
            .and_then(|mute| upnp::tag_text(&mute, "CurrentMute").map(|m| m == "1"))
            .unwrap_or(false);
        Some((level, mute))
    }

    /// # Errors
    ///
    /// The renderer has no volume control, was not reached or refused the
    /// level.
    pub async fn set_volume(&self, level: f64) -> Result<()> {
        let control = self.rendering_control()?;
        let maximum = f64::from(self.volume_maximum(control).await);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "at most `maximum`, which is a `u16`"
        )]
        let volume = (level.clamp(0.0, 1.0) * maximum).round() as u16;
        let arguments = format!(
            "<InstanceID>0</InstanceID><Channel>Master</Channel><DesiredVolume>{volume}</DesiredVolume>"
        );
        upnp::soap(control, "SetVolume", &arguments).await?;
        Ok(())
    }

    /// # Errors
    ///
    /// The renderer has no volume control, was not reached or refused the
    /// change.
    pub async fn set_mute(&self, muted: bool) -> Result<()> {
        let control = self.rendering_control()?;
        let arguments = format!(
            "<InstanceID>0</InstanceID><Channel>Master</Channel><DesiredMute>{}</DesiredMute>",
            u8::from(muted)
        );
        upnp::soap(control, "SetMute", &arguments).await?;
        Ok(())
    }

    /// The renderer's level for full volume, asked once, and again when that
    /// answer is lost. One whose description cannot be read takes the usual
    /// scale for good, or each volume request would wait for it.
    async fn volume_maximum(&self, control: &Service) -> u16 {
        let read = async || {
            let location = control.description.as_ref()?;
            let description = match upnp::describe(location).await {
                Err(NdError::Network(_)) => upnp::describe(location).await,
                answered => answered,
            };
            described_volume_maximum(
                &description
                    .inspect_err(|err| tracing::warn!(%err, "the volume scale could not be read"))
                    .ok()?,
            )
        };
        *self
            .volume_maximum
            .get_or_init(async || read().await.unwrap_or(USUAL_VOLUME_MAXIMUM))
            .await
    }

    fn rendering_control(&self) -> Result<&Service> {
        self.rendering_control
            .as_ref()
            .ok_or_else(|| NdError::Unsupported("this TV has no volume control".into()))
    }
}

/// One format a renderer lists: a content type, lower case, and the DLNA
/// profile it is limited to, `None` for any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Accepted {
    pub content_type: String,
    pub profile: Option<String>,
}

/// Whether `content_type` is among what the renderer accepts, in any profile.
/// `audio/wav` and its two other spellings are one format to every renderer
/// that lists any.
pub fn accepts(accepted: &[Accepted], content_type: &str) -> bool {
    const WAV: [&str; 3] = ["audio/wav", "audio/x-wav", "audio/wave"];
    let wanted = content_type.to_ascii_lowercase();
    accepted.iter().any(|accepted| {
        let listed = accepted.content_type.as_str();
        listed == wanted || (WAV.contains(&listed) && WAV.contains(&wanted.as_str()))
    })
}

/// Whether the renderer plays `film` in a `content_type` container: it lists
/// the type for any profile, or a DLNA profile that names the film. A profile
/// is read by its parts (`AVC_MP4_HP_HD_AAC`: H.264 High, HD, AAC), not
/// matched against DLNA's whole table, so a profile for a smaller HD size
/// passes too.
pub fn accepts_film(accepted: &[Accepted], content_type: &str, film: &AvcFilm) -> bool {
    let wanted = content_type.to_ascii_lowercase();
    accepted
        .iter()
        .filter(|accepted| accepted.content_type == wanted)
        .any(|accepted| {
            accepted
                .profile
                .as_deref()
                .is_none_or(|profile| profile_names_film(profile, film))
        })
}

fn profile_names_film(profile: &str, film: &AvcFilm) -> bool {
    let Some(rest) = profile.strip_prefix("AVC_MP4_") else {
        return false;
    };
    let picture = match film.profile {
        AvcProfile::Baseline => ["BL_", "MP_", "HP_"].iter().any(|p| rest.starts_with(p)),
        AvcProfile::Main => rest.starts_with("MP_") || rest.starts_with("HP_"),
        AvcProfile::High => rest.starts_with("HP_"),
    };
    let size = !film.hd || rest.contains("_HD");
    let sound = match film.audio {
        None => true,
        Some(FilmAudio::Aac) => rest.contains("_AAC"),
        Some(FilmAudio::Mp3) => rest.contains("_MPEG1_L3"),
    };
    picture && size && sound
}

/// The end of the `allowedValueRange` of `Volume` in a RenderingControl
/// description. The variable is a `ui2`, so nothing past that is a level.
fn described_volume_maximum(description: &str) -> Option<u16> {
    description
        .split("<stateVariable")
        .filter_map(|rest| rest.split("</stateVariable>").next())
        .find(|variable| upnp::tag_text(variable, "name").as_deref() == Some("Volume"))
        .and_then(|volume| upnp::tag_text(volume, "maximum")?.parse().ok())
        .filter(|maximum| *maximum > 0)
}

/// `CurrentVolume` (0 to `maximum`) as 0 to 1. Rust's float parser also takes
/// `NaN` and `inf`, which a clamp would pass on or pin to full volume.
fn volume_level(text: &str, maximum: u16) -> Option<f64> {
    let level = text
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|level| level.is_finite())?;
    Some((level / f64::from(maximum)).clamp(0.0, 1.0))
}

/// The third and fourth fields of each `protocolInfo` in a `Sink` list:
/// the content type, and the `DLNA.ORG_PN` profile it is limited to.
fn parse_sink_formats(sink: &str) -> Vec<Accepted> {
    let mut formats: Vec<Accepted> = sink
        .split(',')
        .filter_map(|info| {
            let mut fields = info.trim().splitn(4, ':').skip(2);
            let content_type = fields.next()?.to_ascii_lowercase();
            let profile = fields.next().and_then(|extra| {
                extra
                    .split(';')
                    .find_map(|field| field.strip_prefix("DLNA.ORG_PN="))
                    .map(str::to_string)
            });
            content_type.contains('/').then_some(Accepted {
                content_type,
                profile,
            })
        })
        .collect();
    formats.sort_by(|a, b| (&a.content_type, &a.profile).cmp(&(&b.content_type, &b.profile)));
    formats.dedup();
    formats
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake_renderer::{answer, next_request};

    #[test]
    fn reported_volume_is_a_fraction() {
        assert_eq!(volume_level("37", 100), Some(0.37));
        assert_eq!(volume_level("37", 50), Some(0.74));
        assert_eq!(volume_level("150", 100), Some(1.0));
        for text in ["NaN", "inf", "-inf", "loud", ""] {
            assert_eq!(volume_level(text, 100), None, "{text}");
        }
    }

    /// A RenderingControl description in the form of RenderingControl:1, 2.2,
    /// with `range` as what it says of `Volume`.
    fn volume_description(range: &str) -> String {
        format!(
            "<scpd><serviceStateTable>\
             <stateVariable sendEvents=\"no\"><name>Brightness</name><dataType>ui2</dataType>\
             <allowedValueRange><minimum>0</minimum><maximum>7</maximum></allowedValueRange>\
             </stateVariable>\
             <stateVariable sendEvents=\"no\"><name>Volume</name><dataType>ui2</dataType>{range}\
             </stateVariable>\
             <stateVariable sendEvents=\"no\"><name>VolumeDB</name><dataType>i2</dataType>\
             <allowedValueRange><minimum>-32768</minimum><maximum>0</maximum></allowedValueRange>\
             </stateVariable></serviceStateTable></scpd>"
        )
    }

    fn volume_range(maximum: &str) -> String {
        format!(
            "<allowedValueRange><minimum>0</minimum><maximum> {maximum} </maximum><step>1</step>\
             </allowedValueRange>"
        )
    }

    #[test]
    fn volume_maximum_is_the_described_one() {
        for (maximum, read) in [
            ("50", Some(50)),
            ("65535", Some(u16::MAX)),
            ("0", None),
            ("-1", None),
            ("65536", None),
            ("loud", None),
        ] {
            let description = volume_description(&volume_range(maximum));
            assert_eq!(described_volume_maximum(&description), read, "{maximum}");
        }
        assert_eq!(described_volume_maximum(&volume_description("")), None);
        assert_eq!(described_volume_maximum(""), None);
    }

    /// A renderer that announces where its volume service is described.
    async fn described_renderer() -> (tokio::net::TcpListener, Renderer) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let location = format!("http://{}/dmr.xml", listener.local_addr().unwrap());
        let announced = "<service>\
             <serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType>\
             <SCPDURL>/rc.xml</SCPDURL><controlURL>/rc</controlURL></service>";
        let location = upnp::Endpoint::parse(&location).unwrap();
        let control = Service::find(announced, &location, RENDERING_CONTROL).unwrap();
        let renderer = Renderer::new(&UpnpRenderer {
            address: control.endpoint.addr.ip(),
            av_transport: UpnpService {
                service_type: "urn:schemas-upnp-org:service:AVTransport:1".into(),
                ..control.to_upnp()
            },
            rendering_control: Some(control.to_upnp()),
            connection_manager: None,
        })
        .unwrap();
        (listener, renderer)
    }

    /// On a scale that ends at 50, half the slider is level 25.
    #[tokio::test]
    async fn volume_follows_the_renderer_scale() {
        let scale_of_50 = Some(volume_description(&volume_range("50")));
        for (description, lost, half) in [
            (scale_of_50.clone(), 0, "25"),
            (scale_of_50, 1, "25"),
            (None, 0, "50"),
        ] {
            let (listener, renderer) = described_renderer().await;
            let television = async {
                let mut described = 0;
                loop {
                    let (mut socket, headers, body) = next_request(&listener).await;
                    if headers.starts_with("GET /rc.xml ") {
                        described += 1;
                        if described <= lost {
                            continue;
                        }
                        match &description {
                            Some(description) => answer(&mut socket, "200 OK", description).await,
                            None => answer(&mut socket, "404 Not Found", "").await,
                        }
                        continue;
                    }
                    let level = format!("<CurrentVolume>{half}</CurrentVolume>");
                    answer(&mut socket, "200 OK", &level).await;
                    if headers.contains("#SetVolume") {
                        let desired = upnp::tag_text(&body, "DesiredVolume").unwrap();
                        break (described, desired.into_owned());
                    }
                }
            };
            let sender = async {
                let volume = renderer.volume().await;
                renderer.set_volume(0.5).await.unwrap();
                volume
            };
            let (volume, asked) = tokio::join!(sender, television);
            assert_eq!(volume, Some((0.5, false)));
            assert_eq!(asked, (1 + lost, half.to_string()), "descriptions, level");
        }
    }

    #[test]
    fn sink_list_yields_formats() {
        // Abridged from a Panasonic TX-75GX880's answer.
        let sink = "http-get:*:audio/mpeg:DLNA.ORG_PN=MP3,http-get:*:audio/L16;rate=44100;channels=2:DLNA.ORG_PN=LPCM,\
                    http-get:*:audio/x-wav:*, http-get:*:video/mpeg:*,http-get:*:audio/flac:*,http-get:*:audio:*,junk";
        let formats = parse_sink_formats(sink);
        let listed: Vec<(&str, Option<&str>)> = formats
            .iter()
            .map(|f| (f.content_type.as_str(), f.profile.as_deref()))
            .collect();
        assert_eq!(
            listed,
            [
                ("audio/flac", None),
                ("audio/l16;rate=44100;channels=2", Some("LPCM")),
                ("audio/mpeg", Some("MP3")),
                ("audio/x-wav", None),
                ("video/mpeg", None),
            ]
        );
        assert!(accepts(&formats, "audio/mpeg"));
        assert!(accepts(&formats, "audio/wav"), "any spelling of wav");
        assert!(accepts(&formats, "Audio/MPEG"), "content types ignore case");
        assert!(!accepts(&formats, "audio/ogg"));
        assert!(!accepts(&[], "audio/mpeg"));
    }

    #[test]
    fn films_match_listed_profiles() {
        let film = AvcFilm {
            profile: AvcProfile::High,
            hd: true,
            audio: Some(FilmAudio::Aac),
        };
        let renderer = |sink| parse_sink_formats(sink);
        // Any profile of the container.
        assert!(accepts_film(
            &renderer("http-get:*:video/mp4:*"),
            "video/mp4",
            &film
        ));
        assert!(accepts_film(
            &renderer("http-get:*:video/mp4:DLNA.ORG_PN=AVC_MP4_HP_HD_AAC;DLNA.ORG_FLAGS=8d10"),
            "video/mp4",
            &film
        ));
        for sink in [
            // Main profile, standard definition, MP3, or another container.
            "http-get:*:video/mp4:DLNA.ORG_PN=AVC_MP4_MP_HD_AAC",
            "http-get:*:video/mp4:DLNA.ORG_PN=AVC_MP4_HP_SD_AAC",
            "http-get:*:video/mp4:DLNA.ORG_PN=AVC_MP4_HP_HD_MPEG1_L3",
            "http-get:*:video/mpeg:*",
            "",
        ] {
            assert!(!accepts_film(&renderer(sink), "video/mp4", &film), "{sink}");
        }
        let small = AvcFilm {
            profile: AvcProfile::Baseline,
            hd: false,
            audio: Some(FilmAudio::Mp3),
        };
        assert!(accepts_film(
            &renderer("http-get:*:video/mp4:DLNA.ORG_PN=AVC_MP4_MP_SD_MPEG1_L3"),
            "video/mp4",
            &small
        ));
    }
}
