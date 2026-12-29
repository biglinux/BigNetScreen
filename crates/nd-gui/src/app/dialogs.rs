//! The dialogs the window presents. Each call builds, connects and presents
//! one; a response that needs the window again comes back as an [`AppMsg`].

use std::cell::Cell;
use std::rc::Rc;

use big_gtk_kit::alert::Alert;
use relm4::adw::{self, prelude::*};
use relm4::gtk;

use nd_service::wire;

use super::AppMsg;
use crate::tr;

/// The provider failures behind the banner, in words and as the technical
/// detail. Hiding them dismisses the banner until the next search.
pub(super) fn issues(
    root: &adw::ApplicationWindow,
    issues: &[wire::Issue],
    input: relm4::Sender<AppMsg>,
) {
    let summary = issues
        .iter()
        .map(|issue| super::friendly_reason(&issue.provider, &issue.reason))
        .collect::<Vec<_>>()
        .join("\n\n");
    let detail = issues
        .iter()
        .map(|issue| format!("{}: {}", issue.provider, issue.reason))
        .collect::<Vec<_>>()
        .join("\n");
    let dialog = Alert::new(
        Some(root),
        Some(&tr!("Device discovery problems")),
        Some(&summary),
    );
    add_close(&dialog);
    add_detail(root, &dialog, &detail);
    dialog.add_response("dismiss", &tr!("Hide this warning"));
    dialog.set_default_response(Some("dismiss"));
    dialog.connect_response(Some("dismiss"), move |_, _| {
        input.emit(AppMsg::DismissIssues)
    });
    dialog.present();
}

/// A Close response, where the focus starts.
fn add_close(dialog: &Alert) {
    dialog.add_response("close", &tr!("Close"));
    dialog.set_close_response("close");
    dialog.set_default_response(Some("close"));
}

/// Puts `detail` under the dialog's text where it can be selected, with a
/// response that copies it.
fn add_detail(root: &adw::ApplicationWindow, dialog: &Alert, detail: &str) {
    let label = gtk::Label::builder()
        .label(detail)
        .selectable(true)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .xalign(0.0)
        .css_classes(["caption", "monospace"])
        .build();
    let scrolled = gtk::ScrolledWindow::builder()
        .child(&label)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .max_content_height(200)
        .propagate_natural_height(true)
        .build();
    dialog.set_extra_child(Some(&scrolled));
    dialog.add_response("copy", &tr!("Copy details"));
    // Focus starts on a response, so the detail is not shown all selected.
    label.set_can_focus(false);
    let window = root.downgrade();
    let detail = detail.to_string();
    dialog.connect_response(Some("copy"), move |_, _| {
        if let Some(window) = window.upgrade() {
            window.clipboard().set_text(&detail);
        }
    });
}

/// Which of several screens to share with the receiver `id`.
pub(super) fn choose_screen(
    root: &adw::ApplicationWindow,
    id: String,
    screens: &[(String, String)],
    input: relm4::Sender<AppMsg>,
) {
    let dialog = Alert::new(
        Some(root),
        Some(&tr!("Which screen do you want to share?")),
        Some(&tr!(
            "More than one screen is connected. The receiver shows the one you choose."
        )),
    );
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    for (name, description) in screens {
        let (title, subtitle) = screen_label(name, description);
        let row = adw::ActionRow::builder()
            .use_markup(false)
            .activatable(true)
            .build();
        // Once built: a builder may set the text before the markup is off.
        row.set_title(title);
        row.set_subtitle(subtitle);
        big_gtk_kit::list::offer_activation(&row);
        list.append(&row);
    }
    let names: Vec<String> = screens.iter().map(|(name, _)| name.clone()).collect();
    let asked = dialog.downgrade();
    list.connect_row_activated(move |_, row| {
        let chosen = usize::try_from(row.index()).ok().and_then(|i| names.get(i));
        // Closed at the first choice, so a double click casts once.
        if let (Some(dialog), Some(name)) = (asked.upgrade(), chosen)
            && dialog.close()
        {
            input.emit(AppMsg::CastOnScreen(id.clone(), name.clone()));
        }
    });
    dialog.set_extra_child(Some(&list));
    dialog.add_response("cancel", &tr!("Cancel"));
    dialog.set_close_response("cancel");
    AdwDialogExt::set_focus(dialog.dialog(), list.row_at_index(0).as_ref());
    dialog.present();
}

/// The description of a screen and, apart from it, the connector, the only
/// difference between two identical monitors. big-compositor ends the
/// description with the connector, which is not said twice.
fn screen_label<'a>(name: &'a str, description: &'a str) -> (&'a str, &'a str) {
    let model = description
        .strip_suffix(')')
        .and_then(|rest| rest.strip_suffix(name))
        .and_then(|rest| rest.strip_suffix('('))
        .unwrap_or(description)
        .trim_end();
    if model.is_empty() {
        (name, "")
    } else {
        (model, name)
    }
}

/// Why sharing failed, with the technical detail and a way to the settings
/// that can fix it.
pub(super) fn failure(
    root: &adw::ApplicationWindow,
    summary: &str,
    detail: &str,
    input: relm4::Sender<AppMsg>,
) {
    let dialog = Alert::new(
        Some(root),
        Some(&tr!("Sharing could not be completed")),
        Some(summary),
    );
    add_close(&dialog);
    add_detail(root, &dialog, detail);
    dialog.add_response("settings", &tr!("Settings"));
    dialog.connect_response(Some("settings"), move |_, _| {
        input.emit(AppMsg::ShowSettings)
    });
    dialog.present();
}

/// The preferences could not be saved while the window stays open.
pub(super) fn settings_failure(root: &adw::ApplicationWindow, detail: &str) {
    let dialog = unsaved_settings(root);
    add_close(&dialog);
    add_detail(root, &dialog, detail);
    dialog.present();
}

fn unsaved_settings(root: &adw::ApplicationWindow) -> Alert {
    Alert::new(
        Some(root),
        Some(&tr!("Could not save settings")),
        Some(&tr!(
            "The changes apply until BigNetScreen closes. Check that your configuration folder can be written."
        )),
    )
}

/// A receiver's remembered identity could not be forgotten, so it stays
/// refused.
pub(super) fn forget_failure(root: &adw::ApplicationWindow, detail: &str) {
    let dialog = Alert::new(
        Some(root),
        Some(&tr!("Could not forget this receiver's identity")),
        Some(&tr!(
            "BigNetScreen could not change the file where it remembers receivers. Check that its data folder can be read and written, then choose Trust again."
        )),
    );
    add_close(&dialog);
    add_detail(root, &dialog, detail);
    dialog.present();
}

/// Another transmission is running: stop it and start the new one, or keep it.
pub(super) fn switch_stream(root: &adw::ApplicationWindow, input: relm4::Sender<AppMsg>) {
    let dialog = Alert::new(
        Some(root),
        Some(&tr!("Stop the current sharing?")),
        Some(&tr!("The current sharing stops before the new one starts.")),
    );
    dialog.add_response("keep", &tr!("Keep sharing"));
    dialog.add_response("switch", &tr!("Stop and switch"));
    dialog.set_response_appearance("switch", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("keep"));
    dialog.set_close_response("keep");
    dialog.connect_response(Some("switch"), move |_, _| input.emit(AppMsg::SwitchStream));
    dialog.present();
}

/// The preferences could not be saved on close: keep the window open, or close
/// it and lose them. `allow_close` lets the window's close request through.
pub(super) fn save_failure(
    root: &adw::ApplicationWindow,
    reason: &str,
    allow_close: Rc<Cell<bool>>,
) {
    let dialog = unsaved_settings(root);
    dialog.add_response("back", &tr!("Keep open"));
    dialog.add_response("close", &tr!("Close without saving"));
    add_detail(root, &dialog, reason);
    dialog.set_default_response(Some("back"));
    dialog.set_close_response("back");
    let window = root.downgrade();
    dialog.connect_response(Some("close"), move |_, _| {
        allow_close.set(true);
        if let Some(window) = window.upgrade() {
            window.close();
        }
    });
    dialog.present();
}

/// Shown while the NDI installer runs. It cannot be dismissed; the caller
/// force-closes it when the installer finishes.
pub(super) fn ndi_installing(root: &adw::ApplicationWindow) -> Alert {
    let dialog = Alert::new(
        Some(root),
        Some(&tr!("Installing NDI…")),
        Some(&tr!(
            "Authenticate when prompted. Downloading and building the package may take a few minutes. Keep the app open until installation finishes."
        )),
    );
    dialog.set_can_close(false);
    dialog.set_extra_child(Some(&adw::Spinner::new()));
    dialog.present();
    dialog
}

/// How the NDI installation ended, with the installer's output on failure.
/// `sharing`: the service restarts to load NDI only once that share ends.
pub(super) fn ndi_install_result(
    root: &adw::ApplicationWindow,
    result: Result<(), String>,
    sharing: bool,
) {
    let dialog = match result {
        Ok(()) => {
            let body = if sharing {
                tr!("You can publish with NDI as soon as the current sharing ends.")
            } else {
                tr!("You can now publish with NDI.")
            };
            Alert::new(Some(root), Some(&tr!("NDI installed")), Some(&body))
        }
        Err(error) => {
            tracing::warn!(%error, "NDI installation failed or was cancelled");
            let dialog = Alert::new(
                Some(root),
                Some(&tr!("NDI installation did not finish")),
                Some(&tr!(
                    "Installation failed or authentication was cancelled. You can try again or install the library manually."
                )),
            );
            let details = gtk::TextView::builder()
                .editable(false)
                .cursor_visible(false)
                .monospace(true)
                .wrap_mode(gtk::WrapMode::WordChar)
                .build();
            details.buffer().set_text(&error);
            let scroll = gtk::ScrolledWindow::builder()
                .min_content_height(140)
                .max_content_height(200)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .child(&details)
                .build();
            dialog.set_extra_child(Some(&scroll));
            dialog
        }
    };
    dialog.add_response("close", &tr!("Close"));
    dialog.set_close_response("close");
    dialog.present();
}

/// NDI needs a proprietary runtime: offers to install it where the installer
/// works, and points to the vendor's guide everywhere else.
pub(super) fn ndi_install_offer(
    root: &adw::ApplicationWindow,
    can_install: bool,
    input: relm4::Sender<AppMsg>,
) {
    let body = if can_install {
        tr!(
            "NDI needs a proprietary library that is not included with BigNetScreen. Install ndi-sdk from the AUR, the tools that build it and Avahi, the service that lets receivers find this computer? Your system will ask for administrator authentication. Other sharing methods work without it."
        )
    } else {
        tr!(
            "NDI needs a proprietary library that is not included with BigNetScreen. Install the NDI 5 or 6 runtime for your distribution, then share with NDI again. Other sharing methods work without it."
        )
    };
    let dialog = Alert::new(Some(root), Some(&tr!("NDI runtime required")), Some(&body));
    dialog.add_response("close", &tr!("Close"));
    dialog.set_close_response("close");
    let link = if can_install {
        dialog.add_response("install", &tr!("Install"));
        dialog.set_response_appearance("install", adw::ResponseAppearance::Suggested);
        dialog.connect_response(Some("install"), move |_, _| {
            input.emit(AppMsg::InstallNdi);
        });
        gtk::LinkButton::with_label(crate::ndi_setup::AUR_URL, &tr!("View ndi-sdk in the AUR"))
    } else {
        dialog.connect_response(Some("close"), move |_, _| {
            input.emit(AppMsg::NdiGuideClosed);
        });
        gtk::LinkButton::with_label(crate::ndi_setup::GUIDE_URL, &tr!("NDI setup"))
    };
    dialog.set_extra_child(Some(&link));
    dialog.present();
}

pub(super) fn about(root: &adw::ApplicationWindow) {
    let about = adw::AboutDialog::builder()
        .application_name("BigNetScreen")
        .application_icon("br.com.biglinux.BigNetScreen")
        .version(crate::APP_VERSION)
        .developer_name("BigCommunity")
        .license_type(gtk::License::Gpl30)
        .website("https://github.com/biglinux/BigNetScreen")
        .comments(tr!(
            "Share your screen with TVs, projectors and web browsers"
        ))
        .build();
    about.present(Some(root));
}

#[cfg(test)]
mod tests {
    use super::screen_label;

    #[test]
    fn connector_stands_apart_from_description() {
        let cases = [
            ("DP-1", "Dell U2723QE (DP-1)", ("Dell U2723QE", "DP-1")),
            ("DP-2", "Dell U2723QE", ("Dell U2723QE", "DP-2")),
            ("HDMI-A-1", "", ("HDMI-A-1", "")),
            ("HDMI-A-1", "(HDMI-A-1)", ("HDMI-A-1", "")),
            ("DP-1", "Panel (DP-11)", ("Panel (DP-11)", "DP-1")),
        ];
        for (name, description, expected) in cases {
            assert_eq!(screen_label(name, description), expected, "{description:?}");
        }
    }
}
