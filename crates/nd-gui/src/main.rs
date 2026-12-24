//! Entry point of the BigNetScreen graphical application.
//!
//! - [`app`]: the window, a client of the sharing service.
//! - [`i18n`]: gettext setup and the `tr!` macros.
//! - [`ndi_setup`]: the optional NDI runtime installation.
//! - [`pages`]: the parts of the window.

mod app;
mod i18n;
mod ndi_setup;
mod pages;

use std::process::ExitCode;

use app::AppModel;
use relm4::RelmApp;

const APP_ID: &str = "br.com.biglinux.BigNetScreen";
static STARTED: std::sync::LazyLock<std::time::Instant> =
    std::sync::LazyLock::new(std::time::Instant::now);

pub const APP_VERSION: &str = nd_service::VERSION;

const USAGE: &str = "\
BigNetScreen: share a Linux screen with network receivers.

Usage: bignetscreen [--version | --help]

Without arguments, opens the graphical application.";

fn main() -> ExitCode {
    // These answers must work without a display, portal or media plugins.
    let words: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|word| word.to_string_lossy().into_owned())
        .collect();
    match words.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => {}
        ["--version" | "-V"] => {
            println!("BigNetScreen {APP_VERSION}");
            return ExitCode::SUCCESS;
        }
        ["--help" | "-h"] => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        _ => {
            eprintln!(
                "bignetscreen: cannot take `{}`\n\n{USAGE}",
                words.join(" ").escape_debug()
            );
            return ExitCode::from(2);
        }
    }
    std::sync::LazyLock::force(&STARTED);
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    i18n::init();

    tracing::info!(
        version = APP_VERSION,
        sandboxed = nd_capture::is_sandboxed(),
        "BigNetScreen starting"
    );

    // Useful in a bug report: which encoder will actually be used.
    let driver = nd_core::pipeline::GpuDriver::detect();
    match nd_core::pipeline::best_encoder(driver, nd_core::pipeline::Acceleration::preferred()) {
        Ok(encoder) => tracing::info!(?driver, ?encoder, "video encoding"),
        Err(err) => tracing::error!(?driver, %err, "no H.264 encoder available"),
    }

    // Read once at start-up so that the first session already obeys them, and
    // so a broken settings file is reported here rather than at the moment
    // someone hits cast.
    let settings = nd_core::settings::current();
    tracing::info!(?settings, "preferences");

    let app = RelmApp::new(APP_ID);
    big_gtk_kit::css::install(
        include_str!("style.css"),
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    big_gtk_kit::install();
    app.run::<AppModel>(());
    ExitCode::SUCCESS
}
