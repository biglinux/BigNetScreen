//! Gettext setup and the `tr!` macros every interface text goes through. The
//! `msgid`s are in English; the translations live in `po/<lang>.po` and are
//! installed as `<prefix>/share/locale/<lang>/LC_MESSAGES/bignetscreen.mo`.

use std::path::PathBuf;

/// The application's gettext domain.
pub const DOMAIN: &str = "bignetscreen";

/// Sets gettext up. Call once, at the start of `main`.
pub fn init() {
    // SAFETY: main calls this before starting threads or the runtime.
    unsafe { gettextrs::setlocale(gettextrs::LocaleCategory::LcAll, "") };

    // `BIGNETSCREEN_LOCALEDIR` allows running straight from the build tree;
    // installed, this program is `<prefix>/bin/bignetscreen`.
    let localedir = std::env::var_os("BIGNETSCREEN_LOCALEDIR")
        .map(PathBuf::from)
        .or_else(|| {
            let program = std::env::current_exe().ok()?;
            Some(program.parent()?.parent()?.join("share/locale"))
        });
    if let Some(localedir) = &localedir
        && let Err(err) = gettextrs::bindtextdomain(DOMAIN, localedir)
    {
        tracing::warn!(%err, "bindtextdomain failed; the UI will stay in the source language");
    }
    let _ = gettextrs::bind_textdomain_codeset(DOMAIN, "UTF-8");
    if let Err(err) = gettextrs::textdomain(DOMAIN) {
        tracing::warn!(%err, "textdomain failed");
    }
    tracing::debug!(?localedir, "i18n initialized");
}

/// Translates a piece of text.
#[macro_export]
macro_rules! tr {
    ($msg:expr) => {
        gettextrs::gettext($msg)
    };
}

/// Translates honoring plural forms.
#[macro_export]
macro_rules! tr_n {
    ($singular:expr, $plural:expr, $n:expr) => {
        gettextrs::ngettext($singular, $plural, $n as u32)
    };
}
