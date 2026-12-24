//! The log of an example, on standard error.

/// Shows what `RUST_LOG` asks for, or else `default`.
pub fn start(default: &str) {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default)),
        )
        .init();
}
