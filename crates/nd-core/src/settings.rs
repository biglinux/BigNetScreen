//! The preferences the person sets once and expects to hold.
//!
//! A setting that changes nothing is worse than no setting, so two rules
//! shape this module:
//!
//! 1. Everything here has a consumer. Each field is read somewhere that
//!    changes what leaves the machine: the encoder's resolution and frame rate,
//!    the audio branch, which receivers are listed, the port the receiver
//!    connects back to. Nothing is stored just because a mock-up drew a switch.
//! 2. It is global, like [`crate::latency`]. A preference describes what
//!    the person wants of the application, not a property of one stream, and
//!    the sessions that read it are started deep inside the protocol crates.
//!
//! The file is `~/.config/bignetscreen/settings.conf`, `key = value`, one per
//! line. Hand-written rather than serde: it is a dozen scalars, the format has
//! to survive being edited by hand, and an unknown key must never stop the
//! application from starting.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError, RwLock};
use std::time::SystemTime;

/// Which protocol to prefer when a receiver offers more than one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Protocol {
    /// Whatever gives the best result for each receiver.
    #[default]
    Auto,
    /// Miracast only, over Wi-Fi Direct and the local network.
    Miracast,
    /// The local network only: every receiver but those of Wi-Fi Direct.
    Cast,
}

impl Protocol {
    fn as_key(self) -> &'static str {
        match self {
            Protocol::Auto => "auto",
            Protocol::Miracast => "miracast",
            Protocol::Cast => "cast",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Protocol::Auto),
            "miracast" => Some(Protocol::Miracast),
            "cast" => Some(Protocol::Cast),
            _ => None,
        }
    }
}

/// The ceiling put on the picture that is sent.
///
/// A cap, never a target: a screen smaller than the cap is sent at its own
/// size, and the receiver's own limit still applies on top of this one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Quality {
    /// 3840x2160.
    ///
    /// Above what a Cast receiver is *known* to take: the protocol never
    /// declares a maximum, so this is the person saying "send what my screen
    /// has and let the receiver refuse if it must".
    Max,
    /// 2560x1440.
    Ultra,
    /// 1920x1080.
    #[default]
    High,
    /// 1280x720: for a weak link, or a receiver that stutters at 1080p.
    Medium,
    /// 854x480.
    Low,
    HdPlus,
    Wxga,
    Wuxga,
    Wqxga,
    Ultrawide,
    Custom,
}

impl Quality {
    /// The resolution cap this quality stands for.
    pub fn resolution(self) -> (u32, u32) {
        match self {
            Quality::Max => (3840, 2160),
            Quality::Ultra => (2560, 1440),
            Quality::High => (1920, 1080),
            Quality::Medium => (1280, 720),
            Quality::Low => (854, 480),
            Quality::HdPlus => (1600, 900),
            Quality::Wxga => (1280, 800),
            Quality::Wuxga => (1920, 1200),
            Quality::Wqxga => (2560, 1600),
            Quality::Ultrawide => (3440, 1440),
            Quality::Custom => (1920, 1080),
        }
    }

    fn as_key(self) -> &'static str {
        match self {
            Quality::Max => "max",
            Quality::Ultra => "ultra",
            Quality::High => "high",
            Quality::Medium => "medium",
            Quality::Low => "low",
            Quality::HdPlus => "900p",
            Quality::Wxga => "800p",
            Quality::Wuxga => "1200p",
            Quality::Wqxga => "1600p",
            Quality::Ultrawide => "ultrawide",
            Quality::Custom => "custom",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "max" => Some(Quality::Max),
            "ultra" => Some(Quality::Ultra),
            "high" => Some(Quality::High),
            "medium" => Some(Quality::Medium),
            "low" => Some(Quality::Low),
            "900p" => Some(Quality::HdPlus),
            "800p" => Some(Quality::Wxga),
            "1200p" => Some(Quality::Wuxga),
            "1600p" => Some(Quality::Wqxga),
            "ultrawide" => Some(Quality::Ultrawide),
            "custom" => Some(Quality::Custom),
            _ => None,
        }
    }
}

/// Everything the person can change, in one place.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub protocol: Protocol,
    pub quality: Quality,
    pub custom_width: u32,
    pub custom_height: u32,
    /// Frames per second asked of the encoder. Clamped to 1..=60 on load.
    pub fps: u32,
    /// Send what the computer is playing.
    pub system_audio: bool,
    /// Offer a virtual sound card and send only what is routed to it.
    ///
    /// Narrows [`Self::system_audio`] rather than replacing it: with this on,
    /// "the computer's sound" means the card's monitor instead of the default
    /// output's, so a notification or a private call stays on the computer.
    /// The microphone switch is unaffected: that is the person's own voice,
    /// not something an application routes anywhere.
    pub virtual_audio: bool,
    /// Mix the microphone into the audio that is sent.
    pub microphone: bool,
    /// The microphone's gain, 0..=100.
    pub mic_volume: u8,
    /// Search for receivers as soon as the application starts.
    pub auto_discovery: bool,
    /// What to favour when delay and smoothness pull apart.
    ///
    /// One choice on one scale, not two switches: a person cannot want the
    /// lowest delay and the smoothest playback at once, and offering both as
    /// independent toggles would make a state the product has to resolve behind
    /// their back.
    pub latency: crate::latency::Profile,
    /// How this computer names itself to a receiver. Empty = the host name.
    pub device_name: String,
    /// A fixed port for the receiver to connect back to, for a firewall that
    /// is managed by hand. `0` = let the system pick one.
    pub port: u16,
    /// Encode on the graphics card when one can.
    ///
    /// On by default and worth turning off in exactly one situation: a driver
    /// that accepts the encoder, reports no error and produces a picture that
    /// is wrong or absent. The startup probe catches an encoder that emits
    /// nothing; it cannot catch one that emits rubbish, and that is a person's
    /// judgement to make rather than ours.
    pub hardware_encoding: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            protocol: Protocol::Auto,
            quality: Quality::High,
            custom_width: 1920,
            custom_height: 1080,
            fps: 30,
            system_audio: true,
            // Off by default: it only helps somebody who has decided which
            // application to send, and it costs a device in everybody else's
            // sound settings.
            virtual_audio: false,
            microphone: false,
            mic_volume: 80,
            auto_discovery: true,
            latency: crate::latency::Profile::Responsive,
            device_name: String::new(),
            port: 0,
            hardware_encoding: true,
        }
    }
}

impl Settings {
    pub fn resolution_limit(&self) -> (u32, u32) {
        if self.quality == Quality::Custom {
            (
                valid_dimension(self.custom_width),
                valid_dimension(self.custom_height),
            )
        } else {
            self.quality.resolution()
        }
    }

    /// The name to show on the receiver: what was configured, or the host name.
    pub fn display_name(&self) -> String {
        let configured = self.device_name.trim();
        if !configured.is_empty() {
            return configured.to_string();
        }
        std::fs::read_to_string("/etc/hostname")
            .ok()
            .map(|h| h.trim().to_string())
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| "BigNetScreen".to_string())
    }

    fn to_file(&self) -> String {
        format!(
            "{FILE_HEADER}\n\
             protocol = {}\n\
             quality = {}\n\
             custom_width = {}\n\
             custom_height = {}\n\
             fps = {}\n\
             system_audio = {}\n\
             virtual_audio = {}\n\
             microphone = {}\n\
             mic_volume = {}\n\
             auto_discovery = {}\n\
             latency = {}\n\
             device_name = {}\n\
             port = {}\n\
             hardware_encoding = {}\n",
            self.protocol.as_key(),
            self.quality.as_key(),
            valid_dimension(self.custom_width),
            valid_dimension(self.custom_height),
            self.fps,
            self.system_audio,
            self.virtual_audio,
            self.microphone,
            self.mic_volume,
            self.auto_discovery,
            latency_key(self.latency),
            self.device_name.replace(['\n', '\r'], " "),
            self.port,
            self.hardware_encoding,
        )
    }

    /// Reads what it understands, keeps the default for the rest, and returns
    /// the other lines, comments included: a newer version's file, or one
    /// edited by hand with a typo, must not stop the application from starting.
    fn from_file(text: &str) -> (Self, String) {
        let mut settings = Settings::default();
        let mut not_understood = String::new();
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line == FILE_HEADER {
                continue;
            }
            let understood = key_and_value(line)
                .and_then(|(key, value)| settings.read_key(key, value))
                .is_some();
            if !understood {
                tracing::debug!(line, "settings line kept as it is");
                not_understood.push_str(line);
                not_understood.push('\n');
            }
        }
        (settings, not_understood)
    }

    /// Takes the setting `key` from `value`, a number brought within its bounds.
    /// `None` when there is no such setting or it takes no such value, which
    /// changes nothing but the sound: that is then the least it can be.
    fn read_key(&mut self, key: &str, value: &str) -> Option<()> {
        match key {
            "protocol" => self.protocol = Protocol::parse(value)?,
            "quality" => self.quality = Quality::parse(value)?,
            "custom_width" => self.custom_width = valid_dimension(value.parse().ok()?),
            "custom_height" => self.custom_height = valid_dimension(value.parse().ok()?),
            "fps" => self.fps = value.parse::<u32>().ok()?.clamp(1, 60),
            "hardware_encoding" => self.hardware_encoding = value.parse().ok()?,
            "system_audio" => {
                let sent = value.parse().ok();
                self.system_audio = sent.unwrap_or(false);
                sent?;
            }
            "virtual_audio" => {
                let apart = value.parse().ok();
                self.virtual_audio = apart.unwrap_or(true);
                apart?;
            }
            "microphone" => self.microphone = value.parse().ok()?,
            "mic_volume" => self.mic_volume = value.parse::<u32>().ok()?.min(100) as u8,
            "auto_discovery" => self.auto_discovery = value.parse().ok()?,
            "latency" => self.latency = parse_latency(value)?,
            // Written by versions that had a film switch and nothing else.
            // Read so upgrading keeps the choice; never written again.
            "film_mode" if value == "true" => self.latency = crate::latency::Profile::Film,
            "film_mode" => {}
            "device_name" => self.device_name = value.to_string(),
            "port" => self.port = value.parse().ok()?,
            _ => return None,
        }
        Some(())
    }
}

const FILE_HEADER: &str =
    "# BigNetScreen settings. Edited by the application; safe to edit by hand.";

fn key_and_value(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.split_once('=')?;
    Some((key.trim(), value.trim()))
}

/// The value `text`, a settings file, gives `key`.
fn value_of<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines()
        .filter_map(key_and_value)
        .find_map(|(name, value)| (name == key).then_some(value))
}

/// The latency profile's name in the settings file.
fn latency_key(profile: crate::latency::Profile) -> &'static str {
    match profile {
        crate::latency::Profile::Low => "low",
        crate::latency::Profile::Responsive => "responsive",
        crate::latency::Profile::Film => "film",
    }
}

fn parse_latency(value: &str) -> Option<crate::latency::Profile> {
    match value {
        "low" => Some(crate::latency::Profile::Low),
        "responsive" => Some(crate::latency::Profile::Responsive),
        "film" => Some(crate::latency::Profile::Film),
        _ => None,
    }
}

/// The custom resolution's bounds, in pixels per side.
pub const MIN_DIMENSION: u32 = 160;
pub const MAX_DIMENSION: u32 = 7680;

/// A custom width or height within the bounds, rounded down to even: the
/// encoders take only even sizes.
pub fn valid_dimension(value: u32) -> u32 {
    value.clamp(MIN_DIMENSION, MAX_DIMENSION) & !1
}

/// The settings in force and whether the file they came from may be replaced.
#[derive(Clone, Default)]
struct Loaded {
    settings: Settings,
    /// The file's lines that set nothing here, saved back with the rest.
    not_understood: String,
    /// When the file was last changed, as of the read or save this holds.
    modified: Option<SystemTime>,
    /// Set when the file exists but could not be read: [`persist`] leaves it
    /// alone, since the settings in force are defaults, not what it holds.
    read_error: Option<std::io::ErrorKind>,
    /// Set while the settings in force are defaults that stand in for a file
    /// that was never read.
    never_read: bool,
    /// Set while the settings in force hold a change the file does not.
    unsaved: bool,
    /// Set when saving that change failed.
    save_failed: bool,
}

impl Loaded {
    /// The settings in force, unless they only stand in for an unread file.
    fn chosen(&self) -> std::io::Result<Settings> {
        match self.read_error {
            Some(kind) if self.never_read => Err(std::io::Error::new(
                kind,
                match path() {
                    Some(path) => format!("{} could not be read: {kind}", path.display()),
                    None => kind.to_string(),
                },
            )),
            _ => Ok(self.settings.clone()),
        }
    }

    /// Puts `settings` in force. A line not understood goes once its setting is
    /// changed here.
    fn choose(&mut self, settings: &Settings) {
        let (before, after) = (self.settings.to_file(), settings.to_file());
        self.drop_settings(|key| value_of(&before, key) != value_of(&after, key));
        self.unsaved = true;
        self.settings = settings.clone();
    }

    /// Puts the defaults in force. Of the lines not understood, only comments
    /// and settings that are not among those here stay.
    fn restore(&mut self) {
        let defaults = Settings::default();
        self.choose(&defaults);
        let known = defaults.to_file();
        self.drop_settings(|key| value_of(&known, key).is_some());
    }

    /// Drops the lines not understood whose key is `dropped`.
    fn drop_settings(&mut self, dropped: impl Fn(&str) -> bool) {
        self.not_understood = self
            .not_understood
            .lines()
            .filter(|line| key_and_value(line).is_none_or(|(key, _)| !dropped(key)))
            .map(|line| format!("{line}\n"))
            .collect();
    }

    /// What a save starting now writes. Until it fails, a file that changes is
    /// its own doing, not another program's edit.
    fn begin_save(&mut self) -> Self {
        self.save_failed = false;
        self.clone()
    }

    /// Notes that `written` is in the file, whose time is `modified`. Whatever
    /// differs from it is still to be saved.
    fn end_save(&mut self, written: &Self, modified: Option<SystemTime>) {
        self.unsaved =
            self.settings != written.settings || self.not_understood != written.not_understood;
        self.modified = modified;
    }
}

static CURRENT: RwLock<Option<Loaded>> = RwLock::new(None);

/// Where the settings file lives.
pub fn path() -> Option<PathBuf> {
    crate::persistence::app_dir(crate::persistence::BaseDir::Config)
        .map(|dir| dir.join("settings.conf"))
}

fn load(path: &Path) -> Loaded {
    // Before the read: a change made during it counts as one made after.
    let modified = modified(path);
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let (settings, not_understood) = Settings::from_file(&text);
            Loaded {
                settings,
                not_understood,
                modified,
                ..Loaded::default()
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Loaded::default(),
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "settings file unreadable; leaving it as it is"
            );
            Loaded {
                read_error: Some(err.kind()),
                never_read: true,
                ..Loaded::default()
            }
        }
    }
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path)
        .and_then(|file| file.modified())
        .ok()
}

fn save(path: &Path, loaded: &Loaded) -> std::io::Result<()> {
    if let Some(kind) = loaded.read_error {
        return Err(std::io::Error::new(
            kind,
            format!(
                "{} could not be read, so it is not replaced",
                path.display()
            ),
        ));
    }
    // The file may hold what another program saved since it was read.
    if !loaded.unsaved {
        return Ok(());
    }
    let text = loaded.settings.to_file() + &loaded.not_understood;
    crate::persistence::write_private(path, text.as_bytes())
}

fn current_loaded() -> Loaded {
    if let Some(loaded) = CURRENT
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
    {
        return loaded.clone();
    }
    // Read under the lock, so a change made meanwhile is not replaced by what
    // the file held before it.
    let mut current = CURRENT.write().unwrap_or_else(PoisonError::into_inner);
    current.get_or_insert_with(load_current).clone()
}

/// The file as it is, with the latency profile, which the pipeline reads from
/// a module of its own, brought in step.
fn load_current() -> Loaded {
    let loaded = path().map_or_else(Loaded::default, |path| load(&path));
    crate::latency::set(loaded.settings.latency);
    loaded
}

/// The settings in force, reading the file on first use.
///
/// A file that exists but cannot be read gives the defaults for this run, and
/// [`persist`] refuses to write over it until a [`reload`] reads it.
pub fn current() -> Settings {
    current_loaded().settings
}

/// Re-reads the file, discarding whatever this process had cached.
///
/// [`current`] answers from the cache and never looks at the disk again, which
/// suits a process that owns its preferences. The session service is told
/// when the window changed them, and reloads with this, latency profile
/// included. A file that cannot be read leaves the settings in force as they
/// are: the defaults send sound the person may have turned off.
///
/// # Errors
///
/// The file could not be read this time nor any time before, so the settings in
/// force are defaults the person did not choose.
pub fn reload() -> std::io::Result<Settings> {
    let mut current = CURRENT.write().unwrap_or_else(PoisonError::into_inner);
    let loaded = match (current.take(), path()) {
        (Some(in_force), Some(path)) => unless_unreadable(load(&path), in_force),
        _ => load_current(),
    };
    crate::latency::set(loaded.settings.latency);
    current.insert(loaded).chosen()
}

/// [`reload`], keeping a change made here that is still to be saved: for a
/// process that shows the settings while another may edit the file.
///
/// A file that cannot be read leaves the settings in force as they are. One
/// that could not be read before and can be now, or that changed since a save
/// failed, wins over the changes made here, which [`persist`] did not save.
pub fn refresh() -> Settings {
    let mut current = CURRENT.write().unwrap_or_else(PoisonError::into_inner);
    let loaded = match (current.take(), path()) {
        (Some(in_force), Some(path)) => refreshed(in_force, &path),
        _ => load_current(),
    };
    crate::latency::set(loaded.settings.latency);
    current.insert(loaded).settings.clone()
}

fn refreshed(in_force: Loaded, path: &Path) -> Loaded {
    // Before the read: recording its failure would stop the save under way.
    let edited_since = in_force.save_failed && modified(path) != in_force.modified;
    if in_force.unsaved && in_force.read_error.is_none() && !edited_since {
        return in_force;
    }
    unless_unreadable(load(path), in_force)
}

fn unless_unreadable(file: Loaded, in_force: Loaded) -> Loaded {
    if file.read_error.is_some() {
        Loaded {
            read_error: file.read_error,
            ..in_force
        }
    } else {
        file
    }
}

/// Applies new settings to the running process without touching the disk.
///
/// For callers that write on their own schedule: the preferences page
/// coalesces a slider's stream of values into one [`persist`] instead of a
/// write per pixel of movement.
///
/// Settings equal to those in force are to be saved too: the file may hold
/// others.
pub fn set_in_memory(settings: &Settings) {
    let mut current = CURRENT.write().unwrap_or_else(PoisonError::into_inner);
    let loaded = current.get_or_insert_with(load_current);
    loaded.choose(settings);
    crate::latency::set(settings.latency);
}

/// [`set_in_memory`] with the defaults, which also replace a value of these
/// settings that was not understood.
pub fn restore_defaults() {
    let mut current = CURRENT.write().unwrap_or_else(PoisonError::into_inner);
    let loaded = current.get_or_insert_with(load_current);
    loaded.restore();
    crate::latency::set(loaded.settings.latency);
}

/// Saves the latest in-memory settings, writing only when some are unsaved,
/// and returns those now saved, as far as this process knows.
/// Blocking: call off the GUI thread.
/// Serializing before reading prevents a delayed writer restoring old values.
///
/// # Errors
///
/// No configuration directory, a settings file that existed but could not be
/// read when it was loaded, or the write failing.
pub fn persist() -> std::io::Result<Settings> {
    static WRITER: Mutex<()> = Mutex::new(());
    let _writer = WRITER.lock().unwrap_or_else(|err| err.into_inner());
    let path = path().ok_or_else(|| std::io::Error::other("no configuration directory"))?;
    let written = CURRENT
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(load_current)
        .begin_save();
    let saved = save(&path, &written);
    if let Some(loaded) = CURRENT
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .as_mut()
    {
        loaded.save_failed = saved.is_err();
        if saved.is_ok() && written.unsaved {
            loaded.end_save(&written, modified(&path));
        }
    }
    saved.map(|()| written.settings)
}

#[cfg(test)]
mod tests;
