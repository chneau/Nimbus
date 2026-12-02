use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use xcloud::device_info::Resolution;
use xcloud::stream::CodecPreference;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum PresentPref {
    #[default]
    LowLatency,
    VSync,
    Immediate,
}

impl PresentPref {
    pub const ALL: [PresentPref; 3] = [Self::LowLatency, Self::VSync, Self::Immediate];
    pub fn label(self) -> &'static str {
        match self {
            Self::LowLatency => "Low latency (mailbox)",
            Self::VSync => "V-Sync",
            Self::Immediate => "Immediate (lowest latency, may tear)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Upscaling {
    #[default]
    Off,
    Fsr,
}

pub const UI_SCALES: [f32; 4] = [0.9, 1.0, 1.1, 1.25];

fn default_ui_scale() -> f32 {
    1.0
}

impl Upscaling {
    pub const ALL: [Upscaling; 2] = [Self::Off, Self::Fsr];
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Fsr => "FSR (when stream < display)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Preset {
    LowLatency,
    #[default]
    Balanced,
    Smooth,
}

impl Preset {
    pub const ALL: [Preset; 3] = [Preset::LowLatency, Preset::Balanced, Preset::Smooth];
    pub fn label(self) -> &'static str {
        match self {
            Preset::LowLatency => "Low latency",
            Preset::Balanced => "Balanced",
            Preset::Smooth => "Smooth",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub resolution: Resolution,
    pub codec: CodecPreference,
    pub max_bitrate_mbps: u32,
    pub present: PresentPref,
    pub sharpness: f32,
    pub upscaling: Upscaling,
    #[serde(default = "default_ui_scale")]
    pub ui_scale: f32,
    pub reduce_motion: bool,
    pub show_stats: bool,
    pub fullscreen_on_stream: bool,
    pub start_fullscreen: bool,
    pub deadzone: f32,
    pub audio_buffer_ms: u32,
    pub playout_ms: u32,
    pub preset: Preset,
    pub present_fps: u32,
    pub zero_copy: bool,
    pub software_decode: bool,
    pub locale: String,
    pub xcloud_region: Option<String>,
    pub check_updates_on_start: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            resolution: Resolution::P1080Hq,
            codec: CodecPreference::Main,
            max_bitrate_mbps: 0,
            present: PresentPref::LowLatency,
            sharpness: 0.35,
            upscaling: Upscaling::Off,
            ui_scale: 1.0,
            reduce_motion: false,
            show_stats: false,
            fullscreen_on_stream: true,
            start_fullscreen: false,
            deadzone: 0.08,
            audio_buffer_ms: 40,
            playout_ms: 50,
            preset: Preset::Balanced,
            present_fps: 0,
            zero_copy: cfg!(target_os = "macos"),
            software_decode: false,
            locale: "en-US".into(),
            xcloud_region: None,
            check_updates_on_start: false,
        }
    }
}

impl Settings {
    pub fn apply_preset(&mut self, preset: Preset) {
        self.preset = preset;
        match preset {
            Preset::LowLatency => {
                self.playout_ms = 30;
                self.present = PresentPref::LowLatency;
                self.sharpness = 0.25;
            }
            Preset::Balanced => {
                self.playout_ms = 50;
                self.present = PresentPref::LowLatency;
                self.sharpness = 0.35;
            }
            Preset::Smooth => {
                self.playout_ms = 80;
                self.present = PresentPref::VSync;
                self.sharpness = 0.45;
            }
        }
    }

    pub fn load(path: &Path) -> Self {
        let Some(data) = std::fs::read(path).ok() else {
            return Self::default();
        };
        match serde_json::from_slice::<Self>(&data) {
            Ok(settings) => settings.normalized(),
            Err(error) => {
                tracing::warn!(
                    path = %path.display(),
                    %error,
                    "settings are invalid; keeping a backup and using defaults"
                );
                let backup = path.with_extension("json.invalid");
                if let Err(error) = std::fs::rename(path, &backup) {
                    tracing::warn!(
                        path = %backup.display(),
                        %error,
                        "could not back up invalid settings"
                    );
                }
                Self::default()
            }
        }
    }

    fn normalized(mut self) -> Self {
        self.playout_ms = self.playout_ms.min(150);
        self.max_bitrate_mbps = self.max_bitrate_mbps.min(200_000);
        self.audio_buffer_ms = self.audio_buffer_ms.clamp(10, 200);
        self.deadzone = self.deadzone.clamp(0.0, 0.5);
        self.sharpness = self.sharpness.clamp(0.0, 1.0);
        if !UI_SCALES.iter().any(|s| (s - self.ui_scale).abs() < 0.001) {
            self.ui_scale = 1.0;
        }
        if !matches!(self.present_fps, 0 | 24 | 30 | 40 | 60) {
            self.present_fps = 0;
        }
        if self.locale.is_empty() {
            self.locale = "en-US".into();
        }
        self
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let data = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        let tmp = path.with_extension("json.tmp");
        let result = (|| {
            std::fs::write(&tmp, data)?;
            std::fs::rename(&tmp, path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }
}

#[derive(Debug, Clone)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub cache_dir: PathBuf,
}

impl Paths {
    pub fn new() -> Self {
        if let Ok(dir) = std::env::var("NIMBUS_HOME") {
            let base = PathBuf::from(dir);
            return Self {
                config_dir: base.join("config"),
                cache_dir: base.join("cache"),
            };
        }
        let dirs = directories::ProjectDirs::from("dev", "nimbus", "Nimbus");
        match dirs {
            Some(d) => Self {
                config_dir: d.config_dir().to_owned(),
                cache_dir: d.cache_dir().to_owned(),
            },
            None => Self {
                config_dir: PathBuf::from(".nimbus/config"),
                cache_dir: PathBuf::from(".nimbus/cache"),
            },
        }
    }

    pub fn settings(&self) -> PathBuf {
        self.config_dir.join("settings.json")
    }

    pub fn account(&self) -> PathBuf {
        self.config_dir.join("account.json")
    }

    pub fn logs(&self) -> PathBuf {
        self.config_dir.join("logs")
    }

    pub fn diagnostics(&self) -> PathBuf {
        self.config_dir.join("diagnostics")
    }
}
