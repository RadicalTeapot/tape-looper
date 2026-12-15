//! The one unsafe module of the Linux backend: a `pw_filter` node over `pipewire-sys`.
//!
//! [`Node::start`] creates PipeWire's thread loop, a filter node with one DSP port (32-bit float
//! mono) per channel, and connects it with real-time processing, so the process callback runs on
//! PipeWire's data thread. Each graph cycle, that callback hands the ports' buffers to
//! [`Cycle::run`](super::Cycle::run). Dropping the [`Node`] removes it from the graph and stops the
//! threads.
//!
//! Which thread runs what:
//!
//! - `on_process` runs on PipeWire's data thread (the audio thread). It touches only the [`Cycle`]
//!   and the port handles, and never allocates or locks.
//! - `on_state_changed` and `on_param_changed` run on the thread loop's thread. They touch only
//!   [`Shared`], whose mutexes the audio thread never takes.
//! - [`Node::start`] and `Drop` run on the app's thread, and call into PipeWire only before the
//!   thread loop starts or while holding its lock.

use std::cell::UnsafeCell;
use std::ffi::{CStr, CString, c_char, c_void};
use std::ptr;
use std::sync::{Arc, Once};

use libspa_sys as spa;
use pipewire_sys as pw;

use super::{Clock, Cycle, MAX_PORTS, PortLatency, Shared};
use crate::stream::Monitor;
use crate::{BackendError, Direction};

/// What the node looks like in the graph.
pub(super) struct NodeSpec<'a> {
    /// `node.name` and `node.description`.
    pub(super) name: &'a str,
    /// Input port names, in channel order.
    pub(super) inputs: Vec<String>,
    /// Output port names, in channel order.
    pub(super) outputs: Vec<String>,
    /// `node.latency`: the quantum the node asks for, as `frames/rate`.
    pub(super) latency: String,
    /// `node.rate`: the rate to ask the graph for, if any.
    pub(super) rate: Option<u32>,
}

/// Everything the callbacks reach through their `data` pointer.
struct Callbacks {
    /// Only `on_process` touches this, on the audio thread.
    cycle: UnsafeCell<Cycle>,
    shared: Arc<Shared>,
    /// Told when PipeWire drops a running node.
    monitor: Arc<Monitor>,
    /// The filter itself, for reading PipeWire's clock. Set before the node connects.
    filter: *mut pw::pw_filter,
    /// Port handles from `pw_filter_add_port`, in channel order. Fixed before the node connects.
    inputs: Vec<*mut c_void>,
    outputs: Vec<*mut c_void>,
}

/// A running filter node. Dropping it removes the node and stops PipeWire's threads.
pub(super) struct Node {
    thread_loop: *mut pw::pw_thread_loop,
    filter: *mut pw::pw_filter,
    callbacks: *mut Callbacks,
    /// PipeWire keeps a pointer to this until the filter is destroyed.
    _events: Box<pw::pw_filter_events>,
}

impl Node {
    /// Creates the node, connects it to the graph and starts PipeWire's threads. The node plays
    /// silence until [`Cycle`] receives the app's process.
    pub(super) fn start(
        spec: &NodeSpec<'_>,
        cycle: Cycle,
        shared: Arc<Shared>,
        monitor: Arc<Monitor>,
    ) -> Result<Node, BackendError> {
        if spec.inputs.len() > MAX_PORTS || spec.outputs.len() > MAX_PORTS {
            return Err(BackendError::Unsupported(format!(
                "more than {MAX_PORTS} ports in one direction"
            )));
        }
        let name = c_string(spec.name)?;
        init();

        // SAFETY: plain C struct of an integer and nullable function pointers: all zeroes is valid.
        let mut events: Box<pw::pw_filter_events> = Box::new(unsafe { std::mem::zeroed() });
        events.version = pw::PW_VERSION_FILTER_EVENTS;
        events.state_changed = Some(on_state_changed);
        events.param_changed = Some(on_param_changed);
        events.process = Some(on_process);

        let callbacks = Box::into_raw(Box::new(Callbacks {
            cycle: UnsafeCell::new(cycle),
            shared,
            monitor,
            filter: ptr::null_mut(),
            inputs: Vec::with_capacity(spec.inputs.len()),
            outputs: Vec::with_capacity(spec.outputs.len()),
        }));
        // From here on, dropping `node` frees whatever has been created so far.
        let mut node = Node {
            thread_loop: ptr::null_mut(),
            filter: ptr::null_mut(),
            callbacks,
            _events: events,
        };

        // SAFETY: the thread loop does not run until `pw_thread_loop_start` below, so until then
        // nothing else touches the filter or `callbacks`. Every pointer passed is valid for the call,
        // and the events struct and `callbacks` outlive the filter (`Drop` destroys it first).
        unsafe {
            node.thread_loop = pw::pw_thread_loop_new(c"tape-looper".as_ptr(), ptr::null());
            if node.thread_loop.is_null() {
                return Err(os_error("could not create PipeWire's thread loop"));
            }

            let props = properties(&[
                (pw::PW_KEY_MEDIA_TYPE, "Audio"),
                (pw::PW_KEY_MEDIA_CATEGORY, "Duplex"),
                (pw::PW_KEY_MEDIA_ROLE, "DSP"),
                (pw::PW_KEY_NODE_NAME, spec.name),
                (pw::PW_KEY_NODE_DESCRIPTION, spec.name),
                (pw::PW_KEY_NODE_LATENCY, &spec.latency),
                // Run even when no port is patched, so the engine keeps time on the dummy driver.
                (pw::PW_KEY_NODE_ALWAYS_PROCESS, "true"),
            ])?;
            if let Some(rate) = spec.rate {
                set(props, pw::PW_KEY_NODE_RATE, &format!("1/{rate}"))?;
            }
            node.filter = pw::pw_filter_new_simple(
                pw::pw_thread_loop_get_loop(node.thread_loop),
                name.as_ptr(),
                props, // taken over by the filter, even on failure
                &*node._events,
                callbacks.cast(),
            );
            if node.filter.is_null() {
                return Err(os_error("could not connect to PipeWire"));
            }
            (*callbacks).filter = node.filter;

            for (direction, names) in [
                (spa::SPA_DIRECTION_INPUT, &spec.inputs),
                (spa::SPA_DIRECTION_OUTPUT, &spec.outputs),
            ] {
                for (index, port_name) in names.iter().enumerate() {
                    let props = properties(&[
                        (pw::PW_KEY_FORMAT_DSP, "32 bit float mono audio"),
                        (pw::PW_KEY_PORT_NAME, port_name),
                        (
                            pw::PW_KEY_AUDIO_CHANNEL,
                            channel_position(names.len(), index),
                        ),
                    ])?;
                    let port = pw::pw_filter_add_port(
                        node.filter,
                        direction,
                        pw::pw_filter_port_flags_PW_FILTER_PORT_FLAG_MAP_BUFFERS,
                        size_of::<u64>(),
                        props,
                        ptr::null_mut(),
                        0,
                    );
                    if port.is_null() {
                        return Err(os_error(&format!("could not add port {port_name}")));
                    }
                    let list = if direction == spa::SPA_DIRECTION_INPUT {
                        &mut (*callbacks).inputs
                    } else {
                        &mut (*callbacks).outputs
                    };
                    list.push(port);
                }
            }

            if pw::pw_filter_connect(
                node.filter,
                // Real-time processing on PipeWire's data thread; latency handled by `on_param_changed`.
                pw::pw_filter_flags_PW_FILTER_FLAG_RT_PROCESS
                    | pw::pw_filter_flags_PW_FILTER_FLAG_CUSTOM_LATENCY,
                ptr::null_mut(),
                0,
            ) < 0
            {
                return Err(os_error("could not connect the node to the graph"));
            }
            if pw::pw_thread_loop_start(node.thread_loop) < 0 {
                return Err(os_error("could not start PipeWire's thread loop"));
            }
        }
        Ok(node)
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        // SAFETY: the filter is destroyed under the thread loop's lock, which also stops the data
        // thread from calling `on_process` again. Then the threads stop, and only after that is
        // `callbacks` freed: nothing can reach it any more.
        unsafe {
            if !self.thread_loop.is_null() {
                if !self.filter.is_null() {
                    pw::pw_thread_loop_lock(self.thread_loop);
                    pw::pw_filter_destroy(self.filter);
                    pw::pw_thread_loop_unlock(self.thread_loop);
                }
                pw::pw_thread_loop_stop(self.thread_loop);
                pw::pw_thread_loop_destroy(self.thread_loop);
            }
            drop(Box::from_raw(self.callbacks));
        }
    }
}

/// Initialises libpipewire once per process.
fn init() {
    static INIT: Once = Once::new();
    // SAFETY: `pw_init` accepts null arguments, and `Once` keeps it to one call.
    INIT.call_once(|| unsafe { pw::pw_init(ptr::null_mut(), ptr::null_mut()) });
}

/// The process callback, on PipeWire's data thread: one graph cycle.
unsafe extern "C" fn on_process(data: *mut c_void, position: *mut spa::spa_io_position) {
    if position.is_null() {
        return;
    }
    // SAFETY: `data` is the `Callbacks` this node was created with, alive until the filter is
    // destroyed. Only this callback touches `cycle`, and PipeWire never runs it twice at once.
    // `position` is valid for this cycle.
    unsafe {
        let callbacks = &*data.cast::<Callbacks>();
        let cycle = &mut *callbacks.cycle.get();
        let io = &(*position).clock;
        let clock = Clock {
            id: io.id,
            flags: io.flags,
            rate: io.rate.denom,
            frames: u32::try_from(io.duration).unwrap_or(0),
            xrun: io.xrun,
            next_nsec: io.next_nsec,
        };
        let frames = clock.frames;
        // Each port's buffer for this cycle, or none. The slices live until this cycle ends.
        let buffer = |port: Option<&*mut c_void>| -> *mut f32 {
            match port {
                Some(&port) if frames > 0 => pw::pw_filter_get_dsp_buffer(port, frames).cast(),
                _ => ptr::null_mut(),
            }
        };
        let inputs: [Option<&[f32]>; MAX_PORTS] = std::array::from_fn(|i| {
            let samples = buffer(callbacks.inputs.get(i));
            (!samples.is_null()).then(|| std::slice::from_raw_parts(samples, frames as usize))
        });
        let mut outputs: [Option<&mut [f32]>; MAX_PORTS] = std::array::from_fn(|i| {
            let samples = buffer(callbacks.outputs.get(i));
            (!samples.is_null()).then(|| std::slice::from_raw_parts_mut(samples, frames as usize))
        });
        cycle.run(
            clock,
            &inputs[..callbacks.inputs.len()],
            &mut outputs[..callbacks.outputs.len()],
            // Real-time safe: reads the monotonic clock PipeWire's cycle times are on.
            || pw::pw_filter_get_nsec(callbacks.filter),
        );
    }
}

/// The node's state changed, on the thread loop's thread.
unsafe extern "C" fn on_state_changed(
    data: *mut c_void,
    _old: pw::pw_filter_state,
    state: pw::pw_filter_state,
    error: *const c_char,
) {
    // SAFETY: `data` is this node's `Callbacks`; this thread touches only its `shared` and `monitor`
    // parts. `error` is null or a C string valid for this call.
    unsafe {
        let callbacks = &*data.cast::<Callbacks>();
        let shared = &callbacks.shared;
        let failed = state == pw::pw_filter_state_PW_FILTER_STATE_ERROR
            || state == pw::pw_filter_state_PW_FILTER_STATE_UNCONNECTED;
        if failed && shared.has_run() {
            // A running node was dropped (the PipeWire daemon stopped or restarted): audio has
            // stopped, and a new stream has to be started to recover.
            callbacks.monitor.set_device_lost(Direction::Output);
        }
        if state == pw::pw_filter_state_PW_FILTER_STATE_ERROR {
            let reason = if error.is_null() {
                "unknown error".to_owned()
            } else {
                CStr::from_ptr(error).to_string_lossy().into_owned()
            };
            shared.set_failure(format!("PipeWire: {reason}"));
        } else if state == pw::pw_filter_state_PW_FILTER_STATE_UNCONNECTED && shared.has_run() {
            // The PipeWire daemon went away (or restarted) under a running node.
            shared.set_failure("PipeWire disconnected the node".to_owned());
        }
    }
}

/// A port parameter changed, on the thread loop's thread. Only latency matters here.
///
/// The node is connected with `PW_FILTER_FLAG_CUSTOM_LATENCY`, so PipeWire hands it each port's
/// latency (capture latency upstream of an input port, playback latency downstream of an output port)
/// and leaves it to the node to pass that through: the inputs' capture latency is published on the
/// output ports, and the outputs' playback latency on the input ports. The node adds none of its own:
/// it reads and writes its ports in the same cycle.
unsafe extern "C" fn on_param_changed(
    data: *mut c_void,
    port: *mut c_void,
    id: u32,
    param: *const spa::spa_pod,
) {
    if port.is_null() || id != spa::SPA_PARAM_Latency {
        return;
    }
    // SAFETY: `data` is this node's `Callbacks`; this thread touches only `shared`, `filter` and the
    // port lists, which are fixed once the node is connected. `param` is null or a valid pod. The
    // pod builder writes into `buffer`, which outlives the pod, and PipeWire copies the pod.
    unsafe {
        let callbacks = &*data.cast::<Callbacks>();
        // The latency direction each side receives: capture (output direction) on input ports,
        // playback (input direction) on output ports.
        let (direction, index, received, others) =
            if let Some(i) = callbacks.inputs.iter().position(|&p| p == port) {
                (
                    Direction::Input,
                    i,
                    spa::SPA_DIRECTION_OUTPUT,
                    &callbacks.outputs,
                )
            } else if let Some(i) = callbacks.outputs.iter().position(|&p| p == port) {
                (
                    Direction::Output,
                    i,
                    spa::SPA_DIRECTION_INPUT,
                    &callbacks.inputs,
                )
            } else {
                return;
            };
        let mut info: spa::spa_latency_info = std::mem::zeroed();
        let latency = if param.is_null() {
            PortLatency::default()
        } else if spa::spa_latency_parse(param, &mut info) >= 0 && info.direction == received {
            PortLatency {
                quantum: info.min_quantum,
                rate: info.min_rate,
                ns: info.min_ns,
            }
        } else {
            // Not a latency the graph reported to us (for example our own, published below).
            return;
        };
        let total = callbacks.shared.set_port_latency(direction, index, latency);

        let published = spa::spa_latency_info {
            direction: received,
            min_quantum: total.quantum,
            max_quantum: total.quantum,
            min_rate: total.rate,
            max_rate: total.rate,
            min_ns: total.ns,
            max_ns: total.ns,
        };
        let mut buffer = [0u64; 32];
        let mut builder: spa::spa_pod_builder = std::mem::zeroed();
        spa::spa_pod_builder_init(
            &mut builder,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
        );
        let pod = spa::spa_latency_build(&mut builder, spa::SPA_PARAM_Latency, &published);
        if pod.is_null() {
            return;
        }
        let mut params = [pod.cast_const()];
        for &other in others {
            pw::pw_filter_update_params(callbacks.filter, other, params.as_mut_ptr(), 1);
        }
    }
}

/// The `audio.channel` position for a port, so patchbays and auto-connect pair left with left.
fn channel_position(channels: usize, index: usize) -> &'static str {
    match (channels, index) {
        (1, _) => "MONO",
        (2, 0) => "FL",
        (2, _) => "FR",
        _ => "UNK",
    }
}

/// A `pw_properties` holding these pairs. The caller passes it to a function that takes it over.
///
/// # Safety
///
/// Calls into libpipewire; `pw_init` must have run.
unsafe fn properties(pairs: &[(&[u8], &str)]) -> Result<*mut pw::pw_properties, BackendError> {
    // SAFETY: a null key makes an empty set; no variadic arguments follow it.
    let props = unsafe { pw::pw_properties_new(ptr::null()) };
    if props.is_null() {
        return Err(os_error("could not allocate PipeWire properties"));
    }
    for (key, value) in pairs {
        // SAFETY: `props` is valid; on failure it is freed before returning.
        if let Err(e) = unsafe { set(props, key, value) } {
            unsafe { pw::pw_properties_free(props) };
            return Err(e);
        }
    }
    Ok(props)
}

/// Sets one property. `key` is one of `pipewire-sys`'s NUL-terminated `PW_KEY_*` constants.
///
/// # Safety
///
/// `props` must be a valid `pw_properties`.
unsafe fn set(props: *mut pw::pw_properties, key: &[u8], value: &str) -> Result<(), BackendError> {
    let key = CStr::from_bytes_with_nul(key)
        .map_err(|_| BackendError::Device("a PipeWire key is not NUL-terminated".to_owned()))?;
    let value = c_string(value)?;
    // SAFETY: both strings are valid for the call; PipeWire copies them.
    unsafe { pw::pw_properties_set(props, key.as_ptr(), value.as_ptr()) };
    Ok(())
}

fn c_string(text: &str) -> Result<CString, BackendError> {
    CString::new(text).map_err(|_| BackendError::Unsupported(format!("the name {text:?}")))
}

/// A backend error with the OS error PipeWire left in `errno`.
fn os_error(what: &str) -> BackendError {
    BackendError::Device(format!("{what}: {}", std::io::Error::last_os_error()))
}
