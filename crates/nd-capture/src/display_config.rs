//! Keeping the user's own screen as it was while a virtual monitor exists.
//!
//! Mutter looks for a stored configuration each time the set of monitors
//! changes. For a set with a virtual monitor there is none, so it generates one
//! from each monitor's preferred mode and scale: a laptop panel at scale 1.0
//! comes back at 1.25 with variable refresh rate off.
//!
//! [`crate::mutter`] takes a snapshot of the arrangement before the virtual
//! monitor appears, applies it with the new screen appended to the right, and
//! restores it when the session ends.

use std::collections::HashMap;

use zbus::Connection;
use zbus::{OwnedVariant, Variant};

use nd_core::{NdError, Result};

/// The `ApplyMonitorsConfig` method that applies a configuration without
/// writing it to the user's stored ones.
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
    /// Reads the current arrangement. `None` when
    /// `org.gnome.Mutter.DisplayConfig` is not there (another compositor, or
    /// Flatpak).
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
                // The monitor's current mode: its preferred one may have
                // another scale and refresh rate.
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
    /// its right at the given mode and at scale 1.0, as any other scale makes
    /// the receiver upscale.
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

    /// Puts the arrangement back, since Mutter also generates a default one
    /// when the virtual monitor goes away.
    ///
    /// Retried: `ApplyMonitorsConfig` rejects a serial that is not the current
    /// one, and the serial keeps changing while the virtual monitor is torn
    /// down.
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
/// (`Meta-0`, `Meta-1`, …). It appears once a pipeline connects to the stream,
/// and no API names its connector, so it is the virtual one that was not there
/// before.
pub async fn wait_for_virtual_connector(
    conn: &Connection,
    before: &[String],
    timeout: std::time::Duration,
) -> Option<String> {
    let Ok(proxy) = DisplayConfigProxy::new(conn).await else {
        return None;
    };

    // Mutter applies its default layout as the extra screen appears, and the
    // user's screen shows the wrong scale until the saved one is back, so this
    // follows the signal. The timeout covers a missed one.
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

/// How many logical monitors the desktop has, which is what the portal's picker
/// lists: unlike [`connectors`], mirrored outputs count once and a closed lid's
/// panel not at all. `None` when the display configuration cannot be read or
/// reports none.
pub async fn logical_monitor_count(conn: &Connection) -> Option<usize> {
    let proxy = DisplayConfigProxy::new(conn).await.ok()?;
    let (_, _, logical, _) = proxy.get_current_state().await.ok()?;
    (!logical.is_empty()).then_some(logical.len())
}

/// The preferred mode of a connector, and its size.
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

    /// What `ApplyMonitorsConfig` was asked for, in its order.
    type Applied = (
        u32,
        u32,
        Vec<ReceivedMonitor>,
        HashMap<String, OwnedVariant>,
    );

    /// A compositor with one screen, turned on its side at 144 Hz, that lists
    /// another in its first `extra` answers. The serial is the answer's number.
    struct Compositor {
        extra: u32,
        answers: u32,
        applied: Vec<Applied>,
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
            let identity = |name: &str| (name.into(), String::new(), String::new(), String::new());
            let mode = |id: &str, rate, state: &str| {
                let state = HashMap::from([(state.into(), OwnedVariant::from(true))]);
                (id.into(), 2560, 1600, rate, 1.25, vec![1.0, 1.25], state)
            };
            let modes = vec![
                mode("60 Hz", 60.0, "is-preferred"),
                mode("144 Hz", 144.0, "is-current"),
            ];
            let picture = HashMap::from([
                ("is-underscanning".into(), OwnedVariant::from(true)),
                ("color-mode".into(), OwnedVariant::from(1u32)),
                ("display-name".into(), OwnedVariant::from(7u32)),
            ]);
            let mut monitors = vec![(identity("DP-1"), modes, picture)];
            if self.answers <= self.extra {
                monitors.push((identity("Meta-1"), Vec::new(), HashMap::new()));
            }
            let assigned = vec![identity("DP-1")];
            let logical = vec![(0, 0, 1.25, 1, true, assigned, HashMap::new())];
            let desktop = HashMap::from([
                ("layout-mode".into(), OwnedVariant::from(2u32)),
                (
                    "supports-changing-layout-mode".into(),
                    OwnedVariant::from(true),
                ),
            ]);
            (self.answers, monitors, logical, desktop)
        }

        fn apply_monitors_config(
            &mut self,
            serial: u32,
            method: u32,
            logical: Vec<ReceivedMonitor>,
            properties: HashMap<String, OwnedVariant>,
        ) {
            self.applied.push((serial, method, logical, properties));
        }
    }

    const PATH: &str = "/org/gnome/Mutter/DisplayConfig";

    /// Our end of the bus of a [`Compositor`], and its own.
    async fn compositor(extra: u32) -> (Connection, Connection) {
        crate::tests::stand_in_bus(|bus| {
            let compositor = Compositor {
                extra,
                answers: 0,
                applied: Vec::new(),
            };
            bus.serve_at(PATH, compositor)
        })
        .await
    }

    #[tokio::test]
    async fn screen_keeps_its_arrangement_beside_an_extra_one() {
        let (conn, mutter) = compositor(0).await;
        let before = LayoutSnapshot::capture(&conn).await.unwrap();
        before.extend_with(&conn, "Meta-1", "4K").await.unwrap();
        before.restore(&conn).await.unwrap();

        let screen = || {
            let picture = HashMap::from([
                ("underscanning".into(), OwnedVariant::from(true)),
                ("color-mode".into(), OwnedVariant::from(1u32)),
            ]);
            let shown = vec![("DP-1".into(), "144 Hz".into(), picture)];
            (0, 0, 1.25, 1, true, shown)
        };
        let shown = vec![("Meta-1".into(), "4K".into(), HashMap::new())];
        let extra = (1600, 0, 1.0, 0, false, shown);
        let desktop = || HashMap::from([("layout-mode".into(), OwnedVariant::from(2u32))]);
        let objects = mutter.object_server();
        let compositor = objects.interface::<_, Compositor>(PATH).await.unwrap();
        assert_eq!(
            compositor.get().await.applied,
            [
                (2, METHOD_TEMPORARY, vec![screen(), extra], desktop()),
                (3, METHOD_TEMPORARY, vec![screen()], desktop()),
            ]
        );
    }

    /// A screen plugged in while the virtual one was up makes the saved layout
    /// someone else's.
    #[tokio::test]
    async fn restore_waits_for_the_same_screens() {
        for (extra, serial) in [(0, Some(1)), (2, Some(3)), (u32::MAX, None)] {
            let (conn, mutter) = compositor(extra).await;
            snapshot(&[(0, "DP-1", true)]).restore(&conn).await.unwrap();
            let objects = mutter.object_server();
            let compositor = objects.interface::<_, Compositor>(PATH).await.unwrap();
            let applied = &compositor.get().await.applied;
            assert_eq!(applied.first().map(|call| call.0), serial, "{extra}");
        }
    }
}
