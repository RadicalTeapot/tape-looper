//! Which links to make for [`Connect`]: worked out from a snapshot of the graph, with no PipeWire
//! calls, so it is tested without PipeWire. [`filter`](super::filter) collects the snapshot from
//! PipeWire's registry and creates the links.

use crate::Connect;

/// A node in the graph, as the registry announced it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct GraphNode {
    pub(super) id: u32,
    /// `node.name`: what the `default` metadata names a default device by.
    pub(super) name: String,
    /// `node.description`, for people; empty if the node has none.
    pub(super) description: String,
}

/// A port in the graph, as the registry announced it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct GraphPort {
    pub(super) id: u32,
    /// The node it belongs to.
    pub(super) node: u32,
    /// Whether audio leaves the node through it (`port.direction` is `out`).
    pub(super) output: bool,
    /// `audio.channel`, such as `FL`, `FR` or `MONO`; empty if not given.
    pub(super) channel: String,
    /// `port.name`.
    pub(super) name: String,
    /// `port.monitor`: a sink's copy of what it plays. Never linked as a device's capture.
    pub(super) monitor: bool,
}

/// What the registry and the `default` metadata have said so far.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Graph {
    pub(super) nodes: Vec<GraphNode>,
    pub(super) ports: Vec<GraphPort>,
    /// `node.name` of the default source (`default.audio.source`), if there is one.
    pub(super) default_source: Option<String>,
    /// `node.name` of the default sink (`default.audio.sink`), if there is one.
    pub(super) default_sink: Option<String>,
}

impl Graph {
    /// Forgets a node or port that left the graph.
    pub(super) fn remove(&mut self, id: u32) {
        self.nodes.retain(|n| n.id != id);
        self.ports.retain(|p| p.id != id);
    }

    fn node_named(&self, name: &str) -> Option<&GraphNode> {
        self.nodes.iter().find(|n| n.name == name)
    }

    /// The node's ports in one direction, monitors left out, in the order the registry announced them.
    fn ports_of(&self, node: u32, output: bool) -> Vec<&GraphPort> {
        self.ports
            .iter()
            .filter(|p| p.node == node && p.output == output && !p.monitor)
            .collect()
    }
}

/// One link: from an output port to an input port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Link {
    pub(super) output_node: u32,
    pub(super) output_port: u32,
    pub(super) input_node: u32,
    pub(super) input_port: u32,
}

/// The links to make, and how to describe each side of the node once they are made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Plan {
    pub(super) links: Vec<Link>,
    /// [`StreamInfo::input_device`](crate::StreamInfo::input_device).
    pub(super) input_device: String,
    /// [`StreamInfo::output_device`](crate::StreamInfo::output_device).
    pub(super) output_device: String,
}

/// How each side of a node that links nothing is described.
pub(super) fn unlinked(node_name: &str) -> (String, String) {
    (
        format!("PipeWire node \"{node_name}\" (input ports)"),
        format!("PipeWire node \"{node_name}\" (output ports)"),
    )
}

/// Works out the links for `connect` from node `own` (called `node_name`, with these input and output
/// port names, in channel order) once `graph` holds everything the registry announced. A missing
/// default device, or a port the graph does not show, leaves that side unlinked and says so in its
/// description.
pub(super) fn plan(
    graph: &Graph,
    own: u32,
    node_name: &str,
    inputs: &[String],
    outputs: &[String],
    connect: Connect,
) -> Plan {
    let ours = |names: &[String], output: bool| -> Vec<&GraphPort> {
        // Ours in channel order, as named, not in the order the registry announced them.
        names
            .iter()
            .filter_map(|name| {
                graph
                    .ports
                    .iter()
                    .find(|p| p.node == own && p.output == output && &p.name == name)
            })
            .collect()
    };
    let (our_inputs, our_outputs) = (ours(inputs, false), ours(outputs, true));
    let (plain_input, plain_output) = unlinked(node_name);
    let not_linked = |side: &str, why: &str| {
        format!("PipeWire node \"{node_name}\" ({side} ports; not linked: {why})")
    };
    // PipeWire lists the node's own ports before the node starts running, so this is a bug if it
    // happens; say so rather than link half the ports.
    const OWN_PORTS_MISSING: &str = "PipeWire did not list the node's own ports";
    let own_ports_listed = our_inputs.len() == inputs.len() && our_outputs.len() == outputs.len();
    let mut links = Vec::new();
    let (input_device, output_device) = match connect {
        Connect::Nothing => (plain_input, plain_output),
        _ if !own_ports_listed => (
            not_linked("input", OWN_PORTS_MISSING),
            not_linked("output", OWN_PORTS_MISSING),
        ),
        Connect::OwnOutputs => {
            links.extend(pair(&our_outputs, &our_inputs));
            if links.is_empty() {
                (plain_input, plain_output)
            } else {
                (
                    format!("PipeWire node \"{node_name}\", inputs wired from its own outputs"),
                    format!("PipeWire node \"{node_name}\", outputs wired to its own inputs"),
                )
            }
        }
        Connect::DefaultDevices => {
            let mut side = |default: &Option<String>, device_is_source: bool| -> String {
                let (kind, own_side, ours) = if device_is_source {
                    ("source", "input", &our_inputs)
                } else {
                    ("sink", "output", &our_outputs)
                };
                let Some(device) = default.as_deref().and_then(|name| graph.node_named(name))
                else {
                    return not_linked(own_side, &format!("no default {kind}"));
                };
                let label = if device.description.is_empty() {
                    &device.name
                } else {
                    &device.description
                };
                let theirs = graph.ports_of(device.id, device_is_source);
                let made = if device_is_source {
                    pair(&theirs, ours)
                } else {
                    pair(ours, &theirs)
                };
                if made.is_empty() {
                    return not_linked(
                        own_side,
                        &format!("the default {kind} \"{label}\" has no ports to link"),
                    );
                }
                links.extend(made);
                if device_is_source {
                    format!("PipeWire node \"{node_name}\", inputs from \"{label}\"")
                } else {
                    format!("PipeWire node \"{node_name}\", outputs to \"{label}\"")
                }
            };
            let input = side(&graph.default_source, true);
            let output = side(&graph.default_sink, false);
            (input, output)
        }
    };
    Plan {
        links,
        input_device,
        output_device,
    }
}

/// Links output ports `from` to input ports `to`: each input port takes the output ports of its own
/// channel (left with left). Where no channel matches, a single output port feeds every input port (a
/// mono microphone into both inputs), every output port feeds a single input port (stereo into a mono
/// speaker), and otherwise ports pair up in order.
pub(super) fn pair(from: &[&GraphPort], to: &[&GraphPort]) -> Vec<Link> {
    let link = |out: &GraphPort, input: &GraphPort| Link {
        output_node: out.node,
        output_port: out.id,
        input_node: input.node,
        input_port: input.id,
    };
    let mut links = Vec::new();
    for (index, input) in to.iter().enumerate() {
        let same_channel: Vec<_> = from
            .iter()
            .filter(|out| is_position(&out.channel) && out.channel == input.channel)
            .collect();
        if !same_channel.is_empty() {
            links.extend(same_channel.into_iter().map(|out| link(out, input)));
        } else if from.len() == 1 {
            links.push(link(from[0], input));
        } else if to.len() == 1 {
            links.extend(from.iter().map(|out| link(out, input)));
        } else if let Some(out) = from.get(index) {
            links.push(link(out, input));
        }
    }
    links
}

/// Whether an `audio.channel` names a real speaker position that pairs ports by itself.
fn is_position(channel: &str) -> bool {
    !matches!(channel, "" | "UNK" | "MONO")
}

/// The `name` in a `default` metadata value such as `{ "name": "alsa_output.pci-0000_00_1f.3" }`.
/// The value is SPA JSON; this reads only the one string field it holds.
pub(super) fn json_name(value: &str) -> Option<String> {
    let after_key = &value[value.find("\"name\"")? + "\"name\"".len()..];
    let after_colon = after_key
        .trim_start()
        .strip_prefix([':', '='])?
        .trim_start();
    let body = after_colon.strip_prefix('"')?;
    let mut name = String::new();
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(name),
            '\\' => name.push(chars.next()?),
            c => name.push(c),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(id: u32, node: u32, output: bool, channel: &str, name: &str) -> GraphPort {
        GraphPort {
            id,
            node,
            output,
            channel: channel.to_owned(),
            name: name.to_owned(),
            monitor: false,
        }
    }

    fn node(id: u32, name: &str, description: &str) -> GraphNode {
        GraphNode {
            id,
            name: name.to_owned(),
            description: description.to_owned(),
        }
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    /// Our node (10) with stereo ports, a stereo sink (20, with monitors) and a mono mic (30).
    fn graph() -> Graph {
        let mut monitor_l = port(23, 20, true, "FL", "monitor_FL");
        monitor_l.monitor = true;
        Graph {
            nodes: vec![
                node(10, "Tape Looper", "Tape Looper"),
                node(20, "alsa_output.analog", "Built-in Audio"),
                node(30, "alsa_input.usb-mic", "USB Mic"),
            ],
            ports: vec![
                // Ours, announced out of order.
                port(12, 10, false, "FR", "in_R"),
                port(11, 10, false, "FL", "in_L"),
                port(13, 10, true, "FL", "out_L"),
                port(14, 10, true, "FR", "out_R"),
                port(21, 20, false, "FL", "playback_FL"),
                port(22, 20, false, "FR", "playback_FR"),
                monitor_l,
                port(31, 30, true, "MONO", "capture_MONO"),
            ],
            default_source: Some("alsa_input.usb-mic".to_owned()),
            default_sink: Some("alsa_output.analog".to_owned()),
        }
    }

    fn link(output_node: u32, output_port: u32, input_node: u32, input_port: u32) -> Link {
        Link {
            output_node,
            output_port,
            input_node,
            input_port,
        }
    }

    fn planned(graph: &Graph, connect: Connect) -> Plan {
        plan(
            graph,
            10,
            "Tape Looper",
            &names(&["in_L", "in_R"]),
            &names(&["out_L", "out_R"]),
            connect,
        )
    }

    #[test]
    fn default_devices_link_left_with_left_and_a_mono_mic_into_both_inputs() {
        let plan = planned(&graph(), Connect::DefaultDevices);
        assert_eq!(
            plan.links,
            vec![
                link(30, 31, 10, 11),
                link(30, 31, 10, 12),
                link(10, 13, 20, 21),
                link(10, 14, 20, 22),
            ]
        );
        assert_eq!(
            plan.input_device,
            "PipeWire node \"Tape Looper\", inputs from \"USB Mic\""
        );
        assert_eq!(
            plan.output_device,
            "PipeWire node \"Tape Looper\", outputs to \"Built-in Audio\""
        );
    }

    #[test]
    fn a_missing_default_leaves_that_side_unlinked_and_says_so() {
        let mut graph = graph();
        graph.default_source = None;
        graph.default_sink = Some("unplugged".to_owned());
        let plan = planned(&graph, Connect::DefaultDevices);
        assert!(plan.links.is_empty());
        assert!(
            plan.input_device.contains("no default source"),
            "{}",
            plan.input_device
        );
        assert!(
            plan.output_device.contains("no default sink"),
            "{}",
            plan.output_device
        );
    }

    #[test]
    fn own_outputs_wire_to_the_inputs_of_the_same_channel() {
        let plan = planned(&graph(), Connect::OwnOutputs);
        assert_eq!(plan.links, vec![link(10, 13, 10, 11), link(10, 14, 10, 12)]);
        assert!(
            plan.input_device.contains("wired from its own outputs"),
            "{}",
            plan.input_device
        );
    }

    #[test]
    fn nothing_links_nothing() {
        let plan = planned(&graph(), Connect::Nothing);
        assert!(plan.links.is_empty());
        assert_eq!(
            plan.input_device,
            "PipeWire node \"Tape Looper\" (input ports)"
        );
    }

    #[test]
    fn stereo_into_a_mono_speaker_and_unnamed_channels_in_order() {
        let ours = [
            port(1, 1, true, "FL", "out_L"),
            port(2, 1, true, "FR", "out_R"),
        ];
        let speaker = [port(9, 2, false, "MONO", "playback_MONO")];
        let from: Vec<_> = ours.iter().collect();
        assert_eq!(
            pair(&from, &speaker.iter().collect::<Vec<_>>()),
            vec![link(1, 1, 2, 9), link(1, 2, 2, 9)]
        );
        let aux = [
            port(7, 3, false, "AUX0", "in_1"),
            port(8, 3, false, "AUX1", "in_2"),
        ];
        assert_eq!(
            pair(&from, &aux.iter().collect::<Vec<_>>()),
            vec![link(1, 1, 3, 7), link(1, 2, 3, 8)]
        );
    }

    #[test]
    fn the_default_metadata_value_names_the_node() {
        assert_eq!(
            json_name(r#"{"name":"alsa_output.pci-0000_00_1f.3.analog-stereo"}"#).as_deref(),
            Some("alsa_output.pci-0000_00_1f.3.analog-stereo")
        );
        assert_eq!(
            json_name(r#"{ "name": "a \"b\"" }"#).as_deref(),
            Some("a \"b\"")
        );
        assert_eq!(json_name("{ name = x }"), None);
        assert_eq!(json_name(r#"{"name":"unterminated"#), None);
    }
}
