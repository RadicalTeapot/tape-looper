//! The config file: which audio devices to open, the output buffer depth and the manual latency trim.
//!
//! It lives at `%LOCALAPPDATA%\Tape Looper\config.json` on Windows and
//! `$XDG_CONFIG_HOME/tape-looper/config.json` (or `~/.config/tape-looper/config.json`) on Linux. Every
//! field is optional in the file, unknown fields are ignored, and a missing file means the defaults, so
//! a hand-edited or older file still loads. Example:
//!
//! ```json
//! {
//!   "input_device": null,
//!   "output_device": "{0.0.0.00000000}.{8d2a1f0c-...}",
//!   "sample_rate": null,
//!   "period_frames": null,
//!   "output_buffer_ms": null,
//!   "auto_connect": false,
//!   "latency_trim_ms": 1.5
//! }
//! ```

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use backend::{Connect, DeviceChoice, DeviceId, StreamConfig};
use serde::{Deserialize, Serialize};

/// What the app remembers between runs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// The input device's ID (as `tape-looper devices` prints it), or `None` for the system default.
    pub input_device: Option<String>,
    /// The output device's ID, or `None` for the system default.
    pub output_device: Option<String>,
    /// Sample rate in Hz, or `None` for the output device's own rate (on Linux, the PipeWire graph's
    /// rate).
    pub sample_rate: Option<u32>,
    /// Device period in frames, or `None` for the device default (on Linux, the PipeWire quantum the
    /// node asks for, 256 frames by default).
    pub period_frames: Option<u32>,
    /// How much audio the output device's buffer holds, in milliseconds, or `None` for the default:
    /// 20 ms, or `period_frames` if that is longer (Windows only). Callbacks still come once per
    /// device period; a deeper buffer rides out late callbacks (a dropout otherwise) and adds as much
    /// output latency. A value that is not a positive number counts as `None`.
    pub output_buffer_ms: Option<f32>,
    /// Linux only: link the PipeWire node's inputs to the default source and its outputs to the
    /// default sink when audio starts. Off, the ports are left for the user to patch.
    pub auto_connect: bool,
    /// Added to the latency the backend reports, in milliseconds, before it is used to place overdubs.
    /// Positive if overdubs land late, negative if they land early. `tape-looper loopback-test`
    /// measures it.
    pub latency_trim_ms: f32,
}

impl Config {
    /// Where the config file lives on this machine, or `None` if the environment does not say
    /// (no `LOCALAPPDATA` on Windows, no `XDG_CONFIG_HOME` or `HOME` on Linux).
    pub fn default_path() -> Option<PathBuf> {
        let var = |name| std::env::var_os(name).filter(|v| !v.is_empty());
        let dir = if cfg!(windows) {
            PathBuf::from(var("LOCALAPPDATA")?).join("Tape Looper")
        } else if let Some(config) = var("XDG_CONFIG_HOME") {
            PathBuf::from(config).join("tape-looper")
        } else {
            PathBuf::from(var("HOME")?)
                .join(".config")
                .join("tape-looper")
        };
        Some(dir.join("config.json"))
    }

    /// Reads the config file. A file that does not exist yet gives the defaults.
    pub fn load(path: &Path) -> Result<Config, ConfigError> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Config::default()),
            Err(e) => return Err(ConfigError::Io(path.to_owned(), e.to_string())),
        };
        serde_json::from_str(&text).map_err(|e| ConfigError::Parse(path.to_owned(), e.to_string()))
    }

    /// Writes the config file, creating its folder if needed. Writes to a temporary file first and
    /// renames it over the old one, so a crash never leaves half a file.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        let io_error = |e: io::Error| ConfigError::Io(path.to_owned(), e.to_string());
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(io_error)?;
        }
        let mut text = serde_json::to_string_pretty(self)
            .map_err(|e| ConfigError::Parse(path.to_owned(), e.to_string()))?;
        text.push('\n');
        let temporary = path.with_extension("json.tmp");
        fs::write(&temporary, text).map_err(io_error)?;
        fs::rename(&temporary, path).map_err(io_error)
    }

    /// The stream to ask the backend for: stereo in and out on the chosen devices (on Linux, linked to
    /// the default devices if `auto_connect` is on).
    pub fn stream_config(&self) -> StreamConfig {
        let choice = |id: &Option<String>| match id {
            Some(id) => DeviceChoice::Id(DeviceId::new(id.clone())),
            None => DeviceChoice::Default,
        };
        StreamConfig {
            input: choice(&self.input_device),
            output: choice(&self.output_device),
            sample_rate: self.sample_rate,
            period_frames: self.period_frames,
            output_buffer: self
                .output_buffer_ms
                .filter(|ms| *ms > 0.0)
                .and_then(|ms| Duration::try_from_secs_f64(f64::from(ms) / 1e3).ok()),
            connect: if self.auto_connect {
                Connect::DefaultDevices
            } else {
                Connect::Nothing
            },
            ..StreamConfig::default()
        }
    }
}

/// Why the config file could not be read or written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigError {
    /// The file exists but could not be read, or could not be written.
    Io(PathBuf, String),
    /// The file is not valid config JSON.
    Parse(PathBuf, String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(path, e) => write!(f, "{}: {e}", path.display()),
            Self::Parse(path, e) => write!(f, "{} is not a valid config file: {e}", path.display()),
        }
    }
}

impl std::error::Error for ConfigError {}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh, empty folder under the system temp folder.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join("tape-looper-tests")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_missing_file_gives_the_defaults() {
        let path = scratch("missing").join("config.json");
        assert_eq!(Config::load(&path), Ok(Config::default()));
    }

    #[test]
    fn save_creates_the_folder_and_load_reads_back_the_same_config() {
        let path = scratch("round-trip").join("nested").join("config.json");
        let config = Config {
            input_device: Some("in-id".to_owned()),
            output_device: Some("out-id".to_owned()),
            sample_rate: Some(44_100),
            period_frames: Some(256),
            output_buffer_ms: Some(30.0),
            auto_connect: true,
            latency_trim_ms: -2.5,
        };
        config.save(&path).unwrap();
        assert_eq!(Config::load(&path), Ok(config));
        assert!(!path.with_extension("json.tmp").exists());
    }

    #[test]
    fn missing_fields_take_defaults_and_unknown_fields_are_ignored() {
        let path = scratch("partial").join("config.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{ "latency_trim_ms": 3.0, "from_the_future": true }"#,
        )
        .unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(
            config,
            Config {
                latency_trim_ms: 3.0,
                ..Config::default()
            }
        );
    }

    #[test]
    fn a_broken_file_is_an_error_naming_the_file() {
        let path = scratch("broken").join("config.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{ not json").unwrap();
        let error = Config::load(&path).unwrap_err();
        assert!(matches!(error, ConfigError::Parse(..)));
        assert!(error.to_string().contains("config.json"));
    }

    #[test]
    fn the_stream_asks_for_the_chosen_devices_in_stereo() {
        let config = Config {
            input_device: Some("in-id".to_owned()),
            period_frames: Some(128),
            ..Config::default()
        };
        let stream = config.stream_config();
        assert_eq!(stream.input, DeviceChoice::Id(DeviceId::new("in-id")));
        assert_eq!(stream.output, DeviceChoice::Default);
        assert_eq!((stream.input_channels, stream.output_channels), (2, 2));
        assert_eq!(
            (stream.sample_rate, stream.period_frames),
            (None, Some(128))
        );
        assert_eq!(stream.output_buffer, None, "the backend's default");
        assert_eq!(stream.connect, Connect::Nothing, "patched by hand");
    }

    #[test]
    fn auto_connect_links_the_default_devices() {
        let config = Config {
            auto_connect: true,
            ..Config::default()
        };
        assert_eq!(config.stream_config().connect, Connect::DefaultDevices);
    }

    #[test]
    fn the_output_buffer_is_passed_on_in_milliseconds_and_nonsense_means_the_default() {
        let with = |ms| {
            Config {
                output_buffer_ms: Some(ms),
                ..Config::default()
            }
            .stream_config()
            .output_buffer
        };
        assert_eq!(with(30.0), Some(Duration::from_millis(30)));
        assert_eq!(with(0.0), None);
        assert_eq!(with(-5.0), None);
        assert_eq!(with(f32::NAN), None);
        assert_eq!(with(f32::INFINITY), None);
    }

    #[test]
    fn an_older_file_without_the_output_buffer_still_loads() {
        let config: Config =
            serde_json::from_str(r#"{ "period_frames": null, "latency_trim_ms": 12.4375 }"#)
                .unwrap();
        assert_eq!(config.output_buffer_ms, None);
        assert_eq!(config.latency_trim_ms, 12.4375);
    }

    #[test]
    #[cfg(windows)]
    fn on_windows_the_file_lives_in_local_app_data() {
        let path = Config::default_path().expect("LOCALAPPDATA is set");
        assert!(path.ends_with(Path::new("Tape Looper").join("config.json")));
        assert!(path.starts_with(std::env::var("LOCALAPPDATA").unwrap()));
    }
}
