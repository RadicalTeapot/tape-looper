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
//!
//! # Linking at start
//!
//! For [`Connect::DefaultDevices`] and [`Connect::OwnOutputs`] the node also links its own ports, on
//! the thread loop's thread. A registry listener collects the graph's nodes and ports into a
//! [`Graph`](super::links::Graph), and the `default` metadata names the default source and sink. Once
//! the node is up, two round trips to the server (`sync`, then `done`) make sure the snapshot holds
//! the node's own ports and the defaults; [`links::plan`](super::links::plan) then picks the links,
//! which are created through PipeWire's `link-factory`. They belong to this client, so PipeWire removes
//! them when the node goes. A third round trip collects any error, and the outcome goes to
//! [`Shared::set_links`].

use std::cell::{RefCell, UnsafeCell};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr;
use std::sync::{Arc, Once};

use libspa_sys as spa;
use pipewire_sys as pw;

use super::links::{self, Graph, GraphNode, GraphPort};
use super::{Clock, Cycle, MAX_PORTS, PortLatency, Shared};
use crate::stream::Monitor;
use crate::{BackendError, Connect, Direction};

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
    /// What to link the ports to once the node is up.
    pub(super) connect: Connect,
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
    /// Linking at start, if asked for. Only the thread loop's thread touches it.
    linker: Option<RefCell<Linker>>,
}

/// Where linking at start has got to. See the [module docs](self).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// Waiting for the node to be up (paused or streaming).
    WaitingForNode,
    /// Waiting for the first round trip, after which every global the server had is known and the
    /// `default` metadata is bound.
    FirstSync(c_int),
    /// Waiting for the second round trip, after which the metadata's values are known too.
    SecondSync(c_int),
    /// Links requested; waiting for the round trip after which any error about them has arrived.
    Linking(c_int),
    Done,
}

/// The state of linking at start, on the thread loop's thread.
struct Linker {
    connect: Connect,
    node_name: String,
    input_names: Vec<String>,
    output_names: Vec<String>,
    stage: Stage,
    graph: Graph,
    core: *mut pw::pw_core,
    registry: *mut pw::pw_registry,
    /// The bound `default` metadata, once the registry announced it.
    metadata: *mut c_void,
    /// PipeWire keeps pointers to these hooks until the proxies they listen on are destroyed, which
    /// happens when the filter is destroyed, before the `Linker` is freed. Boxed so they never move.
    core_hook: Box<spa::spa_hook>,
    registry_hook: Box<spa::spa_hook>,
    metadata_hook: Box<spa::spa_hook>,
    /// The descriptions [`links::plan`] gave, sent on once the links are made.
    descriptions: (String, String),
    /// Errors the server reported while the links were being made.
    errors: Vec<String>,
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
            linker: (spec.connect != Connect::Nothing).then(|| {
                RefCell::new(Linker {
                    connect: spec.connect,
                    node_name: spec.name.to_owned(),
                    input_names: spec.inputs.clone(),
                    output_names: spec.outputs.clone(),
                    stage: Stage::WaitingForNode,
                    graph: Graph::default(),
                    core: ptr::null_mut(),
                    registry: ptr::null_mut(),
                    metadata: ptr::null_mut(),
                    // SAFETY: a hook is plain data, and PipeWire initialises it when it is added.
                    core_hook: Box::new(unsafe { std::mem::zeroed() }),
                    registry_hook: Box::new(unsafe { std::mem::zeroed() }),
                    metadata_hook: Box::new(unsafe { std::mem::zeroed() }),
                    descriptions: Default::default(),
                    errors: Vec::new(),
                })
            }),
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
            if let Some(linker) = &(*callbacks).linker {
                listen_to_the_graph(&mut linker.borrow_mut(), node.filter, callbacks.cast())?;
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
        let up = state == pw::pw_filter_state_PW_FILTER_STATE_PAUSED
            || state == pw::pw_filter_state_PW_FILTER_STATE_STREAMING;
        if up && let Some(linker) = &callbacks.linker {
            let mut linker = linker.borrow_mut();
            if linker.stage == Stage::WaitingForNode {
                linker.stage = Stage::FirstSync(sync(linker.core));
            }
        }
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

/// Starts listening to the core (for round trips and errors) and the registry (for the graph), before
/// the thread loop starts.
///
/// # Safety
///
/// `filter` is connected, the thread loop is not running yet, and `data` is the node's `Callbacks`,
/// which outlive the filter.
unsafe fn listen_to_the_graph(
    linker: &mut Linker,
    filter: *mut pw::pw_filter,
    data: *mut c_void,
) -> Result<(), BackendError> {
    static CORE_EVENTS: pw::pw_core_events = pw::pw_core_events {
        version: pw::PW_VERSION_CORE_EVENTS,
        info: None,
        done: Some(on_core_done),
        ping: None,
        error: Some(on_core_error),
        remove_id: None,
        bound_id: None,
        add_mem: None,
        remove_mem: None,
        bound_props: None,
    };
    static REGISTRY_EVENTS: pw::pw_registry_events = pw::pw_registry_events {
        version: pw::PW_VERSION_REGISTRY_EVENTS,
        global: Some(on_global),
        global_remove: Some(on_global_remove),
    };
    // SAFETY: the core and registry are PipeWire interfaces whose method tables have these types; the
    // hooks and event tables outlive them (see `Linker`).
    unsafe {
        linker.core = pw::pw_filter_get_core(filter);
        if linker.core.is_null() {
            return Err(BackendError::Device(
                "the PipeWire node has no connection to link with".to_owned(),
            ));
        }
        let (core, object) = methods::<pw::pw_core_methods>(linker.core.cast());
        if let Some(add_listener) = core.add_listener {
            add_listener(object, &mut *linker.core_hook, &CORE_EVENTS, data);
        }
        linker.registry = match core.get_registry {
            Some(get_registry) => get_registry(object, pw::PW_VERSION_REGISTRY, 0),
            None => ptr::null_mut(),
        };
        if linker.registry.is_null() {
            return Err(os_error("could not read PipeWire's registry"));
        }
        let (registry, object) = methods::<pw::pw_registry_methods>(linker.registry.cast());
        if let Some(add_listener) = registry.add_listener {
            add_listener(object, &mut *linker.registry_hook, &REGISTRY_EVENTS, data);
        }
    }
    Ok(())
}

/// The method table and object of a PipeWire interface (what the C headers' `spa_api_method_*` macros
/// call through).
///
/// # Safety
///
/// `interface` is a live PipeWire proxy whose methods are an `M`.
unsafe fn methods<'a, M>(interface: *mut c_void) -> (&'a M, *mut c_void) {
    // SAFETY: every PipeWire proxy starts with its `spa_interface`, as the caller promises.
    unsafe {
        let interface = &*interface.cast::<spa::spa_interface>();
        (&*interface.cb.funcs.cast::<M>(), interface.cb.data)
    }
}

/// Asks the server for a round trip; [`on_core_done`] gets the returned sequence number back.
///
/// # Safety
///
/// `core` is the live core, on the thread loop's thread.
unsafe fn sync(core: *mut pw::pw_core) -> c_int {
    // SAFETY: as the caller promises.
    unsafe {
        let (methods, object) = methods::<pw::pw_core_methods>(core.cast());
        methods
            .sync
            .map_or(-1, |sync| sync(object, pw::PW_ID_CORE, 0))
    }
}

/// The registry announced a global object: keep the nodes and ports, and bind the `default` metadata.
unsafe extern "C" fn on_global(
    data: *mut c_void,
    id: u32,
    _permissions: u32,
    kind: *const c_char,
    _version: u32,
    props: *const spa::spa_dict,
) {
    static METADATA_EVENTS: pw::pw_metadata_events = pw::pw_metadata_events {
        version: pw::PW_VERSION_METADATA_EVENTS,
        property: Some(on_metadata_property),
    };
    // SAFETY: `data` is this node's `Callbacks`, and this thread is the only one using its linker.
    // `kind` and `props` are valid for this call.
    unsafe {
        let Some(linker) = &(*data.cast::<Callbacks>()).linker else {
            return;
        };
        let mut linker = linker.borrow_mut();
        let kind = CStr::from_ptr(kind).to_bytes_with_nul();
        let get = |key: &[u8]| lookup(props, key).unwrap_or_default();
        if kind == pw::PW_TYPE_INTERFACE_Node {
            linker.graph.nodes.push(GraphNode {
                id,
                name: get(pw::PW_KEY_NODE_NAME),
                description: get(pw::PW_KEY_NODE_DESCRIPTION),
            });
        } else if kind == pw::PW_TYPE_INTERFACE_Port {
            let Ok(node) = get(pw::PW_KEY_NODE_ID).parse() else {
                return;
            };
            linker.graph.ports.push(GraphPort {
                id,
                node,
                output: get(pw::PW_KEY_PORT_DIRECTION) == "out",
                channel: get(pw::PW_KEY_AUDIO_CHANNEL),
                name: get(pw::PW_KEY_PORT_NAME),
                monitor: get(pw::PW_KEY_PORT_MONITOR) == "true",
            });
        } else if kind == pw::PW_TYPE_INTERFACE_Metadata
            && get(pw::PW_KEY_METADATA_NAME) == "default"
            && linker.metadata.is_null()
        {
            let (registry, object) = methods::<pw::pw_registry_methods>(linker.registry.cast());
            let Some(bind) = registry.bind else {
                return;
            };
            let metadata = bind(
                object,
                id,
                pw::PW_TYPE_INTERFACE_Metadata.as_ptr().cast(),
                pw::PW_VERSION_METADATA,
                0,
            );
            if metadata.is_null() {
                return;
            }
            linker.metadata = metadata;
            let (methods, object) = methods::<pw::pw_metadata_methods>(metadata);
            if let Some(add_listener) = methods.add_listener {
                add_listener(object, &mut *linker.metadata_hook, &METADATA_EVENTS, data);
            }
        }
    }
}

/// A global object left the graph.
unsafe extern "C" fn on_global_remove(data: *mut c_void, id: u32) {
    // SAFETY: as in `on_global`.
    unsafe {
        if let Some(linker) = &(*data.cast::<Callbacks>()).linker {
            linker.borrow_mut().graph.remove(id);
        }
    }
}

/// A value in the `default` metadata: the default sink or source, as `{ "name": "<node.name>" }`.
unsafe extern "C" fn on_metadata_property(
    data: *mut c_void,
    subject: u32,
    key: *const c_char,
    _kind: *const c_char,
    value: *const c_char,
) -> c_int {
    // SAFETY: as in `on_global`; `key` and `value` are null or C strings valid for this call.
    unsafe {
        let Some(linker) = &(*data.cast::<Callbacks>()).linker else {
            return 0;
        };
        if subject != pw::PW_ID_CORE || key.is_null() {
            return 0;
        }
        let name = (!value.is_null())
            .then(|| links::json_name(&CStr::from_ptr(value).to_string_lossy()))
            .flatten();
        let mut linker = linker.borrow_mut();
        match CStr::from_ptr(key).to_bytes() {
            b"default.audio.source" => linker.graph.default_source = name,
            b"default.audio.sink" => linker.graph.default_sink = name,
            _ => {}
        }
    }
    0
}

/// A round trip finished: move linking on a stage.
unsafe extern "C" fn on_core_done(data: *mut c_void, id: u32, seq: c_int) {
    if id != pw::PW_ID_CORE {
        return;
    }
    // SAFETY: as in `on_global`. Creating the links calls into PipeWire on its own thread.
    unsafe {
        let callbacks = &*data.cast::<Callbacks>();
        let Some(linker) = &callbacks.linker else {
            return;
        };
        let mut linker = linker.borrow_mut();
        match linker.stage {
            Stage::FirstSync(pending) if pending == seq => {
                linker.stage = Stage::SecondSync(sync(linker.core));
            }
            Stage::SecondSync(pending) if pending == seq => {
                let plan = links::plan(
                    &linker.graph,
                    pw::pw_filter_get_node_id(callbacks.filter),
                    &linker.node_name,
                    &linker.input_names,
                    &linker.output_names,
                    linker.connect,
                );
                let feedback = linker.connect == Connect::OwnOutputs;
                for link in &plan.links {
                    if let Err(e) = create_link(linker.core, link, feedback) {
                        linker.errors.push(e.to_string());
                    }
                }
                linker.descriptions = (plan.input_device, plan.output_device);
                linker.stage = Stage::Linking(sync(linker.core));
            }
            Stage::Linking(pending) if pending == seq => {
                linker.stage = Stage::Done;
                let outcome = if linker.errors.is_empty() {
                    Ok(linker.descriptions.clone())
                } else {
                    Err(format!(
                        "PipeWire could not link the node: {}",
                        linker.errors.join("; ")
                    ))
                };
                callbacks.shared.set_links(outcome);
            }
            _ => {}
        }
    }
}

/// The server reported an error. While links are being made, it is about one of them.
unsafe extern "C" fn on_core_error(
    data: *mut c_void,
    _id: u32,
    _seq: c_int,
    res: c_int,
    message: *const c_char,
) {
    // SAFETY: as in `on_global`; `message` is null or a C string valid for this call.
    unsafe {
        let Some(linker) = &(*data.cast::<Callbacks>()).linker else {
            return;
        };
        let mut linker = linker.borrow_mut();
        if matches!(linker.stage, Stage::Linking(_)) {
            let message = if message.is_null() {
                std::io::Error::from_raw_os_error(-res).to_string()
            } else {
                CStr::from_ptr(message).to_string_lossy().into_owned()
            };
            linker.errors.push(message);
        }
    }
}

/// Asks PipeWire's `link-factory` for one link, owned by this client. `feedback` marks a link that
/// closes a loop in the graph, so PipeWire schedules it as one.
///
/// # Safety
///
/// `core` is the live core, on the thread loop's thread.
unsafe fn create_link(
    core: *mut pw::pw_core,
    link: &links::Link,
    feedback: bool,
) -> Result<(), BackendError> {
    // SAFETY: `props` is valid until freed below; PipeWire copies the dictionary.
    unsafe {
        let props = properties(&[
            (pw::PW_KEY_LINK_OUTPUT_NODE, &link.output_node.to_string()),
            (pw::PW_KEY_LINK_OUTPUT_PORT, &link.output_port.to_string()),
            (pw::PW_KEY_LINK_INPUT_NODE, &link.input_node.to_string()),
            (pw::PW_KEY_LINK_INPUT_PORT, &link.input_port.to_string()),
            (pw::PW_KEY_OBJECT_LINGER, "false"),
            (
                pw::PW_KEY_LINK_FEEDBACK,
                if feedback { "true" } else { "false" },
            ),
        ])?;
        let (methods, object) = methods::<pw::pw_core_methods>(core.cast());
        let proxy = methods.create_object.map_or(ptr::null_mut(), |create| {
            create(
                object,
                c"link-factory".as_ptr(),
                pw::PW_TYPE_INTERFACE_Link.as_ptr().cast(),
                pw::PW_VERSION_LINK,
                &(*props).dict,
                0,
            )
        });
        pw::pw_properties_free(props);
        if proxy.is_null() {
            return Err(os_error("could not ask PipeWire for a link"));
        }
    }
    Ok(())
}

/// The value of `key` (a NUL-terminated `PW_KEY_*`) in a dictionary, if present.
///
/// # Safety
///
/// `dict` is null or a valid dictionary.
unsafe fn lookup(dict: *const spa::spa_dict, key: &[u8]) -> Option<String> {
    if dict.is_null() {
        return None;
    }
    let key = CStr::from_bytes_with_nul(key).ok()?;
    // SAFETY: a valid dictionary holds `n_items` items whose keys and values are C strings or null.
    unsafe {
        let dict = &*dict;
        if dict.items.is_null() {
            return None;
        }
        let items = std::slice::from_raw_parts(dict.items, dict.n_items as usize);
        items
            .iter()
            .find(|item| !item.key.is_null() && CStr::from_ptr(item.key) == key)
            .filter(|item| !item.value.is_null())
            .map(|item| CStr::from_ptr(item.value).to_string_lossy().into_owned())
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
