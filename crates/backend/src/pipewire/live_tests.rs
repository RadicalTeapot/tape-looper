//! Tests against the machine's running PipeWire. They are ignored by default; run them with
//! `cargo test -p backend pipewire -- --ignored --test-threads 1` on a Linux desktop with PipeWire and
//! `pw-link` (package `pipewire-utils`) installed.
//!
//! Each test names its node after itself, so a node left over by a failed run cannot be mistaken for
//! the one under test. Tests that patch the node to the default devices play only silence.

use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use super::*;

/// The ports a `pw-link` listing shows (`-i` inputs, `-o` outputs), as `node:port`.
fn ports(flag: &str) -> Vec<String> {
    let output = Command::new("pw-link")
        .arg(flag)
        .output()
        .expect("pw-link runs (install pipewire-utils)");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| line.trim().to_owned())
        .collect()
}

/// Links two ports with `pw-link`, or unlinks them with `-d`.
fn pw_link(args: &[&str]) {
    let status = Command::new("pw-link")
        .args(args)
        .status()
        .expect("pw-link runs");
    assert!(status.success(), "pw-link {args:?} failed");
}

/// The node name of the default sink or source (`default.audio.sink` / `default.audio.source`).
fn default_node(key: &str) -> String {
    let output = Command::new("pw-metadata")
        .args(["0", key])
        .output()
        .expect("pw-metadata runs");
    let text = String::from_utf8_lossy(&output.stdout);
    let start = text.find("{\"name\":\"").expect("a default device") + 9;
    let end = start + text[start..].find('"').expect("closing quote");
    text[start..end].to_owned()
}

/// What a test process saw: process calls and the longest block.
#[derive(Default)]
struct Seen {
    calls: AtomicU64,
    longest_block: AtomicU32,
}

/// A silent process that counts its calls and, if `stall_every` is given, busy-waits for `stall`
/// in every `stall_every`-th call.
fn counting(seen: &Arc<Seen>, stall: Option<(u64, Duration)>) -> BuildProcess<'static> {
    let seen = Arc::clone(seen);
    Box::new(move |_: &StreamInfo| {
        Box::new(move |_: &[&[f32]], outs: &mut [&mut [f32]]| {
            let calls = seen.calls.fetch_add(1, Ordering::Relaxed) + 1;
            seen.longest_block
                .fetch_max(outs[0].len() as u32, Ordering::Relaxed);
            if let Some((every, how_long)) = stall
                && calls.is_multiple_of(every)
            {
                let until = Instant::now() + how_long;
                while Instant::now() < until {
                    std::hint::spin_loop();
                }
            }
        }) as Box<dyn Process>
    })
}

fn start(name: &str, config: &StreamConfig, build: BuildProcess<'_>) -> RunningStream {
    PipeWireBackend::new()
        .with_node_name(name)
        .start(config, build)
        .expect("the node starts")
}

#[test]
#[ignore = "uses the machine's PipeWire"]
fn the_node_shows_its_ports_in_the_graph_and_leaves_with_the_stream() {
    let name = "Tape Looper test ports";
    let seen = Arc::new(Seen::default());
    let stream = start(name, &StreamConfig::default(), counting(&seen, None));
    let expected_inputs = [format!("{name}:in_L"), format!("{name}:in_R")];
    let expected_outputs = [format!("{name}:out_L"), format!("{name}:out_R")];
    let (inputs, outputs) = (ports("-i"), ports("-o"));
    for port in &expected_inputs {
        assert!(inputs.contains(port), "{port} missing from {inputs:?}");
    }
    for port in &expected_outputs {
        assert!(outputs.contains(port), "{port} missing from {outputs:?}");
    }
    let info = stream.info().clone();
    println!("{info:?}");
    assert!(info.sample_rate > 0);
    assert_eq!(info.max_block_frames, DEFAULT_QUANTUM as usize);
    assert!(stream.health().callbacks > 0 || seen.calls.load(Ordering::Relaxed) == 0);

    drop(stream);
    thread::sleep(Duration::from_millis(200));
    let after = ports("-o");
    assert!(
        !after.iter().any(|p| p.starts_with(&format!("{name}:"))),
        "the node left the graph"
    );
}

/// The POC's Linux run: an unpatched node at a 256-frame quantum, for 10 s. Every cycle must be one
/// block of 256 frames, at the graph's pace, with no xruns. This needs no other app on the graph
/// asking for a shorter quantum.
#[test]
#[ignore = "uses the machine's PipeWire"]
fn runs_at_the_asked_quantum_without_xruns() {
    let seen = Arc::new(Seen::default());
    let config = StreamConfig {
        period_frames: Some(256),
        ..StreamConfig::default()
    };
    let stream = start("Tape Looper test quantum", &config, counting(&seen, None));
    // Let the node settle on its driver first.
    thread::sleep(Duration::from_secs(1));
    let (calls_before, health_before) = (seen.calls.load(Ordering::Relaxed), stream.health());
    let started = Instant::now();
    thread::sleep(Duration::from_secs(10));
    let calls = seen.calls.load(Ordering::Relaxed) - calls_before;
    let elapsed = started.elapsed().as_secs_f64();
    let health = stream.health();
    println!("{health:#?}");

    let rate = f64::from(stream.info().sample_rate);
    let expected = elapsed * rate / 256.0;
    println!("{calls} calls in {elapsed:.2} s; {expected:.0} expected at 256 frames");
    assert_eq!(seen.longest_block.load(Ordering::Relaxed), 256);
    assert!(
        (calls as f64 - expected).abs() < expected * 0.05,
        "the graph ran at another quantum: {calls} calls, {expected:.0} expected"
    );
    assert_eq!(health.xruns, health_before.xruns, "no xruns");
    assert_eq!(health.budget_us, 5_333, "one 256-frame cycle at 48 kHz");
    assert!(health.worst_callback_us < health.budget_us);
}

/// A process that takes longer than a cycle every 50 cycles must show up as xruns: otherwise the
/// soak's "no xruns" means nothing.
#[test]
#[ignore = "uses the machine's PipeWire"]
fn a_process_that_overruns_its_cycle_is_counted() {
    let seen = Arc::new(Seen::default());
    let config = StreamConfig {
        period_frames: Some(256),
        ..StreamConfig::default()
    };
    let stall = Some((50, Duration::from_millis(12)));
    let stream = start("Tape Looper test overrun", &config, counting(&seen, stall));
    thread::sleep(Duration::from_secs(3));
    let health = stream.health();
    println!("{health:#?}");
    let stalls = health.faults.slow_callbacks;
    assert!(stalls > 0, "the stalls happened");
    assert!(
        health.xruns >= stalls,
        "each stall missed its deadline: {} xruns for {stalls} stalls",
        health.xruns
    );
}

/// Patched to the default source and sink, the node reports their latency.
#[test]
#[ignore = "uses the machine's PipeWire and its default devices (plays silence)"]
fn patched_to_the_default_devices_it_reports_their_latency() {
    let name = "Tape Looper test latency";
    let seen = Arc::new(Seen::default());
    let stream = start(name, &StreamConfig::default(), counting(&seen, None));
    let unpatched = {
        thread::sleep(Duration::from_millis(300));
        stream.latency()
    };
    let (source, sink) = (
        default_node("default.audio.source"),
        default_node("default.audio.sink"),
    );
    let links = [
        (format!("{source}:capture_FL"), format!("{name}:in_L")),
        (format!("{name}:out_L"), format!("{sink}:playback_FL")),
    ];
    for (from, to) in &links {
        pw_link(&[from, to]);
    }
    thread::sleep(Duration::from_secs(1));
    let patched = stream.latency();
    let rate = f64::from(stream.info().sample_rate);
    let ms = |frames: u32| f64::from(frames) * 1e3 / rate;
    println!(
        "unpatched {unpatched:?}; patched to {source} and {sink}: {patched:?} \
         (input {:.2} ms, output {:.2} ms)",
        ms(patched.input_frames),
        ms(patched.output_frames)
    );
    for (from, to) in &links {
        pw_link(&["-d", from, to]);
    }
    assert!(patched.input_frames > 0, "capture latency reported");
    assert!(patched.output_frames > 0, "playback latency reported");
}
