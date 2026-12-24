//! The settings that are rarely changed, shown in a dialog, and the owner of
//! every setting: the sidebar's choices ([`super::options`]) arrive here as
//! [`SettingsMsg::Replace`] and are saved with the rest.
//!
//! Every control here is wired to [`nd_core::settings`], and every field of
//! that struct is read by the code that builds a session. Encryption is not a
//! choice: Cast mirroring fixes its own cipher and Miracast offers none.
//!
//! Changes take effect on the next session. The resolution and the audio
//! branch are fixed when the pipeline is built, and rebuilding it under a live
//! cast would drop the picture on the wall.

use relm4::adw::{self, prelude::*};
use relm4::gtk;
use relm4::prelude::*;

use nd_core::settings::{self, Protocol, Settings};

use crate::tr;

/// How long the controls have to settle before the file is written.
///
/// A slider emits dozens of values per second, and a file write for each is
/// wasted work. In memory the change is immediate, only the disk waits.
const SAVE_DELAY: std::time::Duration = std::time::Duration::from_millis(400);

pub struct SettingsPage {
    settings: Settings,
    /// The write scheduled for when the controls settle, if any.
    pending_write: big_gtk_kit::timer::OnceTimer,
}

#[derive(Debug)]
pub enum SettingsMsg {
    /// Settings changed in the sidebar.
    Replace(Settings),
    SetProtocol(Protocol),
    SetHardwareEncoding(bool),
    SetAutoDiscovery(bool),
    SetDeviceName(String),
    SetPort(u16),
    /// The window is in front again: take up what changed in the file.
    Refresh,
    Reset,
    ResetConfirmed,
}

#[derive(Debug)]
pub enum SettingsOutput {
    /// The settings were changed; the root component may need to act on it.
    Changed(Settings),
    /// The file was read again, and whether every change made here is in it.
    Refreshed(Settings, bool),
    Saved(Result<(), String>),
}

#[relm4::component(pub)]
impl Component for SettingsPage {
    type Init = ();
    type Input = SettingsMsg;
    type Output = SettingsOutput;
    /// The settings as another program may have left them on disk.
    type CommandOutput = (Settings, bool);

    view! {
        gtk::ScrolledWindow {
            // Not the name field, where a stray key would rename the computer.
            connect_map[protocol] => move |_| { protocol.grab_focus(); },
            set_hscrollbar_policy: gtk::PolicyType::Never,
            set_propagate_natural_height: true,

            adw::Clamp {
                set_maximum_size: 760,

                gtk::Box {
                    set_orientation: gtk::Orientation::Vertical,
                    set_margin_all: 18,
                    add_css_class: "settings-page",
                    set_spacing: 6,

                    adw::PreferencesGroup {
                        set_title: &tr!("Discovery and devices"),
                        // Not the row's subtitle, which would leave no room for its value.
                        set_description: Some(&tr!("Chromecast, DLNA and AirPlay receivers are on the local network")),

                        #[name = "protocol"]
                        adw::ComboRow {
                            set_title: &tr!("Receivers to look for"),
                            add_prefix = &gtk::Image { set_icon_name: Some("video-display-symbolic"), set_pixel_size: 22, set_valign: gtk::Align::Center, add_css_class: "settings-icon" },
                            set_model: Some(&string_list(&[
                                tr!("Automatic"),
                                tr!("Miracast only"),
                                tr!("Local network only"),
                            ])),
                            connect_selected_notify[sender] => move |row| {
                                sender.input(SettingsMsg::SetProtocol(match row.selected() {
                                    1 => Protocol::Miracast,
                                    2 => Protocol::Cast,
                                    _ => Protocol::Auto,
                                }));
                            } @protocol_handler,
                        },
                        #[name = "auto_discovery"]
                        adw::SwitchRow {
                            set_title: &tr!("Automatic discovery"),
                            add_prefix = &gtk::Image { set_icon_name: Some("network-wireless-symbolic"), set_pixel_size: 22, set_valign: gtk::Align::Center, add_css_class: "settings-icon" },
                            set_subtitle: &tr!("Look for receivers as soon as the app starts"),
                            connect_active_notify[sender] => move |row| {
                                sender.input(SettingsMsg::SetAutoDiscovery(row.is_active()));
                            } @auto_discovery_handler,
                        },

                        #[name = "device_name"]
                        adw::EntryRow {
                            set_title: &tr!("This computer's name ({} when empty)")
                                .replace("{}", &Settings::default().display_name()),
                            add_prefix = &gtk::Image { set_icon_name: Some("computer-symbolic"), set_pixel_size: 22, set_valign: gtk::Align::Center, add_css_class: "settings-icon" },
                            connect_changed[sender] => move |row| {
                                sender.input(SettingsMsg::SetDeviceName(row.text().to_string()));
                            } @device_name_handler,
                        },
                    },

                    adw::PreferencesGroup {
                        set_title: &tr!("Advanced"),
                        set_margin_top: 18,
                        #[name = "hardware_encoding"]
                        adw::SwitchRow {
                            set_title: &tr!("Hardware acceleration"),
                            add_prefix = &gtk::Image { set_icon_name: Some("applications-graphics-symbolic"), set_pixel_size: 22, set_valign: gtk::Align::Center, add_css_class: "settings-icon" },
                            set_subtitle: &tr!(
                                "Encode on the graphics card, which is faster and uses far \
                                 less processor. Turn it off if the picture arrives wrong, \
                                 broken or not at all."
                            ),
                            connect_active_notify[sender] => move |row| {
                                sender.input(SettingsMsg::SetHardwareEncoding(row.is_active()));
                            } @hardware_encoding_handler,
                        },
                        // libadwaita hides its spin row, with all inside, from
                        // screen readers.
                        #[name = "port"]
                        adw::SpinRow::builder().accessible_role(gtk::AccessibleRole::ListItem).build() -> adw::SpinRow {
                            set_title: &tr!("Fixed port"),
                            add_prefix = &gtk::Image { set_icon_name: Some("network-wired-symbolic"), set_pixel_size: 22, set_valign: gtk::Align::Center, add_css_class: "settings-icon" },
                            set_subtitle: &tr!(
                                "0 lets the system choose. Set one only if you opened a \
                                 port on your firewall by hand."
                            ),
                            set_adjustment: Some(&gtk::Adjustment::new(
                                0.0, 0.0, 65535.0, 1.0, 100.0, 0.0,
                            )),
                            set_numeric: true,
                            connect_value_notify[sender] => move |row| {
                                sender.input(SettingsMsg::SetPort(row.value() as u16));
                            } @port_handler,
                        },
                    },

                    // The button moves under the text in a narrow window.
                    adw::WrapBox {
                        set_child_spacing: 12,
                        set_line_spacing: 12,
                        set_justify: adw::JustifyMode::Spread,
                        set_margin_top: 18,
                        add_css_class: "info-card",

                        append = &gtk::Label {
                            set_label: &tr!("Changes are saved automatically"),
                            set_wrap: true,
                            set_xalign: 0.0,
                            add_css_class: "heading",
                        },
                        append = &gtk::Button {
                            set_valign: gtk::Align::Center,
                            connect_clicked => SettingsMsg::Reset,
                            adw::ButtonContent {
                                set_icon_name: "view-refresh-symbolic",
                                set_label: &tr!("Restore defaults"),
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
        let model = SettingsPage {
            settings: settings::current(),
            pending_write: Default::default(),
        };
        let widgets = view_output!();
        model.show(&widgets);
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
            SettingsMsg::Replace(settings) => {
                self.settings = settings;
                self.show(widgets);
            }
            SettingsMsg::SetProtocol(protocol) => self.settings.protocol = protocol,
            SettingsMsg::SetHardwareEncoding(on) => self.settings.hardware_encoding = on,
            SettingsMsg::SetAutoDiscovery(on) => self.settings.auto_discovery = on,
            SettingsMsg::SetDeviceName(name) => self.settings.device_name = name,
            SettingsMsg::SetPort(port) => self.settings.port = port,
            SettingsMsg::Refresh => {
                sender.spawn_oneshot_command(|| {
                    let refreshed = settings::refresh();
                    let saved = settings::persist().is_ok_and(|saved| saved == refreshed);
                    (refreshed, saved)
                });
                return;
            }
            SettingsMsg::Reset => {
                let dialog = big_gtk_kit::alert::Alert::new(
                    Some(root),
                    Some(&tr!("Restore default settings?")),
                    Some(&tr!(
                        "Every setting returns to its default, including this computer's name and the fixed port."
                    )),
                );
                dialog.add_response("cancel", &tr!("Cancel"));
                dialog.add_response("restore", &tr!("Restore"));
                dialog.set_response_appearance("restore", adw::ResponseAppearance::Destructive);
                dialog.set_default_response(Some("cancel"));
                dialog.set_close_response("cancel");
                let input = sender.input_sender().clone();
                dialog.connect_response(Some("restore"), move |_, _| {
                    input.emit(SettingsMsg::ResetConfirmed)
                });
                dialog.present();
                return;
            }
            SettingsMsg::ResetConfirmed => {
                settings::restore_defaults();
                self.settings = Settings::default();
                self.show(widgets);
            }
        }

        self.schedule_write(sender.output_sender().clone());
        let _ = sender.output(SettingsOutput::Changed(self.settings.clone()));
        self.update_view(widgets, sender);
    }

    fn update_cmd_with_view(
        &mut self,
        widgets: &mut Self::Widgets,
        (settings, saved): Self::CommandOutput,
        sender: ComponentSender<Self>,
        _root: &Self::Root,
    ) {
        // A change made while the file was being read is newer than it.
        if settings != settings::current() {
            return;
        }
        if settings != self.settings {
            self.settings = settings.clone();
            self.show(widgets);
        }
        let _ = sender.output(SettingsOutput::Refreshed(settings, saved));
    }

    fn shutdown(&mut self, _widgets: &mut Self::Widgets, _output: relm4::Sender<Self::Output>) {
        // The window flushes asynchronously before allowing shutdown.
        self.pending_write.cancel();
    }
}

impl SettingsPage {
    /// Applies the settings now and saves them once the controls settle,
    /// off the GTK thread (see [`SAVE_DELAY`]).
    fn schedule_write(&mut self, output: relm4::Sender<SettingsOutput>) {
        settings::set_in_memory(&self.settings);
        self.pending_write.arm(SAVE_DELAY, move || {
            relm4::spawn(async move {
                let result = relm4::spawn_blocking(|| settings::persist().map(drop))
                    .await
                    .map_err(|err| err.to_string())
                    .and_then(|result| result.map_err(|err| err.to_string()));
                let _ = output.send(SettingsOutput::Saved(result));
            });
        });
    }

    /// Writes the model into the controls with their handlers blocked, so the
    /// values set here do not read back as the person changing them.
    fn show(&self, widgets: &SettingsPageWidgets) {
        let w = widgets;
        let handlers: [(&gtk::glib::Object, &gtk::glib::SignalHandlerId); 5] = [
            (w.protocol.upcast_ref(), &w.protocol_handler),
            (
                w.hardware_encoding.upcast_ref(),
                &w.hardware_encoding_handler,
            ),
            (w.auto_discovery.upcast_ref(), &w.auto_discovery_handler),
            (w.device_name.upcast_ref(), &w.device_name_handler),
            (w.port.upcast_ref(), &w.port_handler),
        ];
        for (object, handler) in handlers {
            object.block_signal(handler);
        }

        widgets.protocol.set_selected(match self.settings.protocol {
            Protocol::Auto => 0,
            Protocol::Miracast => 1,
            Protocol::Cast => 2,
        });
        widgets
            .hardware_encoding
            .set_active(self.settings.hardware_encoding);
        widgets
            .auto_discovery
            .set_active(self.settings.auto_discovery);
        widgets.device_name.set_text(&self.settings.device_name);
        widgets.port.set_value(f64::from(self.settings.port));

        for (object, handler) in handlers {
            object.unblock_signal(handler);
        }
    }
}

fn string_list(items: &[String]) -> gtk::StringList {
    let list = gtk::StringList::new(&[]);
    for item in items {
        list.append(item);
    }
    list
}
