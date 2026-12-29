//! The xdg-desktop-portal `ScreenCast` backend, over `ashpd`.
//!
//! A monitor capture asks the portal to persist its authorization and keeps
//! the returned restore token, so later casts start with no dialog. With
//! several logical monitors, where the compositor reports them, the portal
//! asks every time. The token lives in
//! `$XDG_DATA_HOME/bignetscreen/restore-token-<kind>`, private to the user.

use std::path::PathBuf;

use ashpd::desktop::screencast::{
    CursorMode, Screencast, SelectSourcesOptions, SourceType as PortalSourceType,
};
use ashpd::desktop::{PersistMode, ResponseError, Session};
use async_trait::async_trait;
use tokio::sync::Mutex;

use nd_core::capture::{CaptureBackend, CaptureSource, SourceType};
use nd_core::{NdError, Result};

use crate::{cap_err, display_config, portal_start};

/// A dialog the person dismissed is no failure.
fn portal_err(err: ashpd::Error) -> NdError {
    match err {
        ashpd::Error::Response(ResponseError::Cancelled) => NdError::Cancelled,
        other => cap_err(other),
    }
}

/// Does a selection of this kind keep its authorisation between casts?
///
/// Sharing "the whole screen" of a single-screen desktop means the same screen
/// every time, so asking again on each cast is noise. Sharing "a window" is a
/// choice, and it is usually a different one: restoring it skipped the picker
/// and silently cast the window from the previous run. A screen among several
/// is a choice too, so a monitor is not restored when `monitors`, the count of
/// logical monitors the compositor reports, is more than one. Logical, because
/// that is what the picker lists: a mirrored projector is one screen to choose.
/// An unknown count keeps restoring.
fn restores_selection(source_type: SourceType, monitors: Option<usize>) -> bool {
    match source_type {
        SourceType::Monitor => monitors.is_none_or(|count| count < 2),
        SourceType::Virtual => true,
        SourceType::Window => false,
    }
}

/// How many logical monitors the desktop has, where the compositor says:
/// Mutter's display configuration on GNOME. `None` elsewhere, and inside
/// Flatpak, whose bus filter hides that interface.
async fn monitor_count() -> Option<usize> {
    let conn = zbus::Connection::session().await.ok()?;
    display_config::logical_monitor_count(&conn).await
}

/// Where the restore token for a given source kind lives.
///
/// The kind is part of the file name on purpose. A token belongs to the
/// selection that produced it, and handing a window's token to a screen
/// request would restore that window instead.
fn restore_token_path(source_type: SourceType) -> Option<PathBuf> {
    let dir = nd_core::persistence::app_dir(nd_core::persistence::BaseDir::Data)?;
    Some(dir.join(format!("restore-token-{}", source_type.as_str())))
}

fn load_restore_token(source_type: SourceType) -> Option<String> {
    let path = restore_token_path(source_type)?;
    let token = std::fs::read_to_string(path).ok()?;
    let token = token.trim().to_string();
    (!token.is_empty()).then_some(token)
}

fn store_restore_token(source_type: SourceType, token: &str) {
    let Some(path) = restore_token_path(source_type) else {
        return;
    };
    if let Err(err) = nd_core::persistence::write_private(&path, token.as_bytes()) {
        tracing::warn!(%err, "could not save the restore token");
        return;
    }
    tracing::debug!("restore token saved");
}

/// Discards the token (the portal rejected it, or the user revoked permission).
fn clear_restore_token(source_type: SourceType) {
    if let Some(path) = restore_token_path(source_type) {
        let _ = std::fs::remove_file(path);
    }
}

/// What `SelectSources` asks for: one source of `source_type`, persisted only
/// when `restorable` (see [`restores_selection`]), restoring `token` when there
/// is one.
fn selection_options(
    source_type: SourceType,
    cursor_mode: CursorMode,
    restorable: bool,
    token: Option<&str>,
) -> SelectSourcesOptions {
    let portal_type = match source_type {
        SourceType::Monitor => PortalSourceType::MONITOR,
        SourceType::Window => PortalSourceType::WINDOW,
        SourceType::Virtual => PortalSourceType::VIRTUAL,
    };
    let options = SelectSourcesOptions::default()
        .set_cursor_mode(cursor_mode)
        .set_sources(portal_type)
        .set_multiple(false)
        .set_persist_mode(if restorable {
            PersistMode::ExplicitlyRevoked
        } else {
            PersistMode::DoNot
        });
    match token {
        Some(token) => options.set_restore_token(token),
        None => options,
    }
}

/// Capture backend through xdg-desktop-portal (`ashpd`).
pub struct PortalBackend {
    session: Mutex<Option<std::sync::Arc<Session<Screencast>>>>,
    /// Whether a selection may be persisted and restored with a token. Off,
    /// no token is read, asked for or written.
    remembers_selection: bool,
}

impl PortalBackend {
    pub fn new() -> Self {
        Self {
            session: Mutex::new(None),
            remembers_selection: true,
        }
    }

    /// A portal capture whose dialog appears on every start.
    pub fn asking_every_time() -> Self {
        Self {
            session: Mutex::new(None),
            remembers_selection: false,
        }
    }

    fn restorable(&self, source_type: SourceType, monitors: Option<usize>) -> bool {
        self.remembers_selection && restores_selection(source_type, monitors)
    }

    /// Starts what the person selects, or selected last time, and keeps the
    /// token that restores it.
    async fn start_selection(
        &self,
        proxy: &Screencast,
        session: &Session<Screencast>,
        source_type: SourceType,
        cursor_mode: CursorMode,
    ) -> Result<portal_start::StartedStream> {
        let monitors = match source_type {
            SourceType::Monitor if self.remembers_selection => monitor_count().await,
            SourceType::Monitor | SourceType::Virtual | SourceType::Window => None,
        };
        let restorable = self.restorable(source_type, monitors);
        let stored_token = restorable
            .then(|| load_restore_token(source_type))
            .flatten();
        let options = selection_options(
            source_type,
            cursor_mode,
            restorable,
            stored_token.as_deref(),
        );
        proxy
            .select_sources(session, options)
            .await
            .map_err(portal_err)?
            .response()
            .map_err(portal_err)?;

        // Start is read as its documented dictionary, pipewire-serial included.
        let streams = portal_start::start(proxy, session).await.inspect_err(|_| {
            // An expired or revoked token fails every later attempt too:
            // discarding it makes the next one ask for permission again.
            if stored_token.is_some() {
                tracing::info!("restore token rejected; discarding it");
                clear_restore_token(source_type);
            }
        })?;
        if restorable && let Some(token) = streams.restore_token.as_deref() {
            store_restore_token(source_type, token);
        }
        Ok(streams)
    }

    /// Opens a session and its stream. The session is recorded before
    /// anything can fail, so [`CaptureBackend::stop`] closes it.
    async fn open(&self, proxy: &Screencast, source_type: SourceType) -> Result<CaptureSource> {
        let session = proxy
            .create_session(Default::default())
            .await
            .map_err(cap_err)?;
        let session = std::sync::Arc::new(session);
        *self.session.lock().await = Some(session.clone());

        // The cursor has to come embedded in the video; if the portal does
        // not support that, carry on without it rather than failing the whole
        // session.
        let cursor_mode = match proxy.available_cursor_modes().await {
            Ok(modes) if modes.contains(CursorMode::EMBEDDED) => CursorMode::EMBEDDED,
            _ => CursorMode::HIDDEN,
        };
        let streams = self
            .start_selection(proxy, &session, source_type, cursor_mode)
            .await?;

        let pipewire_fd = proxy
            .open_pipe_wire_remote(&session, Default::default())
            .await
            .map_err(cap_err)?;

        tracing::info!(
            node_id = streams.node_id,
            pipewire_serial = ?streams.serial,
            size = ?streams.size,
            ?cursor_mode,
            "portal capture started"
        );
        Ok(CaptureSource {
            pipewire_fd: Some(pipewire_fd),
            node_id: streams.node_id,
            pipewire_serial: streams.serial,
            source_type,
            size: streams.size,
            // The portal fronts whatever compositor is there, and their
            // advertised buffer ranges are not all in front of us. The element
            // default stands; asking for more than a producer offers fails the
            // allocation rather than being clamped.
            min_buffers: None,
            media: None,
        })
    }
}

impl Default for PortalBackend {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl CaptureBackend for PortalBackend {
    fn id(&self) -> &'static str {
        if self.remembers_selection {
            "portal"
        } else {
            "portal-asking"
        }
    }

    async fn is_available(&self) -> bool {
        Screencast::new().await.is_ok()
    }

    async fn supported_sources(&self) -> Vec<SourceType> {
        let Ok(proxy) = Screencast::new().await else {
            return Vec::new();
        };
        let Ok(types) = proxy.available_source_types().await else {
            // An old portal without the property: monitor is the guaranteed minimum.
            return vec![SourceType::Monitor];
        };
        let mut out = Vec::new();
        if types.contains(PortalSourceType::MONITOR) {
            out.push(SourceType::Monitor);
        }
        if types.contains(PortalSourceType::WINDOW) {
            out.push(SourceType::Window);
        }
        if types.contains(PortalSourceType::VIRTUAL) {
            out.push(SourceType::Virtual);
        }
        out
    }

    async fn start(&self, source_type: SourceType) -> Result<CaptureSource> {
        let proxy = Screencast::new().await.map_err(cap_err)?;

        // Asking for a type the portal does not support gets the session
        // closed with no explanation; checking first gives the user a useful
        // message.
        let supported = self.supported_sources().await;
        if !supported.contains(&source_type) {
            return Err(NdError::Unsupported(format!(
                "this desktop's portal does not offer {source_type:?} capture \
                 (available: {supported:?})"
            )));
        }

        // A session left open stays in the compositor until the app exits.
        self.stop().await?;
        let started = self.open(&proxy, source_type).await;
        if started.is_err()
            && let Err(err) = self.stop().await
        {
            tracing::warn!(%err, "the failed portal capture did not close");
        }
        started
    }

    async fn stop(&self) -> Result<()> {
        if let Some(session) = self.session.lock().await.take()
            && let Err(err) = session.close().await
        {
            // It may already have been closed by the compositor:
            // informational, and teardown must not fail over it.
            tracing::debug!(%err, "the portal session was already closed");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_screen_is_worth_restoring() {
        assert!(restores_selection(SourceType::Monitor, Some(1)));
        // Desktops that do not report a count keep the dialog-free restore.
        assert!(restores_selection(SourceType::Monitor, None));
        assert!(restores_selection(SourceType::Virtual, None));
        assert!(!restores_selection(SourceType::Window, Some(1)));
    }

    #[test]
    fn one_of_several_screens_asks() {
        // A laptop with an external monitor: the token from the first cast
        // skipped the portal's picker on every later one.
        assert!(!restores_selection(SourceType::Monitor, Some(2)));
        assert!(!restores_selection(SourceType::Monitor, Some(3)));
    }

    #[test]
    fn dismissed_dialog_is_a_cancel() {
        let dismissed = ashpd::Error::Response(ResponseError::Cancelled);
        assert!(matches!(portal_err(dismissed), NdError::Cancelled));
        let failed = ashpd::Error::Response(ResponseError::Other);
        assert!(matches!(portal_err(failed), NdError::Capture(_)));
    }

    #[test]
    fn asking_portal_restores_nothing() {
        let asking = PortalBackend::asking_every_time();
        for source_type in [SourceType::Monitor, SourceType::Virtual, SourceType::Window] {
            for monitors in [None, Some(1), Some(2)] {
                assert!(
                    !asking.restorable(source_type, monitors),
                    "{source_type:?} {monitors:?}"
                );
            }
        }
        assert!(PortalBackend::new().restorable(SourceType::Monitor, Some(1)));
    }

    #[test]
    fn unrestorable_selection_is_dropped() {
        let asked = |restorable, token| {
            let mode = CursorMode::EMBEDDED;
            format!(
                "{:?}",
                selection_options(SourceType::Window, mode, restorable, token)
            )
        };
        let once = asked(false, None);
        assert!(once.contains("persist_mode: Some(DoNot)"), "{once}");
        assert!(once.contains("restore_token: None"), "{once}");
        assert!(once.contains("multiple: Some(false)"), "{once}");
        let kept = asked(true, Some("token"));
        assert!(
            kept.contains("persist_mode: Some(ExplicitlyRevoked)"),
            "{kept}"
        );
        assert!(kept.contains("restore_token: Some(\"token\")"), "{kept}");
    }

    #[test]
    fn token_stays_with_its_source_kind() {
        // A shared token would make the portal restore a window session for
        // the next screen cast.
        let paths: Vec<_> = [SourceType::Monitor, SourceType::Virtual, SourceType::Window]
            .into_iter()
            .filter_map(restore_token_path)
            .collect();
        assert_eq!(paths.len(), 3, "every source kind needs somewhere to store");
        let unique: std::collections::HashSet<_> = paths.iter().collect();
        assert_eq!(unique.len(), paths.len(), "the paths must not collide");
    }

    #[test]
    fn restore_token_path_follows_xdg() {
        // Writes nothing; it only checks the path's shape.
        if let Some(path) = restore_token_path(SourceType::Monitor) {
            assert!(
                path.ends_with("bignetscreen/restore-token-monitor"),
                "{path:?}"
            );
        }
    }
}
