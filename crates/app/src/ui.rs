//! The POC 1 window: plain egui buttons for the transport, a text readout of the track and the stream,
//! and the device pickers and latency trim. The real Mixer, Track and Settings screens come with the
//! MVP.

use std::path::PathBuf;
use std::time::Duration;

use backend::{AudioBackend, DeviceInfo, Direction, StreamState};
use eframe::egui;
use engine::{Command, ParamId, TrackStatus};

use crate::audio::Audio;
use crate::config::Config;
use crate::readout;

/// How often the window redraws while nothing else asks it to, so the readout keeps moving.
const REFRESH: Duration = Duration::from_millis(30);
/// How much a displayed peak falls per redraw, so meters are readable rather than flickering.
const PEAK_FALL: f32 = 0.85;

/// The app's window state. Owns the running audio; closing the window stops it.
pub struct LooperWindow {
    backend: Box<dyn AudioBackend>,
    config: Config,
    config_path: Option<PathBuf>,
    audio: Option<Audio>,
    devices: Vec<DeviceInfo>,
    chosen_input: Option<String>,
    chosen_output: Option<String>,
    overdub: bool,
    feedback: f32,
    peaks: [f32; 2],
    status: Option<TrackStatus>,
    trim_unsaved: bool,
    messages: Vec<String>,
}

impl LooperWindow {
    /// Lists the devices and starts audio with `config`. `messages` are shown at the top of the window
    /// (for example, a config file that could not be read).
    pub fn new(
        backend: Box<dyn AudioBackend>,
        config: Config,
        config_path: Option<PathBuf>,
        messages: Vec<String>,
    ) -> Self {
        let mut window = Self {
            backend,
            chosen_input: config.input_device.clone(),
            chosen_output: config.output_device.clone(),
            config,
            config_path,
            audio: None,
            devices: Vec::new(),
            overdub: ParamId::Overdub.spec().default >= 0.5,
            feedback: ParamId::Feedback.spec().default,
            peaks: [0.0; 2],
            status: None,
            trim_unsaved: false,
            messages,
        };
        window.refresh_devices();
        window.restart_audio();
        window
    }

    fn refresh_devices(&mut self) {
        match self.backend.devices() {
            Ok(devices) => self.devices = devices,
            Err(e) => self.messages.push(format!("Could not list devices: {e}")),
        }
    }

    /// Stops audio (dropping the track) and starts it again on the configured devices.
    fn restart_audio(&mut self) {
        // The old stream must release the devices before the new one opens them.
        self.audio = None;
        self.status = None;
        match Audio::start(self.backend.as_ref(), &self.config, None) {
            Ok(mut audio) => {
                self.messages.extend(audio.notes().iter().cloned());
                audio.send(Command::SetParam(
                    ParamId::Overdub,
                    if self.overdub { 1.0 } else { 0.0 },
                ));
                audio.send(Command::SetParam(ParamId::Feedback, self.feedback));
                self.audio = Some(audio);
            }
            Err(e) => self.messages.push(format!("Audio did not start: {e}")),
        }
    }

    fn save_config(&mut self) {
        match &self.config_path {
            Some(path) => {
                if let Err(e) = self.config.save(path) {
                    self.messages
                        .push(format!("Could not save the config: {e}"));
                }
            }
            None => self.messages.push(
                "No config file location on this machine; settings are not saved.".to_owned(),
            ),
        }
    }

    fn send(&mut self, command: Command) {
        if let Some(audio) = &mut self.audio {
            audio.send(command);
        }
    }

    fn transport(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let enabled = self.audio.is_some();
            for (label, command) in [
                ("Record", Command::Record),
                ("Play", Command::Play),
                ("Stop", Command::Stop),
                ("Clear", Command::Clear),
            ] {
                if ui.add_enabled(enabled, egui::Button::new(label)).clicked() {
                    self.send(command);
                }
            }
        });
        ui.horizontal(|ui| {
            if ui
                .checkbox(&mut self.overdub, "Overdub (off: replace)")
                .changed()
            {
                let value = if self.overdub { 1.0 } else { 0.0 };
                self.send(Command::SetParam(ParamId::Overdub, value));
            }
            ui.label("Feedback");
            let slider = egui::Slider::new(&mut self.feedback, 0.0..=1.0)
                .custom_formatter(|v, _| format!("{:.0}%", v * 100.0));
            if ui.add(slider).changed() {
                self.send(Command::SetParam(ParamId::Feedback, self.feedback));
            }
        });
    }

    fn readout(&self, ui: &mut egui::Ui) {
        let Some(audio) = &self.audio else {
            ui.label("Audio is not running.");
            return;
        };
        let info = audio.info();
        let rate = info.sample_rate;
        let mut lines = Vec::new();
        if let Some(status) = &self.status {
            lines.push(format!(
                "Track     {}",
                readout::state(status.state, self.overdub)
            ));
            lines.push(format!("Position  {}", readout::position(status, rate)));
        }
        lines.push(format!(
            "Levels    in {}   out {}",
            readout::dbfs(self.peaks[0]),
            readout::dbfs(self.peaks[1])
        ));
        lines.push(format!(
            "Stream    {rate} Hz, {}-frame blocks ({})",
            info.max_block_frames,
            readout::millis(info.max_block_frames as f64, rate)
        ));
        lines.push(format!("Input     {}", info.input_device));
        lines.push(format!("Output    {}", info.output_device));
        lines.push(format!(
            "Latency   {}",
            readout::latency(
                audio.latency(),
                audio.trim_ms(),
                audio.latency_offset_frames(),
                rate
            )
        ));
        let health = audio.health();
        lines.push(format!("Health    {}", readout::health(&health)));
        ui.monospace(lines.join("\n"));
        if let StreamState::DeviceLost(direction) = health.state {
            ui.colored_label(
                egui::Color32::from_rgb(0xFF, 0x50, 0x00),
                format!(
                    "The {} device was lost. Pick a device below and restart audio.",
                    if direction == Direction::Input {
                        "input"
                    } else {
                        "output"
                    }
                ),
            );
        }
    }

    fn settings(&mut self, ui: &mut egui::Ui) {
        // A backend with no devices to pick (PipeWire): its ports are patched in the graph instead.
        let pickers = !self.devices.is_empty();
        if !pickers {
            ui.label(
                "There are no devices to pick: audio runs as a PipeWire node with ports in_L, in_R, \
                 out_L and out_R. Patch them in qpwgraph, Helvum or Carla, or with pw-link.",
            );
            let connect = egui::Checkbox::new(
                &mut self.config.auto_connect,
                "Connect to the default input and output at start (restarts audio, clears the track)",
            );
            if ui.add(connect).changed() {
                self.save_config();
                self.restart_audio();
            }
        }
        egui::Grid::new("settings").num_columns(2).show(ui, |ui| {
            for direction in [Direction::Input, Direction::Output] {
                if !pickers {
                    break;
                }
                let (label, chosen) = match direction {
                    Direction::Input => ("Input device", &mut self.chosen_input),
                    Direction::Output => ("Output device", &mut self.chosen_output),
                };
                ui.label(label);
                device_picker(ui, label, &self.devices, direction, chosen);
                ui.end_row();
            }

            ui.label("Latency trim");
            let trim = egui::DragValue::new(&mut self.config.latency_trim_ms)
                .speed(0.1)
                .range(-500.0..=500.0)
                .fixed_decimals(1)
                .suffix(" ms");
            let response = ui.add(trim);
            if response.changed() {
                if let Some(audio) = &mut self.audio {
                    audio.set_trim_ms(self.config.latency_trim_ms);
                }
                self.trim_unsaved = true;
            }
            if self.trim_unsaved && !response.dragged() && !response.has_focus() {
                self.trim_unsaved = false;
                self.save_config();
            }
            ui.end_row();
        });

        ui.horizontal(|ui| {
            let changed = self.chosen_input != self.config.input_device
                || self.chosen_output != self.config.output_device;
            let apply = egui::Button::new("Use these devices (restarts audio, clears the track)");
            if pickers && ui.add_enabled(changed, apply).clicked() {
                self.config.input_device = self.chosen_input.clone();
                self.config.output_device = self.chosen_output.clone();
                self.save_config();
                self.restart_audio();
            }
            if ui.button("Restart audio").clicked() {
                self.refresh_devices();
                self.restart_audio();
            }
        });
        if let Some(path) = &self.config_path {
            ui.small(format!("Config file: {}", path.display()));
        }
    }
}

/// A drop-down of the devices for one direction, plus the system default.
fn device_picker(
    ui: &mut egui::Ui,
    id: &str,
    devices: &[DeviceInfo],
    direction: Direction,
    chosen: &mut Option<String>,
) {
    let name_of = |id: &Option<String>| match id {
        None => "System default".to_owned(),
        Some(id) => devices
            .iter()
            .find(|d| d.direction == direction && d.id.as_str() == id)
            .map_or_else(|| format!("Missing device ({id})"), |d| d.name.clone()),
    };
    egui::ComboBox::from_id_salt(id)
        .width(360.0)
        .selected_text(name_of(chosen))
        .show_ui(ui, |ui| {
            ui.selectable_value(chosen, None, "System default");
            for device in devices.iter().filter(|d| d.direction == direction) {
                let label = if device.is_default {
                    format!("{} (default)", device.name)
                } else {
                    device.name.clone()
                };
                ui.selectable_value(chosen, Some(device.id.as_str().to_owned()), label);
            }
        });
}

impl eframe::App for LooperWindow {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if let Some(audio) = &mut self.audio {
            let status = audio.status();
            audio.update_latency_offset(status.state);
            self.peaks[0] = status.input_peak.max(self.peaks[0] * PEAK_FALL);
            self.peaks[1] = status.output_peak.max(self.peaks[1] * PEAK_FALL);
            self.status = Some(status);
        }

        egui::CentralPanel::default_margins().show(ui, |ui| {
            ui.heading("Tape Looper");
            ui.small("POC 1: one track, record, loop and overdub at 1x");
            if !self.messages.is_empty() {
                ui.separator();
                for message in &self.messages {
                    ui.label(message);
                }
                if ui.small_button("Dismiss").clicked() {
                    self.messages.clear();
                }
            }
            ui.separator();
            self.transport(ui);
            ui.separator();
            self.readout(ui);
            ui.separator();
            self.settings(ui);
        });
        ui.ctx().request_repaint_after(REFRESH);
    }
}
