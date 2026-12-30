//! Where to share: the running session, the receivers found, and the ways to
//! share that need no receiver of ours (web browsers, NDI).
//!
//! What is shared is chosen in the sidebar ([`super::options`]); every Share
//! button here starts that. For files, the list keeps the receivers that play
//! them, and the files to send are picked below it ([`super::media`]).

use relm4::adw::{self, prelude::*};
use relm4::factory::FactoryVecDeque;
use relm4::gtk;
use relm4::prelude::*;

use super::device_row::{DeviceRow, DeviceRowOutput, sync_rows};
use super::{DeviceEntry, Discovery, SessionInfo, latency_hint};
use crate::{tr, tr_n};
use nd_core::sink::SinkKind;

pub struct SharePage {
    devices: FactoryVecDeque<DeviceRow>,
    /// Every receiver found, before the files filter.
    all: Vec<DeviceEntry>,
    /// The AirPlay receivers under the collapsed row, as last shown, and their
    /// rows. They can only be listed, so they are kept out of the way of the
    /// receivers that can be shared to.
    airplay: Vec<DeviceEntry>,
    airplay_rows: Vec<adw::ActionRow>,
    /// Files are shared instead of the screen.
    files: bool,
    /// Some file is chosen to send.
    chosen: bool,
    session: Option<SessionInfo>,
    /// The address the QR code on screen encodes, so the code is redrawn only
    /// when the address changes.
    qr_for: Option<String>,
    /// Where discovery stands; sharing needs the service to answer first.
    discovery: Discovery,
    /// Runs while the copy button shows that the address was copied.
    copied: big_gtk_kit::timer::OnceTimer,
}

/// How long the copy button shows its check mark.
const COPIED_SHOWN: std::time::Duration = std::time::Duration::from_secs(2);

#[derive(Debug)]
pub enum ShareMsg {
    Devices(Vec<DeviceEntry>),
    /// Whether files are shared, and whether any is chosen.
    Files {
        files: bool,
        chosen: bool,
    },
    Session(Option<SessionInfo>),
    Discovery(Discovery),
    Cast(String),
    /// Asks before forgetting the refused receiver's identity.
    TrustAgain(String),
    TrustConfirmed(String),
    Web,
    Ndi,
    /// Put the session's address on the clipboard (for OBS, a chat, a mail).
    CopyUrl,
    /// The copy button returns to its icon.
    CopyShown,
    Stop,
}

#[derive(Debug)]
pub enum ShareOutput {
    /// Whether the receiver list has rows, or shows its placeholder.
    Listed(bool),
    Cast(String),
    Web,
    Ndi,
    /// Forget the device remembered for this receiver.
    ForgetIdentity(String),
    Stop,
}

#[relm4::component(pub)]
impl Component for SharePage {
    type Init = ();
    type Input = ShareMsg;
    type Output = ShareOutput;
    type CommandOutput = ();

    view! {
        gtk::ScrolledWindow {
            set_hscrollbar_policy: gtk::PolicyType::Never,

            adw::Clamp {
                set_maximum_size: 720,

                gtk::Box {
                    set_orientation: gtk::Orientation::Vertical,
                    set_margin_all: 24,
                    set_spacing: 12,

                    // What is running, above the choices that would replace it.
                    #[name = "session_card"]
                    gtk::Box {
                        set_orientation: gtk::Orientation::Vertical,
                        set_spacing: 6,
                        add_css_class: "hero-card",
                        #[watch]
                        set_visible: model.session.is_some(),

                        gtk::Label {
                            #[watch]
                            set_label: &model.session_field(|s| s.activity.clone()),
                            add_css_class: "hero-detail",
                        },
                        gtk::Label {
                            #[watch]
                            set_label: &model.session_field(|s| s.name.clone()),
                            add_css_class: "hero-name",
                            set_wrap: true,
                            set_justify: gtk::Justification::Center,
                        },
                        gtk::Label {
                            #[watch]
                            set_label: &model.connection_line(),
                            #[watch]
                            set_visible: !model.connection_line().is_empty(),
                            add_css_class: "hero-detail",
                            set_wrap: true,
                            set_justify: gtk::Justification::Center,
                        },
                        gtk::Label {
                            #[watch]
                            set_label: &model.session_field(|s| s.mode.clone()),
                            #[watch]
                            set_visible: !model.session_field(|s| s.mode.clone()).is_empty(),
                            add_css_class: "hero-chip",
                            set_halign: gtk::Align::Center,
                            set_margin_top: 4,
                        },

                        // How a receiver joins, for the sessions hosted here.
                        gtk::Box {
                            set_orientation: gtk::Orientation::Vertical,
                            set_spacing: 4,
                            set_margin_top: 12,
                            #[watch]
                            set_visible: model.access().is_some(),

                            gtk::Label {
                                set_label: &tr!("On the TV, phone or computer, open:"),
                                add_css_class: "hero-detail",
                                set_wrap: true,
                                set_justify: gtk::Justification::Center,
                            },
                            gtk::Box {
                                set_spacing: 6,
                                set_halign: gtk::Align::Center,
                                gtk::Label {
                                    #[watch]
                                    set_label: &model.access_field(|a| a.url.clone()),
                                    add_css_class: "access-url",
                                    set_selectable: true,
                                    set_wrap: true,
                                    set_justify: gtk::Justification::Center,
                                },
                                gtk::Button {
                                    #[watch]
                                    set_icon_name: if model.copied.is_pending() {
                                        "object-select-symbolic"
                                    } else {
                                        "edit-copy-symbolic"
                                    },
                                    add_css_class: "flat",
                                    set_valign: gtk::Align::Center,
                                    #[watch]
                                    set_tooltip_text: Some(&if model.copied.is_pending() {
                                        tr!("Address copied")
                                    } else {
                                        tr!("Copy the address")
                                    }),
                                    connect_clicked => ShareMsg::CopyUrl,
                                },
                            },
                            gtk::Label {
                                set_label: &tr!("and enter the PIN"),
                                add_css_class: "hero-detail",
                                set_margin_top: 6,
                            },
                            gtk::Label {
                                #[watch]
                                set_label: &model.access_field(|a| a.pin.clone()),
                                add_css_class: "access-pin",
                            },
                            gtk::Box {
                                add_css_class: "qr-frame",
                                set_halign: gtk::Align::Center,
                                set_margin_top: 8,
                                #[name = "qr_picture"]
                                gtk::Picture {
                                    set_alternative_text: Some(&tr!("QR code that opens the address")),
                                    set_size_request: (168, 168),
                                    set_can_shrink: true,
                                },
                            },
                        },
                        gtk::Button {
                            set_label: &tr!("Stop sharing"),
                            #[watch]
                            set_sensitive: model.session.as_ref().is_some_and(|s| !s.stopping),
                            set_css_classes: &["opaque", "hero-stop"],
                            set_halign: gtk::Align::Center,
                            set_margin_top: 10,
                            connect_clicked => ShareMsg::Stop,
                        },
                    },

                    gtk::Label {
                        set_label: &tr!("Devices nearby"),
                        set_xalign: 0.0,
                        set_margin_top: 6,
                        add_css_class: "heading",
                    },
                    #[local_ref]
                    device_list -> gtk::ListBox {
                        set_selection_mode: gtk::SelectionMode::None,
                        add_css_class: "boxed-list",
                        add_css_class: "device-list",
                        add_css_class: "receiver-list",
                    },
                    gtk::ListBox {
                        #[watch]
                        set_visible: !model.files && !model.airplay.is_empty(),
                        set_selection_mode: gtk::SelectionMode::None,
                        add_css_class: "boxed-list",
                        add_css_class: "device-list",

                        #[name = "airplay_group"]
                        adw::ExpanderRow {
                            set_title: &crate::pages::protocol_label(SinkKind::AirPlay),
                            #[watch]
                            set_subtitle: &tr_n!(
                                "{} receiver found",
                                "{} receivers found",
                                model.airplay.len()
                            )
                            .replace("{}", &model.airplay.len().to_string()),
                            add_prefix = &gtk::Image {
                                set_icon_name: Some(crate::pages::icon_for(SinkKind::AirPlay)),
                                set_pixel_size: 22,
                                set_valign: gtk::Align::Center,
                                add_css_class: "device-icon",
                            },
                        },
                    },
                    gtk::Label {
                        // Without the service there is nothing to search with.
                        #[watch]
                        set_visible: !model.discovery.awaits_service(),
                        #[watch]
                        set_label: &if model.files {
                            tr!("Only receivers that play files are listed: Chromecast, DLNA televisions and Miracast.")
                        } else {
                            tr!(
                                "Chromecast and DLNA receivers must be on the same network. For \
                                 Miracast, open screen mirroring on the TV, then search again."
                            )
                        },
                        set_xalign: 0.0,
                        set_wrap: true,
                        add_css_class: "caption",
                        add_css_class: "dim-label",
                    },

                    gtk::Label {
                        set_label: &tr!("Files"),
                        set_xalign: 0.0,
                        set_margin_top: 12,
                        add_css_class: "heading",
                        #[watch]
                        set_visible: model.files,
                    },
                    // The media section, put here by the window.
                    #[name = "files_slot"]
                    gtk::Box {
                        #[watch]
                        set_visible: model.files,
                    },

                    gtk::Label {
                        set_label: &tr!("Other ways to share"),
                        set_xalign: 0.0,
                        set_margin_top: 12,
                        add_css_class: "heading",
                        #[watch]
                        set_visible: !model.files,
                    },
                    gtk::ListBox {
                        #[watch]
                        set_visible: !model.files,
                        set_selection_mode: gtk::SelectionMode::None,
                        add_css_class: "boxed-list",
                        add_css_class: "device-list",

                        #[name = "web_row"]
                        adw::ActionRow {
                            add_css_class: "device-row",
                            #[watch]
                            set_activatable: !model.discovery.awaits_service(),
                            connect_activated => ShareMsg::Web,
                            set_title: &tr!("Web browser"),
                            set_subtitle: &tr!("Any phone, tablet or computer on this network opens an address and enters a PIN"),
                            add_prefix: &row_icon(SinkKind::WebRtc),
                            add_suffix = &gtk::Button {
                                set_valign: gtk::Align::Center,
                                #[watch]
                                set_sensitive: !model.discovery.awaits_service(),
                                set_label: &tr!("Share"),
                                big_gtk_kit::accessible::name: &tr!("Share with a web browser"),
                                connect_clicked => ShareMsg::Web,
                            },
                        },
                        #[name = "ndi_row"]
                        adw::ActionRow {
                            add_css_class: "device-row",
                            #[watch]
                            set_activatable: !model.discovery.awaits_service(),
                            connect_activated => ShareMsg::Ndi,
                            set_title: &tr!("NDI"),
                            set_subtitle: &tr!("For OBS and other video production software on the network"),
                            add_prefix: &row_icon(SinkKind::Ndi),
                            add_suffix = &gtk::Button {
                                set_valign: gtk::Align::Center,
                                #[watch]
                                set_sensitive: !model.discovery.awaits_service(),
                                set_label: &tr!("Share"),
                                big_gtk_kit::accessible::name: &tr!("Publish with NDI"),
                                connect_clicked => ShareMsg::Ndi,
                            },
                        },
                    },
                },
            },
        }
    }

    fn init(
        _init: Self::Init,
        root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let devices: FactoryVecDeque<DeviceRow> = FactoryVecDeque::builder()
            .launch_default()
            .forward(sender.input_sender(), |output| match output {
                DeviceRowOutput::Cast(id) => ShareMsg::Cast(id),
                DeviceRowOutput::TrustAgain(id) => ShareMsg::TrustAgain(id),
            });
        devices
            .widget()
            .set_placeholder(Some(&crate::pages::discovery_placeholder(
                Discovery::Connecting,
            )));
        let model = SharePage {
            devices,
            all: Vec::new(),
            airplay: Vec::new(),
            airplay_rows: Vec::new(),
            files: false,
            chosen: false,
            session: None,
            qr_for: None,
            discovery: Discovery::Connecting,
            copied: Default::default(),
        };
        let device_list = model.devices.widget();
        let widgets = view_output!();
        ComponentParts { model, widgets }
    }

    fn update_with_view(
        &mut self,
        widgets: &mut Self::Widgets,
        message: Self::Input,
        sender: ComponentSender<Self>,
        root: &Self::Root,
    ) {
        match message {
            ShareMsg::Devices(entries) => {
                self.all = entries;
                self.show_devices(widgets, &sender);
            }
            ShareMsg::Files { files, chosen } => {
                if (files, chosen) != (self.files, self.chosen) {
                    self.files = files;
                    self.chosen = chosen;
                    self.show_devices(widgets, &sender);
                }
            }
            ShareMsg::Session(session) => self.show_session(session, widgets, root),
            ShareMsg::Discovery(discovery) => {
                self.discovery = discovery;
                self.devices
                    .widget()
                    .set_placeholder(Some(&crate::pages::discovery_placeholder(discovery)));
            }
            ShareMsg::Cast(id) => {
                let _ = sender.output(ShareOutput::Cast(id));
            }
            ShareMsg::Web => {
                let _ = sender.output(ShareOutput::Web);
            }
            ShareMsg::Ndi => {
                let _ = sender.output(ShareOutput::Ndi);
            }
            ShareMsg::CopyUrl => self.copy_url(root, &sender),
            ShareMsg::CopyShown => {}
            ShareMsg::Stop => {
                let _ = sender.output(ShareOutput::Stop);
            }
            ShareMsg::TrustAgain(id) => ask_to_trust_again(id, root, sender.input_sender().clone()),
            ShareMsg::TrustConfirmed(id) => {
                let _ = sender.output(ShareOutput::ForgetIdentity(id));
            }
        }
        self.update_view(widgets, sender);
    }
}

fn row_icon(kind: SinkKind) -> gtk::Image {
    gtk::Image::builder()
        .icon_name(crate::pages::icon_for(kind))
        .pixel_size(22)
        .valign(gtk::Align::Center)
        .css_classes(["device-icon"])
        .build()
}

/// Asks before forgetting the refused receiver's identity.
fn ask_to_trust_again(id: String, root: &gtk::ScrolledWindow, input: relm4::Sender<ShareMsg>) {
    let dialog = big_gtk_kit::alert::Alert::new(
        Some(root),
        Some(&tr!("Trust this receiver again?")),
        Some(&tr!(
            "The next device that answers for this receiver will be trusted and \
             remembered. Do this only if you replaced or reset it and nobody else \
             can reach this network."
        )),
    );
    dialog.add_response("cancel", &tr!("Cancel"));
    dialog.add_response("trust", &tr!("Trust again"));
    dialog.set_response_appearance("trust", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    dialog.connect_response(Some("trust"), move |_, _| {
        input.emit(ShareMsg::TrustConfirmed(id.clone()))
    });
    dialog.present();
}

impl SharePage {
    fn show_session(
        &mut self,
        session: Option<SessionInfo>,
        widgets: &SharePageWidgets,
        root: &gtk::ScrolledWindow,
    ) {
        let url = session
            .as_ref()
            .and_then(|s| s.access.as_ref())
            .map(|a| a.url.clone());
        if url != self.qr_for {
            let texture = url.as_deref().and_then(super::qr::texture);
            widgets.qr_picture.set_paintable(texture.as_ref());
            self.qr_for = url;
        }
        match &session {
            // A share started from below leaves its card out of sight.
            Some(_) if self.session.is_none() => root.vadjustment().set_value(0.0),
            Some(running) if !running.stopping => {}
            _ => self.leave_card(widgets, root),
        }
        self.session = session;
    }

    fn copy_url(&self, root: &gtk::ScrolledWindow, sender: &ComponentSender<Self>) {
        if let Some(access) = self.access() {
            root.clipboard().set_text(&access.url);
            big_gtk_kit::announce::announce_from_window(
                root,
                &tr!("Address copied"),
                gtk::AccessibleAnnouncementPriority::Medium,
            );
            let input = sender.input_sender().clone();
            self.copied
                .arm(COPIED_SHOWN, move || input.emit(ShareMsg::CopyShown));
        }
    }

    /// Takes the focus out of the card before its button, or the card itself,
    /// goes away: to the row of the receiver, ready to share again.
    fn leave_card(&self, widgets: &SharePageWidgets, root: &gtk::ScrolledWindow) {
        let focused = root.root().and_then(|window| window.focus());
        if !focused.is_some_and(|widget| widget.is_ancestor(&widgets.session_card)) {
            return;
        }
        let id = self.session.as_ref().map_or("", |session| &session.id);
        if id == nd_service::wire::WEB_ID {
            widgets.web_row.grab_focus();
        } else if id == nd_service::wire::NDI_ID {
            widgets.ndi_row.grab_focus();
        } else {
            // Files a receiver fetches do not name it.
            let index = self.devices.iter().position(|row| row.entry.id == id);
            let row = self
                .devices
                .widget()
                .row_at_index(index.unwrap_or(0) as i32);
            if let Some(row) = row {
                row.grab_focus();
            }
        }
    }

    /// The rows for the receivers found, as the current mode offers them.
    fn show_devices(&mut self, widgets: &SharePageWidgets, sender: &ComponentSender<Self>) {
        let blocked = (self.files && !self.chosen).then(|| tr!("Select files below first"));
        let entries = self
            .all
            .iter()
            .filter(|entry| entry.kind != SinkKind::AirPlay)
            .filter(|entry| !self.files || entry.kind.can_receive_files(&entry.address))
            .map(|entry| {
                let mut entry = entry.clone();
                entry.blocked = blocked.clone();
                entry
            })
            .collect();
        sync_rows(&mut self.devices, entries);
        let _ = sender.output(ShareOutput::Listed(!self.devices.is_empty()));
        self.show_airplay(&widgets.airplay_group);
    }

    /// Lists the AirPlay receivers under their collapsed row. The rows have no
    /// state or action, so they are rebuilt when the set changes.
    fn show_airplay(&mut self, group: &adw::ExpanderRow) {
        let airplay: Vec<DeviceEntry> = self
            .all
            .iter()
            .filter(|entry| entry.kind == SinkKind::AirPlay)
            .cloned()
            .collect();
        if airplay == self.airplay {
            return;
        }
        for row in self.airplay_rows.drain(..) {
            group.remove(&row);
        }
        for entry in &airplay {
            let row = adw::ActionRow::builder()
                .title(&entry.name)
                .subtitle(&entry.address)
                .use_markup(false)
                .build();
            row.add_css_class("device-row");
            row.add_suffix(
                &gtk::Label::builder()
                    .label(entry.badge())
                    .valign(gtk::Align::Center)
                    .css_classes(["badge", "discovery-only"])
                    .build(),
            );
            group.add_row(&row);
            self.airplay_rows.push(row);
        }
        self.airplay = airplay;
    }

    fn session_field<F: Fn(&SessionInfo) -> String>(&self, f: F) -> String {
        self.session.as_ref().map(f).unwrap_or_default()
    }

    fn access(&self) -> Option<&nd_core::sink::SinkAccess> {
        self.session.as_ref().and_then(|s| s.access.as_ref())
    }

    fn access_field<F: Fn(&nd_core::sink::SinkAccess) -> String>(&self, f: F) -> String {
        self.access().map(f).unwrap_or_default()
    }

    /// Address and protocol, then what was measured of the link.
    fn connection_line(&self) -> String {
        let Some(session) = &self.session else {
            return String::new();
        };
        let mut parts = Vec::new();
        if !session.address.is_empty() {
            parts.push(session.address.clone());
        }
        if !session.protocol.is_empty() {
            parts.push(session.protocol.clone());
        }
        if session.measurable {
            parts.push(super::quality_line(session));
        }
        if let Some(hint) = session.kind.and_then(latency_hint) {
            parts.push(hint);
        }
        parts.join(" · ")
    }
}
