//! Keeping the user's own screen out of the virtual monitor's way.
//!
//! Adding a virtual monitor changes the set of monitors, and Mutter reacts by
//! looking for a stored configuration for that new set. There is none, so it
//! generates a default one from each monitor's preferred mode and scale,
//! discarding what the user chose: a laptop panel at scale 1.0 comes back at
//! 1.25 with variable refresh rate off, and casting looks like it made the
//! screen smaller.
//!
//! So [`crate::mutter`] takes the layout over: it snapshots the arrangement
//! before the virtual monitor appears and puts it back with the new screen
//! appended to the right, then restores the snapshot when the session ends.
//! The user's monitors keep the exact mode, scale and position they had.

use std::collections::HashMap;

use zbus::Connection;
use zbus::{OwnedVariant, Variant};

use nd_core::{NdError, Result};

/// How `ApplyMonitorsConfig` should treat the configuration.
///
/// `1` = temporary: it applies now and is not written to the user's stored
/// configuration: casting must not rewrite how someone's
/// desktop is laid out after the session ends.
const METHOD_TEMPORARY: u32 = 1;

/// How many times to try placing the extra screen.
const EXTEND_ATTEMPTS: u32 = 3;

/// How many times to retry restoring the layout.
const RESTORE_ATTEMPTS: u32 = 8;

/// The wait between attempts, while the monitor set settles.
const RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(300);

#[zbus::proxy(
    interface = "org.gnome.Mutter.DisplayConfig",
    default_service = "org.gnome.Mutter.DisplayConfig",
    default_path = "/org/gnome/Mutter/DisplayConfig"
)]
trait DisplayConfig {
    fn get_current_state(
        &self,
    ) -> zbus::Result<(
        u32,
        Vec<MonitorInfo>,
        Vec<LogicalMonitorState>,
        HashMap<String, OwnedVariant>,
    )>;

    #[zbus(signal)]
    fn monitors_changed(&self) -> zbus::Result<()>;

    fn apply_monitors_config(
        &self,
        serial: u32,
        method: u32,
        logical_monitors: &[LogicalMonitorConfig],
        properties: HashMap<&str, Variant<'_>>,
    ) -> zbus::Result<()>;
}

/// A monitor as `GetCurrentState` reports it: identity, modes, properties.
type MonitorInfo = (
    (String, String, String, String),
    Vec<(
        String,
        i32,
        i32,
        f64,
        f64,
        Vec<f64>,
        HashMap<String, OwnedVariant>,
    )>,
    HashMap<String, OwnedVariant>,
);

/// A logical monitor as `GetCurrentState` reports it.
///
/// `(x, y, scale, transform, primary, [(connector, vendor, product, serial)])`
type LogicalMonitorState = (
    i32,
    i32,
    f64,
    u32,
    bool,
    Vec<(String, String, String, String)>,
    HashMap<String, OwnedVariant>,
);

/// A logical monitor as `ApplyMonitorsConfig` expects it.
///
/// `(x, y, scale, transform, primary, [(connector, mode_id, properties)])`
type LogicalMonitorConfig = (
    i32,
    i32,
    f64,
    u32,
    bool,
    Vec<(String, String, HashMap<String, Variant<'static>>)>,
);

/// The desktop arrangement as it was before we touched anything.
#[derive(Debug, Clone)]
pub struct LayoutSnapshot {
    logical: Vec<LogicalMonitorConfig>,
    /// The top right corner of the monitor furthest right, in logical pixels:
    /// where a new screen goes, since it has to touch another one.
    right_corner: (i32, i32),
    layout_mode: u32,
    supports_layout_mode: bool,
    global_scale: Option<f64>,
    connectors: Vec<String>,
}

impl LayoutSnapshot {
    /// Reads the current arrangement.
    ///
    /// Returns `None` when `org.gnome.Mutter.DisplayConfig` is not there
    /// (another compositor, or Flatpak); the caller then skips the layout
    /// handling.
    pub async fn capture(conn: &Connection) -> Option<Self> {
        let proxy = DisplayConfigProxy::new(conn).await.ok()?;
        let (_serial, monitors, logical, props) = proxy.get_current_state().await.ok()?;
        let layout_mode = props
            .get("layout-mode")
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(1);
        let supports_layout_mode = props
            .get("supports-changing-layout-mode")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false);
        let global_scale = props
            .get("global-scale-required")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false)
            .then(|| logical.first().map_or(1.0, |logical| logical.2));
        let all_connectors = monitors
            .iter()
            .map(|((name, ..), ..)| name.clone())
            .collect();

        let mut config = Vec::new();
        let mut right_corner = (0, 0);
        for (x, y, scale, transform, primary, assigned, _) in logical {
            let mut connectors = Vec::new();
            for (connector, _, _, _) in &assigned {
                // The mode the monitor is on *right now*, not its preferred
                // one: reapplying the preferred mode is the very thing that
                // moved the user's screen to scale 1.25.
                if let Some(mode) = current_mode_of(&monitors, connector) {
                    let properties = applied_properties(&monitors, connector);
                    connectors.push((connector.clone(), mode, properties));
                }
            }
            if connectors.is_empty() {
                continue;
            }
            if let Some(width) = logical_width(&monitors, &assigned, scale, transform, layout_mode)
                && x + width > right_corner.0
            {
                right_corner = (x + width, y);
            }
            config.push((x, y, scale, transform, primary, connectors));
        }

        (!config.is_empty()).then_some(Self {
            logical: config,
            right_corner,
            layout_mode,
            supports_layout_mode,
            global_scale,
            connectors: all_connectors,
        })
    }

    fn properties(&self) -> HashMap<&str, Variant<'_>> {
        if self.supports_layout_mode {
            HashMap::from([("layout-mode", Variant::from(self.layout_mode))])
        } else {
            HashMap::new()
        }
    }

    /// Keep the current physical layout when the user rearranged it during capture.
    pub fn without(mut self, connector: &str) -> Option<Self> {
        self.connectors.retain(|name| name != connector);
        for logical in &mut self.logical {
            logical.5.retain(|(name, ..)| name != connector);
        }
        self.logical.retain(|logical| !logical.5.is_empty());
        if !self.logical.iter().any(|logical| logical.4)
            && let Some(first) = self.logical.first_mut()
        {
            first.4 = true;
        }
        // A layout starts at the origin: it moves there when the screen that
        // left was the first.
        let left = self.logical.iter().map(|logical| logical.0).min()?;
        let top = self.logical.iter().map(|logical| logical.1).min()?;
        for logical in &mut self.logical {
            logical.0 -= left;
            logical.1 -= top;
        }
        (!self.logical.is_empty()).then_some(self)
    }

    /// Reapplies the saved arrangement, with `virtual_connector` appended to
    /// its right at the given mode.
    ///
    /// The user's monitors keep the exact mode, scale and position they had.
    /// The new screen goes in at scale 1.0: it exists to receive a video
    /// stream, and any other scale would only make the receiver upscale.
    ///
    /// # Errors
    ///
    /// [`NdError::Capture`] when the compositor cannot say how the monitors are
    /// arranged, or refuses the new arrangement.
    pub async fn extend_with(
        &self,
        conn: &Connection,
        virtual_connector: &str,
        mode: &str,
    ) -> Result<()> {
        let proxy = DisplayConfigProxy::new(conn)
            .await
            .map_err(|e| NdError::Capture(e.to_string()))?;

        let mut logical = self.logical.clone();
        logical.push((
            self.right_corner.0,
            self.right_corner.1,
            self.global_scale.unwrap_or(1.0),
            0,
            false,
            vec![(
                virtual_connector.to_string(),
                mode.to_string(),
                HashMap::new(),
            )],
        ));

        let mut last = String::new();
        for attempt in 1..=EXTEND_ATTEMPTS {
            // A serial from before the monitor set last changed is refused.
            let (serial, ..) = proxy
                .get_current_state()
                .await
                .map_err(|e| NdError::Capture(e.to_string()))?;
            match proxy
                .apply_monitors_config(serial, METHOD_TEMPORARY, &logical, self.properties())
                .await
            {
                Ok(()) => return Ok(()),
                Err(err) => last = err.to_string(),
            }
            tracing::debug!(attempt, %last, "the extra screen was not placed");
            if attempt < EXTEND_ATTEMPTS {
                tokio::time::sleep(RETRY_DELAY).await;
            }
        }
        Err(NdError::Capture(format!(
            "could not arrange the extra screen: {last}"
        )))
    }

    /// Puts the arrangement back exactly as it was.
    ///
    /// Called when the session ends: Mutter regenerates a default layout when
    /// the virtual monitor goes away too, and that default is what changed the
    /// user's scale in the first place.
    ///
    /// Retried: `ApplyMonitorsConfig` rejects a configuration whose serial is
    /// not the current one ("the requested configuration is based on stale
    /// information"), and the serial keeps changing while the virtual monitor
    /// is being torn down.
    ///
    /// # Errors
    ///
    /// [`NdError::Capture`] when the compositor cannot be reached, or still
    /// refuses the arrangement after the last try.
    pub async fn restore(&self, conn: &Connection) -> Result<()> {
        let proxy = DisplayConfigProxy::new(conn)
            .await
            .map_err(|e| NdError::Capture(e.to_string()))?;

        let mut last = String::new();
        for attempt in 1..=RESTORE_ATTEMPTS {
            // Read the serial immediately before using it, every time.
            let (serial, monitors, ..) = proxy
                .get_current_state()
                .await
                .map_err(|e| NdError::Capture(e.to_string()))?;

            if monitors.len() != self.connectors.len()
                || monitors
                    .iter()
                    .any(|((name, ..), ..)| !self.connectors.contains(name))
            {
                // Stop returns before Mutter removes the virtual connector.
                // Let that transient topology settle before treating it as a
                // physical hotplug and preserving the compositor's layout.
                if attempt < RESTORE_ATTEMPTS {
                    tokio::time::sleep(RETRY_DELAY).await;
                    continue;
                }
                tracing::info!("monitor topology changed; preserving the compositor layout");
                return Ok(());
            }

            match proxy
                .apply_monitors_config(serial, METHOD_TEMPORARY, &self.logical, self.properties())
                .await
            {
                Ok(()) => return Ok(()),
                Err(err) => {
                    last = err.to_string();
                    tracing::debug!(attempt, %err, "layout restore rejected");
                    if attempt < RESTORE_ATTEMPTS {
                        tokio::time::sleep(RETRY_DELAY).await;
                    }
                }
            }
        }

        Err(NdError::Capture(format!(
            "could not restore the layout after {RESTORE_ATTEMPTS} attempts: {last}"
        )))
    }
}

/// The monitor properties `ApplyMonitorsConfig` takes back, as `GetCurrentState`
/// reported them, so reapplying a layout keeps underscanning, color mode and
/// RGB range.
fn applied_properties(
    monitors: &[MonitorInfo],
    connector: &str,
) -> HashMap<String, Variant<'static>> {
    let mut properties = HashMap::new();
    let Some((_, _, current)) = monitors.iter().find(|((name, ..), ..)| name == connector) else {
        return properties;
    };
    if let Some(value) = current
        .get("is-underscanning")
        .and_then(|v| bool::try_from(v).ok())
    {
        properties.insert("underscanning".into(), Variant::from(value));
    }
    for name in ["color-mode", "rgb-range"] {
        if let Some(value) = current.get(name).and_then(|v| u32::try_from(v).ok()) {
            properties.insert(name.into(), Variant::from(value));
        }
    }
    properties
}

/// The id of the mode a connector is currently using.
fn current_mode_of(monitors: &[MonitorInfo], connector: &str) -> Option<String> {
    let monitor = monitors.iter().find(|((c, ..), ..)| c == connector)?;
    monitor
        .1
        .iter()
        .find(|(_, _, _, _, _, _, props)| props.contains_key("is-current"))
        .map(|(id, ..)| id.clone())
}

/// A logical monitor's width in logical pixels (physical width ÷ scale).
fn logical_width(
    monitors: &[MonitorInfo],
    assigned: &[(String, String, String, String)],
    scale: f64,
    transform: u32,
    layout_mode: u32,
) -> Option<i32> {
    let (connector, ..) = assigned.first()?;
    let monitor = monitors.iter().find(|((c, ..), ..)| c == connector)?;
    let (_, width, height, ..) = monitor
        .1
        .iter()
        .find(|(_, _, _, _, _, _, props)| props.contains_key("is-current"))?;
    let extent = if transform % 2 == 1 { *height } else { *width };
    let scale = if layout_mode == 2 { 1.0 } else { scale };
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    Some((f64::from(extent) / scale).round() as i32)
}

/// Waits for the virtual monitor to show up and returns its connector name
/// (`Meta-0`, `Meta-1`, …).
///
/// Waiting is not optional: the monitor is only created once PipeWire has
/// negotiated its size, which happens when a pipeline connects to the stream,
/// well after `Start` returns. Looking right away finds nothing.
///
/// There is no API that reports the connector, so it is found by elimination:
/// the virtual one that was not there before.
pub async fn wait_for_virtual_connector(
    conn: &Connection,
    before: &[String],
    timeout: std::time::Duration,
) -> Option<String> {
    let Ok(proxy) = DisplayConfigProxy::new(conn).await else {
        return None;
    };

    // Driven by `MonitorsChanged`: the moment the extra screen appears, Mutter
    // has already applied its generated default layout, and the user's screen
    // shows the wrong scale until ours goes back on. Reacting to the signal
    // keeps that as short as the compositor allows; the timeout below only
    // covers a missed signal.
    let mut changed = proxy.receive_monitors_changed().await.ok();

    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Ok(connected) = connectors(conn).await
            && let Some(found) = new_virtual_connector(connected, before)
        {
            return Some(found);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }

        match changed.as_mut() {
            // Wake on the signal, with a ceiling so a missed signal cannot hang
            // this forever.
            Some(stream) => {
                let _ = tokio::time::timeout(
                    std::time::Duration::from_millis(500),
                    futures::StreamExt::next(stream),
                )
                .await;
            }
            None => tokio::time::sleep(std::time::Duration::from_millis(250)).await,
        }
    }
}

/// Mutter names its virtual outputs `Meta-N`. A cable plugged in meanwhile
/// brings another name: a screen nobody chose to share.
fn new_virtual_connector(connected: Vec<String>, before: &[String]) -> Option<String> {
    connected
        .into_iter()
        .find(|connector| connector.starts_with("Meta-") && !before.contains(connector))
}

/// The connector of the monitor GNOME considers primary.
///
/// Returns `None` only when the display configuration cannot be read at all.
pub async fn primary_connector(conn: &Connection) -> Option<String> {
    let proxy = DisplayConfigProxy::new(conn).await.ok()?;
    let (_serial, monitors, logical, _props) = proxy.get_current_state().await.ok()?;

    for (_x, _y, _scale, _transform, primary, assigned, _props) in &logical {
        if *primary && let Some((connector, ..)) = assigned.first() {
            return Some(connector.clone());
        }
    }
    // No monitor flagged primary (it happens on some setups): the first one is
    // a better answer than failing outright.
    monitors
        .first()
        .map(|((connector, ..), ..)| connector.clone())
}

/// The connectors currently attached.
///
/// # Errors
///
/// [`NdError::Capture`] when the display configuration cannot be read.
pub async fn connectors(conn: &Connection) -> Result<Vec<String>> {
    let state = async {
        DisplayConfigProxy::new(conn)
            .await?
            .get_current_state()
            .await
    };
    let (_, monitors, ..) = state.await.map_err(crate::cap_err)?;
    Ok(monitors
        .into_iter()
        .map(|((connector, ..), ..)| connector)
        .collect())
}

/// How many logical monitors the desktop has: the screens the portal's picker
/// lists. Unlike [`connectors`], mirrored outputs count once and a panel that
/// is attached but off (a closed lid) does not count.
///
/// Returns `None` when the display configuration cannot be read, or reports
/// no logical monitor.
pub async fn logical_monitor_count(conn: &Connection) -> Option<usize> {
    let proxy = DisplayConfigProxy::new(conn).await.ok()?;
    let (_, _, logical, _) = proxy.get_current_state().await.ok()?;
    (!logical.is_empty()).then_some(logical.len())
}

/// The preferred mode of a connector, and its size.
///
/// Puts the extra screen at the resolution the receiver actually has, rather
/// than whatever PipeWire happened to negotiate.
pub async fn preferred_mode(conn: &Connection, connector: &str) -> Option<(String, i32, i32)> {
    let proxy = DisplayConfigProxy::new(conn).await.ok()?;
    let (_, monitors, ..) = proxy.get_current_state().await.ok()?;
    let monitor = monitors.iter().find(|((c, ..), ..)| c == connector)?;
    monitor
        .1
        .iter()
        .find(|(_, _, _, _, _, _, props)| props.contains_key("is-preferred"))
        .or_else(|| monitor.1.first())
        .map(|(id, w, h, ..)| (id.clone(), *w, *h))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn portrait_layout_is_preserved() {
        let monitors = vec![(
            (
                "DP-1".into(),
                "vendor".into(),
                "panel".into(),
                "serial".into(),
            ),
            vec![(
                "mode".into(),
                1920,
                1080,
                60.0,
                1.0,
                vec![1.0, 2.0],
                HashMap::from([("is-current".into(), OwnedVariant::from(true))]),
            )],
            HashMap::new(),
        )];
        let assigned = vec![monitors[0].0.clone()];
        assert_eq!(logical_width(&monitors, &assigned, 2.0, 1, 1), Some(540));
        assert_eq!(logical_width(&monitors, &assigned, 2.0, 1, 2), Some(1080));
        assert_eq!(logical_width(&monitors, &assigned, 2.0, 0, 1), Some(960));
        assert_eq!(logical_width(&monitors, &assigned, 0.0, 0, 1), None);
    }

    #[test]
    fn plugged_screen_is_no_virtual_one() {
        let names = |names: &[&str]| names.iter().map(ToString::to_string).collect::<Vec<_>>();
        let before = names(&["eDP-1", "Meta-0"]);
        let plugged = names(&["eDP-1", "Meta-0", "HDMI-1"]);
        assert_eq!(new_virtual_connector(plugged, &before), None);
        let created = names(&["eDP-1", "Meta-0", "HDMI-1", "Meta-1"]);
        assert_eq!(
            new_virtual_connector(created, &before).as_deref(),
            Some("Meta-1")
        );
    }

    /// Screens 1080 lines high side by side, from `(x, connector, primary)`.
    fn snapshot(screens: &[(i32, &str, bool)]) -> LayoutSnapshot {
        let logical = screens.iter().map(|(x, name, primary)| {
            let assigned = vec![(name.to_string(), "mode".to_string(), HashMap::new())];
            (*x, 0, 1.0, 0, *primary, assigned)
        });
        LayoutSnapshot {
            logical: logical.collect(),
            right_corner: (6400, 0),
            layout_mode: 1,
            supports_layout_mode: false,
            global_scale: None,
            connectors: screens
                .iter()
                .map(|(_, name, _)| name.to_string())
                .collect(),
        }
    }

    #[test]
    fn layout_starts_at_origin() {
        let screens = [
            (0, "Meta-0", true),
            (1920, "DP-1", false),
            (4480, "DP-2", false),
        ];
        let left = snapshot(&screens).without("Meta-0").unwrap();
        let positions: Vec<_> = left.logical.iter().map(|l| (l.0, l.4)).collect();
        assert_eq!(positions, [(0, true), (2560, false)]);
        assert_eq!(left.connectors, ["DP-1", "DP-2"]);
    }

    /// [`LogicalMonitorConfig`] on the receiving side.
    type ReceivedMonitor = (
        i32,
        i32,
        f64,
        u32,
        bool,
        Vec<(String, String, HashMap<String, OwnedVariant>)>,
    );

    /// A compositor with one screen that lists another in its first `extra`
    /// answers, and how many it had given when a layout was applied.
    struct Compositor {
        extra: u32,
        answers: u32,
        applied: Option<u32>,
    }

    #[zbus::interface(name = "org.gnome.Mutter.DisplayConfig")]
    impl Compositor {
        fn get_current_state(
            &mut self,
        ) -> (
            u32,
            Vec<MonitorInfo>,
            Vec<LogicalMonitorState>,
            HashMap<String, OwnedVariant>,
        ) {
            self.answers += 1;
            let shown = 1 + usize::from(self.answers <= self.extra);
            let monitors = ["DP-1", "Meta-1"][..shown].iter().map(|name| {
                let identity = (
                    name.to_string(),
                    String::new(),
                    String::new(),
                    String::new(),
                );
                (identity, Vec::new(), HashMap::new())
            });
            (self.answers, monitors.collect(), Vec::new(), HashMap::new())
        }

        fn apply_monitors_config(
            &mut self,
            _serial: u32,
            _method: u32,
            _logical: Vec<ReceivedMonitor>,
            _properties: HashMap<String, OwnedVariant>,
        ) {
            self.applied = Some(self.answers);
        }
    }

    /// A screen plugged in while the virtual one was up makes the saved layout
    /// someone else's.
    #[tokio::test]
    async fn restore_waits_for_the_same_screens() {
        const PATH: &str = "/org/gnome/Mutter/DisplayConfig";
        for (extra, applied) in [(0, Some(1)), (2, Some(3)), (u32::MAX, None)] {
            let (conn, mutter) = crate::tests::stand_in_bus(|bus| {
                let compositor = Compositor {
                    extra,
                    answers: 0,
                    applied: None,
                };
                bus.serve_at(PATH, compositor)
            })
            .await;
            snapshot(&[(0, "DP-1", true)]).restore(&conn).await.unwrap();
            let objects = mutter.object_server();
            let compositor = objects.interface::<_, Compositor>(PATH).await.unwrap();
            assert_eq!(compositor.get().await.applied, applied, "{extra}");
        }
    }
}
