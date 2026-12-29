//! Choosing between a quick response and smooth playback.
//!
//! The pointer travels in the same frames as the video, so buffering delays both
//! by the same amount. A buffer absorbs variance in arrival (frames landing 10 ms
//! apart and then 80 ms apart). It does not make up for an encoder or a network
//! that cannot keep up: it drains and refills, which adds delay and still
//! stutters. So the person chooses:
//!
//! | Profile | Delay | Suited to |
//! | --- | --- | --- |
//! | [`Profile::Responsive`] | the minimum the pipeline sustains | using the computer on the big screen |
//! | [`Profile::Film`] | a few hundred ms | anything you only watch |
//!
//! Each protocol has its own knob: the pipeline latency, held by the RTP sink, on
//! Miracast; the negotiated `targetDelay` on Cast mirroring; and the receiver's
//! own buffer, left alone, on the Cast HTTP path.
//!
//! On Miracast the buffering happens here and the delay is certain. On Cast the
//! packets leave as soon as they are encoded and `targetDelay` is a request the
//! receiver may clamp or ignore, so film mode can change nothing. The negotiation
//! logs the delay it asked for.

/// What to favor when delay and smoothness pull in opposite directions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Profile {
    /// As little delay as the receiver will agree to hold. A busy network or an
    /// impatient receiver stutters.
    ///
    /// Only the Cast paths can go below [`Profile::Responsive`]: on Miracast
    /// that one already asks for the pipeline's own minimum.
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

/// The playout delay a Cast session in [`Profile::Low`] asks for.
///
/// A receiver with its own player holds every frame this long, so it is delay
/// between the screen and the television; Chromium's player, which mirrors on
/// Google TV since Google Cast 3.74, shows frames by their timestamps and only
/// gives up repairing a frame after it. Never zero: Chromium refuses an offer
/// of zero and ends the session.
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
