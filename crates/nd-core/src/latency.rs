//! Choosing between a quick response and smooth playback. A buffer absorbs
//! variance in arrival; it does not make up for an encoder or a network that
//! cannot keep up.
//!
//! Each protocol has its own knob: the pipeline latency on Miracast, where the
//! delay is certain; the negotiated `targetDelay` on Cast mirroring, which the
//! receiver may clamp or ignore; and none on the Cast HTTP path, whose buffer
//! is the receiver's own.

/// What to favor when delay and smoothness pull in opposite directions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Profile {
    /// As little delay as the receiver agrees to hold: a busy network or an
    /// impatient receiver stutters. Only the Cast paths go below
    /// [`Profile::Responsive`], which on Miracast is already the pipeline's
    /// minimum.
    Low,
    /// The lowest delay the pipeline can sustain.
    #[default]
    Responsive,
    /// Buffered playback: the picture rides out network variance, and
    /// everything, the pointer included, arrives later.
    Film,
}

/// Extra buffering asked of the pipeline in [`Profile::Film`]: enough for
/// ordinary Wi-Fi variance, and short enough to drag a window on the extra
/// screen.
pub const FILM_PIPELINE_LATENCY_MS: u64 = 400;

/// The playout delay asked of a Cast receiver in [`Profile::Film`].
pub const FILM_PLAYOUT_DELAY_MS: u32 = 400;

/// The playout delay a Cast session in [`Profile::Low`] asks for: a receiver
/// with its own player holds every frame this long, and Chromium's only gives
/// up repairing a frame after it. Never zero, an offer Chromium refuses.
pub const LOW_PLAYOUT_DELAY_MS: u32 = 5;

/// The profile in force.
pub fn current() -> Profile {
    crate::settings::in_force(|settings| settings.latency)
}

/// Is buffered playback in force?
pub fn is_film() -> bool {
    current() == Profile::Film
}

/// The playout delay to ask a Cast receiver for, given the profile. The only
/// knob where [`Profile::Low`] differs from [`Profile::Responsive`], which asks
/// for the minimum everywhere else.
pub fn cast_playout_delay_ms(responsive: u32) -> u32 {
    match current() {
        Profile::Low => LOW_PLAYOUT_DELAY_MS,
        Profile::Responsive => responsive,
        Profile::Film => FILM_PLAYOUT_DELAY_MS,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_responsive() {
        assert_eq!(Profile::default(), Profile::Responsive);
    }

    #[test]
    fn film_latency_stays_in_range() {
        // Below 150 ms there is not enough slack to absorb Wi-Fi variance; above
        // 1 s dragging a window onto the screen stops feeling connected.
        const _: () = assert!(FILM_PIPELINE_LATENCY_MS >= 150);
        const _: () = assert!(FILM_PIPELINE_LATENCY_MS <= 1000);
    }
}
