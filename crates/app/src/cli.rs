//! The command line: which mode to run, and options that override the config file for one run.

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

/// Usage text for `--help` and for mistakes on the command line.
pub const USAGE: &str = "\
Usage: tape-looper [COMMAND] [OPTIONS]

Commands:
  (none)            Open the window.
  devices           List the audio devices and their IDs.
  soak              Run the engine for a long time under random commands, recording and
                    overdubbing; fail on any dropout or bridge fault.
      --minutes N   How long to count, after a 10-second warm-up (default 30).
      --seconds N   The same in seconds.
  loopback-test     With a cable from the output to the input, measure the round trip and check
                    that an overdubbed click lands within 1 ms of the original.
      --save        Write the suggested latency trim to the config file.
      --loop-seconds N  Loop length for the test (default 2; the round trip must be under half).

Options for every command:
  --input ID        Use this input device for this run (IDs from `tape-looper devices`).
  --output ID       Use this output device for this run.
  --null            Use no audio device: silent input, discarded output.
  --config PATH     Read (and with --save, write) this config file instead of the usual one.
  -h, --help        Show this help.";

/// A parsed command line.
#[derive(Clone, Debug, PartialEq)]
pub struct Cli {
    /// What to run.
    pub command: Mode,
    /// Overrides for this run.
    pub options: Options,
}

/// What to run.
#[derive(Clone, Debug, PartialEq)]
pub enum Mode {
    /// Open the window.
    Window,
    /// Print [`USAGE`].
    Help,
    /// List the audio devices.
    Devices,
    /// Soak for this long after the warm-up.
    Soak {
        /// The counted duration.
        duration: Duration,
    },
    /// Run the loopback test.
    LoopbackTest {
        /// Write the suggested trim to the config file.
        save: bool,
        /// Loop length for the test, in seconds.
        loop_seconds: Option<f32>,
    },
}

/// Overrides for one run. Nothing here is saved.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Options {
    /// Input device ID instead of the config file's.
    pub input: Option<String>,
    /// Output device ID instead of the config file's.
    pub output: Option<String>,
    /// Run on the null backend.
    pub null: bool,
    /// Config file instead of the usual one.
    pub config: Option<PathBuf>,
}

/// A command line that could not be parsed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliError(pub String);

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}\n\n{USAGE}", self.0)
    }
}

impl std::error::Error for CliError {}

/// Parses the arguments after the program name.
pub fn parse<I>(args: I) -> Result<Cli, CliError>
where
    I: IntoIterator,
    I::Item: Into<String>,
{
    let mut args = args.into_iter().map(Into::into).peekable();
    let mut command = match args.peek().map(String::as_str) {
        Some("devices") => Mode::Devices,
        Some("soak") => Mode::Soak {
            duration: Duration::from_secs(30 * 60),
        },
        Some("loopback-test") => Mode::LoopbackTest {
            save: false,
            loop_seconds: None,
        },
        Some(word) if !word.starts_with('-') => {
            return Err(CliError(format!("unknown command `{word}`")));
        }
        _ => Mode::Window,
    };
    if command != Mode::Window {
        args.next();
    }

    let mut options = Options::default();
    while let Some(arg) = args.next() {
        let mut value = |name: &str| {
            args.next()
                .ok_or_else(|| CliError(format!("{name} needs a value")))
        };
        match (arg.as_str(), &mut command) {
            ("-h" | "--help", _) => command = Mode::Help,
            ("--input", _) => options.input = Some(value("--input")?),
            ("--output", _) => options.output = Some(value("--output")?),
            ("--config", _) => options.config = Some(PathBuf::from(value("--config")?)),
            ("--null", _) => options.null = true,
            ("--minutes", Mode::Soak { duration }) => {
                *duration = Duration::from_secs_f64(60.0 * number(&value("--minutes")?)?);
            }
            ("--seconds", Mode::Soak { duration }) => {
                *duration = Duration::from_secs_f64(number(&value("--seconds")?)?);
            }
            ("--save", Mode::LoopbackTest { save, .. }) => *save = true,
            ("--loop-seconds", Mode::LoopbackTest { loop_seconds, .. }) => {
                *loop_seconds = Some(number(&value("--loop-seconds")?)? as f32);
            }
            _ => return Err(CliError(format!("unexpected argument `{arg}`"))),
        }
    }
    Ok(Cli { command, options })
}

/// A positive, finite number.
fn number(text: &str) -> Result<f64, CliError> {
    text.parse::<f64>()
        .ok()
        .filter(|n| n.is_finite() && *n > 0.0)
        .ok_or_else(|| CliError(format!("`{text}` is not a positive number")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(args: &[&str]) -> Cli {
        parse(args.iter().copied()).unwrap()
    }

    #[test]
    fn no_arguments_opens_the_window() {
        assert_eq!(
            parsed(&[]),
            Cli {
                command: Mode::Window,
                options: Options::default()
            }
        );
        assert!(parsed(&["--null"]).options.null);
    }

    #[test]
    fn soak_takes_minutes_or_seconds() {
        let soak = |args: &[&str]| match parsed(args).command {
            Mode::Soak { duration } => duration,
            other => panic!("{other:?}"),
        };
        assert_eq!(soak(&["soak"]), Duration::from_secs(1800));
        assert_eq!(soak(&["soak", "--minutes", "5"]), Duration::from_secs(300));
        assert_eq!(soak(&["soak", "--seconds", "90"]), Duration::from_secs(90));
    }

    #[test]
    fn loopback_test_options_and_device_overrides() {
        let cli = parsed(&[
            "loopback-test",
            "--save",
            "--input",
            "in-id",
            "--output",
            "out-id",
            "--loop-seconds",
            "3",
            "--config",
            "my.json",
        ]);
        assert_eq!(
            cli.command,
            Mode::LoopbackTest {
                save: true,
                loop_seconds: Some(3.0)
            }
        );
        assert_eq!(cli.options.input.as_deref(), Some("in-id"));
        assert_eq!(cli.options.output.as_deref(), Some("out-id"));
        assert_eq!(cli.options.config, Some(PathBuf::from("my.json")));
    }

    #[test]
    fn mistakes_are_errors() {
        for args in [
            &["record"][..],
            &["soak", "--save"],
            &["devices", "--minutes", "3"],
            &["soak", "--minutes"],
            &["soak", "--minutes", "-2"],
            &["soak", "--minutes", "lots"],
            &["--input"],
        ] {
            assert!(parse(args.iter().copied()).is_err(), "{args:?}");
        }
    }

    #[test]
    fn help_wins() {
        assert_eq!(parsed(&["soak", "--help"]).command, Mode::Help);
        assert_eq!(parsed(&["-h"]).command, Mode::Help);
    }
}
