//! The `tape-looper` executable. Everything lives in the `app` library; this parses the command line and
//! hands over. Run `tape-looper --help` for the commands.

use std::process::ExitCode;

// Debug builds install the allocator `assert_no_alloc` needs, so an allocation on the audio thread
// aborts with a message. Release builds use the system allocator and skip the check.
#[cfg(debug_assertions)]
#[global_allocator]
static ALLOCATOR: assert_no_alloc::AllocDisabler = assert_no_alloc::AllocDisabler;

fn main() -> ExitCode {
    match app::cli::parse(std::env::args().skip(1)) {
        Ok(cli) => app::run(cli),
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
