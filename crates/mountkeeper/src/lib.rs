pub mod cli;
pub mod tui;

use clap::Parser;

/// Entry point used by the binary and by the Python/Node `run(argv)` shims.
pub fn run(argv: Vec<String>) -> i32 {
    let _ = tracing_subscriber::fmt::try_init();
    match cli::Cli::try_parse_from(argv) {
        Ok(cli) => cli::dispatch(cli),
        Err(e) => {
            let code = e.exit_code();
            let _ = e.print();
            code
        }
    }
}

pub fn run_with_args<I, S>(args: I) -> i32
where
    I: IntoIterator<Item = S>,
    S: Into<std::ffi::OsString> + Clone,
{
    run(args
        .into_iter()
        .map(|s| s.into().to_string_lossy().into_owned())
        .collect())
}
