//! The window's side of a session: calls to the service, starting a cast,
//! and folding the service's state into what each page shows.

use super::*;

impl AppModel {
    /// Tells the receiver list where discovery stands.
    pub(super) fn push_discovery(&mut self, discovery: Discovery) {
        if discovery != self.discovery {
            self.discovery = discovery;
            self.share_page.emit(ShareMsg::Discovery(discovery));
        }
    }

    /// Is anything running that the Stop button should end?
    pub(super) fn is_busy(&self) -> bool {
        !self.state.session.is_idle() || self.state.media.active
    }

    /// Calls the service and shows a refusal in the window. Without a service
    /// nothing is sent, as the receiver list already says why.
    pub(super) fn call<F, Fut>(&self, sender: &ComponentSender<Self>, call: F)
    where
        F: FnOnce(ServiceProxy<'static>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = zbus::Result<()>> + Send,
    {
        self.call_then(sender, call, AppCmd::Done, |err| {
            AppCmd::Refused(err.to_string())
        });
    }

    fn call_then<F, Fut>(
        &self,
        sender: &ComponentSender<Self>,
        call: F,
        done: AppCmd,
        refused: fn(zbus::Error) -> AppCmd,
    ) where
        F: FnOnce(ServiceProxy<'static>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = zbus::Result<()>> + Send,
    {
        let Some(service) = self.service.clone() else {
            return;
        };
        sender.oneshot_command(async move {
            match call(service).await {
                Ok(()) => done,
                Err(err) => {
                    tracing::warn!(%err, "the service refused");
                    refused(err)
                }
            }
        });
    }

    /// Asks for a share, after the service has read the settings chosen here.
    fn start_share<F, Fut>(&mut self, sender: &ComponentSender<Self>, call: F)
    where
        F: FnOnce(ServiceProxy<'static>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = zbus::Result<()>> + Send,
    {
        self.starting = self.service.is_some();
        let settings_changed = self.settings_changed;
        let start = move |service: ServiceProxy<'static>| async move {
            if settings_changed {
                relm4::spawn_blocking(settings::persist)
                    .await
                    .map_err(|err| zbus::Error::Failure(err.to_string()))?
                    .map_err(|err| zbus::Error::Failure(format!("{SAVE_FAILED}: {err}")))?;
            }
            service.reload_settings().await?;
            call(service).await
        };
        self.call_then(sender, start, AppCmd::Started, |err| {
            AppCmd::ShareRefused(err.to_string())
        });
    }

    pub(super) fn stop(&mut self, sender: &ComponentSender<Self>) {
        self.failure = None;
        self.status = tr!("Stopping…");
        self.call(sender, |service| async move { service.stop().await });
    }

    pub(super) fn rescan(&mut self, sender: &ComponentSender<Self>) {
        self.failure = None;
        self.dismissed.clear();
        self.status = tr!("Searching…");
        self.call(sender, |service| async move { service.rescan().await });
    }

    pub(super) fn forget_identity(&self, id: String, sender: &ComponentSender<Self>) {
        self.call_then(
            sender,
            |service| async move { service.forget_identity(&id).await },
            AppCmd::IdentityForgotten,
            |err| match &err {
                // The service could not change its file. Anything else is the
                // call's own failure.
                zbus::Error::FDO(bus) if matches!(**bus, zbus::fdo::Error::Failed(_)) => {
                    AppCmd::ForgetFailed(err.to_string())
                }
                _ => AppCmd::Refused(err.to_string()),
            },
        );
    }

    pub(super) fn control_media(
        &mut self,
        command: &nd_core::media::MediaCommand,
        sender: &ComponentSender<Self>,
    ) {
        if let nd_core::media::MediaCommand::Remove(path) = command {
            self.leave_out_of_pending(path);
        }
        let (name, value, path) = wire::media_command_args(command);
        self.call(sender, move |service| async move {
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

    /// Says why the service refused a call. After a refused stop the other
    /// share goes on, and the one asked for must not start whenever it ends.
    pub(super) fn refused(&mut self, reason: String, root: &adw::ApplicationWindow) {
        self.pending = None;
        self.status = self.state.describe();
        big_gtk_kit::announce::announce(
            root,
            &banner_refusal(&reason),
            gtk::AccessibleAnnouncementPriority::Medium,
        );
        self.failure = Some(reason);
    }

    /// Starts what was asked for, or asks first whether it replaces what runs.
    pub(super) fn begin(&mut self, request: Request, sender: &ComponentSender<Self>) {
        let asked = match &request {
            Request::Cast(id) => (id.clone(), vec![self.source_type.as_str().to_string()]),
            Request::Files(files, target) => (target.clone(), paths_of(files)),
        };
        let repeated = self.is_busy()
            && self.asked.as_ref().is_some_and(|(last, at)| {
                *last == asked && self.state.opening(&asked.0, at.elapsed())
            });
        if self.starting || repeated {
            return;
        }
        self.failure = None;
        if self.is_busy() {
            self.switch_to = Some(request);
            if let Some(root) = self
                .share_page
                .widget()
                .root()
                .and_downcast::<adw::ApplicationWindow>()
            {
                dialogs::switch_stream(&root, sender.input_sender().clone());
            }
            return;
        }
        self.asked = Some((asked, Instant::now()));
        match request {
            Request::Cast(id) => self.begin_cast(id, sender),
            Request::Files(files, target) => self.send_files(&files, target, sender),
        }
    }

    /// Takes a file removed from the queue out of the share that waits for the
    /// one playing it to stop.
    fn leave_out_of_pending(&mut self, path: &std::path::Path) {
        if let Some(Request::Files(files, _)) = &mut self.pending {
            files.retain(|file| file.path != path);
            if files.is_empty() {
                self.pending = None;
            }
        }
    }

    /// Stops the running share for the one asked for meanwhile.
    pub(super) fn switch_stream(&mut self, sender: &ComponentSender<Self>) {
        self.pending = self.switch_to.take();
        if self.is_busy() {
            self.stop(sender);
        } else {
            // The other share ended while the question was on screen.
            self.begin_pending(sender);
        }
    }

    /// Starts the share that waited for another one to stop, if any.
    pub(super) fn begin_pending(&mut self, sender: &ComponentSender<Self>) {
        let Some(request) = self.pending.take() else {
            return;
        };
        if let Request::Files(files, _) = &request {
            // The playback that stopped emptied the queue it was playing.
            self.media.emit(MediaMsg::Requeue(files.clone()));
        }
        self.begin(request, sender);
    }

    fn send_files(&mut self, files: &[MediaFile], target: String, sender: &ComponentSender<Self>) {
        let paths = paths_of(files);
        self.start_share(sender, move |service| async move {
            service.send_media(&target, &paths).await
        });
    }

    fn begin_cast(&mut self, id: String, sender: &ComponentSender<Self>) {
        // Which screen, when the compositor streams them directly, is asked
        // here; where it does not, the portal asks once the cast starts.
        if self.source_type == SourceType::Monitor
            && let Some(service) = self.service.clone()
        {
            self.starting = true;
            sender.oneshot_command(async move {
                match service.screens().await {
                    Ok(screens) => AppCmd::Screens { id, screens },
                    Err(err) => AppCmd::ShareRefused(err.to_string()),
                }
            });
            return;
        }
        let source = self.source_type.as_str().to_string();
        self.cast(id, source, sender);
    }

    /// Asks the service to stream `source` to the receiver `id`.
    pub(super) fn cast(&mut self, id: String, source: String, sender: &ComponentSender<Self>) {
        // The page a browser is shown is for a stranger on the network, not for
        // a client, so the service cannot write it: it has no locale. This does.
        let page_text = web_page_text();
        self.status = tr!("Connecting…");
        self.start_share(sender, move |service| async move {
            service.cast(&id, &source, &page_text).await
        });
    }

    /// Takes a fresh reading of the service and tells each page only what
    /// changed for it.
    pub(super) fn apply_state(&mut self, state: ServiceState, sender: &ComponentSender<Self>) {
        let receivers_changed = state.receivers != self.state.receivers;
        let shown_session = self.state.session_info();
        let media_changed = state.media != self.state.media;
        let searching_changed = state.status.kind != self.state.status.kind;
        let virtual_changed = state.virtual_available != self.state.virtual_available;
        let ndi_missing = state.status.is(StatusKind::NdiRuntimeMissing)
            && !self.state.status.is(StatusKind::NdiRuntimeMissing);
        let was_busy = self.is_busy();
        let was_streaming = !self.state.session.is_idle();
        // A refusal is about what ran when it came. Unsaved settings stay so.
        if running(&state) != running(&self.state) && !self.settings_unsaved() {
            self.failure = None;
        }
        self.state = state;
        self.status = self.state.describe();
        if virtual_changed {
            self.options
                .emit(OptionsMsg::VirtualAvailable(self.state.virtual_available));
        }
        let streaming = !self.state.session.is_idle();
        if streaming != was_streaming {
            self.options.emit(OptionsMsg::Sharing(streaming));
        }
        if searching_changed {
            self.announce_status();
        }
        if let Some(discovery) = discovery_after(self.discovery, self.state.status.kind()) {
            self.push_discovery(discovery);
        }
        if receivers_changed {
            self.push_devices();
        }
        if self.state.session_info() != shown_session {
            self.push_session();
        }
        if media_changed {
            self.push_media_status();
        }
        if ndi_missing {
            sender.oneshot_command(async {
                AppCmd::NdiInstallOffer(crate::ndi_setup::can_install().await)
            });
        }
        if !self.is_busy() {
            if was_busy {
                tracing::info!("the session ended");
            }
            self.begin_pending(sender);
        }
    }

    /// The status line changes without focus moving, so a screen reader is
    /// told about the moments that matter.
    fn announce_status(&self) {
        let matters = matches!(
            self.state.status.kind(),
            Some(StatusKind::Connecting | StatusKind::Streaming | StatusKind::Error)
        );
        if matters {
            big_gtk_kit::announce::announce_from_window(
                self.share_page.widget(),
                &self.status,
                gtk::AccessibleAnnouncementPriority::Medium,
            );
        }
    }

    /// The service is gone: every page shows nothing of it.
    pub(super) fn service_lost(&mut self, failure: &LinkFailure) {
        tracing::error!(?failure, "the session service could not be reached");
        self.service = None;
        self.pending = None;
        self.starting = false;
        self.state = ServiceState::default();
        self.options.emit(OptionsMsg::VirtualAvailable(false));
        self.options.emit(OptionsMsg::Sharing(false));
        self.push_devices();
        self.push_session();
        self.media.emit(MediaMsg::Interrupted);
        if *failure == LinkFailure::NotInstalled {
            self.push_discovery(Discovery::NotInstalled);
            self.status = tr!("Sharing service not installed");
        } else {
            self.push_discovery(Discovery::Unreachable);
            self.status = tr!("Reconnecting to the sharing service…");
        }
    }

    pub(super) fn share_refused(&mut self, reason: String, root: &adw::ApplicationWindow) {
        self.starting = false;
        // A Stop from any client is what somebody asked for.
        if Refusal::of(&reason) == Some(Refusal::StoppedReading) {
            self.status = self.state.describe();
        } else {
            self.refused(reason, root);
        }
    }

    /// Casts the only screen, or asks which of several.
    pub(super) fn screens_found(
        &mut self,
        id: String,
        screens: &[(String, String)],
        root: &adw::ApplicationWindow,
        sender: &ComponentSender<Self>,
    ) {
        let monitor = SourceType::Monitor.as_str();
        match screens {
            [] => self.cast(id, monitor.to_string(), sender),
            [(name, _)] => self.cast(id, format!("{monitor}:{name}"), sender),
            _ => {
                self.starting = false;
                dialogs::choose_screen(root, id, screens, sender.input_sender().clone());
            }
        }
    }

    /// Pushes the receivers to the part that shows them.
    pub(super) fn push_devices(&mut self) {
        self.share_page
            .emit(ShareMsg::Devices(self.state.entries()));
    }

    pub(super) fn push_session(&mut self) {
        self.share_page
            .emit(ShareMsg::Session(self.state.session_info()));
    }

    /// Tells the share page whether files are shared, and whether any is
    /// chosen to send.
    pub(super) fn push_files_mode(&self) {
        self.share_page.emit(ShareMsg::Files {
            files: self.share == Share::Files,
            chosen: self.files_chosen,
        });
    }

    pub(super) fn push_media_status(&mut self) {
        if !self.state.media.active {
            // The service gives the reason before it clears the playback.
            self.media.emit(if self.state.status.is(StatusKind::Error) {
                MediaMsg::Interrupted
            } else {
                MediaMsg::Status(None)
            });
            return;
        }
        self.media
            .emit(MediaMsg::Status(Some(self.state.media_status())));
    }

    /// The failure to save the preferences is what the banner says.
    pub(super) fn settings_unsaved(&self) -> bool {
        self.failure
            .as_deref()
            .is_some_and(|failure| failure.starts_with(SAVE_FAILED))
    }

    /// The untranslated reason behind the failure banner, while it applies.
    pub(super) fn refusal(&self) -> Option<&str> {
        let published = &self.state.status;
        self.failure.as_deref().or_else(|| {
            published
                .is(StatusKind::Error)
                .then_some(published.detail.as_str())
        })
    }

    /// The header's title: the status, unless the empty receiver list
    /// already says it. The banner below says why something failed.
    pub(super) fn header_title(&self) -> String {
        if self.failure.is_some() && !self.settings_unsaved() && !self.is_busy() {
            return tr!("Sharing failed");
        }
        let said_below = !self.receivers_listed
            && self.failure.is_none()
            && (self.service.is_none()
                || matches!(
                    self.state.status.kind(),
                    Some(
                        StatusKind::Searching
                            | StatusKind::Found
                            | StatusKind::Empty
                            | StatusKind::DiscoveryOff
                    )
                ));
        if said_below {
            "BigNetScreen".into()
        } else {
            self.status.clone()
        }
    }

    /// The banner text: what is wrong that the person has not already read.
    pub(super) fn issues_summary(&self) -> String {
        self.state
            .issues
            .iter()
            .filter(|issue| !self.dismissed.contains(issue))
            .map(|issue| friendly_reason(&issue.provider, &issue.reason))
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

/// The files' paths, as the service takes them.
fn paths_of(files: &[MediaFile]) -> Vec<String> {
    files
        .iter()
        .map(|file| file.path.display().to_string())
        .collect()
}

/// The running share: its receiver's id, and whether files play.
fn running(state: &ServiceState) -> (&str, bool) {
    (&state.session.id, state.media.active)
}

/// What the receiver list says once the service publishes `kind`. A session's
/// own kinds say nothing about discovery, except as the first State on a
/// connection, which ends the link's placeholder.
fn discovery_after(current: Discovery, kind: Option<StatusKind>) -> Option<Discovery> {
    match kind {
        Some(StatusKind::Searching) => Some(Discovery::Searching),
        Some(StatusKind::DiscoveryOff) => Some(Discovery::Off),
        Some(StatusKind::Found | StatusKind::Empty) => Some(Discovery::Finished),
        _ if current.awaits_service() => Some(Discovery::Finished),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_state_ends_link_placeholder() {
        let cases = [
            (
                Discovery::Connecting,
                Some(StatusKind::Searching),
                Some(Discovery::Searching),
            ),
            (
                Discovery::Connecting,
                Some(StatusKind::DiscoveryOff),
                Some(Discovery::Off),
            ),
            (
                Discovery::Connecting,
                Some(StatusKind::Streaming),
                Some(Discovery::Finished),
            ),
            (Discovery::Connecting, None, Some(Discovery::Finished)),
            (
                Discovery::Unreachable,
                Some(StatusKind::Searching),
                Some(Discovery::Searching),
            ),
            (
                Discovery::Unreachable,
                Some(StatusKind::Idle),
                Some(Discovery::Finished),
            ),
            (
                Discovery::NotInstalled,
                Some(StatusKind::Searching),
                Some(Discovery::Searching),
            ),
            (
                Discovery::Searching,
                Some(StatusKind::Empty),
                Some(Discovery::Finished),
            ),
            (Discovery::Searching, Some(StatusKind::Streaming), None),
            (Discovery::Off, Some(StatusKind::Connecting), None),
        ];
        for (current, kind, expected) in cases {
            assert_eq!(
                discovery_after(current, kind),
                expected,
                "{current:?} then {kind:?}"
            );
        }
    }
}
