//! Tape Looper desktop app: the window, the command-line checks, and the wiring between the UI, the
//! engine and the audio backend.
//!
//! # POC 1 shape
//!
//! - [`audio`] opens the devices named in the [`config`] file through a `backend`, builds the `engine`
//!   at the sample rate and block size the backend agreed, and runs `Engine::process` inside the
//!   backend's process callback. In debug builds that callback runs under `assert_no_alloc`, so any
//!   allocation on the audio thread aborts with a message. [`Audio`] also keeps the
//!   engine's latency offset equal to the backend's measured round trip plus the config file's trim
//!   ([`latency`]).
//! - [`ui`] is the window: plain egui buttons and a text readout ([`readout`]), device pickers and the
//!   latency trim. It talks to the engine only through the engine's command queue and status atomics.
//! - Two subcommands check the POC 1 exit criteria on real hardware: [`soak`] (no dropouts or bridge
//!   faults over 30 minutes of recording and overdubbing) and [`loopback`] (an overdubbed click lands
//!   within 1 ms of the original). They are tested here without hardware on the backend's
//!   `SimBackend`: two simulated devices on drifting clocks, joined by a simulated cable, run through
//!   the same two-clock bridge as WASAPI, with stalls injected to check that faults are caught.
//!   `--sim` runs them the same way from the command line.
//! - [`cli`] parses the command line.
//!
//! There is no worker thread yet: POC 1 has no files to read or write on the audio path. It arrives with
//! chunked tapes in POC 2.
//!
//! # Threads
//!
//! The window (or the subcommand) runs on the main thread and owns the [`Audio`], which
//! must stay on the thread that started it. The engine runs on the backend's audio thread. They share
//! only the engine's lock-free command queue and status atomics, and the backend's health atomics.

pub mod audio;
pub mod cli;
pub mod config;
pub mod latency;
pub mod loopback;
pub mod readout;
pub mod soak;
pub mod ui;

use std::path::PathBuf;
use std::process::ExitCode;

use backend::{AudioBackend, Direction};

use crate::audio::{Audio, BackendChoice, open_backend};
use crate::cli::{Cli, Mode, Options, USAGE};
use crate::config::Config;

// Unit tests run under the allocator that `assert_no_alloc` needs, so the audio-thread path of every
// test that starts audio is checked for allocations too.
#[cfg(test)]
#[global_allocator]
static ALLOCATOR: assert_no_alloc::AllocDisabler = assert_no_alloc::AllocDisabler;

/// Runs what the command line asks for and returns the process's exit code: success, or failure if
/// something went wrong or a check failed.
pub fn run(cli: Cli) -> ExitCode {
    match cli.command {
        Mode::Help => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Mode::Window => run_window(&cli.options),
        Mode::Devices => report(list_devices(&cli.options)),
        Mode::Soak { duration } => report(run_soak(&cli.options, duration)),
        Mode::LoopbackTest {
            save,
            loop_seconds,
            wire,
        } => report(run_loopback(&cli.options, save, loop_seconds, wire)),
    }
}

/// Prints an error, if any, and turns the outcome into an exit code. `Ok(false)` is a failed check.
fn report(outcome: Result<bool, String>) -> ExitCode {
    match outcome {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

/// The config file for this run, the path it came from, and any problem reading it. The command line's
/// device choices and `--connect` override the file's but are not saved.
fn load_config(options: &Options) -> (Config, Option<PathBuf>, Option<String>) {
    let path = options.config.clone().or_else(Config::default_path);
    let (mut config, problem) = match &path {
        Some(path) => match Config::load(path) {
            Ok(config) => (config, None),
            Err(e) => (Config::default(), Some(format!("{e}. Using the defaults."))),
        },
        None => (Config::default(), None),
    };
    if options.input.is_some() {
        config.input_device = options.input.clone();
    }
    if options.output.is_some() {
        config.output_device = options.output.clone();
    }
    if options.connect {
        config.auto_connect = true;
    }
    (config, path, problem)
}

fn backend_for(options: &Options) -> Result<Box<dyn AudioBackend>, String> {
    if options.backend == BackendChoice::System && !cfg!(any(windows, target_os = "linux")) {
        eprintln!("There is no audio backend for this OS; running with no audio device.");
    }
    if options.connect && !(cfg!(target_os = "linux") && options.backend == BackendChoice::System) {
        eprintln!("--connect only links the PipeWire node on Linux; it changes nothing here.");
    }
    open_backend(options.backend).map_err(|e| format!("Could not open the audio system: {e}"))
}

fn run_window(options: &Options) -> ExitCode {
    let (config, path, problem) = load_config(options);
    let backend = match backend_for(options) {
        Ok(backend) => backend,
        Err(message) => return report(Err(message)),
    };
    // Command-line overrides are for one run: don't let the window save them.
    let path = if options.input.is_some() || options.output.is_some() || options.connect {
        None
    } else {
        path
    };
    let native = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Tape Looper")
            .with_inner_size([820.0, 560.0]),
        ..eframe::NativeOptions::default()
    };
    let outcome = eframe::run_native(
        "Tape Looper",
        native,
        Box::new(move |_| {
            // Audio starts here, after the window exists, on the main thread that owns it.
            let messages = problem.into_iter().collect();
            Ok(Box::new(ui::LooperWindow::new(
                backend, config, path, messages,
            )))
        }),
    );
    report(
        outcome
            .map(|()| true)
            .map_err(|e| format!("The window failed: {e}")),
    )
}

fn list_devices(options: &Options) -> Result<bool, String> {
    let backend = backend_for(options)?;
    let devices = backend.devices().map_err(|e| e.to_string())?;
    #[cfg(target_os = "linux")]
    if devices.is_empty() && options.backend == BackendChoice::System {
        println!(
            "On Linux there are no devices to pick: the app is one PipeWire node, \"{}\", with ports \
             in_L, in_R, out_L and out_R. Patch them in qpwgraph, Helvum or Carla, or with pw-link, \
             or let the app link them to the default input and output: `--connect` for one run, or \
             \"auto_connect\": true in the config file.",
            backend::DEFAULT_NODE_NAME
        );
        return Ok(true);
    }
    for direction in [Direction::Input, Direction::Output] {
        println!("{direction:?} devices:");
        for device in devices.iter().filter(|d| d.direction == direction) {
            println!(
                "  {}{}\n    {} channels, {:?} Hz\n    ID: {}",
                device.name,
                if device.is_default { " (default)" } else { "" },
                device.channels,
                device.sample_rates,
                device.id.as_str()
            );
        }
    }
    Ok(true)
}

fn run_soak(options: &Options, duration: std::time::Duration) -> Result<bool, String> {
    let (config, _, problem) = load_config(options);
    if let Some(problem) = problem {
        eprintln!("{problem}");
    }
    let backend = backend_for(options)?;
    let mut audio = Audio::start(backend.as_ref(), &config, None)
        .map_err(|e| format!("Audio did not start: {e}"))?;
    for note in audio.notes() {
        println!("{note}");
    }
    let info = audio.info();
    println!(
        "Soaking for {:.0} min after a 10 s warm-up. Input: {}. Output: {}. {} Hz, {}-frame blocks.",
        duration.as_secs_f64() / 60.0,
        info.input_device,
        info.output_device,
        info.sample_rate,
        info.max_block_frames
    );
    if cfg!(debug_assertions) {
        println!("Debug build: any allocation on the audio thread aborts the run.");
    }
    let soak_options = soak::SoakOptions {
        duration,
        ..soak::SoakOptions::default()
    };
    let report = soak::run(&mut audio, &soak_options, |line| println!("{line}"));
    println!("{report}");
    Ok(report.passed())
}

fn run_loopback(
    options: &Options,
    save: bool,
    loop_seconds: Option<f32>,
    wire: bool,
) -> Result<bool, String> {
    if wire && !(cfg!(target_os = "linux") && options.backend == BackendChoice::System) {
        return Err("--wire links a PipeWire node to itself, so it needs Linux and no --null or \
                    --sim. On Windows, use --input loopback:<output ID> (see `tape-looper devices`)."
            .to_owned());
    }
    let (mut config, path, problem) = load_config(options);
    if let Some(problem) = problem {
        eprintln!("{problem}");
    }
    let backend = backend_for(options)?;
    let mut test_options = loopback::LoopbackOptions::default();
    if let Some(seconds) = loop_seconds {
        test_options.loop_seconds = seconds;
    }
    test_options.wire = wire;
    let report = loopback::run(backend.as_ref(), &config, &test_options, |line| {
        println!("{line}");
    })
    .map_err(|e| e.to_string())?;
    println!("{report}");
    if save && report.loopback_input {
        println!(
            "Nothing saved: a trim measured through a loopback input does not apply to recording."
        );
    } else if save {
        let path = path.ok_or("No config file location on this machine; nothing saved.")?;
        // Keep the file's own device choices, not this run's overrides.
        let mut saved = Config::load(&path).unwrap_or_default();
        saved.latency_trim_ms = report.suggested_trim_ms();
        config.latency_trim_ms = saved.latency_trim_ms;
        saved.save(&path).map_err(|e| e.to_string())?;
        println!(
            "Saved a trim of {:+.1} ms to {}. Run the test again to check it.",
            config.latency_trim_ms,
            path.display()
        );
    }
    Ok(report.passed())
}
