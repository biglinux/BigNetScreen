//! The window: the choices made before sharing on the left, where to share on
//! the right, and the state that outlives either.
//!
//! The window is a client of the session service ([`service_link`]): it asks for
//! actions over D-Bus and draws what the service publishes. Closing it stops
//! the drawing, never a running session.
//!
//! - The pages are told, they do not ask: each change pushes the current list
//!   to every page that shows one, so two parts of the window cannot disagree
//!   about what is connected.
//! - Failures are visible: a protocol that will not start becomes a banner
//!   saying why, and a refused action replaces the status line.

mod dialogs;
mod service_link;
mod session;
mod window;
mod wording;

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use big_gtk_kit::alert::Alert;
use big_gtk_kit::dialog::{Dialog, WeakDialog};
use relm4::adw::{self, prelude::*};
use relm4::gtk;
use relm4::prelude::*;

use nd_chromecast::file_server::MediaFile;
use nd_core::capture::SourceType;
use nd_core::settings::{self, Settings};
use nd_service::dbus::ServiceProxy;
use nd_service::wire::{self, Refusal, StatusKind};

use crate::pages::Discovery;
use crate::pages::media::{MediaMsg, MediaOutput, MediaPage};
use crate::pages::options::{OptionsMsg, OptionsOutput, OptionsPanel, Share};
use crate::pages::settings::{SettingsMsg, SettingsOutput, SettingsPage};
use crate::pages::share::{ShareMsg, ShareOutput, SharePage};
use crate::tr;
use service_link::{Connection, LinkFailure, ServiceState, follow_the_service};
use wording::{SAVE_FAILED, banner_refusal, friendly_reason, known_refusal, web_page_text};

pub struct AppModel {
    options: Controller<OptionsPanel>,
    share_page: Controller<SharePage>,
    media: Controller<MediaPage>,
    settings_page: Controller<SettingsPage>,
    /// Holds the settings page; each opening puts it in a dialog.
    settings_view: adw::ToolbarView,
    /// The open settings dialog, presented again rather than built twice.
    settings_dialog: Option<WeakDialog>,

    /// What is shared, as chosen in the sidebar.
    share: Share,
    /// Some file is chosen to send.
    files_chosen: bool,
    /// The session service, once it has answered. `None` while connecting, or
    /// after it could not be reached, which shows as a banner.
    service: Option<ServiceProxy<'static>>,
    state: ServiceState,
    /// The sentence under the window title, in the person's language.
    status: String,
    failure: Option<String>,
    /// The person dealt with the error the service still publishes.
    error_settled: bool,
    /// What was asked for while something else ran, until the person says
    /// whether to switch.
    switch_to: Option<Request>,
    /// What to start once the running share has stopped.
    pending: Option<Request>,
    /// A share was asked for and the service has not answered: another press
    /// on Share is the same request.
    starting: bool,
    /// The last share asked for, in the words the service got, and when.
    asked: Option<((String, Vec<String>), Instant)>,
    settings_changed: bool,
    /// Issues the person has dismissed, so the banner does not come back for
    /// something they have already read.
    dismissed: Vec<wire::Issue>,
    /// What will be captured when a receiver is picked: the last screen
    /// choice, kept while files are chosen.
    source_type: SourceType,
    /// What the empty receiver list says.
    discovery: Discovery,
    /// The receiver list has rows; without, its placeholder speaks.
    receivers_listed: bool,
    ndi_installing: Rc<Cell<bool>>,
    ndi_install_dialog: Option<Alert>,
    /// Lets the next close request through; set once nothing is left to save.
    allow_close: Rc<Cell<bool>>,
}

/// A share the person asked for.
#[derive(Debug)]
enum Request {
    /// The chosen source, to the receiver with this id.
    Cast(String),
    /// These files, to the receiver with this id.
    Files(Vec<MediaFile>, String),
}

#[derive(Debug)]
pub enum AppMsg {
    CloseRequested,
    /// What to share was chosen in the sidebar.
    Share(Share),
    /// Settings changed in the sidebar.
    OptionsChanged(Settings),
    ShowSettings,
    PublishNdi,
    /// Share to web browsers on the network.
    PublishWeb,
    InstallNdi,
    /// The guide to install NDI by hand was closed.
    NdiGuideClosed,
    /// Start streaming the chosen source to this receiver.
    Cast(String),
    /// Stream the screen with this connector to this receiver.
    CastOnScreen(String, String),
    /// A refused receiver's identity was forgotten, so its refusal is dealt with.
    Retrusted,
    /// A refused receiver's identity could not be forgotten, and why.
    ForgetFailed(String),
    Stop,
    /// Stop the running session, then start the one asked for meanwhile.
    SwitchStream,
    Rescan,
    /// Whether the receiver list has rows, or shows its placeholder.
    Listed(bool),
    DismissIssues,
    ShowIssues,
    ShowFailure,
    SettingsChanged(Settings),
    SettingsRefreshed(Settings, bool),
    SettingsSaved(Result<(), String>),
    /// Send these files to the receiver with this id.
    SendMedia(Vec<MediaFile>, String),
    /// Whether any file is chosen to send.
    FilesChosen(bool),
    CancelMedia,
    ControlMedia(nd_core::media::MediaCommand),
    About,
}

#[derive(Debug)]
pub enum AppCmd {
    NdiInstalled(std::result::Result<(), String>),
    NdiInstallOffer(bool),
    /// The service answered and is ours to talk to.
    Connected(Box<Connection>),
    /// The service could not be reached.
    Unreachable(LinkFailure),
    /// A fresh reading of everything the service publishes.
    State(Box<ServiceState>),
    /// The screens the service streams directly, (connector, description),
    /// for a screen cast to this receiver; empty where the portal asks.
    Screens {
        id: String,
        screens: Vec<(String, String)>,
    },
    /// A call the service refused.
    Refused(String),
    ShareRefused(String),
    /// The share asked for has begun.
    Started,
    Done,
    PreferencesFlushed(Result<(), String>),
}

/// `sidebar` as the BigLinux desktop's settings draw theirs: the picture, the name
/// and the color of the card "Screen, TV and projector" over `options`.
fn paint_sidebar(sidebar: &adw::ToolbarView, options: &gtk::ScrolledWindow) {
    const HUE: u16 = 262;
    const PICTURE: &str = "aparencia";
    big_gtk_kit::painted_side::paint(sidebar, HUE);
    sidebar.set_content(gtk::Widget::NONE);
    let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
    column.append(&big_gtk_kit::painted_side::head(
        &big_gtk_kit::painted_side::picture(PICTURE),
        "BigNetScreen",
        &tr!("Send the picture to your TV or projector"),
    ));
    column.append(options);
    sidebar.set_content(Some(&column));
}

#[relm4::component(pub)]
impl Component for AppModel {
    type Init = ();
    type Input = AppMsg;
    type Output = ();
    type CommandOutput = AppCmd;

    view! {
        adw::ApplicationWindow {
            set_title: Some("BigNetScreen"),
            add_css_class: "bns-window",
            set_default_width: 1180,
            set_default_height: 800,
            set_width_request: 480,
            set_height_request: 480,

            // The sidebar's cards open on this layer, over the whole window.
            #[local_ref]
            layer -> gtk::Overlay {
            #[wrap(Some)]
            #[name = "split"]
            set_child = &adw::OverlaySplitView {
                set_min_sidebar_width: 300.0,
                set_max_sidebar_width: 360.0,
                set_sidebar_width_fraction: 0.32,

                #[wrap(Some)]
                #[name = "sidebar"]
                set_sidebar = &adw::ToolbarView {
                    add_css_class: "bns-sidebar",
                    #[name = "sidebar_header"]
                    add_top_bar = &adw::HeaderBar {
                        #[wrap(Some)]
                        set_title_widget = &adw::WindowTitle {
                            set_title: "BigNetScreen",
                        },
                    },
                    #[wrap(Some)]
                    set_content = model.options.widget(),
                },

                #[wrap(Some)]
                set_content = &adw::ToolbarView {
                    add_top_bar = &adw::HeaderBar {
                        #[name = "sidebar_button"]
                        pack_start = &gtk::Button {
                            set_icon_name: "sidebar-show-symbolic",
                            set_tooltip_text: Some(&tr!("Show the options")),
                            set_visible: false,
                        },

                        #[wrap(Some)]
                        set_title_widget = &adw::WindowTitle {
                            #[watch]
                            set_title: &model.header_title(),
                        },

                        pack_end = &gtk::MenuButton {
                            set_icon_name: "open-menu-symbolic",
                            set_tooltip_text: Some(&tr!("Main menu")),
                            set_primary: true,
                            set_menu_model: Some(&main_menu()),
                        },
                        #[name = "search_button"]
                        pack_end = &gtk::Button {
                            #[watch]
                            set_sensitive: model.service.is_some(),
                            set_tooltip_text: Some(&tr!("Search for devices again (F5)")),
                            connect_clicked => AppMsg::Rescan,
                            adw::ButtonContent {
                                set_icon_name: "view-refresh-symbolic",
                                set_label: &tr!("Search"),
                            },
                        },
                    },

                    #[wrap(Some)]
                    set_content = &gtk::Box {
                        set_orientation: gtk::Orientation::Vertical,

                        // Both banners can carry text from the service.
                        adw::Banner {
                            set_use_markup: false,
                            #[watch]
                            set_revealed: !model.issues_summary().is_empty(),
                            #[watch]
                            set_title: &model.issues_summary(),
                            // Named apart from the other banner's button.
                            set_button_label: Some(&tr!("Discovery details")),
                            connect_button_clicked => AppMsg::ShowIssues,
                        },

                        adw::Banner {
                            set_use_markup: false,
                            #[watch]
                            set_revealed: model.refusal().is_some(),
                            #[watch]
                            set_title: &model.refusal().map(banner_refusal).unwrap_or_default(),
                            set_button_label: Some(&tr!("Details")),
                            connect_button_clicked => AppMsg::ShowFailure,
                        },

                        #[local_ref]
                        share_view -> gtk::ScrolledWindow {
                            set_vexpand: true,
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
        let layer = gtk::Overlay::new();
        let options = OptionsPanel::builder().launch(layer.clone()).forward(
            sender.input_sender(),
            |output| match output {
                OptionsOutput::Share(share) => AppMsg::Share(share),
                OptionsOutput::Settings(settings) => AppMsg::OptionsChanged(settings),
            },
        );
        let share_page = SharePage::builder()
            .launch(())
            .forward(sender.input_sender(), |output| match output {
                ShareOutput::Listed(listed) => AppMsg::Listed(listed),
                ShareOutput::Cast(id) => AppMsg::Cast(id),
                ShareOutput::Web => AppMsg::PublishWeb,
                ShareOutput::Ndi => AppMsg::PublishNdi,
                ShareOutput::Retrusted => AppMsg::Retrusted,
                ShareOutput::ForgetFailed(reason) => AppMsg::ForgetFailed(reason),
                ShareOutput::Stop => AppMsg::Stop,
            });
        let media = MediaPage::builder()
            .launch(())
            .forward(sender.input_sender(), |output| match output {
                MediaOutput::Send(files, target) => AppMsg::SendMedia(files, target),
                MediaOutput::Chosen(chosen) => AppMsg::FilesChosen(chosen),
                MediaOutput::Cancel => AppMsg::CancelMedia,
                MediaOutput::Control(command) => AppMsg::ControlMedia(command),
            });
        let settings_page = SettingsPage::builder().launch(()).forward(
            sender.input_sender(),
            |output| match output {
                SettingsOutput::Changed(settings) => AppMsg::SettingsChanged(settings),
                SettingsOutput::Refreshed(settings, saved) => {
                    AppMsg::SettingsRefreshed(settings, saved)
                }
                SettingsOutput::Saved(result) => AppMsg::SettingsSaved(result),
            },
        );
        let settings_view = adw::ToolbarView::new();
        // Built by the kit, so a double-click on a button in the bar never maximizes.
        settings_view.add_top_bar(&big_gtk_kit::window_handle::header_bar(
            adw::HeaderBar::builder(),
        ));
        settings_view.set_content(Some(settings_page.widget()));

        let model = AppModel {
            failure: None,
            error_settled: false,
            switch_to: None,
            pending: None,
            starting: false,
            asked: None,
            settings_changed: false,
            options,
            share_page,
            media,
            settings_page,
            settings_view,
            settings_dialog: None,
            share: Share::Screen,
            files_chosen: false,
            service: None,
            state: ServiceState::default(),
            status: tr!("Connecting…"),
            dismissed: Vec::new(),
            source_type: SourceType::Monitor,
            discovery: Discovery::Connecting,
            receivers_listed: false,
            ndi_installing: Default::default(),
            ndi_install_dialog: None,
            allow_close: Default::default(),
        };

        let share_view = model.share_page.widget();
        let widgets = view_output!();
        model
            .share_page
            .widgets()
            .files_slot
            .append(model.media.widget());
        if big_os_kit::compositor_session::painted_side() {
            widgets.sidebar_header.set_show_title(false);
            paint_sidebar(&widgets.sidebar, model.options.widget());
        }
        window::hide_sidebar_when_narrow(&root, &widgets.split, &widgets.sidebar_button);
        window::add_actions(&root, &sender);
        window::add_shortcuts(&root, &sender);
        model.close_through_the_app(&root, &sender);
        // The file may have been edited while another window was in front.
        let settings_input = model.settings_page.sender().clone();
        root.connect_is_active_notify(move |window| {
            if window.is_active() {
                settings_input.emit(SettingsMsg::Refresh);
            }
        });
        window::log_first_frame(&root);

        follow_the_service(&sender);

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
            AppMsg::CloseRequested => self.close_requested(root, &sender),
            AppMsg::Share(share) => {
                self.share = share;
                if let Some(source) = share.source() {
                    self.source_type = source;
                }
                self.push_files_mode();
                if widgets.split.is_collapsed() {
                    widgets.split.set_show_sidebar(false);
                }
            }
            AppMsg::OptionsChanged(settings) => {
                self.settings_page.emit(SettingsMsg::Replace(settings));
            }
            AppMsg::ShowSettings => self.show_settings(root),
            // The service checks the plugins and refuses with a reason the
            // status line explains.
            AppMsg::PublishNdi => {
                if !self.ndi_installing.get() {
                    self.begin(Request::Cast(nd_ndi::ID.into()), &sender);
                }
            }
            AppMsg::PublishWeb => self.begin(Request::Cast(nd_webrtc::ID.into()), &sender),
            AppMsg::InstallNdi => {
                if self.ndi_installing.get() {
                    return;
                }
                self.ndi_installing.set(true);
                self.ndi_install_dialog = Some(dialogs::ndi_installing(root));
                sender.oneshot_command(async {
                    AppCmd::NdiInstalled(crate::ndi_setup::install().await)
                });
            }
            // The service keeps a failed load of the runtime until it exits; the
            // next one finds what was installed meanwhile.
            AppMsg::NdiGuideClosed => {
                self.call(&sender, |service| async move {
                    service.restart_when_idle().await
                });
            }
            AppMsg::Cast(id) if self.share == Share::Files => {
                self.media.emit(MediaMsg::SendTo(id));
            }
            AppMsg::Cast(id) => {
                tracing::info!(source = ?self.source_type, "capture source chosen");
                self.begin(Request::Cast(id), &sender);
            }
            AppMsg::FilesChosen(chosen) => {
                self.files_chosen = chosen;
                self.push_files_mode();
            }
            AppMsg::CastOnScreen(id, screen) => {
                tracing::info!(%screen, "screen chosen");
                let monitor = SourceType::Monitor.as_str();
                self.cast(id, format!("{monitor}:{screen}"), &sender);
            }
            AppMsg::SwitchStream => {
                self.pending = self.switch_to.take();
                if self.is_busy() {
                    sender.input(AppMsg::Stop);
                } else {
                    // The other share ended while the question was on screen.
                    self.begin_pending(&sender);
                }
            }
            AppMsg::Retrusted => {
                self.error_settled =
                    Refusal::of(&self.state.status.detail) == Some(Refusal::IdentityChanged);
            }
            AppMsg::ForgetFailed(reason) => dialogs::forget_failure(root, &reason),
            AppMsg::Stop | AppMsg::CancelMedia => {
                self.failure = None;
                self.status = tr!("Stopping…");
                self.call(&sender, |service| async move { service.stop().await });
            }
            // F5 reaches here with the Search button insensitive.
            AppMsg::Rescan if self.service.is_none() => {}
            AppMsg::Rescan => {
                self.failure = None;
                self.dismissed.clear();
                self.status = tr!("Searching…");
                self.call(&sender, |service| async move { service.rescan().await });
            }
            AppMsg::Listed(listed) => self.receivers_listed = listed,
            AppMsg::DismissIssues => self.dismissed = self.state.issues.clone(),
            AppMsg::ShowIssues => {
                dialogs::issues(root, &self.state.issues, sender.input_sender().clone())
            }
            AppMsg::ShowFailure => self.show_failure(root, &sender),
            AppMsg::SettingsChanged(new) => {
                self.settings_changed = true;
                self.failure = None;
                self.options.emit(OptionsMsg::Settings(new));
            }
            AppMsg::SettingsRefreshed(new, saved) => {
                self.options.emit(OptionsMsg::Settings(new));
                if saved && self.settings_unsaved() {
                    self.failure = None;
                    sender.input(AppMsg::SettingsSaved(Ok(())));
                }
            }
            AppMsg::SettingsSaved(result) => match result {
                Ok(()) => self.call(
                    &sender,
                    |service| async move { service.reload_settings().await },
                ),
                Err(reason) => self.failure = Some(format!("{SAVE_FAILED}: {reason}")),
            },
            AppMsg::SendMedia(files, target) => {
                self.begin(Request::Files(files, target), &sender);
            }
            AppMsg::ControlMedia(command) => {
                if let nd_core::media::MediaCommand::Remove(path) = &command {
                    self.leave_out_of_pending(path);
                }
                let (name, value, path) = wire::media_command_args(&command);
                self.call(&sender, move |service| async move {
                    match service.control_media(name, value, &path).await {
                        // It ended as the control was used.
                        Err(zbus::Error::MethodError(name, ..))
                            if name.as_str() == Refusal::NothingPlaying.error_name() =>
                        {
                            Ok(())
                        }
                        answer => answer,
                    }
                });
            }
            AppMsg::About => dialogs::about(root),
        }

        self.update_view(widgets, sender);
    }

    /// Handles a background result and repaints: overriding
    /// `update_cmd_with_view` replaces relm4's default cycle, so without the
    /// `update_view` call at the end no command result reaches the window.
    fn update_cmd_with_view(
        &mut self,
        widgets: &mut Self::Widgets,
        message: Self::CommandOutput,
        sender: ComponentSender<Self>,
        root: &Self::Root,
    ) {
        // relm4 prints its `update_cmd_with_view` span only when an event
        // happens inside it, so a variant that logs nothing would leave no
        // trace that it arrived.
        tracing::debug!(kind = message.kind(), "command output arrived");
        match message {
            AppCmd::Done => return,
            AppCmd::Started => self.starting = false,
            AppCmd::PreferencesFlushed(result) => match result {
                Ok(()) => {
                    self.allow_close.set(true);
                    root.close();
                }
                Err(reason) => dialogs::save_failure(root, &reason, self.allow_close.clone()),
            },
            AppCmd::NdiInstalled(result) => {
                self.ndi_installing.set(false);
                if let Some(dialog) = self.ndi_install_dialog.take() {
                    dialog.force_close();
                }
                if result.is_ok() {
                    self.call(&sender, |service| async move {
                        service.restart_when_idle().await
                    });
                }
                dialogs::ndi_install_result(root, result, self.is_busy());
            }
            AppCmd::NdiInstallOffer(can_install) => {
                if self.state.status.is(StatusKind::NdiRuntimeMissing) {
                    dialogs::ndi_install_offer(root, can_install, sender.input_sender().clone());
                }
            }
            AppCmd::Connected(connection) => {
                self.failure = None;
                tracing::info!("connected to the session service");
                self.service = Some(connection.0);
            }
            AppCmd::Unreachable(failure) => self.service_lost(&failure),
            AppCmd::Screens { id, screens } => self.screens_found(id, &screens, root, &sender),
            AppCmd::Refused(reason) => self.refused(reason, root),
            AppCmd::ShareRefused(reason) => self.share_refused(reason, root),
            AppCmd::State(state) => self.apply_state(*state, &sender),
        }

        self.update_view(widgets, sender);
    }
}

impl AppCmd {
    /// The variant's name, for the log.
    fn kind(&self) -> &'static str {
        match self {
            AppCmd::NdiInstalled(_) => "ndi-installed",
            AppCmd::NdiInstallOffer(_) => "ndi-install-offer",
            AppCmd::Connected(_) => "connected",
            AppCmd::Unreachable(_) => "unreachable",
            AppCmd::State(_) => "state",
            AppCmd::Screens { .. } => "screens",
            AppCmd::Refused(_) | AppCmd::ShareRefused(_) => "refused",
            AppCmd::Started => "started",
            AppCmd::Done => "done",
            AppCmd::PreferencesFlushed(_) => "preferences-flushed",
        }
    }
}

/// The window's menu, flat: GTK leaks unmerged menu sections.
fn main_menu() -> gtk::gio::Menu {
    let menu = gtk::gio::Menu::new();
    menu.append(Some(&tr!("Settings")), Some("win.settings"));
    menu.append(Some(&tr!("About BigNetScreen")), Some("win.about"));
    menu
}

#[cfg(test)]
mod tests {
    use super::*;
    use big_gtk_kit::hover_card::CardEvent;

    /// Runs on a session bus where nothing provides the sharing service, as
    /// the hidden session's own bus is.
    #[test]
    #[ignore = "requires an isolated GTK session whose bus lacks the service"]
    fn missing_service_named_and_search_off() {
        adw::init().unwrap();
        let controller = AppModel::builder().launch(());
        controller.widget().present();
        assert_eq!(controller.model().discovery, Discovery::Connecting);
        // What a share leaves behind when the service dies during it.
        let options = controller.model().options.sender().clone();
        options.emit(OptionsMsg::Sharing(true));
        assert!(!controller.widgets().search_button.is_sensitive());
        let context = gtk::glib::MainContext::default();
        for _ in 0..50 {
            if controller.model().discovery != Discovery::Connecting {
                break;
            }
            context.block_on(gtk::glib::timeout_future(Duration::from_millis(100)));
        }
        assert_eq!(controller.model().discovery, Discovery::NotInstalled);
        context.block_on(gtk::glib::timeout_future(Duration::from_millis(100)));
        assert!(!controller.model().options.model().sharing);
        assert!(!controller.widgets().search_button.is_sensitive());
        // The empty list says it; the header does not repeat it.
        assert_eq!(controller.model().header_title(), "BigNetScreen");
        controller.widget().destroy();
    }

    #[test]
    #[ignore = "requires isolated GTK and XDG_CONFIG_HOME=/proc/bns-leak-test"]
    fn save_error_dialog_releases_its_window() {
        assert_eq!(
            std::env::var("XDG_CONFIG_HOME").unwrap(),
            "/proc/bns-leak-test"
        );
        adw::init().unwrap();
        struct Finalized(std::rc::Rc<std::cell::Cell<bool>>);
        impl Drop for Finalized {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }
        let context = gtk::glib::MainContext::default();
        for force in [false, true].into_iter().cycle().take(10) {
            let finalized = std::rc::Rc::new(std::cell::Cell::new(false));
            let controller = AppModel::builder().launch(());
            // SAFETY: this test exclusively owns the key and observes its destructor.
            unsafe {
                controller
                    .widget()
                    .set_data("bns-save-finalization", Finalized(finalized.clone()));
            }
            controller.widget().present();
            let mut changed = settings::current();
            changed.system_audio = !changed.system_audio;
            settings::set_in_memory(&changed);
            controller.state().get_mut().model.settings_changed = true;
            controller.emit(AppMsg::CloseRequested);
            for _ in 0..20 {
                context.block_on(gtk::glib::timeout_future(Duration::from_millis(50)));
                if controller.widget().visible_dialog().is_some() {
                    break;
                }
            }
            let dialog = controller
                .widget()
                .visible_dialog()
                .unwrap()
                .downcast::<adw::AlertDialog>()
                .unwrap();
            if force {
                controller.widget().destroy();
            } else {
                dialog.set_close_response("close");
                dialog.close();
            }
            drop(dialog);
            drop(controller);
            context.block_on(gtk::glib::timeout_future(Duration::from_millis(500)));
            assert!(
                finalized.get(),
                "save-error window did not finalize (force={force})"
            );
        }
        println!("save-error window census: new=10, fin=10");
    }

    #[test]
    #[ignore = "requires an isolated GTK session"]
    fn window_tree_finalizes_after_close() {
        adw::init().unwrap();
        let finalized = std::rc::Rc::new(std::cell::Cell::new(0));
        struct Finalized(std::rc::Rc<std::cell::Cell<usize>>);
        impl Drop for Finalized {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }
        let context = gtk::glib::MainContext::default();
        let cycles = std::env::var("BIGNETSCREEN_LEAK_CYCLES")
            .map(|value| value.parse::<usize>().unwrap())
            .unwrap_or(5);
        for cycle in 1..=cycles {
            let controller = AppModel::builder().launch(());
            // SAFETY: this test owns this qdata key and never reads its value.
            // Its destructor observes finalization, rather than disposal.
            unsafe {
                controller
                    .widgets()
                    .split
                    .set_data("bns-test-finalization", Finalized(finalized.clone()));
            }
            controller.widget().present();
            context.block_on(gtk::glib::timeout_future(Duration::from_millis(100)));
            controller.widgets().split.set_show_sidebar(false);
            controller.widgets().sidebar_button.emit_clicked();
            assert!(controller.widgets().split.shows_sidebar());
            // A card of the sidebar and the settings dialog, each opened once.
            controller
                .model()
                .options
                .emit(OptionsMsg::Card(CardEvent::Activated(0)));
            controller.emit(AppMsg::ShowSettings);
            context.block_on(gtk::glib::timeout_future(Duration::from_millis(100)));
            controller.widget().destroy();
            drop(controller);
            context.block_on(gtk::glib::timeout_future(Duration::from_millis(100)));
            assert_eq!(finalized.get(), cycle, "window tree did not finalize");
        }
        println!("window census: new={cycles}, fin={}", finalized.get());
    }
}
