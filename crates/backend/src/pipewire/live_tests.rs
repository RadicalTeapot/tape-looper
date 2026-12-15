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

/// Every link in the graph, as (`output node:port`, `input node:port`), from `pw-link -lo`.
fn links() -> Vec<(String, String)> {
    let output = Command::new("pw-link")
        .arg("-lo")
        .output()
        .expect("pw-link runs");
    let mut links = Vec::new();
    let mut from = String::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if let Some(to) = line.trim().strip_prefix("|->") {
            links.push((from.clone(), to.trim().to_owned()));
        } else if !line.starts_with(' ') {
            from = line.trim().to_owned();
        }
    }
    links
}

/// The links that touch the node called `name`.
fn links_of(name: &str) -> Vec<(String, String)> {
    let prefix = format!("{name}:");
    links()
        .into_iter()
        .filter(|(from, to)| from.starts_with(&prefix) || to.starts_with(&prefix))
        .collect()
}

/// `Connect::DefaultDevices`: by the time the stream has started, the node takes its inputs from the
/// default source and plays into the default sink, left with left, and reports their latency. The
/// links go with the stream.
#[test]
#[ignore = "uses the machine's PipeWire and its default devices (plays silence)"]
fn connected_to_the_default_devices_at_start() {
    let name = "Tape Looper test connect";
    let seen = Arc::new(Seen::default());
    let config = StreamConfig {
        connect: Connect::DefaultDevices,
        ..StreamConfig::default()
    };
    let stream = start(name, &config, counting(&seen, None));
    let info = stream.info().clone();
    println!("{}\n{}", info.input_device, info.output_device);
    let made = links_of(name);
    println!("{made:#?}");
    let (source, sink) = (
        default_node("default.audio.source"),
        default_node("default.audio.sink"),
    );
    for port in ["in_L", "in_R"] {
        assert!(
            made.iter()
                .any(|(from, to)| from.starts_with(&format!("{source}:"))
                    && to == &format!("{name}:{port}")),
            "{port} takes the default source {source}"
        );
    }
    for (port, theirs) in [("out_L", "FL"), ("out_R", "FR")] {
        assert!(
            made.iter()
                .any(|(from, to)| from == &format!("{name}:{port}")
                    && to.starts_with(&format!("{sink}:"))
                    && to.ends_with(theirs)),
            "{port} plays into the default sink {sink}'s {theirs}"
        );
    }
    assert!(
        info.input_device.contains("inputs from"),
        "{}",
        info.input_device
    );
    assert!(
        info.output_device.contains("outputs to"),
        "{}",
        info.output_device
    );
    assert!(!info.input_is_loopback);

    thread::sleep(Duration::from_millis(500));
    let latency = stream.latency();
    println!("{latency:?}");
    assert!(
        latency.input_frames > 0 && latency.output_frames > 0,
        "{latency:?}"
    );

    drop(stream);
    thread::sleep(Duration::from_millis(200));
    assert!(links_of(name).is_empty(), "the links went with the stream");
}

/// `Connect::OwnOutputs`: each output feeds the input of the same channel, and what the node plays
/// comes back exactly, one graph cycle later.
#[test]
#[ignore = "uses the machine's PipeWire"]
fn wired_to_itself_it_hears_its_output_one_cycle_later() {
    let name = "Tape Looper test wire";
    let config = StreamConfig {
        connect: Connect::OwnOutputs,
        period_frames: Some(256),
        ..StreamConfig::default()
    };
    // Plays a counter that wraps every `WRAP` frames on the left and its negative on the right, and
    // records the first frame of each input block whose left and right are such a pair (the wire
    // does not swap channels).
    const WRAP: u64 = 900;
    let heard = Arc::new(AtomicU64::new(0));
    let played = Arc::new(AtomicU64::new(0));
    let build: BuildProcess<'_> = {
        let (heard, played) = (Arc::clone(&heard), Arc::clone(&played));
        Box::new(move |_: &StreamInfo| {
            let mut frame = 0u64;
            Box::new(move |ins: &[&[f32]], outs: &mut [&mut [f32]]| {
                let (left, right) = (ins[0][0], ins[1][0]);
                if left > 0.0 && right == -left {
                    heard.store((left * 1e3).round() as u64, Ordering::Relaxed);
                    played.store(frame, Ordering::Relaxed);
                }
                for n in 0..outs[0].len() {
                    // 0.001 to 0.9: never silence, never clipped.
                    let value = ((frame + n as u64) % WRAP + 1) as f32 * 1e-3;
                    outs[0][n] = value;
                    outs[1][n] = -value;
                }
                frame += outs[0].len() as u64;
            }) as Box<dyn Process>
        })
    };
    let stream = start(name, &config, build);
    let info = stream.info().clone();
    assert!(info.input_is_loopback);
    assert!(info.input_device.contains("wired"), "{}", info.input_device);
    let made = links_of(name);
    assert!(
        made.contains(&(format!("{name}:out_L"), format!("{name}:in_L"))),
        "{made:?}"
    );
    assert!(
        made.contains(&(format!("{name}:out_R"), format!("{name}:in_R"))),
        "{made:?}"
    );

    thread::sleep(Duration::from_millis(100));
    // The value heard at the start of block `played` was written at frame `heard - 1` (modulo WRAP).
    let (heard, played) = (
        heard.load(Ordering::Relaxed),
        played.load(Ordering::Relaxed),
    );
    assert!(heard > 0, "the wire carried the output back");
    let delay = (played + WRAP - (heard - 1)) % WRAP;
    println!("heard at frame {played} what was played {delay} frames earlier");
    assert_eq!(delay, 256, "one 256-frame cycle later");
    drop(stream);
}
