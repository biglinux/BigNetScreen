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
    /// Wi-Fi Direct only (Miracast).
    Miracast,
    /// Network receivers only (Chromecast, DLNA and AirPlay discovery).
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
    /// `None`, with nothing changed, when there is no such setting or it takes
    /// no such value.
    fn read_key(&mut self, key: &str, value: &str) -> Option<()> {
        match key {
            "protocol" => self.protocol = Protocol::parse(value)?,
            "quality" => self.quality = Quality::parse(value)?,
            "custom_width" => self.custom_width = valid_dimension(value.parse().ok()?),
            "custom_height" => self.custom_height = valid_dimension(value.parse().ok()?),
            "fps" => self.fps = value.parse::<u32>().ok()?.clamp(1, 60),
            "hardware_encoding" => self.hardware_encoding = value.parse().ok()?,
            "system_audio" => self.system_audio = value.parse().ok()?,
            "virtual_audio" => self.virtual_audio = value.parse().ok()?,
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
    /// The settings in force, unless they only stand in for an unread file, or
    /// for a choice of sound it words in a way not understood.
    fn chosen(&self) -> std::io::Result<Settings> {
        for key in ["system_audio", "virtual_audio"] {
            if value_of(&self.not_understood, key).is_some() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("{key} is neither true nor false in the settings file"),
                ));
            }
        }
        match self.read_error {
            Some(kind) if self.never_read => Err(std::io::Error::new(
                kind,
                "the settings file could not be read",
            )),
            _ => Ok(self.settings.clone()),
        }
    }

    /// Puts `settings` in force. A line not understood goes once its setting is
    /// chosen here, by a change or by restoring the settings already in force.
    fn choose(&mut self, settings: &Settings) {
        let (before, after) = (self.settings.to_file(), settings.to_file());
        let restored = before == after;
        let kept = |line: &&str| {
            let Some((key, _)) = key_and_value(line) else {
                return true;
            };
            let chosen = value_of(&after, key);
            chosen.is_none() || (!restored && chosen == value_of(&before, key))
        };
        self.not_understood = self
            .not_understood
            .lines()
            .filter(kept)
            .map(|line| format!("{line}\n"))
            .collect();
        self.unsaved = true;
        self.settings = settings.clone();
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
/// Settings equal to those in force are to be saved too: restoring the defaults
/// replaces whatever the file holds.
pub fn set_in_memory(settings: &Settings) {
    let mut current = CURRENT.write().unwrap_or_else(PoisonError::into_inner);
    let loaded = current.get_or_insert_with(load_current);
    loaded.choose(settings);
    crate::latency::set(settings.latency);
}

/// Saves the latest in-memory settings, writing only when some are unsaved.
/// Blocking: call off the GUI thread.
/// Serializing before reading prevents a delayed writer restoring old values.
///
/// # Errors
///
/// No configuration directory, a settings file that existed but could not be
/// read when it was loaded, or the write failing.
pub fn persist() -> std::io::Result<()> {
    static WRITER: Mutex<()> = Mutex::new(());
    let _writer = WRITER.lock().unwrap_or_else(|err| err.into_inner());
    let path = path().ok_or_else(|| std::io::Error::other("no configuration directory"))?;
    let written = current_loaded();
    let saved = save(&path, &written);
    if let Some(loaded) = CURRENT
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .as_mut()
    {
        loaded.save_failed = saved.is_err();
        if saved.is_ok() && written.unsaved {
            loaded.unsaved = loaded.settings != written.settings;
            loaded.modified = modified(&path);
        }
    }
    saved
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Settings {
        Settings::from_file(text).0
    }

    #[test]
    fn reload_bypasses_the_cache() {
        // The service's whole relationship with the preferences file. The
        // sentinel is a name no file on any machine holds, so the assertion
        // holds whatever the person running the tests has configured.
        let _lock = crate::latency::exclusive();
        let restore = current();
        const SENTINEL: &str = "cache-only-never-written-to-any-file";
        set_in_memory(&Settings {
            device_name: SENTINEL.into(),
            ..restore
        });
        assert_eq!(current().device_name, SENTINEL);
        assert_eq!(refresh().device_name, SENTINEL, "unsaved, so kept");
        assert_ne!(reload().unwrap().device_name, SENTINEL);
        set_in_memory(&restore);
    }

    #[test]
    fn edited_file_is_taken_up() {
        let path = std::env::temp_dir().join(format!("nd-settings-{}", std::process::id()));
        let in_force = |unsaved, read_error| Loaded {
            settings: Settings {
                device_name: "Mine".into(),
                ..Default::default()
            },
            read_error,
            unsaved,
            ..Default::default()
        };
        let name = |loaded: Loaded| (loaded.settings.device_name, loaded.read_error);
        let unreadable = Some(std::io::ErrorKind::IsADirectory);

        std::fs::write(&path, "device_name = File\n").unwrap();
        let edited = [(false, None), (true, unreadable), (true, None)]
            .map(|(unsaved, error)| name(refreshed(in_force(unsaved, error), &path)));
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let kept = [(false, None), (true, unreadable), (true, None)]
            .map(|(unsaved, error)| name(refreshed(in_force(unsaved, error), &path)));
        std::fs::remove_dir(&path).unwrap();

        assert_eq!(edited, ["File", "File", "Mine"].map(|n| (n.into(), None)));
        let errors = [unreadable, unreadable, None];
        assert_eq!(kept, errors.map(|error| ("Mine".into(), error)));
    }

    #[test]
    fn file_edited_after_failed_save_wins() {
        let path = std::env::temp_dir().join(format!("nd-settings-late-{}", std::process::id()));
        std::fs::write(&path, "device_name = File\n").unwrap();
        let in_force = |modified| Loaded {
            settings: read("device_name = Mine"),
            modified,
            unsaved: true,
            save_failed: true,
            ..Default::default()
        };
        let untouched = refreshed(in_force(modified(&path)), &path);
        let edited = refreshed(in_force(Some(SystemTime::UNIX_EPOCH)), &path);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(untouched.settings.device_name, "Mine");
        assert_eq!(edited.settings.device_name, "File");
    }

    #[test]
    fn newer_versions_keys_survive_a_save() {
        let path = std::env::temp_dir().join(format!("nd-settings-newer-{}", std::process::id()));
        let newer = "# Mine\nfps = 60\nfilm_mode = true\nfuture_option = 7\nquality = 8k\n";
        std::fs::write(&path, newer).unwrap();
        let mut loaded = load(&path);
        let chosen = Settings {
            fps: 24,
            ..loaded.settings.clone()
        };
        loaded.choose(&chosen);
        save(&path, &loaded).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(read(&text), chosen);
        for kept in [
            "# Mine\n",
            "future_option = 7\n",
            "quality = 8k\n",
            FILE_HEADER,
        ] {
            assert_eq!(text.matches(kept).count(), 1, "{kept}");
        }
        assert!(!text.contains("film_mode"), "{text}");
    }

    #[test]
    fn misworded_sound_choice_is_unknown() {
        for (text, understood) in [
            ("system_audio = off", false),
            ("virtual_audio = yes", false),
            ("# system_audio = off", true),
            ("microphone = no", true),
        ] {
            let (settings, not_understood) = Settings::from_file(text);
            let loaded = Loaded {
                settings: settings.clone(),
                not_understood,
                ..Default::default()
            };
            assert_eq!(loaded.chosen().is_ok(), understood, "{text}");
            let other_change = Settings {
                fps: 24,
                ..settings.clone()
            };
            let sound_change = Settings {
                system_audio: !settings.system_audio,
                virtual_audio: !settings.virtual_audio,
                ..settings.clone()
            };
            for (change, settled) in [
                (other_change, understood),
                (sound_change, true),
                (settings, true),
            ] {
                let mut changed = loaded.clone();
                changed.choose(&change);
                assert_eq!(changed.chosen().is_ok(), settled, "{text}: {change:?}");
            }
        }
    }

    #[test]
    fn file_never_read_leaves_choices_unknown() {
        // A folder in the file's place: it exists and cannot be read as text.
        let unreadable = load(&std::env::temp_dir());
        assert!(unreadable.chosen().is_err());
        let still = refreshed(unreadable, &std::env::temp_dir());
        assert!(still.chosen().is_err());
        let read_before = Loaded {
            settings: read("system_audio = false"),
            ..Default::default()
        };
        let kept = refreshed(read_before, &std::env::temp_dir());
        assert!(!kept.chosen().unwrap().system_audio);
        assert!(load(std::path::Path::new("/nonexistent")).chosen().is_ok());
    }

    #[test]
    fn custom_resolution_is_bounded() {
        let settings = read("quality=custom\ncustom_width=3441\ncustom_height=1441");
        assert_eq!(settings.resolution_limit(), (3440, 1440));
        assert_eq!(read(&settings.to_file()), settings);
        assert_eq!(
            read("quality=custom\ncustom_width=0\ncustom_height=99999").resolution_limit(),
            (160, 7680)
        );
        assert_eq!(read("quality=1200p").resolution_limit(), (1920, 1200));
        assert_eq!(read("quality=high").resolution_limit(), (1920, 1080));
    }

    #[test]
    fn hardware_encoding_off_persists() {
        let off = Settings {
            hardware_encoding: false,
            ..Default::default()
        };
        assert!(!read(&off.to_file()).hardware_encoding);
        // And a file from before this key existed keeps the acceleration.
        assert!(read("fps = 30").hardware_encoding);
    }

    #[test]
    fn settings_round_trip() {
        let settings = Settings {
            protocol: Protocol::Miracast,
            quality: Quality::Medium,
            fps: 60,
            system_audio: false,
            virtual_audio: true,
            microphone: true,
            mic_volume: 42,
            auto_discovery: false,
            latency: crate::latency::Profile::Film,
            device_name: "Tales' laptop".to_string(),
            port: 31789,
            custom_width: 1920,
            custom_height: 1080,
            // Every field here is away from its default on purpose: the round
            // trip only proves anything for a value the parser had to read.
            hardware_encoding: false,
        };
        assert_eq!(read(&settings.to_file()), settings);
    }

    #[test]
    fn latency_profiles_round_trip() {
        for latency in [
            crate::latency::Profile::Low,
            crate::latency::Profile::Responsive,
            crate::latency::Profile::Film,
        ] {
            let settings = Settings {
                latency,
                ..Settings::default()
            };
            assert_eq!(read(&settings.to_file()).latency, latency);
        }
    }

    #[test]
    fn upgrade_keeps_film_switch_choice() {
        // Older files carry a `film_mode` boolean; someone who had turned it
        // on keeps the film profile.
        assert_eq!(
            read("film_mode = true").latency,
            crate::latency::Profile::Film
        );
        // And "off" was the default, which is what the default still is.
        assert_eq!(
            read("film_mode = false").latency,
            Settings::default().latency
        );
        // A hand-edited typo keeps the default rather than inventing a feel.
        assert_eq!(
            read("latency = fastest").latency,
            Settings::default().latency
        );
    }

    #[test]
    fn broken_file_still_loads() {
        // Everything that could come out of a hand-edited file: an unknown key,
        // a value of the wrong type, a stray line, a comment.
        let text = "# comment\n\
                    protocol = telepathy\n\
                    fps = plenty\n\
                    mic_volume = 900\n\
                    nonsense\n\
                    future_option = 7\n\
                    quality = medium\n";
        let settings = read(text);
        assert_eq!(settings.protocol, Protocol::Auto, "unparseable → default");
        assert_eq!(settings.fps, Settings::default().fps);
        assert_eq!(settings.mic_volume, 100, "clamped, not rejected");
        assert_eq!(settings.quality, Quality::Medium, "the valid key survives");
    }

    #[test]
    fn the_frame_rate_cannot_be_absurd() {
        // A hand-edited 240 would be asked of the encoder verbatim and produce
        // a stream no receiver accepts.
        assert_eq!(read("fps = 240").fps, 60);
        assert_eq!(read("fps = 0").fps, 1);
    }

    #[test]
    fn quality_steps_strictly_shrink() {
        // A "lower" quality that enlarged one side would cost bandwidth
        // instead of saving it, and a step that repeated the one above would
        // be a choice with no effect.
        let ladder = [
            Quality::Max,
            Quality::Ultra,
            Quality::High,
            Quality::Medium,
            Quality::Low,
        ];
        for pair in ladder.windows(2) {
            let (aw, ah) = pair[0].resolution();
            let (bw, bh) = pair[1].resolution();
            assert!(bw < aw && bh < ah, "{:?} vs {:?}", pair[0], pair[1]);
        }
    }

    #[test]
    fn every_quality_survives_the_file() {
        for quality in [
            Quality::Max,
            Quality::Ultra,
            Quality::High,
            Quality::Medium,
            Quality::Low,
            Quality::HdPlus,
            Quality::Wxga,
            Quality::Wuxga,
            Quality::Wqxga,
            Quality::Ultrawide,
            Quality::Custom,
        ] {
            let written = Settings {
                quality,
                ..Default::default()
            };
            assert_eq!(read(&written.to_file()).quality, quality);
        }
    }

    #[test]
    fn unreadable_switch_keeps_default() {
        let settings = read(
            "system_audio = yes\nhardware_encoding = on\nauto_discovery = TRUE\nmicrophone = 1\nvirtual_audio = true",
        );
        assert_eq!(
            settings,
            Settings {
                virtual_audio: true,
                ..Default::default()
            }
        );
    }

    #[test]
    fn name_writes_no_other_key() {
        let settings = Settings {
            device_name: "TV\r\nport = 1".to_string(),
            ..Default::default()
        };
        let read = read(&settings.to_file());
        assert_eq!(read.port, 0);
        assert_eq!(read.device_name, "TV  port = 1");
    }

    #[test]
    fn change_keeps_unread_file_protected() {
        let _exclusive = crate::latency::exclusive();
        let restore = CURRENT.read().unwrap().clone();
        *CURRENT.write().unwrap() = Some(Loaded {
            settings: Settings::default(),
            read_error: Some(std::io::ErrorKind::PermissionDenied),
            ..Default::default()
        });
        set_in_memory(&Settings::default());
        let kept = current_loaded();
        *CURRENT.write().unwrap() = restore;
        assert_eq!(kept.read_error, Some(std::io::ErrorKind::PermissionDenied));
        assert!(kept.unsaved, "restored defaults still go to the file");
    }

    #[test]
    fn blank_name_falls_back() {
        let settings = Settings {
            device_name: "   ".to_string(),
            ..Default::default()
        };
        assert!(
            !settings.display_name().is_empty(),
            "blank must fall back, never show an empty name on the receiver"
        );
        let named = Settings {
            device_name: " Studio TV ".to_string(),
            ..Default::default()
        };
        assert_eq!(named.display_name(), "Studio TV");
    }

    #[test]
    fn saved_settings_leave_the_file_alone() {
        let path = std::env::temp_dir().join(format!("nd-settings-saved-{}", std::process::id()));
        let edited = "auto_discovery = false\n";
        std::fs::write(&path, edited).unwrap();
        let mut loaded = Loaded::default();
        save(&path, &loaded).unwrap();
        let left = std::fs::read_to_string(&path).unwrap();
        loaded.unsaved = true;
        save(&path, &loaded).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(left, edited);
        assert_eq!(read(&written), loaded.settings);
        assert!(read(&written).auto_discovery);
    }

    #[test]
    fn unreadable_file_never_replaced() {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let dir =
            std::env::temp_dir().join(format!("nd-settings-unreadable-{}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();

        let missing = dir.join("missing.conf");
        let mut loaded = load(&missing);
        assert!(loaded.read_error.is_none(), "a missing file is a first run");
        loaded.unsaved = true;
        save(&missing, &loaded).unwrap();
        assert!(missing.exists());

        let invalid_utf8 = dir.join("invalid.conf");
        std::fs::write(&invalid_utf8, b"device_name = \xff\xfe\n").unwrap();
        let no_permission = dir.join("locked.conf");
        std::fs::write(&no_permission, b"device_name = mine\n").unwrap();
        std::fs::set_permissions(&no_permission, std::fs::Permissions::from_mode(0o000)).unwrap();
        let directory = dir.join("directory.conf");
        std::fs::create_dir(&directory).unwrap();

        for path in [&invalid_utf8, &no_permission, &directory] {
            if path == &no_permission && std::fs::File::open(path).is_ok() {
                eprintln!(
                    "{}: mode 000 is readable here (root), row not run",
                    path.display()
                );
                continue;
            }
            let loaded = load(path);
            let name = path.display();
            assert!(loaded.read_error.is_some(), "{name}: read error kept");
            assert_eq!(loaded.settings, Settings::default(), "{name}: usable");
            assert!(save(path, &loaded).is_err(), "{name}: save refused");
        }

        std::fs::set_permissions(&no_permission, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            std::fs::read(&no_permission).unwrap(),
            b"device_name = mine\n"
        );
        assert_eq!(
            std::fs::read(&invalid_utf8).unwrap(),
            b"device_name = \xff\xfe\n"
        );
        assert!(directory.is_dir());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
