//! These run in real time, a few seconds each.

use super::*;
use crate::{Latency, Process, StreamState};
use std::sync::atomic::{AtomicI64, AtomicU64};

/// Boxes a closure as a process callback (closures need the `FnMut` bound to infer their signature).
fn boxed<F>(f: F) -> Box<dyn Process>
where
    F: FnMut(&[&[f32]], &mut [&mut [f32]]) + Send + 'static,
{
    Box::new(f)
}

fn silent(_: &StreamInfo) -> Box<dyn Process> {
    boxed(|_: &[&[f32]], _: &mut [&mut [f32]]| {})
}

/// What the click process measured: the latest round trip, in frames, and how many clicks came back.
#[derive(Clone)]
struct Clicks {
    round_trip: Arc<AtomicI64>,
    returned: Arc<AtomicU64>,
}

/// A process that plays a click on every output channel every quarter second and measures, at the next
/// click, where the loudest input sample since the last one arrived.
fn clicks() -> (Clicks, BuildProcess<'static>) {
    let clicks = Clicks {
        round_trip: Arc::new(AtomicI64::new(i64::MIN)),
        returned: Arc::new(AtomicU64::new(0)),
    };
    let shared = clicks.clone();
    let build = Box::new(move |info: &StreamInfo| {
        let every = u64::from(info.sample_rate / 4);
        let (mut frame, mut clicked) = (0u64, None::<u64>);
        let mut loudest = (0u64, 0.0f32);
        boxed(move |ins: &[&[f32]], outs: &mut [&mut [f32]]| {
            for n in 0..outs[0].len() {
                let level = ins[0][n].abs();
                if level > loudest.1 {
                    loudest = (frame, level);
                }
                if frame % every == 0 {
                    if let Some(at) = clicked
                        && loudest.1 > 0.1
                    {
                        let trip = loudest.0 as i64 - at as i64;
                        shared.round_trip.store(trip, Ordering::Relaxed);
                        shared.returned.fetch_add(1, Ordering::Relaxed);
                    }
                    for out in outs.iter_mut() {
                        out[n] = 1.0;
                    }
                    clicked = Some(frame);
                    loudest = (0, 0.0);
                }
                frame += 1;
            }
        })
    });
    (clicks, build)
}

fn stereo() -> StreamConfig {
    StreamConfig::default()
}

/// Starts `backend` with the click process, runs it for `seconds`, and returns the measured round trip
/// and the reported latency, both in frames.
fn measure(backend: &SimBackend, seconds: f64) -> (i64, Latency, crate::Health) {
    let (clicks, build) = clicks();
    let stream = backend.start(&stereo(), build).unwrap();
    thread::sleep(Duration::from_secs_f64(seconds));
    let latency = stream.latency();
    let health = stream.health();
    drop(stream);
    assert!(
        clicks.returned.load(Ordering::Relaxed) >= 4,
        "the clicks did not come back"
    );
    (clicks.round_trip.load(Ordering::Relaxed), latency, health)
}

const ONE_MS: i64 = 48;

#[test]
fn lists_one_default_device_per_direction_and_rejects_others() {
    let backend = SimBackend::new().with_input(SimDevice {
        sample_rate: 22_050,
        period_frames: 256,
    });
    let devices = backend.devices().unwrap();
    assert_eq!(devices.len(), 2);
    assert!(devices.iter().all(|d| d.is_default));
    assert_eq!(devices[0].direction, Direction::Input);
    assert!(devices[0].sample_rates.contains(&22_050));

    let missing = DeviceId::new("no-such-device");
    let error = backend
        .start(
            &StreamConfig {
                input: DeviceChoice::Id(missing.clone()),
                ..stereo()
            },
            Box::new(silent),
        )
        .err();
    assert_eq!(error, Some(BackendError::DeviceNotFound(missing)));
}

#[test]
fn the_engine_runs_at_the_output_rate_and_period() {
    let backend = SimBackend::new().with_input(SimDevice {
        sample_rate: 44_100,
        period_frames: 441,
    });
    let config = StreamConfig {
        sample_rate: Some(96_000),
        period_frames: Some(256),
        ..stereo()
    };
    let stream = backend.start(&config, Box::new(silent)).unwrap();
    assert_eq!(stream.info().sample_rate, 96_000);
    assert_eq!(stream.info().max_block_frames, 256);
    assert_eq!(stream.info().input_device, INPUT_NAME);
    thread::sleep(Duration::from_millis(100));
    assert!(stream.health().callbacks >= 10);
}

#[test]
fn on_matching_clocks_the_reported_latency_is_the_measured_round_trip() {
    let (trip, latency, health) = measure(&SimBackend::new(), 2.5);
    let reported = i64::from(latency.round_trip_frames());
    assert!(
        (trip - reported).abs() <= ONE_MS,
        "measured {trip}, reported {reported}"
    );
    assert_eq!(
        (health.xruns, health.ring_underruns, health.ring_overflows),
        (0, 0, 0)
    );
    assert_eq!(health.state, StreamState::Running);
}

#[test]
fn across_drifting_clocks_and_rates_the_report_still_matches() {
    let backend = SimBackend::new()
        .with_input(SimDevice {
            sample_rate: 44_100,
            period_frames: 448,
        })
        .with_output(SimDevice {
            sample_rate: 48_000,
            period_frames: 512,
        })
        .with_drift_ppm(-200.0)
        .with_jitter_ms(1.5);
    let (trip, latency, health) = measure(&backend, 2.5);
    let reported = i64::from(latency.round_trip_frames());
    assert!(
        (trip - reported).abs() <= ONE_MS,
        "measured {trip}, reported {reported}"
    );
    assert_eq!(
        (health.xruns, health.ring_underruns, health.ring_overflows),
        (0, 0, 0)
    );
}

#[test]
fn the_cable_delay_is_measured_but_not_reported() {
    let backend = SimBackend::new().with_cable_delay(Duration::from_millis(5));
    let (trip, latency, _) = measure(&backend, 2.5);
    let missing = trip - i64::from(latency.round_trip_frames());
    assert!(
        (missing - 5 * ONE_MS).abs() <= ONE_MS,
        "measured {trip}, reported {latency:?}"
    );
}

#[test]
fn an_output_stall_counts_one_dropout() {
    let backend = SimBackend::new().with_stall(Stall {
        direction: Direction::Output,
        at: Duration::from_millis(800),
        length: Duration::from_millis(100),
    });
    let stream = backend.start(&stereo(), Box::new(silent)).unwrap();
    thread::sleep(Duration::from_millis(1500));
    let health = stream.health();
    assert_eq!(health.xruns, 1, "{health:?}");
}

#[test]
fn a_short_output_stall_is_absorbed() {
    // Shorter than the time the device has buffered: nothing is missed.
    let backend = SimBackend::new().with_stall(Stall {
        direction: Direction::Output,
        at: Duration::from_millis(500),
        length: Duration::from_millis(4),
    });
    let stream = backend.start(&stereo(), Box::new(silent)).unwrap();
    thread::sleep(Duration::from_millis(1000));
    assert_eq!(stream.health().xruns, 0);
}

#[test]
fn an_input_stall_runs_the_bridge_dry() {
    let backend = SimBackend::new().with_stall(Stall {
        direction: Direction::Input,
        at: Duration::from_millis(800),
        length: Duration::from_millis(100),
    });
    let stream = backend.start(&stereo(), Box::new(silent)).unwrap();
    thread::sleep(Duration::from_millis(1500));
    let health = stream.health();
    assert!(health.ring_underruns >= 1, "{health:?}");
    assert_eq!(health.xruns, 0, "{health:?}");
}

#[test]
fn without_a_cable_the_input_is_silent() {
    let (clicks, build) = clicks();
    let stream = SimBackend::new()
        .without_cable()
        .start(&stereo(), build)
        .unwrap();
    thread::sleep(Duration::from_millis(800));
    assert!(stream.health().callbacks > 50);
    assert_eq!(clicks.returned.load(Ordering::Relaxed), 0);
}

#[test]
fn the_cable_feeds_each_input_from_its_output_or_the_last_one() {
    let mut cable = Cable::new(2, 1000, 0.0);
    // Frames 0..3 on two channels, then a gap of two frames, then frames 5..7.
    cable.store(0, &[1.0, -1.0, 2.0, -2.0, 3.0, -3.0], 2);
    cable.store(5, &[6.0, -6.0, 7.0, -7.0], 2);
    let at = |frame: f64, channel| cable.at(START_SECONDS + frame / 1000.0, channel);
    assert_eq!(at(1.0, 0), 2.0);
    assert_eq!(at(1.0, 1), -2.0);
    assert_eq!(at(3.0, 0), 0.0, "the skipped frames are silence");
    assert_eq!(at(6.2, 0), 7.0);
    assert_eq!(at(7.0, 0), 0.0, "not played yet");
    assert_eq!(at(-3.0, 0), 0.0, "before the start");
}
