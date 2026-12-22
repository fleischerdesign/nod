use tracing_subscriber::EnvFilter;

/// Initializes tracing to stderr (text format, ANSI auto).
pub fn init_tracing() {
    init_tracing_with(false, true);
}

/// Initializes tracing to stderr in text or JSON format.
///
/// Logs never go to stdout: stdout is reserved for command results and
/// machine-facing envelopes.
pub fn init_tracing_with(json: bool, ansi: bool) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    if json {
        let _ = tracing_subscriber::fmt()
            .json()
            .with_env_filter(filter)
            .with_target(false)
            .with_ansi(ansi)
            .with_writer(std::io::stderr)
            .try_init();
    } else {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_target(false)
            .with_ansi(ansi)
            .with_writer(std::io::stderr)
            .try_init();
    }
}
