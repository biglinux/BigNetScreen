use super::*;
use crate::test_support::ran_alone;

/// Serializes the tests that change the settings in force, which are one per
/// process. They are loaded before the lock is handed out, so a test that reads
/// them without it never loads the file in the middle of another.
pub(crate) fn exclusive() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    let guard = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    current();
    guard
}

pub(crate) fn choose_latency(latency: crate::latency::Profile) {
    set_in_memory(&Settings {
        latency,
        ..current()
    });
}

fn read(text: &str) -> Settings {
    Settings::from_file(text).0
}

#[test]
fn reload_bypasses_the_cache() {
    // The service's whole relationship with the preferences file. The
    // sentinel is a name no file on any machine holds, so the assertion
    // holds whatever the person running the tests has configured.
    let _lock = exclusive();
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
    let mut saving = in_force(Some(SystemTime::UNIX_EPOCH));
    saving.begin_save();
    let saved_again = refreshed(saving, &path);
    std::fs::remove_file(&path).unwrap();
    assert_eq!(untouched.settings.device_name, "Mine");
    assert_eq!(edited.settings.device_name, "File");
    assert_eq!(saved_again.settings.device_name, "Mine");
}

#[test]
fn newer_versions_keys_survive_a_save() {
    let path = std::env::temp_dir().join(format!("nd-settings-newer-{}", std::process::id()));
    let newer = "# Mine\nfps = 60\nfilm_mode = true\nfuture_option = 7\nquality = 8k\nsystem_audio = hdmi\n";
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
        "system_audio = hdmi\n",
        FILE_HEADER,
    ] {
        assert_eq!(text.matches(kept).count(), 1, "{kept}");
    }
    assert!(!text.contains("film_mode"), "{text}");
}

#[test]
fn restore_replaces_unclear_values() {
    let (settings, not_understood) =
        Settings::from_file("# Mine\nquality = 8k\nvirtual_audio = yes\nfuture_option = 7\n");
    let mut loaded = Loaded {
        settings,
        not_understood,
        ..Default::default()
    };
    loaded.restore();
    assert_eq!(loaded.settings, Settings::default());
    assert_eq!(loaded.not_understood, "# Mine\nfuture_option = 7\n");
}

#[test]
fn restore_outlasts_an_older_save() {
    let (settings, not_understood) = Settings::from_file("quality = 8k\n");
    let mut loaded = Loaded {
        settings,
        not_understood,
        ..Default::default()
    };
    let written = loaded.begin_save();
    loaded.restore();
    assert_eq!(loaded.settings, written.settings, "it reads as the default");
    loaded.end_save(&written, None);
    assert!(loaded.unsaved);
}

#[test]
fn unclear_sound_choice_sends_less() {
    for (text, sound) in [
        ("system_audio = off", (false, false)),
        ("virtual_audio = yes", (true, true)),
        ("# system_audio = off", (true, false)),
    ] {
        let settings = read(text);
        let read = (settings.system_audio, settings.virtual_audio);
        assert_eq!(read, sound, "{text}");
    }
}

#[test]
fn changed_setting_replaces_its_line() {
    let (settings, not_understood) = Settings::from_file("quality = 8k");
    let mut loaded = Loaded {
        settings: settings.clone(),
        not_understood,
        ..Default::default()
    };
    loaded.choose(&settings);
    assert_eq!(loaded.not_understood, "quality = 8k\n");
    loaded.choose(&Settings {
        quality: Quality::Low,
        ..settings
    });
    assert!(loaded.not_understood.is_empty());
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
        custom_width: 2560,
        custom_height: 1600,
        // Every field here is away from its default on purpose: the round
        // trip only proves anything for a value the parser had to read.
        hardware_encoding: false,
    };
    assert_eq!(read(&settings.to_file()), settings);
}

#[test]
fn every_protocol_survives_the_file() {
    for protocol in [Protocol::Auto, Protocol::Miracast, Protocol::Cast] {
        let written = Settings {
            protocol,
            ..Default::default()
        };
        assert_eq!(read(&written.to_file()).protocol, protocol);
    }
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
    assert_eq!(settings.protocol, Protocol::Auto, "unparsable → default");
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
    let settings =
        read("hardware_encoding = on\nauto_discovery = TRUE\nmicrophone = 1\nvirtual_audio = true");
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
    let _exclusive = exclusive();
    let restore = CURRENT.read().unwrap().clone();
    *CURRENT.write().unwrap() = Some(Loaded {
        settings: Settings::default(),
        read_error: Some(std::io::ErrorKind::PermissionDenied),
        ..Default::default()
    });
    set_in_memory(&Settings::default());
    let kept = std::mem::replace(&mut *CURRENT.write().unwrap(), restore).unwrap();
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
    let dir = std::env::temp_dir().join(format!("nd-settings-unreadable-{}", std::process::id()));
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

#[test]
fn choices_are_saved_and_read_again() {
    use std::os::unix::fs::PermissionsExt;
    if ran_alone("settings::tests::choices_are_saved_and_read_again", &[]) {
        return;
    }
    let chosen = Settings {
        fps: 24,
        system_audio: false,
        ..current()
    };
    let path = path().unwrap();
    set_in_memory(&chosen);
    assert!(
        !path.exists(),
        "a slider's values are not written one by one"
    );
    assert_eq!(persist().unwrap(), chosen);
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(read(&text), chosen);
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    let edited = text.replace("fps = 24", "fps = 50");
    std::fs::write(&path, &edited).unwrap();
    assert_eq!(current().fps, 24);
    assert_eq!(reload().unwrap().fps, 50);
    persist().unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);

    restore_defaults();
    persist().unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(read(&text), Settings::default());
}

#[test]
fn failed_save_is_tried_again() {
    if ran_alone("settings::tests::failed_save_is_tried_again", &[]) {
        return;
    }
    let chosen = Settings {
        fps: 24,
        ..current()
    };
    set_in_memory(&chosen);
    let folder = path().unwrap().parent().unwrap().to_path_buf();
    std::fs::create_dir_all(folder.parent().unwrap()).unwrap();
    std::fs::write(&folder, "").unwrap();
    assert!(persist().is_err());
    assert_eq!(current(), chosen);
    std::fs::remove_file(&folder).unwrap();
    persist().unwrap();
    assert_eq!(reload().unwrap(), chosen);
}
