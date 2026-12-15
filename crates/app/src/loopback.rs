//! `tape-looper loopback-test`: with a cable from the output back to the input, checks that an overdub
//! lands where it was heard, and measures the true round-trip latency.
//!
//! This is the check for the POC 1 exit criterion "a click overdubbed against an existing click lands
//! within 1 ms of it after latency compensation". It drives the real engine on the real devices:
//!
//! 1. Starts audio and waits for the backend's latency measurement to settle. The engine's offset is
//!    then the reported round trip plus the config file's trim, and stays fixed for the test.
//! 2. Records a first take while a click is played into the output. The click travels down the cable
//!    and is recorded; the time from playing it to it arriving at the engine's input is the **measured
//!    round trip**.
//! 3. The loop plays the recorded click back, again through the cable. One full pass is recorded in
//!    replace mode, punched in and out half a loop away from the click, so the tape now holds the
//!    click as it came back from playing the loop: the overdub.
//! 4. On the next pass, the click is played from where the overdub put it. Its distance from where the
//!    original click played is the **landing error**: zero when the offset matches the true round trip.
//!
//! The click is found in the engine's own output stream, not through the cable, so the landing error is
//! exact to the frame. A virtual cable (such as VB-Audio's) works as well as a real one, and `--sim`
//! runs it on the backend's simulated devices and cable, with no hardware at all.
//!
//! Two cable-free paths run the same test on the real audio system:
//!
//! - On Windows the input can be a loopback capture of the output (`--input loopback:<output ID>`,
//!   listed by `tape-looper devices`), through real WASAPI streams. The round trip runs through the
//!   Windows mixer.
//! - On Linux, `--wire` links the PipeWire node's outputs to its own inputs: a cable inside the graph.
//!   The round trip is exactly one graph cycle, which no port reports as latency.
//!
//! Either way the click plays at -54 dBFS, which is inaudible on speakers and comes back exactly,
//! since the path is digital. The round trip does not pass the device's converters, so the overdub is
//! checked against the measured round trip (the engine placed it exactly one offset back), and the
//! suggested trim is not saved.
//!
//! The suggested trim makes the offset equal the measured round trip; `--save` writes it to the config
//! file. Run the test again to see it pass.

use std::fmt;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use backend::{AudioBackend, BackendError, Connect, Latency, Process};
use engine::{Command, ParamId, TrackState, TrackStatus};
use rtrb::{Consumer, Producer, RingBuffer};

use crate::audio::Audio;
use crate::config::Config;
use crate::readout;

/// The click's level, as played into the output.
const CLICK: f32 = 0.5;
/// The click's level when the input is a copy of the output made inside the audio system (-54 dBFS):
/// inaudible. That path is otherwise digital silence, so the click is detected down to an eighth of
/// this (-72 dBFS): on Windows the bridge's resampler and any audio effects on the output smear a
/// one-sample click, and it came back at about a third of its level on a laptop's speakers.
const QUIET_CLICK: f32 = 0.002;
/// Frames the capture ring holds: over a second even at 192 kHz.
const CAPTURE_FRAMES: usize = 1 << 18;
/// The landing error the exit criterion allows, in milliseconds.
const ALLOWED_ERROR_MS: f64 = 1.0;

/// How to run the loopback test.
#[derive(Clone, Debug, PartialEq)]
pub struct LoopbackOptions {
    /// How long to let the backend's latency measurement settle before starting.
    pub settle: Duration,
    /// Loop length in seconds. The round trip must be shorter than half of it.
    pub loop_seconds: f32,
    /// The quietest returning click that counts, as a linear peak (0.01 is -40 dBFS).
    pub threshold: f32,
    /// Ask the backend to link the outputs to the inputs itself ([`Connect::OwnOutputs`]: on Linux, a
    /// cable inside the PipeWire graph). Backends that open devices ignore it.
    pub wire: bool,
}

impl Default for LoopbackOptions {
    /// Settles for 1.5 s, records a 2-second loop, accepts a click down to -40 dBFS, and expects a
    /// cable.
    fn default() -> Self {
        Self {
            settle: Duration::from_millis(1500),
            loop_seconds: 2.0,
            threshold: 0.01,
            wire: false,
        }
    }
}

/// What the loopback test measured.
#[derive(Clone, Debug, PartialEq)]
pub struct LoopbackReport {
    /// The engine's sample rate.
    pub sample_rate: u32,
    /// The round trip the backend reported when the offset was set.
    pub reported: Latency,
    /// The trim from the config file, in milliseconds.
    pub trim_ms: f32,
    /// The offset the engine placed the overdub with, in frames.
    pub offset_frames: u32,
    /// Frames from playing the click to it arriving at the engine's input.
    pub round_trip_frames: i64,
    /// Where the overdubbed click landed relative to the original, in frames; positive is late.
    pub landing_error_frames: i64,
    /// The level the click came back at, as a linear peak.
    pub returned_peak: f32,
    /// Whether the input was a copy of the output made inside the audio system (Windows loopback
    /// capture, or a PipeWire node wired to itself): then the round trip and suggested trim do not
    /// apply to recording.
    pub loopback_input: bool,
}

impl LoopbackReport {
    /// The landing error in milliseconds; positive is late.
    pub fn landing_error_ms(&self) -> f64 {
        self.landing_error_frames as f64 * 1e3 / f64::from(self.sample_rate)
    }

    /// The trim that makes the offset equal the measured round trip, in milliseconds.
    pub fn suggested_trim_ms(&self) -> f32 {
        let missing = self.round_trip_frames - i64::from(self.reported.round_trip_frames());
        (missing as f64 * 1e3 / f64::from(self.sample_rate)) as f32
    }

    /// How far the overdub landed from where the measured round trip puts it, in milliseconds: the
    /// landing error minus what the offset lacks of the measured round trip. Near zero when the engine
    /// placed the overdub exactly one offset behind and the delay held still between the takes.
    pub fn residual_ms(&self) -> f64 {
        let predicted = self.round_trip_frames - i64::from(self.offset_frames);
        (self.landing_error_frames - predicted) as f64 * 1e3 / f64::from(self.sample_rate)
    }

    /// Whether the overdub landed within 1 ms of the original. Through a loopback input, where no trim
    /// can line it up for recording, whether it landed within 1 ms of where the measured round trip
    /// puts it ([`residual_ms`](Self::residual_ms)).
    pub fn passed(&self) -> bool {
        let error = if self.loopback_input {
            self.residual_ms()
        } else {
            self.landing_error_ms()
        };
        error.abs() <= ALLOWED_ERROR_MS
    }
}

impl fmt::Display for LoopbackReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let rate = self.sample_rate;
        let ms = |frames: i64| readout::millis(frames as f64, rate);
        writeln!(
            f,
            "Reported latency: {}.",
            readout::latency(self.reported, self.trim_ms, Some(self.offset_frames), rate)
        )?;
        writeln!(
            f,
            "Measured round trip (click out to click back in): {} ({} frames), returned at {}.",
            ms(self.round_trip_frames),
            self.round_trip_frames,
            readout::dbfs(self.returned_peak)
        )?;
        let error = self.landing_error_frames;
        let direction = match error {
            0 => "exactly on the original".to_owned(),
            e if e > 0 => format!("{} late ({e} frames)", ms(e)),
            e => format!("{} early ({} frames)", ms(-e), -e),
        };
        writeln!(f, "The overdubbed click landed {direction}.")?;
        if self.loopback_input {
            writeln!(
                f,
                "The input is a copy of the output made inside the audio system, so this checks \
                 that the overdub landed where the measured round trip puts it: {:.2} ms off.",
                self.residual_ms()
            )?;
            writeln!(
                f,
                "A trim of {:+.1} ms would line it up on this path, but the path does not pass the \
                 device's converters, so it is not saved.",
                self.suggested_trim_ms()
            )?;
        } else {
            writeln!(
                f,
                "Suggested trim: {:+.1} ms (`--save` writes it to the config file).",
                self.suggested_trim_ms()
            )?;
        }
        if self.passed() {
            write!(f, "PASS (within {ALLOWED_ERROR_MS} ms)")
        } else {
            write!(f, "FAIL (must be within {ALLOWED_ERROR_MS} ms)")
        }
    }
}

/// Why the loopback test could not measure anything.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoopbackError(pub String);

impl fmt::Display for LoopbackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LoopbackError {}

impl From<BackendError> for LoopbackError {
    fn from(error: BackendError) -> Self {
        Self(error.to_string())
    }
}

/// Runs the loopback test on `backend` with the devices and trim in `config`, calling `progress` with a
/// line at each stage. Takes about `settle` plus four loop lengths.
pub fn run(
    backend: &dyn AudioBackend,
    config: &Config,
    options: &LoopbackOptions,
    mut progress: impl FnMut(&str),
) -> Result<LoopbackReport, LoopbackError> {
    let (tap, capture, click) = tap();
    let mut stream_config = config.stream_config();
    if options.wire {
        stream_config.connect = Connect::OwnOutputs;
    }
    let audio = Audio::start_stream(
        backend,
        stream_config,
        config.latency_trim_ms,
        Some(Box::new(tap)),
    )?;
    let rate = audio.info().sample_rate;
    let loopback_input = audio.info().input_is_loopback;
    let (level, threshold) = if loopback_input {
        (QUIET_CLICK, QUIET_CLICK / 8.0)
    } else {
        (CLICK, options.threshold)
    };
    progress(&format!(
        "Input: {}. Output: {}. {} Hz.",
        audio.info().input_device,
        audio.info().output_device,
        rate
    ));
    for note in audio.notes() {
        progress(note);
    }
    let mut test = Test {
        audio,
        capture,
        follow_latency: true,
    };

    // 1. Let the latency settle, then freeze the offset. Replace mode for the measuring pass.
    test.send(Command::SetParam(ParamId::Overdub, 0.0))?;
    test.wait(options.settle);
    test.follow_latency = false;
    test.audio.update_latency_offset(TrackState::Stopped);
    let reported = test.audio.latency();
    let offset_frames = test
        .audio
        .latency_offset_frames()
        .ok_or_else(|| LoopbackError("the engine never got a latency offset".to_owned()))?;
    progress(&format!(
        "Latency: {}",
        readout::latency(reported, config.latency_trim_ms, Some(offset_frames), rate)
    ));

    // 2. A first take with a click played into the output partway through.
    let loop_duration = Duration::from_secs_f32(options.loop_seconds.max(0.2));
    progress("Recording a click through the cable...");
    test.send(Command::Record)?;
    test.wait(loop_duration / 10);
    click.store(level.to_bits(), Ordering::Relaxed);
    test.wait(loop_duration * 9 / 10);
    let take_end = test.capture.frames();
    test.send(Command::Play)?;
    let status = test.wait_for("the loop to start", |status, _| {
        status.state == TrackState::Playing
    })?;
    let length = status.length_frames;

    let (played, _) = find_click(&test.capture.output, 0..take_end, threshold)
        .ok_or_else(|| LoopbackError("the click was never played (a bug)".to_owned()))?;
    let (arrived, returned_peak) = find_click(&test.capture.input, played..take_end, threshold)
        .ok_or_else(|| {
            let loudest = find_click(&test.capture.input, played..take_end, 0.0)
                .map_or(0.0, |(_, level)| level);
            LoopbackError(format!(
                "No click came back within {:.1} s (the loudest input was {}; the click needs {}). \
                 Connect a cable (or a virtual cable) from the output to the input and check the \
                 input level, or use a longer --loop-seconds.",
                (take_end - played) as f64 / f64::from(rate),
                readout::dbfs(loudest),
                readout::dbfs(threshold)
            ))
        })?;
    let round_trip = arrived - played;
    let longest = round_trip.max(offset_frames as usize);
    if 2 * longest + rate as usize / 20 >= length {
        return Err(LoopbackError(format!(
            "The round trip ({}) or the offset ({}) is too long for a {:.1} s loop; use a longer \
             --loop-seconds.",
            readout::millis(round_trip as f64, rate),
            readout::millis(f64::from(offset_frames), rate),
            options.loop_seconds
        )));
    }
    progress(&format!(
        "The click came back after {}.",
        readout::millis(round_trip as f64, rate)
    ));

    // 3. Find where the loop plays the click, and replace one pass punched half a loop away from it.
    test.wait_for("the loop's first pass", |_, capture| {
        capture.frames() >= take_end + length
    })?;
    let (first_pass, _) = find_click(&test.capture.output, take_end..take_end + length, threshold)
        .ok_or_else(|| LoopbackError("the loop did not play the recorded click".to_owned()))?;
    let margin = rate as usize / 20;
    // `pass` is where the click plays on the pass the punch-in falls in.
    let mut pass = first_pass;
    while pass + length / 2 < test.capture.frames() + margin {
        pass += length;
    }
    let punch_in = pass + length / 2;
    progress("Overdubbing one pass...");
    test.wait_for("the punch-in point", |_, capture| {
        capture.frames() >= punch_in
    })?;
    test.send(Command::Record)?;
    test.wait_for("the punch-out point", |_, capture| {
        capture.frames() >= punch_in + length
    })?;
    test.send(Command::Record)?;

    // 4. The pass after the overdub plays the click from where it landed.
    let expected = pass + 2 * length;
    let window = expected - length / 4..expected + length / 4;
    test.wait_for("the pass after the overdub", |_, capture| {
        capture.frames() >= window.end
    })?;
    let (landed, _) = find_click(&test.capture.output, window, threshold)
        .ok_or_else(|| LoopbackError("the overdub lost the click".to_owned()))?;

    test.capture.drain();
    let dropped = test.capture.dropped.load(Ordering::Relaxed);
    if dropped > 0 {
        return Err(LoopbackError(format!(
            "the capture fell behind and lost {dropped} frames"
        )));
    }
    Ok(LoopbackReport {
        sample_rate: rate,
        reported,
        trim_ms: config.latency_trim_ms,
        offset_frames,
        round_trip_frames: round_trip as i64,
        landing_error_frames: landed as i64 - expected as i64,
        returned_peak,
        loopback_input,
    })
}

/// The loudest sample in `samples[range]` (clipped to the slice), as its index and absolute level, if
/// it reaches `threshold`. The first one wins a tie.
pub fn find_click(samples: &[f32], range: Range<usize>, threshold: f32) -> Option<(usize, f32)> {
    let end = range.end.min(samples.len());
    let start = range.start.min(end);
    let mut best: Option<(usize, f32)> = None;
    for (i, sample) in samples[start..end].iter().enumerate() {
        let level = sample.abs();
        if best.is_none_or(|(_, b)| level > b) {
            best = Some((start + i, level));
        }
    }
    best.filter(|&(_, level)| level >= threshold)
}

/// The test's audio and everything it has captured so far.
struct Test {
    audio: Audio,
    capture: Capture,
    /// Whether to keep the latency offset following the backend's measurement.
    follow_latency: bool,
}

impl Test {
    const POLL: Duration = Duration::from_millis(5);
    /// How long any stage may take before the test gives up.
    const TIMEOUT: Duration = Duration::from_secs(20);

    fn send(&mut self, command: Command) -> Result<(), LoopbackError> {
        if self.audio.send(command) {
            Ok(())
        } else {
            Err(LoopbackError(
                "the engine stopped taking commands".to_owned(),
            ))
        }
    }

    /// One poll: drains the capture and keeps the offset current (until it is frozen).
    fn poll(&mut self) -> TrackStatus {
        self.capture.drain();
        let status = self.audio.status();
        if self.follow_latency {
            self.audio.update_latency_offset(status.state);
        }
        status
    }

    fn wait(&mut self, duration: Duration) {
        let end = Instant::now() + duration;
        while Instant::now() < end {
            self.poll();
            thread::sleep(Self::POLL);
        }
    }

    fn wait_for(
        &mut self,
        what: &str,
        mut done: impl FnMut(&TrackStatus, &Capture) -> bool,
    ) -> Result<TrackStatus, LoopbackError> {
        let give_up = Instant::now() + Self::TIMEOUT;
        loop {
            let status = self.poll();
            if done(&status, &self.capture) {
                return Ok(status);
            }
            if Instant::now() > give_up {
                return Err(LoopbackError(format!(
                    "timed out waiting for {what} (is audio running? {})",
                    readout::health(&self.audio.health())
                )));
            }
            thread::sleep(Self::POLL);
        }
    }
}

/// Builds the audio-thread stage that plays the click and captures the engine's first input and first
/// output channel, the reader for that capture, and the switch that plays one click: store the click's
/// level in it, as `f32` bits.
fn tap() -> (Tap, Capture, Arc<AtomicU32>) {
    let (producer, consumer) = RingBuffer::new(CAPTURE_FRAMES);
    let click = Arc::new(AtomicU32::new(0));
    let dropped = Arc::new(AtomicU64::new(0));
    let tap = Tap {
        click: Arc::clone(&click),
        frames: producer,
        dropped: Arc::clone(&dropped),
    };
    let capture = Capture {
        frames: consumer,
        input: Vec::new(),
        output: Vec::new(),
        dropped,
    };
    (tap, capture, click)
}

/// Runs on the audio thread after the engine: adds the click to every output when asked, then copies
/// the first input and output channel into the capture ring. Never allocates or blocks.
struct Tap {
    /// The level of a click to play, as `f32` bits; 0 for none.
    click: Arc<AtomicU32>,
    frames: Producer<[f32; 2]>,
    dropped: Arc<AtomicU64>,
}

impl Process for Tap {
    fn process(&mut self, inputs: &[&[f32]], outputs: &mut [&mut [f32]]) {
        let level = f32::from_bits(self.click.swap(0, Ordering::Relaxed));
        if level != 0.0 {
            for channel in outputs.iter_mut() {
                if let Some(first) = channel.first_mut() {
                    *first += level;
                }
            }
        }
        let Some(output) = outputs.first() else {
            return;
        };
        for (n, &out) in output.iter().enumerate() {
            let input = inputs.first().map_or(0.0, |channel| channel[n]);
            if self.frames.push([input, out]).is_err() {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// The control thread's copy of everything the tap captured, frame 0 being the stream's first frame.
struct Capture {
    frames: Consumer<[f32; 2]>,
    input: Vec<f32>,
    output: Vec<f32>,
    dropped: Arc<AtomicU64>,
}

impl Capture {
    /// Moves everything waiting in the ring into the vectors.
    fn drain(&mut self) {
        let Ok(chunk) = self.frames.read_chunk(self.frames.slots()) else {
            return;
        };
        let (first, second) = chunk.as_slices();
        for &[input, output] in first.iter().chain(second) {
            self.input.push(input);
            self.output.push(output);
        }
        chunk.commit_all();
    }

    /// Frames captured so far.
    fn frames(&self) -> usize {
        self.output.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use backend::{NullBackend, SimBackend, SimDevice};

    #[test]
    fn the_click_is_the_loudest_sample_in_range_if_loud_enough() {
        let mut samples = vec![0.001; 100];
        samples[30] = -0.4;
        samples[31] = 0.3;
        samples[80] = 0.9;
        assert_eq!(find_click(&samples, 0..60, 0.01), Some((30, 0.4)));
        assert_eq!(find_click(&samples, 0..1000, 0.01), Some((80, 0.9)));
        assert_eq!(find_click(&samples, 40..70, 0.01), None);
        assert_eq!(find_click(&samples, 200..300, 0.01), None);
    }

    fn quick() -> LoopbackOptions {
        LoopbackOptions {
            settle: Duration::from_millis(100),
            loop_seconds: 0.5,
            ..LoopbackOptions::default()
        }
    }

    /// A simulated cable with a 20 ms round trip; the backend reports `reported` as its latency.
    fn cable(reported: Latency) -> NullBackend {
        NullBackend::new().with_cable(960).with_latency(reported)
    }

    #[test]
    fn with_an_accurate_report_the_overdub_lands_on_the_original() {
        let backend = cable(Latency {
            input_frames: 300,
            output_frames: 660,
        });
        let report = run(&backend, &Config::default(), &quick(), |_| {}).unwrap();
        assert_eq!(report.round_trip_frames, 960, "{report}");
        assert_eq!(report.offset_frames, 960, "{report}");
        assert_eq!(report.landing_error_frames, 0, "{report}");
        assert!(report.passed());
        assert_eq!(report.suggested_trim_ms(), 0.0);
    }

    #[test]
    fn a_short_report_makes_overdubs_late_and_the_suggested_trim_fixes_it() {
        let backend = cable(Latency {
            input_frames: 0,
            output_frames: 480,
        });
        let report = run(&backend, &Config::default(), &quick(), |_| {}).unwrap();
        assert_eq!(report.landing_error_frames, 480, "{report}");
        assert!(!report.passed());
        assert_eq!(report.suggested_trim_ms(), 10.0);

        let trimmed = Config {
            latency_trim_ms: report.suggested_trim_ms(),
            ..Config::default()
        };
        let report = run(&backend, &trimmed, &quick(), |_| {}).unwrap();
        assert_eq!(report.landing_error_frames, 0, "{report}");
        assert!(report.passed());
    }

    /// Long enough for the bridge's latency measurement to settle.
    fn settled() -> LoopbackOptions {
        LoopbackOptions {
            settle: Duration::from_millis(1500),
            loop_seconds: 0.5,
            ..LoopbackOptions::default()
        }
    }

    #[test]
    fn across_drifting_devices_the_reported_latency_lands_the_overdub_within_1_ms() {
        // Exit criterion 3 on simulated hardware: two devices on separate clocks at different rates,
        // through the real bridge, with nothing but the backend's own latency measurement.
        let backend = SimBackend::new()
            .with_input(SimDevice {
                sample_rate: 44_100,
                period_frames: 441,
            })
            .with_drift_ppm(120.0)
            .with_jitter_ms(1.5);
        let report = run(&backend, &Config::default(), &settled(), |_| {}).unwrap();
        assert!(report.passed(), "{report}");
        assert!(report.round_trip_frames > 0, "{report}");
    }

    #[test]
    fn a_hidden_cable_delay_makes_overdubs_late_until_the_suggested_trim_is_saved() {
        let backend = SimBackend::new()
            .with_drift_ppm(-60.0)
            .with_cable_delay(Duration::from_millis(5));
        let report = run(&backend, &Config::default(), &settled(), |_| {}).unwrap();
        assert!(!report.passed(), "{report}");
        assert!((report.landing_error_ms() - 5.0).abs() <= 1.0, "{report}");
        assert!((report.suggested_trim_ms() - 5.0).abs() <= 1.0, "{report}");

        let trimmed = Config {
            latency_trim_ms: report.suggested_trim_ms(),
            ..Config::default()
        };
        let report = run(&backend, &trimmed, &settled(), |_| {}).unwrap();
        assert!(report.passed(), "{report}");
    }

    #[test]
    fn through_loopback_capture_the_check_is_against_the_measured_round_trip() {
        let report = |loopback_input| {
            LoopbackReport {
                sample_rate: 48_000,
                reported: Latency::default(),
                trim_ms: 0.0,
                offset_frames: 960,
                round_trip_frames: 1200,
                // 240 frames late, as the round trip predicts, plus 10.
                landing_error_frames: 250,
                returned_peak: 0.002,
                loopback_input,
            }
            .to_string()
        };
        let cable = report(false);
        assert!(cable.contains("Suggested trim"), "{cable}");
        assert!(cable.contains("FAIL"), "5.2 ms late: {cable}");
        let loopback = report(true);
        assert!(!loopback.contains("Suggested trim"), "{loopback}");
        assert!(loopback.contains("not saved"), "{loopback}");
        assert!(loopback.contains("0.21 ms off"), "{loopback}");
        assert!(loopback.contains("PASS"), "{loopback}");
    }

    /// The whole test on real WASAPI streams with no cable: the input is a loopback capture of the
    /// default output, and the click plays at -54 dBFS, which is inaudible. Other sound playing on that
    /// output at the same time can be mistaken for the click.
    #[cfg(windows)]
    #[test]
    #[ignore = "uses the machine's default audio output"]
    fn passes_on_wasapi_loopback_capture() {
        let backend = backend::WasapiBackend::new().unwrap();
        let devices = backend.devices().unwrap();
        let output = devices
            .iter()
            .find(|d| d.direction == backend::Direction::Output && d.is_default)
            .expect("a default output");
        let loopback_name = format!("{} (loopback)", output.name);
        let input = devices
            .iter()
            .find(|d| d.direction == backend::Direction::Input && d.name == loopback_name)
            .expect("the default output's loopback input");
        let config = Config {
            input_device: Some(input.id.as_str().to_owned()),
            output_device: Some(output.id.as_str().to_owned()),
            ..Config::default()
        };
        let report = run(&backend, &config, &LoopbackOptions::default(), |line| {
            println!("{line}");
        })
        .unwrap();
        println!("{report}");
        assert!(report.loopback_input);
        assert!(report.passed(), "{report}");
    }

    /// The whole test on the machine's PipeWire with no cable: the node's outputs are linked to its own
    /// inputs, so the click comes back exactly one graph cycle (256 frames) later, which no port
    /// reports. With a trim of one cycle, the overdub must land exactly on the original; with none,
    /// exactly one cycle late, which is where the measured round trip puts it.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "uses the machine's PipeWire (links the test node to itself only; plays nothing)"]
    fn passes_over_a_wire_inside_pipewire() {
        let backend = backend::PipeWireBackend::new().with_node_name("Tape Looper test loopback");
        let options = LoopbackOptions {
            wire: true,
            ..LoopbackOptions::default()
        };
        let one_cycle_ms = 256.0 * 1e3 / 48_000.0;
        for trim_ms in [0.0, one_cycle_ms] {
            let config = Config {
                period_frames: Some(256),
                latency_trim_ms: trim_ms,
                ..Config::default()
            };
            let report = run(&backend, &config, &options, |line| println!("{line}")).unwrap();
            println!("{report}");
            assert!(report.loopback_input);
            assert!(report.passed(), "{report}");
            assert_eq!(
                report.round_trip_frames, 256,
                "one graph cycle at 48 kHz: {report}"
            );
            assert_eq!(
                report.landing_error_frames,
                256 - i64::from(report.offset_frames),
                "{report}"
            );
        }
    }

    #[test]
    fn without_a_cable_the_test_says_nothing_came_back() {
        let error = run(&NullBackend::new(), &Config::default(), &quick(), |_| {}).unwrap_err();
        assert!(error.0.contains("No click came back"), "{error}");
    }
}
