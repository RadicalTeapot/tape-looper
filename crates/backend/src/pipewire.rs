//! The Linux backend: the app is one duplex PipeWire node, built on PipeWire's filter API
//! (`pw_filter`), with input and output ports processed in one callback on the graph's clock.
//!
//! Split in two:
//!
//! - This module holds [`PipeWireBackend`] and [`Cycle`], the work of one graph cycle on the audio
//!   thread: take the engine when it arrives, copy the input ports into planar buffers, call the app's
//!   [`Process`] in blocks of at most [`StreamInfo::max_block_frames`], copy the result to the output
//!   ports, and count faults and latency from the graph's clock. It uses no PipeWire types, so its tests
//!   run without PipeWire.
//! - [`filter`] is the only unsafe code: it creates the node and its ports over `pipewire-sys`, runs
//!   PipeWire's thread loop, and calls [`Cycle::run`] from the node's process callback. When
//!   [`StreamConfig::connect`] asks for it, it also links the node's ports at start.
//! - [`links`] decides which links to make from a snapshot of the graph, without PipeWire, so its
//!   tests run anywhere.
//!
//! # Starting
//!
//! PipeWire tells a node the graph's sample rate only when it first runs the node, but the engine has
//! to be built at that rate before audio starts. So the node first plays silence. Once the first cycle
//! has published the rate, [`AudioBackend::start`] calls the app's `build` closure on the calling
//! thread, then hands the [`Process`] to the audio thread through a one-slot lock-free ring.
//!
//! When the node links its own ports ([`Connect::DefaultDevices`] or [`Connect::OwnOutputs`]), `start`
//! also waits for the links to be made, so the stream's description names what the node is linked to
//! and PipeWire is already reporting the linked devices' latency.

mod filter;
mod links;

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, AtomicI64, AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rtrb::{Consumer, RingBuffer};

use crate::process::{Planar, call_process};
use crate::stream::Monitor;
use crate::{
    AudioBackend, BackendError, BuildProcess, Connect, DeviceInfo, Direction, Latency,
    MAX_CHANNELS, Process, RunningStream, StreamConfig, StreamInfo, check_channels,
};

/// The node's name in the PipeWire graph when none is given, as patchbays (qpwgraph, Helvum, Carla)
/// show it.
pub const DEFAULT_NODE_NAME: &str = "Tape Looper";

/// The quantum (frames per graph cycle) the node asks for when [`StreamConfig::period_frames`] is
/// `None`: 256 frames is about 5.3 ms at 48 kHz.
pub const DEFAULT_QUANTUM: u32 = 256;

/// The largest quantum the node may ask for. PipeWire's default `clock.quantum-limit` is 8192.
const MAX_QUANTUM: u32 = 8192;

/// How long [`PipeWireBackend::start`](AudioBackend::start) waits for PipeWire to run the node for the
/// first time, and then for the links it asked for.
const START_TIMEOUT: Duration = Duration::from_secs(5);

/// The clock flag PipeWire sets before calling a node whose previous cycle missed its deadline
/// (`SPA_IO_CLOCK_FLAG_XRUN_RECOVER` in `spa/node/io.h`).
const CLOCK_FLAG_XRUN_RECOVER: u32 = 1 << 1;

/// The Linux backend: one duplex PipeWire node built on `pw_filter`.
///
/// The node shows up in qpwgraph, Helvum or Carla under its name (default [`DEFAULT_NODE_NAME`]), with
/// input ports `in_L`, `in_R` and output ports `out_L`, `out_R` for a stereo stream (`in_1` ... and
/// `out_1` ... for other channel counts). By default it connects to nothing: patch its ports in a
/// patchbay or with `pw-link`. Unpatched, PipeWire still runs it, on the graph's dummy driver, so
/// audio (and the engine) runs either way.
/// - [`StreamConfig::connect`] makes the node link its own ports at start: to the default source and
///   sink ([`Connect::DefaultDevices`]), or outputs to inputs ([`Connect::OwnOutputs`]). The links
///   belong to the app and go away with the stream; they are made once, so they do not follow a
///   default device that changes later. [`StreamInfo::input_device`] and
///   [`StreamInfo::output_device`] say what each side was linked to, or why it was not.
///
/// - There are no devices to pick: [`devices`](AudioBackend::devices) is empty, and the device choices
///   in [`StreamConfig`] are ignored.
/// - Input and output are processed in one callback on the graph's clock, so there is no drift to
///   correct and no ring between them.
/// - The node asks for a quantum of [`StreamConfig::period_frames`] (default [`DEFAULT_QUANTUM`]) and
///   follows the graph's sample rate. [`StreamConfig::sample_rate`] asks the graph for that rate, and
///   the stream fails to start if the graph runs at another one. Other nodes may make the graph run
///   at another quantum; a longer cycle is processed in several blocks.
/// - Latency is what PipeWire reports for the ports: the capture side upstream of the inputs and the
///   playback side downstream of the outputs, so it follows how the ports are patched.
/// - An xrun is counted when a cycle ends after the next one was due (the node missed its deadline;
///   also counted in [`Faults::late_outputs`](crate::Faults::late_outputs)), when PipeWire flags a
///   missed deadline this node did not see itself, and when the driver (the sound card) reports lost
///   time ([`Faults::last_xrun_gap_us`](crate::Faults::last_xrun_gap_us) holds how much).
#[derive(Clone, Debug)]
pub struct PipeWireBackend {
    node_name: String,
}

impl PipeWireBackend {
    /// A backend whose node is called [`DEFAULT_NODE_NAME`].
    pub fn new() -> Self {
        Self {
            node_name: DEFAULT_NODE_NAME.to_owned(),
        }
    }

    /// Names the node, for example to run two instances side by side (tests do).
    pub fn with_node_name(mut self, name: impl Into<String>) -> Self {
        self.node_name = name.into();
        self
    }

    /// The node's name in the graph.
    pub fn node_name(&self) -> &str {
        &self.node_name
    }
}

impl Default for PipeWireBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioBackend for PipeWireBackend {
    fn devices(&self) -> Result<Vec<DeviceInfo>, BackendError> {
        Ok(Vec::new())
    }

    fn start(
        &self,
        config: &StreamConfig,
        build: BuildProcess<'_>,
    ) -> Result<RunningStream, BackendError> {
        check_channels(config)?;
        let quantum = config.period_frames.unwrap_or(DEFAULT_QUANTUM);
        if quantum == 0 || quantum > MAX_QUANTUM {
            return Err(BackendError::Unsupported(format!(
                "a {quantum}-frame quantum (1 to {MAX_QUANTUM})"
            )));
        }
        if config.sample_rate == Some(0) {
            return Err(BackendError::Unsupported(
                "a sample rate of 0 Hz".to_owned(),
            ));
        }
        // The node asks for its quantum as a duration: `quantum` frames at the rate it expects.
        let expected_rate = config.sample_rate.unwrap_or(48_000);

        let shared = Arc::new(Shared::new(config.input_channels, config.output_channels));
        let monitor = Arc::new(Monitor::new(block_duration(quantum, expected_rate)));
        let (handoff, incoming) = RingBuffer::<Box<dyn Process>>::new(1);
        let cycle = Cycle::new(
            CycleSetup {
                input_channels: config.input_channels,
                output_channels: config.output_channels,
                max_block: quantum as usize,
            },
            incoming,
            Arc::clone(&shared),
            Arc::clone(&monitor),
        );
        let node = filter::Node::start(
            &filter::NodeSpec {
                name: &self.node_name,
                inputs: port_names("in", config.input_channels),
                outputs: port_names("out", config.output_channels),
                latency: format!("{quantum}/{expected_rate}"),
                rate: config.sample_rate,
                connect: config.connect,
            },
            cycle,
            Arc::clone(&shared),
            Arc::clone(&monitor),
        )?;

        let rate = wait_for_first_cycle(&shared)?;
        if let Some(asked) = config.sample_rate
            && asked != rate
        {
            return Err(BackendError::Unsupported(format!(
                "{asked} Hz: the PipeWire graph runs at {rate} Hz (leave the sample rate unset to \
                 follow the graph)"
            )));
        }
        monitor.set_budget(block_duration(quantum, rate));
        let (input_device, output_device) = match config.connect {
            Connect::Nothing => links::unlinked(&self.node_name),
            _ => wait_for_links(&shared)?,
        };

        let info = StreamInfo {
            sample_rate: rate,
            max_block_frames: quantum as usize,
            input_channels: config.input_channels,
            output_channels: config.output_channels,
            input_device,
            output_device,
            input_is_loopback: config.connect == Connect::OwnOutputs,
        };
        let mut handoff = handoff;
        if handoff.push(build(&info)).is_err() {
            unreachable!("the one-slot ring is empty until the process is handed over");
        }
        Ok(RunningStream::new(info, monitor, Box::new(node)))
    }
}

/// Waits until the node's first cycle has published the graph's rate, or the node failed.
fn wait_for_first_cycle(shared: &Shared) -> Result<u32, BackendError> {
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if let Some(failure) = shared.failure() {
            return Err(BackendError::Device(failure));
        }
        let rate = shared.rate.load(Ordering::Acquire);
        if rate != 0 {
            return Ok(rate);
        }
        if Instant::now() > deadline {
            return Err(BackendError::Device(format!(
                "PipeWire did not run the node within {} s",
                START_TIMEOUT.as_secs()
            )));
        }
        thread::sleep(Duration::from_millis(2));
    }
}

/// Waits until the node has made the links it was asked for, and returns how to describe its input and
/// output side.
fn wait_for_links(shared: &Shared) -> Result<(String, String), BackendError> {
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if let Some(failure) = shared.failure() {
            return Err(BackendError::Device(failure));
        }
        if let Some(outcome) = shared.links() {
            return outcome.map_err(BackendError::Device);
        }
        if Instant::now() > deadline {
            return Err(BackendError::Device(format!(
                "PipeWire did not link the node within {} s",
                START_TIMEOUT.as_secs()
            )));
        }
        thread::sleep(Duration::from_millis(2));
    }
}

/// Port names: `in_L`, `in_R` (or `out_L`, `out_R`) for two channels, otherwise `in_1`, `in_2`, ...
fn port_names(prefix: &str, channels: usize) -> Vec<String> {
    if channels == 2 {
        vec![format!("{prefix}_L"), format!("{prefix}_R")]
    } else {
        (1..=channels).map(|n| format!("{prefix}_{n}")).collect()
    }
}

fn block_duration(frames: u32, rate: u32) -> Duration {
    Duration::from_secs_f64(f64::from(frames) / f64::from(rate.max(1)))
}

/// A port's latency as PipeWire reports it: a part that scales with the quantum, a part in frames and
/// a part in nanoseconds (the fields of `spa_latency_info`, minimum side).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct PortLatency {
    /// In quanta (graph cycles).
    pub(crate) quantum: f32,
    /// In frames at the graph's rate.
    pub(crate) rate: i32,
    /// In nanoseconds.
    pub(crate) ns: i64,
}

impl PortLatency {
    /// The latency in frames for a cycle of `quantum` frames at `rate` Hz.
    fn frames(self, quantum: u32, rate: u32) -> u32 {
        let frames = f64::from(self.quantum) * f64::from(quantum)
            + f64::from(self.rate)
            + self.ns as f64 * f64::from(rate) / 1e9;
        frames.round().clamp(0.0, f64::from(u32::MAX)) as u32
    }

    /// The larger of two latencies, part by part.
    fn max(self, other: Self) -> Self {
        Self {
            quantum: self.quantum.max(other.quantum),
            rate: self.rate.max(other.rate),
            ns: self.ns.max(other.ns),
        }
    }
}

/// One direction's latency, readable on the audio thread without locking.
#[derive(Default)]
struct SharedLatency {
    quantum_bits: AtomicU32,
    rate: AtomicI32,
    ns: AtomicI64,
}

impl SharedLatency {
    fn store(&self, latency: PortLatency) {
        self.quantum_bits
            .store(latency.quantum.to_bits(), Ordering::Relaxed);
        self.rate.store(latency.rate, Ordering::Relaxed);
        self.ns.store(latency.ns, Ordering::Relaxed);
    }

    fn load(&self) -> PortLatency {
        PortLatency {
            quantum: f32::from_bits(self.quantum_bits.load(Ordering::Relaxed)),
            rate: self.rate.load(Ordering::Relaxed),
            ns: self.ns.load(Ordering::Relaxed),
        }
    }
}

/// What the node's callbacks share with the thread that started it.
///
/// The audio thread only touches the atomics. The mutexes are for PipeWire's main-loop thread (state
/// and latency changes) and the starting thread.
pub(crate) struct Shared {
    /// The graph's rate as the first cycle saw it; 0 until then. The engine is built at this rate.
    rate: AtomicU32,
    /// Latency upstream of the input ports and downstream of the output ports, the largest of each
    /// direction's ports.
    input_latency: SharedLatency,
    output_latency: SharedLatency,
    /// Each port's latency, input ports then output ports (main-loop thread only).
    port_latencies: Mutex<(Vec<PortLatency>, Vec<PortLatency>)>,
    /// Why the node failed, once it has.
    failure: Mutex<Option<String>>,
    /// Once the links asked for at start are made: how to describe the input and output side, or
    /// why linking failed.
    links: Mutex<Option<Result<(String, String), String>>>,
}

impl Shared {
    fn new(inputs: usize, outputs: usize) -> Self {
        Self {
            rate: AtomicU32::new(0),
            input_latency: SharedLatency::default(),
            output_latency: SharedLatency::default(),
            port_latencies: Mutex::new((
                vec![PortLatency::default(); inputs],
                vec![PortLatency::default(); outputs],
            )),
            failure: Mutex::new(None),
            links: Mutex::new(None),
        }
    }

    /// Records the latency PipeWire reported for one port, and returns that direction's latency: the
    /// largest of its ports'. Called on the main-loop thread, never on the audio thread: it locks.
    pub(crate) fn set_port_latency(
        &self,
        direction: Direction,
        port: usize,
        latency: PortLatency,
    ) -> PortLatency {
        let mut ports = self
            .port_latencies
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (list, shared) = match direction {
            Direction::Input => (&mut ports.0, &self.input_latency),
            Direction::Output => (&mut ports.1, &self.output_latency),
        };
        if let Some(slot) = list.get_mut(port) {
            *slot = latency;
        }
        let total = list.iter().fold(PortLatency::default(), |a, &b| a.max(b));
        shared.store(total);
        total
    }

    /// Records why the node failed. Keeps the first reason.
    pub(crate) fn set_failure(&self, reason: String) {
        let mut failure = self.failure.lock().unwrap_or_else(|e| e.into_inner());
        failure.get_or_insert(reason);
    }

    fn failure(&self) -> Option<String> {
        self.failure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Records how linking at start went (main-loop thread).
    pub(crate) fn set_links(&self, outcome: Result<(String, String), String>) {
        *self.links.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome);
    }

    fn links(&self) -> Option<Result<(String, String), String>> {
        self.links.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Whether the node has run at least once.
    pub(crate) fn has_run(&self) -> bool {
        self.rate.load(Ordering::Acquire) != 0
    }
}

/// The parts of the driver's clock (`spa_io_clock`) one cycle needs.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Clock {
    /// Identifies the driver; changes when the node moves to another driver.
    pub(crate) id: u32,
    /// `spa_io_clock` flags.
    pub(crate) flags: u32,
    /// The graph's sample rate in Hz.
    pub(crate) rate: u32,
    /// Frames in this cycle (the quantum).
    pub(crate) frames: u32,
    /// Lost time the driver has accumulated, in frames at `rate`.
    pub(crate) xrun: u64,
    /// When the next cycle is due, in nanoseconds on `CLOCK_MONOTONIC`; 0 if unknown.
    pub(crate) next_nsec: u64,
}

/// Sizes for a [`Cycle`].
pub(crate) struct CycleSetup {
    pub(crate) input_channels: usize,
    pub(crate) output_channels: usize,
    /// The longest block the app's [`Process`] is called with.
    pub(crate) max_block: usize,
}

/// The work of one graph cycle on the audio thread. See the [module docs](self).
pub(crate) struct Cycle {
    incoming: Consumer<Box<dyn Process>>,
    process: Option<Box<dyn Process>>,
    input: Planar,
    output: Planar,
    max_block: usize,
    shared: Arc<Shared>,
    monitor: Arc<Monitor>,
    /// The driver's clock id and accumulated xrun at the previous cycle.
    previous_clock: Option<(u32, u64)>,
    /// The quantum of the previous cycle, to update the callback budget when it changes.
    previous_frames: u32,
    /// Whether the previous cycle ended after the next one was due (and was counted as an xrun).
    missed_deadline: bool,
}

impl Cycle {
    /// Allocates the planar buffers; call before audio starts.
    pub(crate) fn new(
        setup: CycleSetup,
        incoming: Consumer<Box<dyn Process>>,
        shared: Arc<Shared>,
        monitor: Arc<Monitor>,
    ) -> Self {
        Self {
            incoming,
            process: None,
            input: Planar::new(setup.input_channels, setup.max_block),
            output: Planar::new(setup.output_channels, setup.max_block),
            max_block: setup.max_block.max(1),
            shared,
            monitor,
            previous_clock: None,
            previous_frames: 0,
            missed_deadline: false,
        }
    }

    /// Processes one graph cycle. Runs on the audio thread: never allocates, locks or blocks.
    ///
    /// `inputs` and `outputs` hold one buffer per port, `clock.frames` long, or `None` where PipeWire
    /// gave the port no buffer (an input reads as silence, an output is skipped). Outputs are written
    /// in full. `now_nsec` reads `CLOCK_MONOTONIC` in nanoseconds, to check the cycle's deadline.
    pub(crate) fn run(
        &mut self,
        clock: Clock,
        inputs: &[Option<&[f32]>],
        outputs: &mut [Option<&mut [f32]>],
        now_nsec: impl FnOnce() -> u64,
    ) {
        let started = Instant::now();
        let frames = clock.frames as usize;
        if clock.rate != 0 && !self.shared.has_run() {
            // The first cycle: the engine is built at this rate.
            self.shared.rate.store(clock.rate, Ordering::Release);
        }
        if self.process.is_none() {
            self.process = self.incoming.pop().ok();
        }
        if clock.rate == 0 || frames == 0 || self.process.is_none() {
            silence(outputs);
            return;
        }

        self.count_faults(clock);
        if clock.frames != self.previous_frames {
            self.previous_frames = clock.frames;
            self.monitor
                .set_budget(block_duration(clock.frames, clock.rate));
        }

        let Some(process) = self.process.as_mut() else {
            return;
        };
        let mut start = 0;
        while start < frames {
            let block = self.max_block.min(frames - start);
            let capacity = self.input.capacity();
            for (channel, run) in self
                .input
                .samples_mut()
                .chunks_exact_mut(capacity)
                .enumerate()
            {
                match inputs.get(channel).copied().flatten() {
                    Some(port) if port.len() >= start + block => {
                        run[..block].copy_from_slice(&port[start..start + block]);
                    }
                    _ => run[..block].fill(0.0),
                }
            }
            call_process(process.as_mut(), &self.input, &mut self.output, block);
            for (channel, port) in outputs.iter_mut().enumerate() {
                if let Some(port) = port
                    && port.len() >= start + block
                {
                    port[start..start + block]
                        .copy_from_slice(&self.output.channel(channel)[..block]);
                }
            }
            start += block;
        }

        self.monitor.set_latency(Latency {
            input_frames: self
                .shared
                .input_latency
                .load()
                .frames(clock.frames, clock.rate),
            output_frames: self
                .shared
                .output_latency
                .load()
                .frames(clock.frames, clock.rate),
        });
        self.monitor.record_callback(started.elapsed());
        let now = now_nsec();
        self.missed_deadline = clock.next_nsec != 0 && now > clock.next_nsec;
        if self.missed_deadline {
            // The next cycle was due before this one finished: the driver found the graph unfinished,
            // which is a dropout.
            let lateness = (now - clock.next_nsec) as f64 / 1e9;
            self.monitor.record_late_output(lateness);
            self.monitor.record_output_xrun(0.0, lateness);
        }
    }

    /// Counts the xruns this cycle's clock reports. Each kind counts once per cycle.
    fn count_faults(&mut self, clock: Clock) {
        if clock.flags & CLOCK_FLAG_XRUN_RECOVER != 0 && !self.missed_deadline {
            // PipeWire says this node missed the previous cycle's deadline, and it was not already
            // counted when that cycle ended.
            self.monitor.record_xrun();
        }
        if let Some((id, xrun)) = self.previous_clock
            && id == clock.id
            && clock.xrun > xrun
        {
            // The driver lost time (the sound card ran dry or overflowed).
            let gap = (clock.xrun - xrun) as f64 / f64::from(clock.rate);
            self.monitor.record_output_xrun(gap, 0.0);
        }
        self.previous_clock = Some((clock.id, clock.xrun));
        if clock.rate != self.shared.rate.load(Ordering::Relaxed) {
            // The graph switched to another rate: the engine runs at the wrong one from here on, which
            // is as audible as a dropout. Counted once per cycle until the graph switches back.
            self.monitor.record_xrun();
        }
    }
}

fn silence(outputs: &mut [Option<&mut [f32]>]) {
    for port in outputs.iter_mut().flatten() {
        port.fill(0.0);
    }
}

/// The most ports a node has in one direction, for building per-cycle port lists on the stack.
const MAX_PORTS: usize = MAX_CHANNELS;

#[cfg(test)]
mod tests {
    use super::*;
    use assert_no_alloc::assert_no_alloc;

    const RATE: u32 = 48_000;

    fn clock(frames: u32) -> Clock {
        Clock {
            id: 7,
            flags: 0,
            rate: RATE,
            frames,
            xrun: 0,
            next_nsec: 0,
        }
    }

    struct Rig {
        cycle: Cycle,
        handoff: rtrb::Producer<Box<dyn Process>>,
        shared: Arc<Shared>,
        monitor: Arc<Monitor>,
    }

    fn rig(max_block: usize) -> Rig {
        let shared = Arc::new(Shared::new(2, 2));
        let monitor = Arc::new(Monitor::new(Duration::from_millis(5)));
        let (handoff, incoming) = RingBuffer::new(1);
        let cycle = Cycle::new(
            CycleSetup {
                input_channels: 2,
                output_channels: 2,
                max_block,
            },
            incoming,
            Arc::clone(&shared),
            Arc::clone(&monitor),
        );
        Rig {
            cycle,
            handoff,
            shared,
            monitor,
        }
    }

    /// A process that records each block's length and writes `input + 10 * (channel + 1)` to each
    /// output.
    fn adder() -> (Arc<Mutex<Vec<usize>>>, Box<dyn Process>) {
        let blocks = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&blocks);
        let process = move |ins: &[&[f32]], outs: &mut [&mut [f32]]| {
            if let Ok(mut blocks) = sink.try_lock() {
                // Recording allocates; tests that check allocation run with an already-sized vector.
                if blocks.len() < blocks.capacity() {
                    blocks.push(outs[0].len());
                }
            }
            for (channel, out) in outs.iter_mut().enumerate() {
                for (o, i) in out.iter_mut().zip(ins[channel].iter()) {
                    *o = i + 10.0 * (channel as f32 + 1.0);
                }
            }
        };
        (blocks, Box::new(process))
    }

    fn run(rig: &mut Rig, clock: Clock, ins: [&[f32]; 2], outs: &mut [Vec<f32>; 2]) {
        let inputs = [Some(ins[0]), Some(ins[1])];
        let [left, right] = outs;
        let mut outputs = [Some(&mut left[..]), Some(&mut right[..])];
        rig.cycle.run(clock, &inputs, &mut outputs, || 0);
    }

    #[test]
    fn plays_silence_and_publishes_the_rate_until_the_process_arrives() {
        let mut rig = rig(256);
        let input = vec![0.5; 256];
        let mut outs = [vec![9.0; 256], vec![9.0; 256]];
        run(&mut rig, clock(256), [&input, &input], &mut outs);
        assert!(outs.iter().all(|o| o.iter().all(|&s| s == 0.0)));
        assert_eq!(rig.shared.rate.load(Ordering::Acquire), RATE);
        assert_eq!(rig.monitor.health().callbacks, 0);

        let (_, process) = adder();
        assert!(rig.handoff.push(process).is_ok());
        run(&mut rig, clock(256), [&input, &input], &mut outs);
        assert_eq!(outs[0], vec![10.5; 256]);
        assert_eq!(outs[1], vec![20.5; 256]);
        assert_eq!(rig.monitor.health().callbacks, 1);
    }

    #[test]
    fn a_long_cycle_runs_in_blocks_of_at_most_the_asked_quantum() {
        let mut rig = rig(256);
        let (blocks, process) = adder();
        blocks.lock().unwrap().reserve(16);
        assert!(rig.handoff.push(process).is_ok());

        let input: Vec<f32> = (0..1000).map(|i| i as f32).collect();
        let mut outs = [vec![0.0; 1000], vec![0.0; 1000]];
        run(&mut rig, clock(1000), [&input, &input], &mut outs);
        assert_eq!(*blocks.lock().unwrap(), vec![256, 256, 256, 232]);
        // Every block reads its own stretch of the input and writes its own stretch of the output.
        let expected: Vec<f32> = input.iter().map(|i| i + 10.0).collect();
        assert_eq!(outs[0], expected);
    }

    #[test]
    fn a_port_without_a_buffer_reads_as_silence_and_is_not_written() {
        let mut rig = rig(64);
        let (_, process) = adder();
        assert!(rig.handoff.push(process).is_ok());
        let input = vec![1.0; 64];
        let mut right = vec![7.0; 64];
        let inputs = [Some(&input[..]), None];
        let mut outputs = [None, Some(&mut right[..])];
        rig.cycle.run(clock(64), &inputs, &mut outputs, || 0);
        assert_eq!(right, vec![20.0; 64], "silent input plus 20");
    }

    #[test]
    fn a_cycle_never_allocates() {
        let mut rig = rig(256);
        let (blocks, process) = adder();
        assert!(rig.handoff.push(process).is_ok());
        let _keep = blocks;
        let input = vec![0.25; 1024];
        let mut outs = [vec![0.0; 1024], vec![0.0; 1024]];
        let inputs = [Some(&input[..]), Some(&input[..])];
        let [left, right] = &mut outs;
        let mut outputs = [Some(&mut left[..]), Some(&mut right[..])];
        let mut flagged = clock(1024);
        flagged.flags = CLOCK_FLAG_XRUN_RECOVER;
        assert_no_alloc(|| {
            // The first cycle takes the process from the ring; later ones count faults.
            rig.cycle.run(clock(1024), &inputs, &mut outputs, || 0);
            rig.cycle.run(flagged, &inputs, &mut outputs, || 5);
        });
        assert_eq!(rig.monitor.health().xruns, 1);
    }

    #[test]
    fn counts_missed_deadlines_and_driver_xruns() {
        let mut rig = rig(256);
        let (_, process) = adder();
        assert!(rig.handoff.push(process).is_ok());
        let input = vec![0.0; 256];
        let mut outs = [vec![0.0; 256], vec![0.0; 256]];
        run(&mut rig, clock(256), [&input, &input], &mut outs);
        assert_eq!(rig.monitor.health().xruns, 0);

        // PipeWire flags that this node missed the previous deadline.
        let mut flagged = clock(256);
        flagged.flags = CLOCK_FLAG_XRUN_RECOVER;
        run(&mut rig, flagged, [&input, &input], &mut outs);
        assert_eq!(rig.monitor.health().xruns, 1);

        // The driver reports 480 frames (10 ms) of lost time.
        let mut lost = clock(256);
        lost.xrun = 480;
        run(&mut rig, lost, [&input, &input], &mut outs);
        let health = rig.monitor.health();
        assert_eq!((health.xruns, health.faults.output_xruns), (2, 1));
        assert_eq!(health.faults.last_xrun_gap_us, 10_000);

        // Same total next cycle: nothing new.
        run(&mut rig, lost, [&input, &input], &mut outs);
        assert_eq!(rig.monitor.health().xruns, 2);
    }

    #[test]
    fn moving_to_another_driver_is_no_xrun() {
        let mut rig = rig(256);
        let (_, process) = adder();
        assert!(rig.handoff.push(process).is_ok());
        let input = vec![0.0; 256];
        let mut outs = [vec![0.0; 256], vec![0.0; 256]];
        let mut dummy = clock(256);
        dummy.xrun = 5;
        run(&mut rig, dummy, [&input, &input], &mut outs);
        // Patched to a sound card: a new driver whose xrun total starts elsewhere.
        let mut card = clock(256);
        card.id = 42;
        card.xrun = 9_000;
        run(&mut rig, card, [&input, &input], &mut outs);
        assert_eq!(rig.monitor.health().xruns, 0);
    }

    #[test]
    fn a_callback_ending_after_the_next_cycle_was_due_is_an_xrun() {
        let mut rig = rig(256);
        let (_, process) = adder();
        assert!(rig.handoff.push(process).is_ok());
        let input = vec![0.0; 256];
        let inputs = [Some(&input[..]), Some(&input[..])];
        let mut outs = [vec![0.0; 256], vec![0.0; 256]];
        let [left, right] = &mut outs;
        let mut outputs = [Some(&mut left[..]), Some(&mut right[..])];
        let mut due = clock(256);
        due.next_nsec = 1_000_000;
        rig.cycle.run(due, &inputs, &mut outputs, || 900_000);
        assert_eq!(rig.monitor.health().faults.late_outputs, 0);
        rig.cycle.run(due, &inputs, &mut outputs, || 1_400_000);
        let health = rig.monitor.health();
        let faults = health.faults;
        assert_eq!((faults.late_outputs, faults.last_late_output_us), (1, 400));
        assert_eq!((health.xruns, faults.last_xrun_lateness_us), (1, 400));

        // PipeWire flags the same miss on the next cycle: still one xrun.
        let mut flagged = clock(256);
        flagged.flags = CLOCK_FLAG_XRUN_RECOVER;
        rig.cycle.run(flagged, &inputs, &mut outputs, || 0);
        assert_eq!(rig.monitor.health().xruns, 1);
    }

    #[test]
    fn a_rate_change_in_the_graph_counts_as_a_dropout() {
        let mut rig = rig(256);
        let (_, process) = adder();
        assert!(rig.handoff.push(process).is_ok());
        let input = vec![0.0; 256];
        let mut outs = [vec![0.0; 256], vec![0.0; 256]];
        run(&mut rig, clock(256), [&input, &input], &mut outs);
        let mut other = clock(256);
        other.rate = 44_100;
        run(&mut rig, other, [&input, &input], &mut outs);
        assert_eq!(rig.monitor.health().xruns, 1);
    }

    #[test]
    fn latency_combines_quanta_frames_and_nanoseconds() {
        let latency = PortLatency {
            quantum: 1.0,
            rate: 64,
            ns: 1_000_000,
        };
        // One 256-frame quantum, 64 frames, 1 ms = 48 frames at 48 kHz.
        assert_eq!(latency.frames(256, RATE), 256 + 64 + 48);
    }

    #[test]
    fn each_direction_reports_its_slowest_port() {
        let mut rig = rig(256);
        let (_, process) = adder();
        assert!(rig.handoff.push(process).is_ok());
        let shared = Arc::clone(&rig.shared);
        let port = |rate| PortLatency {
            quantum: 0.0,
            rate,
            ns: 0,
        };
        shared.set_port_latency(Direction::Input, 0, port(100));
        shared.set_port_latency(Direction::Input, 1, port(300));
        shared.set_port_latency(Direction::Output, 0, port(1024));
        shared.set_port_latency(Direction::Output, 7, port(99_999)); // no such port: ignored
        let input = vec![0.0; 256];
        let mut outs = [vec![0.0; 256], vec![0.0; 256]];
        run(&mut rig, clock(256), [&input, &input], &mut outs);
        assert_eq!(
            rig.monitor.latency(),
            Latency {
                input_frames: 300,
                output_frames: 1024
            }
        );
    }

    #[test]
    fn stereo_ports_are_named_left_and_right() {
        assert_eq!(port_names("in", 2), ["in_L", "in_R"]);
        assert_eq!(port_names("out", 1), ["out_1"]);
        assert_eq!(port_names("out", 3), ["out_1", "out_2", "out_3"]);
    }
}

#[cfg(test)]
mod live_tests;
