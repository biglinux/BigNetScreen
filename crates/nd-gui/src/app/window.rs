//! What the window does whatever it shows: its actions and shortcuts, closing
//! through the application, and its sidebar in a narrow window.

use super::*;

/// Puts the sidebar behind `sidebar_button` in a narrow window.
pub(super) fn hide_sidebar_when_narrow(
    root: &adw::ApplicationWindow,
    split: &adw::OverlaySplitView,
    sidebar_button: &gtk::Button,
) {
    let compact = adw::Breakpoint::new(
        adw::BreakpointCondition::parse("max-width: 860px").expect("valid breakpoint"),
    );
    compact.add_setter(split, "collapsed", Some(&true.to_value()));
    compact.add_setter(split, "show-sidebar", Some(&false.to_value()));
    compact.add_setter(sidebar_button, "visible", Some(&true.to_value()));
    big_gtk_kit::breakpoint::add(root, compact);
    let split = split.downgrade();
    sidebar_button.connect_clicked(move |_| {
        if let Some(split) = split.upgrade() {
            split.set_show_sidebar(true);
        }
    });
}

/// What the menu's entries activate.
pub(super) fn add_actions(root: &adw::ApplicationWindow, sender: &ComponentSender<AppModel>) {
    for (name, message) in [
        ("settings", (|| AppMsg::ShowSettings) as fn() -> AppMsg),
        ("about", || AppMsg::About),
    ] {
        let action = gtk::gio::SimpleAction::new(name, None);
        let input = sender.input_sender().clone();
        action.connect_activate(move |_, _| input.emit(message()));
        root.add_action(&action);
    }
}

/// Ctrl+Q closes through the window, so the close request still flushes
/// preferences; F5 searches again; Ctrl+, opens the settings.
pub(super) fn add_shortcuts(root: &adw::ApplicationWindow, sender: &ComponentSender<AppModel>) {
    let shortcuts = gtk::ShortcutController::new();
    shortcuts.set_scope(gtk::ShortcutScope::Managed);
    let add = |trigger: &str, action: gtk::CallbackAction| {
        shortcuts.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string(trigger),
            Some(action),
        ));
    };
    let emit = |message: fn() -> AppMsg| {
        let input = sender.input_sender().clone();
        gtk::CallbackAction::new(move |_, _| {
            input.emit(message());
            gtk::glib::Propagation::Stop
        })
    };
    let window = root.downgrade();
    add(
        "<Control>q",
        gtk::CallbackAction::new(move |_, _| {
            if let Some(window) = window.upgrade() {
                window.close();
            }
            gtk::glib::Propagation::Stop
        }),
    );
    add("F5", emit(|| AppMsg::Rescan));
    add("<Control>comma", emit(|| AppMsg::ShowSettings));
    root.add_controller(shortcuts);
}

impl AppModel {
    /// Turns a close request into [`AppMsg::CloseRequested`] until
    /// `allow_close` is set, and refuses it while NDI is being installed.
    pub(super) fn close_through_the_app(
        &self,
        root: &adw::ApplicationWindow,
        sender: &ComponentSender<Self>,
    ) {
        let ndi_installing = self.ndi_installing.clone();
        let allow_close = self.allow_close.clone();
        let close_input = sender.input_sender().clone();
        root.connect_close_request(move |_| {
            if allow_close.get() {
                return gtk::glib::Propagation::Proceed;
            }
            if !ndi_installing.get() {
                close_input.emit(AppMsg::CloseRequested);
            }
            gtk::glib::Propagation::Stop
        });
    }

    /// Closes the window once the settings are saved and the service told.
    pub(super) fn close_requested(
        &self,
        root: &adw::ApplicationWindow,
        sender: &ComponentSender<Self>,
    ) {
        if !self.settings_changed {
            self.allow_close.set(true);
            root.close();
            return;
        }
        let service = self.service.clone();
        sender.oneshot_command(async move {
            let result = relm4::spawn_blocking(|| settings::persist().map(drop))
                .await
                .map_err(|err| err.to_string())
                .and_then(|result| result.map_err(|err| err.to_string()));
            if result.is_ok()
                && let Some(service) = service
            {
                // Closing before the debounce fires must still notify the service.
                let _ =
                    tokio::time::timeout(Duration::from_secs(10), service.reload_settings()).await;
            }
            AppCmd::PreferencesFlushed(result)
        });
    }

    pub(super) fn show_settings(&mut self, root: &adw::ApplicationWindow) {
        let dialog = self
            .settings_dialog
            .as_ref()
            .and_then(WeakDialog::upgrade)
            .unwrap_or_else(|| {
                Dialog::builder(Some(root))
                    .title(tr!("Settings"))
                    .content_width(560)
                    .child(&self.settings_view)
                    .build()
            });
        self.settings_dialog = Some(dialog.downgrade());
        dialog.present();
    }

    pub(super) fn install_ndi(
        &mut self,
        root: &adw::ApplicationWindow,
        sender: &ComponentSender<Self>,
    ) {
        if self.ndi_installing.replace(true) {
            return;
        }
        self.ndi_install_dialog = Some(dialogs::ndi_installing(root));
        sender.oneshot_command(async { AppCmd::NdiInstalled(crate::ndi_setup::install().await) });
    }

    /// Explains the refusal or the error the banner is about.
    pub(super) fn show_failure(
        &self,
        root: &adw::ApplicationWindow,
        sender: &ComponentSender<Self>,
    ) {
        // The banner may be closing over a refusal that is already gone.
        let detail = self.refusal().unwrap_or(&self.state.status.detail);
        if let Some(reason) = detail.strip_prefix(SAVE_FAILED) {
            dialogs::settings_failure(root, reason.trim_start_matches(": "));
        } else {
            let summary = known_refusal(detail)
                .unwrap_or_else(|| tr!("The details below say what went wrong."));
            dialogs::failure(root, &summary, detail, sender.input_sender().clone());
        }
    }
}

/// How long the window took to show, for a report of a slow start.
pub(super) fn log_first_frame(root: &adw::ApplicationWindow) {
    let mapped = std::cell::Cell::new(false);
    root.connect_map(move |window| {
        if mapped.replace(true) {
            return;
        }
        tracing::info!(
            elapsed_ms = crate::STARTED.elapsed().as_millis() as u64,
            renderer = ?window.renderer().map(|renderer| renderer.type_().name()),
            "main window mapped"
        );
        if let Some(clock) = window.frame_clock() {
            let handler = std::rc::Rc::new(std::cell::Cell::new(None));
            let id = clock.connect_after_paint({
                let handler = handler.clone();
                move |clock| {
                    tracing::info!(
                        elapsed_ms = crate::STARTED.elapsed().as_millis() as u64,
                        "first window frame rendered"
                    );
                    if let Some(id) = handler.take() {
                        clock.disconnect(id);
                    }
                }
            });
            handler.set(Some(id));
        }
    });
}
