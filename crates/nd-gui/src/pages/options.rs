//! The choices made before sharing, as rows of the sidebar: what to share,
//! the sound, the microphone, the picture and the delay.
//!
//! Each row shows its value and opens a card with the choices beside it
//! ([`big_gtk_kit::hover_card`]), on the window's overlay. The settings
//! page persists them: a change goes out as a whole [`Settings`], and the
//! saved value comes back through [`OptionsMsg::Settings`].

use relm4::adw::{self, prelude::*};
use relm4::gtk;
use relm4::prelude::*;

use nd_core::capture::SourceType;
use nd_core::latency::Profile;
use nd_core::settings::{self, Quality, Settings};

use crate::tr;
use big_gtk_kit::hover_card::{CardEvent, HoverCards};
use big_gtk_kit::side_card::{self, CARD_WIDTH};

/// What the receiver will show.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Share {
    #[default]
    Screen,
    Window,
    Extra,
    /// Photos, videos and music played by the receiver itself.
    Files,
}

impl Share {
    /// The capture behind this choice; files are not captured.
    pub fn source(self) -> Option<SourceType> {
        match self {
            Share::Screen => Some(SourceType::Monitor),
            Share::Window => Some(SourceType::Window),
            Share::Extra => Some(SourceType::Virtual),
            Share::Files => None,
        }
    }

    fn label(self) -> String {
        match self {
            Share::Screen => tr!("Whole screen"),
            Share::Window => tr!("A window"),
            Share::Extra => tr!("Extra screen"),
            Share::Files => tr!("Files"),
        }
    }
}

/// Which sound goes with the picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sound {
    Off,
    All,
    Routed,
}

impl Sound {
    fn of(settings: &Settings) -> Self {
        match (settings.system_audio, settings.virtual_audio) {
            (false, _) => Sound::Off,
            (true, false) => Sound::All,
            (true, true) => Sound::Routed,
        }
    }
}

/// The resolution choices, largest first and the custom size last.
const QUALITIES: [Quality; 11] = [
    Quality::Max,
    Quality::Ultrawide,
    Quality::Wqxga,
    Quality::Ultra,
    Quality::Wuxga,
    Quality::High,
    Quality::HdPlus,
    Quality::Wxga,
    Quality::Medium,
    Quality::Low,
    Quality::Custom,
];

const FRAME_RATES: [u32; 5] = [24, 25, 30, 50, 60];

/// One sidebar row and the card it opens.
struct Row {
    row: gtk::ListBoxRow,
    value: gtk::Label,
    /// Why the row does not apply, shown in place of the value.
    reason: gtk::Label,
    /// The same reason, in the card above its choices.
    notice: gtk::Label,
    /// Takes the focus for the notice: a label that cannot be selected refuses it.
    notice_focus: gtk::Box,
    /// The card's choices, which cannot be picked while the row does not apply.
    choices: gtk::Widget,
    /// The card: the description and the choices, held to the card's width.
    card: adw::Clamp,
}

impl Row {
    /// Shows `reason` in place of the value when the row does not apply, and
    /// `notice` in the card.
    fn explain(&self, reason: Option<&String>, notice: Option<&String>) {
        if let Some(reason) = reason {
            self.reason.set_label(reason);
        }
        if let Some(notice) = notice {
            self.notice.set_label(notice);
        }
        // The row stays usable so its card still opens and says why; a
        // disabled row would dim the reason past reading.
        self.choices.set_sensitive(reason.is_none());
        self.notice_focus.set_visible(notice.is_some());
        self.value.set_visible(reason.is_none());
        self.reason.set_visible(reason.is_some());
        let description = match reason {
            Some(reason) => reason.as_str().into(),
            None => self.value.label(),
        };
        self.row
            .update_property(&[gtk::accessible::Property::Description(&description)]);
    }
}

/// A card's choices, each tile standing for one value.
struct Tiles<T>(Vec<(T, gtk::CheckButton)>);

impl<T: Copy + PartialEq + 'static> Tiles<T> {
    /// Tiles for `choices`, each sending `message` with its value when picked.
    fn new(
        choices: impl IntoIterator<Item = (T, String, String)>,
        sender: &ComponentSender<OptionsPanel>,
        message: fn(T) -> OptionsMsg,
    ) -> Self {
        let mut tiles = Vec::new();
        let mut first: Option<gtk::CheckButton> = None;
        for (value, name, detail) in choices {
            let tile = side_card::tile(&name, &detail);
            tile.set_group(first.as_ref());
            first.get_or_insert_with(|| tile.clone());
            let input = sender.input_sender().clone();
            tile.connect_toggled(move |tile| {
                if tile.is_active() {
                    input.emit(message(value));
                }
            });
            tiles.push((value, tile));
        }
        Self(tiles)
    }

    /// Marks the tile for `value`. The `toggled` it emits comes back as a
    /// message for the value already held, which changes nothing.
    fn show(&self, value: T) {
        if let Some((_, tile)) = self.0.iter().find(|(v, _)| *v == value) {
            tile.set_active(true);
        }
    }

    fn get(&self, value: T) -> Option<&gtk::CheckButton> {
        self.0
            .iter()
            .find(|(v, _)| *v == value)
            .map(|(_, tile)| tile)
    }

    fn column(&self) -> gtk::Box {
        let column = gtk::Box::new(gtk::Orientation::Vertical, 6);
        for (_, tile) in &self.0 {
            column.append(tile);
        }
        column
    }
}

pub struct OptionsPanel {
    settings: Settings,
    share: Share,
    virtual_available: bool,
    /// A share is running: it keeps the sound it started with.
    pub(crate) sharing: bool,
    rows: [Row; 5],
    cards: HoverCards,
    share_card: ShareCard,
    sound_card: SoundCard,
    microphone_card: MicrophoneCard,
    quality_card: QualityCard,
    delay_tiles: Tiles<Profile>,
}

#[derive(Debug)]
pub enum OptionsMsg {
    /// The settings as saved, after a change from here or elsewhere.
    Settings(Settings),
    VirtualAvailable(bool),
    /// Whether a share is running.
    Sharing(bool),
    Card(CardEvent),
    Share(Share),
    Sound(Sound),
    Microphone(bool),
    MicVolume(u8),
    Quality(Quality),
    Width(u32),
    Height(u32),
    Fps(u32),
    Delay(Profile),
    OpenSound,
}

#[derive(Debug)]
pub enum OptionsOutput {
    Share(Share),
    Settings(Settings),
}

#[relm4::component(pub)]
impl Component for OptionsPanel {
    /// The window's overlay, where the cards open.
    type Init = gtk::Overlay;
    type Input = OptionsMsg;
    type Output = OptionsOutput;
    type CommandOutput = ();

    view! {
        gtk::ScrolledWindow {
            set_hscrollbar_policy: gtk::PolicyType::Never,
            set_vexpand: true,

            gtk::Box {
                set_orientation: gtk::Orientation::Vertical,
                set_margin_all: 12,
                set_spacing: 6,

                #[name = "list"]
                gtk::ListBox {
                    set_selection_mode: gtk::SelectionMode::None,
                    add_css_class: "boxed-list",
                    add_css_class: "options-list",
                    connect_row_activated[sender] => move |_, row| open_card(row, &sender),
                },
                gtk::Label {
                    set_label: &tr!("Audio"),
                    set_xalign: 0.0,
                    set_margin_top: 12,
                    set_margin_start: 6,
                    add_css_class: "heading",
                },
                #[name = "sound_list"]
                gtk::ListBox {
                    set_selection_mode: gtk::SelectionMode::None,
                    add_css_class: "boxed-list",
                    add_css_class: "options-list",
                    connect_row_activated[sender] => move |_, row| open_card(row, &sender),
                },
            },
        }
    }

    fn init(
        layer: Self::Init,
        root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let widgets = view_output!();

        let share_card = ShareCard::new(&sender);
        let sound_card = SoundCard::new(&sender);
        let microphone_card = MicrophoneCard::new(&sender);
        let quality_card = QualityCard::new(&sender);
        let delay_tiles = Tiles::new(
            [
                (
                    Profile::Low,
                    tr!("Low"),
                    tr!("For using the computer on the big screen"),
                ),
                (Profile::Responsive, tr!("Balanced"), tr!("The default")),
                (Profile::Film, tr!("Film"), tr!("Smoothest, for watching")),
            ],
            &sender,
            OptionsMsg::Delay,
        );

        let rows = rows(
            &share_card,
            &sound_card,
            &microphone_card,
            &quality_card,
            &delay_tiles,
        );
        // The picture's settings, then the sound's, as the sidebar groups
        // them; a row is found by its name, its place in `rows`.
        for (index, row) in rows.iter().enumerate() {
            row.row.set_widget_name(&index.to_string());
            match index {
                1 | 2 => widgets.sound_list.append(&row.row),
                _ => widgets.list.append(&row.row),
            }
        }
        let input = sender.input_sender().clone();
        let cards = HoverCards::new(
            &layer,
            rows.iter().map(|row| row.row.clone().upcast()).collect(),
            rows.iter().map(|row| row.card.clone().upcast()).collect(),
            move |event| input.emit(OptionsMsg::Card(event)),
        );
        // A scrolled sidebar moves the rows out from under their card.
        let input = sender.input_sender().clone();
        root.vadjustment()
            .connect_value_changed(move |_| input.emit(OptionsMsg::Card(CardEvent::Close)));
        // So does a narrow window's sidebar as it closes.
        let input = sender.input_sender().clone();
        root.connect_unmap(move |_| input.emit(OptionsMsg::Card(CardEvent::Close)));

        let model = OptionsPanel {
            settings: settings::current(),
            share: Share::Screen,
            virtual_available: false,
            sharing: false,
            rows,
            cards,
            share_card,
            sound_card,
            microphone_card,
            quality_card,
            delay_tiles,
        };
        model.show();
        ComponentParts { model, widgets }
    }

    fn update(&mut self, message: Self::Input, sender: ComponentSender<Self>, root: &Self::Root) {
        let before = self.settings.clone();
        match message {
            OptionsMsg::Settings(settings) => {
                if settings == self.settings {
                    return;
                }
                self.settings = settings;
                self.show();
                return;
            }
            OptionsMsg::VirtualAvailable(available) => {
                self.virtual_available = available;
                // A choice the desktop does not offer falls back to the one
                // that always works.
                if !available && self.share == Share::Extra {
                    self.share = Share::Screen;
                    let _ = sender.output(OptionsOutput::Share(self.share));
                }
                self.show();
                return;
            }
            OptionsMsg::Sharing(sharing) => {
                self.sharing = sharing;
                self.show();
                return;
            }
            OptionsMsg::Card(event) => {
                if self.cards.handle(event) {
                    self.focus_choice();
                }
                return;
            }
            OptionsMsg::Share(share) => {
                if share != self.share {
                    self.share = share;
                    let _ = sender.output(OptionsOutput::Share(share));
                    self.show();
                }
                return;
            }
            OptionsMsg::OpenSound => {
                open_sound_settings(root);
                return;
            }
            // The tile `show` marked: `virtual_audio` keeps its value while
            // the sound is off.
            OptionsMsg::Sound(sound) if sound == Sound::of(&self.settings) => return,
            OptionsMsg::Sound(sound) => {
                self.settings.system_audio = sound != Sound::Off;
                self.settings.virtual_audio = sound == Sound::Routed;
            }
            OptionsMsg::Microphone(on) => self.settings.microphone = on,
            OptionsMsg::MicVolume(volume) => self.settings.mic_volume = volume,
            OptionsMsg::Quality(quality) => self.settings.quality = quality,
            OptionsMsg::Width(width) => {
                self.settings.custom_width = settings::valid_dimension(width)
            }
            OptionsMsg::Height(height) => {
                self.settings.custom_height = settings::valid_dimension(height)
            }
            OptionsMsg::Fps(fps) => self.settings.fps = fps,
            OptionsMsg::Delay(profile) => self.settings.latency = profile,
        }
        if self.settings != before {
            self.show();
            let _ = sender.output(OptionsOutput::Settings(self.settings.clone()));
        }
    }
}

impl OptionsPanel {
    /// Moves the focus to the picked choice in the open card, or to the notice
    /// of why none can be picked: Escape closes the card from inside it.
    fn focus_choice(&self) {
        let s = &self.settings;
        let tile = match self.cards.open() {
            Some(0) => self.share_card.tiles.get(self.share),
            Some(1) => self.sound_card.tiles.get(Sound::of(s)),
            Some(2) => self.microphone_card.tiles.get(s.microphone),
            Some(3) => self.quality_card.sizes.get(s.quality),
            Some(4) => self.delay_tiles.get(s.latency),
            _ => None,
        };
        let focused = tile.is_some_and(|tile| tile.grab_focus());
        if !focused && let Some(row) = self.cards.open().and_then(|index| self.rows.get(index)) {
            row.notice_focus.grab_focus();
        }
    }

    /// Puts the current values on the rows and in the cards.
    fn show(&self) {
        let s = &self.settings;
        let [share, sound, microphone, quality, delay] = &self.rows;
        share
            .value
            .set_label(&self.share_card.show(self.share, self.virtual_available));
        let current = Sound::of(s);
        sound.value.set_label(&self.sound_card.show(current));
        microphone.value.set_label(&self.microphone_card.show(s));
        quality.value.set_label(&self.quality_card.show(s));
        self.delay_tiles.show(s.latency);
        delay.value.set_label(&match s.latency {
            Profile::Low => tr!("Low"),
            Profile::Responsive => tr!("Balanced"),
            Profile::Film => tr!("Film"),
        });

        // Files bring their own sound, and their picture is converted only when
        // the receiver cannot play it. A running share keeps the sound it
        // started with.
        let files = self.share == Share::Files;
        let fixed_sound = tr!("Stop sharing to change it");
        let not_for_files = tr!("Not used for files");
        let converted_files = tr!("For files, used only when this computer converts them");
        for (index, row) in self.rows.iter().enumerate() {
            let is_sound = matches!(index, 1 | 2);
            let reason = if is_sound && files {
                Some(&not_for_files)
            } else if is_sound && self.sharing {
                Some(&fixed_sound)
            } else {
                None
            };
            let notice = reason.or((files && index != 0).then_some(&converted_files));
            let added = match index {
                1 => current != Sound::Off,
                2 => s.microphone,
                _ => false,
            };
            row.explain(reason, notice);
            set_applied(row, added && !files);
        }
    }
}

/// What the receiver shows.
struct ShareCard {
    tiles: Tiles<Share>,
    /// Why the extra screen cannot be chosen, under its tile.
    extra_reason: gtk::Label,
    content: gtk::Box,
}

impl ShareCard {
    fn new(sender: &ComponentSender<OptionsPanel>) -> Self {
        let tiles = Tiles::new(
            [
                (
                    Share::Screen,
                    tr!("Everything on your screen, as you see it"),
                ),
                (
                    Share::Window,
                    tr!("Only the window you pick; the rest stays private"),
                ),
                (
                    Share::Extra,
                    tr!("A new screen beside yours, to use as a second monitor"),
                ),
                (
                    Share::Files,
                    tr!("Photos, videos and music, played by the receiver"),
                ),
            ]
            .map(|(share, detail)| (share, share.label(), detail)),
            sender,
            OptionsMsg::Share,
        );
        let extra_reason = caption(&tr!("This desktop cannot create an extra screen."));
        extra_reason.add_css_class("dim-label");
        extra_reason.set_wrap(true);
        let content = tiles.column();
        content.insert_child_after(&extra_reason, tiles.get(Share::Extra));
        Self {
            tiles,
            extra_reason,
            content,
        }
    }

    /// Shows `share` picked, and returns the row's value.
    fn show(&self, share: Share, virtual_available: bool) -> String {
        self.tiles.show(share);
        if let Some(extra) = self.tiles.get(Share::Extra) {
            extra.set_sensitive(virtual_available);
        }
        self.extra_reason.set_visible(!virtual_available);
        share.label()
    }
}

/// The sound that goes with the picture.
struct SoundCard {
    tiles: Tiles<Sound>,
    open_sound: gtk::Button,
    content: gtk::Box,
}

impl SoundCard {
    fn new(sender: &ComponentSender<OptionsPanel>) -> Self {
        let tiles = Tiles::new(
            [
                (Sound::Off, tr!("No sound"), String::new()),
                (
                    Sound::All,
                    tr!("All computer sound"),
                    tr!("Everything this computer plays, notifications included"),
                ),
                (
                    Sound::Routed,
                    tr!("Only chosen applications"),
                    tr!("Adds a “BigNetScreen” output: only what you send to it is shared"),
                ),
            ],
            sender,
            OptionsMsg::Sound,
        );
        let open_sound = gtk::Button::with_label(&tr!("Open sound settings"));
        open_sound.set_halign(gtk::Align::Start);
        let input = sender.input_sender().clone();
        open_sound.connect_clicked(move |_| input.emit(OptionsMsg::OpenSound));
        let content = tiles.column();
        content.append(&open_sound);
        Self {
            tiles,
            open_sound,
            content,
        }
    }

    fn show(&self, sound: Sound) -> String {
        self.tiles.show(sound);
        self.open_sound.set_visible(sound == Sound::Routed);
        match sound {
            Sound::Off => tr!("Off"),
            Sound::All => tr!("All"),
            Sound::Routed => tr!("Chosen apps"),
        }
    }
}

/// The microphone and its volume.
struct MicrophoneCard {
    tiles: Tiles<bool>,
    volume: gtk::Scale,
    content: gtk::Box,
}

impl MicrophoneCard {
    fn new(sender: &ComponentSender<OptionsPanel>) -> Self {
        let tiles = Tiles::new(
            [
                (false, tr!("Off"), String::new()),
                (true, tr!("On"), tr!("Mix your voice into what is sent")),
            ],
            sender,
            OptionsMsg::Microphone,
        );
        let volume = big_gtk_kit::slider::with_range(gtk::Orientation::Horizontal, 0.0, 100.0, 5.0);
        volume.set_draw_value(true);
        volume.set_value_pos(gtk::PositionType::Right);
        volume.set_digits(0);
        volume.update_property(&[gtk::accessible::Property::Label(&tr!("Microphone volume"))]);
        let input = sender.input_sender().clone();
        volume.connect_value_changed(move |scale| {
            input.emit(OptionsMsg::MicVolume(scale.value() as u8))
        });
        let content = tiles.column();
        content.append(&caption(&tr!("Microphone volume")));
        content.append(&volume);
        Self {
            tiles,
            volume,
            content,
        }
    }

    fn show(&self, settings: &Settings) -> String {
        self.tiles.show(settings.microphone);
        self.volume.set_sensitive(settings.microphone);
        if self.volume.value() as u8 != settings.mic_volume {
            self.volume.set_value(f64::from(settings.mic_volume));
        }
        if settings.microphone {
            format!("{} %", settings.mic_volume)
        } else {
            tr!("Off")
        }
    }
}

/// The largest picture and the frame rate.
struct QualityCard {
    sizes: Tiles<Quality>,
    rates: Tiles<u32>,
    custom_size: gtk::Box,
    custom_width: gtk::SpinButton,
    custom_height: gtk::SpinButton,
    content: gtk::Box,
}

impl QualityCard {
    fn new(sender: &ComponentSender<OptionsPanel>) -> Self {
        let sizes = Tiles::new(
            QUALITIES.map(|quality| (quality, quality_label(quality), String::new())),
            sender,
            OptionsMsg::Quality,
        );
        let grid = gtk::Grid::builder()
            .column_spacing(6)
            .row_spacing(6)
            .column_homogeneous(true)
            .build();
        for (index, (_, tile)) in sizes.0.iter().enumerate() {
            grid.attach(tile, (index % 2) as i32, (index / 2) as i32, 1, 1);
        }
        let custom_width = dimension(&tr!("Width (pixels)"), sender, OptionsMsg::Width);
        let custom_height = dimension(&tr!("Height (pixels)"), sender, OptionsMsg::Height);
        let custom_size = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        custom_size.append(&custom_width);
        custom_size.append(&gtk::Label::new(Some("×")));
        custom_size.append(&custom_height);
        let rates = Tiles::new(
            FRAME_RATES.map(|fps| (fps, fps.to_string(), String::new())),
            sender,
            OptionsMsg::Fps,
        );
        let rate_row = gtk::Box::builder().spacing(6).homogeneous(true).build();
        for (_, tile) in &rates.0 {
            rate_row.append(tile);
        }
        let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
        content.append(&grid);
        content.append(&custom_size);
        content.append(&caption(&tr!("Frames per second")));
        content.append(&rate_row);
        Self {
            sizes,
            rates,
            custom_size,
            custom_width,
            custom_height,
            content,
        }
    }

    fn show(&self, settings: &Settings) -> String {
        self.sizes.show(settings.quality);
        self.custom_size
            .set_visible(settings.quality == Quality::Custom);
        for (spin, value) in [
            (&self.custom_width, settings.custom_width),
            (&self.custom_height, settings.custom_height),
        ] {
            if spin.value() as u32 != value {
                spin.set_value(f64::from(value));
            }
        }
        self.rates.show(settings.fps);
        let (width, height) = match settings.quality {
            Quality::Custom => (settings.custom_width, settings.custom_height),
            quality => quality.resolution(),
        };
        // The short name only for the sizes everyone knows by it.
        let size = match settings.quality {
            Quality::Max | Quality::Ultra | Quality::High | Quality::Medium | Quality::Low => {
                format!("{height}p")
            }
            _ => format!("{width} × {height}"),
        };
        format!("{size} · {} FPS", settings.fps)
    }
}

/// Opens the card of a row, named after its place in [`OptionsPanel::rows`].
fn open_card(row: &gtk::ListBoxRow, sender: &ComponentSender<OptionsPanel>) {
    if let Ok(index) = row.widget_name().parse() {
        sender.input(OptionsMsg::Card(CardEvent::Activated(index)));
    }
}

/// The sidebar's rows, each with the card it opens.
fn rows(
    share: &ShareCard,
    sound: &SoundCard,
    microphone: &MicrophoneCard,
    quality: &QualityCard,
    delay: &Tiles<Profile>,
) -> [Row; 5] {
    [
        row(
            "video-display-symbolic",
            &tr!("Share"),
            &tr!("What the receiver shows. Choose before picking where to share."),
            &share.content,
        ),
        row(
            "audio-volume-high-symbolic",
            &tr!("Sound"),
            &tr!("The sound that goes with the picture."),
            &sound.content,
        ),
        row(
            "audio-input-microphone-symbolic",
            &tr!("Microphone"),
            &tr!("Your voice, mixed into the sound that is sent."),
            &microphone.content,
        ),
        row(
            // Not `view-fullscreen-symbolic`: the BigLinux icon theme ships
            // it as a 16 px drawing in a 22 px file without a viewBox, so
            // GTK leaves it in the tile's top-left corner.
            "image-x-generic-symbolic",
            &tr!("Quality"),
            &tr!(
                "The largest picture sent; a smaller screen is sent as it is. Many \
                 Chromecast models stay at 1080p and 30 frames per second."
            ),
            &quality.content,
        ),
        row(
            "preferences-system-time-symbolic",
            &tr!("Delay"),
            &tr!(
                "Buffering smooths uneven playback and delays everything, the pointer \
                 included. Chromecast may ignore it."
            ),
            &delay.column(),
        ),
    ]
}

/// A row of the sidebar: an icon tile, the setting's name and its value,
/// opening a card with `description` over `choices`.
fn row(icon: &str, title: &str, description: &str, choices: &impl IsA<gtk::Widget>) -> Row {
    let badge = gtk::Image::builder()
        .icon_name(icon)
        .pixel_size(22)
        .valign(gtk::Align::Center)
        .css_classes(["option-badge"])
        .accessible_role(gtk::AccessibleRole::Presentation)
        .build();
    let name = gtk::Label::builder()
        .label(title)
        .xalign(0.0)
        .css_classes(["option-title"])
        .build();
    let text = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .valign(gtk::Align::Center)
        .hexpand(true)
        .build();
    let reason = gtk::Label::builder()
        .label(tr!("Not used for files"))
        .xalign(0.0)
        .wrap(true)
        .visible(false)
        .css_classes(["caption", "option-reason"])
        .build();
    text.append(&name);
    text.append(&reason);
    let value = gtk::Label::builder()
        .xalign(1.0)
        .valign(gtk::Align::Center)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .css_classes(["option-value"])
        .build();
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    content.append(&badge);
    content.append(&text);
    content.append(&value);
    let row = gtk::ListBoxRow::builder()
        .child(&content)
        .css_classes(["option-row"])
        .build();
    row.update_property(&[gtk::accessible::Property::Label(title)]);
    big_gtk_kit::list::offer_activation(&row);

    let about = gtk::Label::builder()
        .label(description)
        .xalign(0.0)
        .wrap(true)
        .max_width_chars(36)
        .css_classes(["dimmed"])
        .build();
    // kept: the body of `side_card::card`, which also wraps it in the scroller
    // `HoverCards` adds itself; the kit's classes give it the kit's look.
    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .css_classes(["side-card-content"])
        .build();
    let notice = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .max_width_chars(36)
        .css_classes(["heading"])
        .build();
    let notice_focus = gtk::Box::builder()
        .focusable(true)
        .visible(false)
        .accessible_role(gtk::AccessibleRole::Group)
        .build();
    big_gtk_kit::accessible::relate(
        &notice_focus,
        gtk::AccessibleRelation::LabelledBy,
        &[notice.upcast_ref()],
    );
    notice_focus.append(&notice);
    content.append(&about);
    content.append(&notice_focus);
    content.append(choices);
    // A long line wraps instead of widening the card.
    let card = adw::Clamp::builder()
        .child(&content)
        .maximum_size(CARD_WIDTH)
        .tightening_threshold(CARD_WIDTH)
        .build();
    Row {
        row,
        value,
        reason,
        notice,
        notice_focus,
        choices: choices.clone().upcast(),
        card,
    }
}

fn caption(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .margin_top(6)
        .css_classes(["caption-heading"])
        .build()
}

fn dimension(
    label: &str,
    sender: &ComponentSender<OptionsPanel>,
    message: fn(u32) -> OptionsMsg,
) -> gtk::SpinButton {
    let spin = gtk::SpinButton::new(
        Some(&gtk::Adjustment::new(
            1920.0,
            f64::from(settings::MIN_DIMENSION),
            f64::from(settings::MAX_DIMENSION),
            2.0,
            16.0,
            0.0,
        )),
        2.0,
        0,
    );
    spin.set_numeric(true);
    spin.set_hexpand(true);
    spin.update_property(&[gtk::accessible::Property::Label(label)]);
    let input = sender.input_sender().clone();
    spin.connect_value_changed(move |spin| input.emit(message(spin.value() as u32)));
    spin
}

/// Fills the row's badge while the setting adds something to what is sent.
fn set_applied(row: &Row, applied: bool) {
    if applied {
        row.row.add_css_class("applied");
    } else {
        row.row.remove_css_class("applied");
    }
}

fn quality_label(quality: Quality) -> String {
    match quality {
        Quality::Max => tr!("Maximum (2160p)"),
        Quality::Ultra => tr!("Very high (1440p)"),
        Quality::High => tr!("High (1080p)"),
        Quality::Medium => tr!("Medium (720p)"),
        Quality::Low => tr!("Low (480p)"),
        Quality::Custom => tr!("Custom size"),
        sized => {
            let (width, height) = sized.resolution();
            format!("{width} × {height}")
        }
    }
}

/// Opens the desktop's sound settings, where an application's playback is
/// moved to the BigNetScreen output.
fn open_sound_settings(root: &gtk::ScrolledWindow) {
    let command = [
        ("systemsettings", "systemsettings kcm_pulseaudio"),
        ("gnome-control-center", "gnome-control-center sound"),
        ("pavucontrol-qt", "pavucontrol-qt"),
        ("pavucontrol", "pavucontrol"),
    ]
    .into_iter()
    .find(|(program, _)| big_os_kit::subprocess::program_on_path(program));
    let result = command
        .ok_or_else(|| tr!("Open your desktop's sound settings to choose the BigNetScreen output."))
        .and_then(|(_, command)| {
            gtk::gio::AppInfo::create_from_commandline(
                command,
                None,
                gtk::gio::AppInfoCreateFlags::NONE,
            )
            // The display's context carries the activation token that lets
            // the compositor raise the opened window.
            .and_then(|app| app.launch(&[], Some(&root.display().app_launch_context())))
            .map_err(|err| err.to_string())
        });
    if let Err(reason) = result {
        let dialog =
            big_gtk_kit::alert::Alert::new(Some(root), Some(&tr!("Sound settings")), Some(&reason));
        dialog.add_response("close", &tr!("Close"));
        dialog.present();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a graphical GTK session"]
    fn shown_settings_come_back_unchanged() {
        adw::init().unwrap();
        let changed = std::rc::Rc::new(std::cell::Cell::new(false));
        let seen = changed.clone();
        let panel = OptionsPanel::builder()
            .launch(gtk::Overlay::new())
            .connect_receiver(move |_, _| seen.set(true));
        let settings = Settings {
            system_audio: false,
            virtual_audio: true,
            microphone: true,
            quality: Quality::Low,
            fps: 60,
            latency: Profile::Film,
            ..Settings::default()
        };
        panel.emit(OptionsMsg::Settings(settings.clone()));
        let moment = gtk::glib::timeout_future(std::time::Duration::from_millis(100));
        gtk::glib::MainContext::default().block_on(moment);
        assert_eq!(panel.model().settings, settings);
        assert!(!changed.get());
    }
}
