use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    pub input: String,
    pub folder: String,
    pub tmp_dir: String,
    pub output_name: String,
    pub width: String,
    pub height: String,
    pub fps: String,
    pub gpu: String,
    pub dll: String,
    pub bridge: String,
    pub multiplier: u32,
    pub interp_height: String,
    pub preview_fps: String,
    pub upscale_to: String,
    pub tier: String,
    /// LSFG model: "3.1" (default) or "4.0".
    #[serde(default = "default_model")]
    pub model: String,
    /// LSFG 4.0 color settings. Defaults match lsfg-vk's 8-bit sRGB path.
    #[serde(default = "default_bit_depth")]
    pub bit_depth: String,
    #[serde(default = "default_color_space")]
    pub color_space: String,
    #[serde(default = "default_transfer_function")]
    pub transfer_function: String,
    pub flow: f32,
    pub interpolate: bool,
    pub upscale: bool,
    pub performance: bool,
    pub fp16: bool,
    pub audio: bool,
    pub vaapi: bool,
    pub shm: bool,
    pub sequential: bool,
    pub gpu_decode: bool,
    pub scene_detect: bool,
    pub big_pipes: bool,
    pub low_mem: bool,
    pub gpu_upscale: bool,
    pub preview: bool,
    pub gpu_override: bool,
    pub remember_input: bool,
    /// Print computer/video/run specs at the start of every run's log.
    #[serde(default)]
    pub advanced_log: bool,
}

fn default_model() -> String {
    "3.1".to_string()
}

fn default_bit_depth() -> String {
    "8".to_string()
}

fn default_color_space() -> String {
    "srgb".to_string()
}

fn default_transfer_function() -> String {
    "srgb".to_string()
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            input: String::new(),
            folder: String::new(),
            tmp_dir: String::new(),
            output_name: String::new(),
            width: String::new(),
            height: String::new(),
            fps: String::new(),
            gpu: String::new(),
            dll: String::new(),
            bridge: String::new(),
            multiplier: 2,
            interp_height: "0".to_string(),
            preview_fps: "15".to_string(),
            upscale_to: "0".to_string(),
            tier: "balanced".to_string(),
            model: default_model(),
            bit_depth: default_bit_depth(),
            color_space: default_color_space(),
            transfer_function: default_transfer_function(),
            flow: 0.5,
            interpolate: true,
            upscale: false,
            performance: true,
            fp16: false,
            audio: true,
            vaapi: false,
            shm: true,
            sequential: false,
            gpu_decode: false,
            scene_detect: false,
            big_pipes: false,
            low_mem: false,
            gpu_upscale: false,
            preview: false,
            gpu_override: false,
            remember_input: false,
            advanced_log: false,
        }
    }
}

pub fn settings_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(|h| PathBuf::from(h).join(".config"))
        })
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("lsfg-vfi-cpui").join("settings.json")
}

pub fn load() -> Option<Settings> {
    let text = std::fs::read_to_string(settings_path()).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn save(settings: &Settings) {
    let path = settings_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string_pretty(settings) {
        let _ = std::fs::write(path, text);
    }
}
