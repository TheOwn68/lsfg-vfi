//! lsfg-vfi GUI on CPUI (native Rust, CPU-rendered; no WebView).
//! Port of the Tauri GUI in ../../lsfg-vfi. Linux-first; Windows/macOS
//! encode variants are behind cfg branches in backend.rs.

mod backend;
mod settings;

use backend::{
    kill_pids, probe, run_benchmark, run_pipeline, Detected, Emitter, JobEvent, Pids,
    RunOptions, VideoInfo,
};
use cpui::{App, AppControl, Appearance, Bitmap, FileDialog, Options, Sizing, Ui, Waker};
use settings::Settings;
use std::path::Path;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

const MULTIPLIERS: [(u32, &str); 3] = [(2, "2×"), (3, "3×"), (4, "4×")];
const INTERP_HEIGHTS: [(u32, &str); 5] = [
    (0, "Full res"),
    (480, "480p"),
    (540, "540p"),
    (720, "720p"),
    (1080, "1080p"),
];
const MODELS: [(&str, &str); 2] = [
    ("3.1", "LSFG 3.1 (default)"),
    ("4.0", "LSFG 4.0 (better quality)"),
];
const UPSCALE_TOS: [(u32, &str); 4] = [
    (720, "720p"),
    (1080, "1080p"),
    (1440, "1440p"),
    (2160, "4K (2160p)"),
];
const PREVIEW_FPS: [(u32, &str); 6] = [
    (5, "5"), (10, "10"), (15, "15"), (20, "20"), (25, "25"), (30, "30"),
];
const TIERS: [(&str, &str); 3] = [
    ("speed", "Speed — fastest"),
    ("balanced", "Balanced — 540p+, flow 0.5"),
    ("quality", "Quality — full res"),
];

fn model_options() -> [(String, &'static str); 2] {
    [
        (MODELS[0].0.to_string(), MODELS[0].1),
        (MODELS[1].0.to_string(), MODELS[1].1),
    ]
}

fn tier_options() -> [(String, &'static str); 3] {
    [
        (TIERS[0].0.to_string(), TIERS[0].1),
        (TIERS[1].0.to_string(), TIERS[1].1),
        (TIERS[2].0.to_string(), TIERS[2].1),
    ]
}

#[derive(Clone)]
struct JobTx {
    tx: Sender<JobEvent>,
    waker: Waker,
}

struct LsfgApp {
    settings: Settings,
    saved_snapshot: Option<Settings>,
    detected: Detected,
    probed: Option<VideoInfo>,
    rx: Option<Receiver<JobEvent>>,
    pending_run: bool,
    pending_bench: bool,
    running: bool,
    pids: Pids,
    progress: f64,
    log: Vec<String>,
    preview: Option<Bitmap>,
    mon_rx: Option<Receiver<String>>,
    flow_text: String,
    log_seen: usize,
    resource_on: bool,
    resource_text: String,
    output_edited: bool,
}

impl LsfgApp {
    fn log(&mut self, line: impl Into<String>) {
        let line = line.into();
        if std::env::var_os("LSFG_CPUI_DEBUG").is_some() {
            eprintln!("{line}");
        }
        self.log.push(line);
        if self.log.len() > 500 {
            let drop = self.log.len() - 500;
            self.log.drain(..drop);
        }
    }

    fn parse_u32(s: &str) -> u32 {
        s.trim().parse().unwrap_or(0)
    }
    fn parse_f64(s: &str) -> f64 {
        s.trim().parse().unwrap_or(0.0)
    }

    fn effective_upscale_to(&self) -> u32 {
        let ut = Self::parse_u32(&self.settings.upscale_to);
        let source_h = self.probed.as_ref().map(|p| p.height).unwrap_or(0);
        if ut > source_h && UPSCALE_TOS.iter().any(|(v, _)| *v == ut) {
            return ut;
        }
        UPSCALE_TOS
            .iter()
            .map(|(v, _)| *v)
            .find(|v| *v > source_h)
            .unwrap_or(2160)
    }

    fn output_path(&self) -> String {
        if !self.settings.output_name.trim().is_empty() {
            let name = self.settings.output_name.trim();
            if Path::new(name).extension().is_some() && name.contains('/') {
                return name.to_string();
            }
            let folder = if self.settings.folder.trim().is_empty() {
                backend::home().join("Downloads")
            } else {
                Path::new(&self.settings.folder).to_path_buf()
            };
            return folder
                .join(name)
                .to_string_lossy()
                .into_owned();
        }
        let folder = if self.settings.folder.trim().is_empty() {
            backend::home().join("Downloads")
        } else {
            Path::new(&self.settings.folder).to_path_buf()
        };
        let stem = Path::new(&self.settings.input)
            .file_stem()
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_else(|| "video".to_string());
        folder
            .join(format!("{stem}_lsfg.mp4"))
            .to_string_lossy()
            .into_owned()
    }

    fn start_run(&mut self, waker: Waker) {
        if self.rx.is_some() {
            return;
        }
        self.log.clear();
        self.log_seen = 0;
        self.log("[run] starting");
        let opts = self.run_options();
        let (tx, rx) = channel::<JobEvent>();
        let emitter = Emitter::new(tx, waker);
        self.rx = Some(rx);
        self.running = true;
        self.progress = 0.0;
        let pids = Arc::clone(&self.pids);
        thread::spawn(move || run_pipeline(opts, emitter, pids));
    }

    fn start_bench(&mut self, waker: Waker) {
        if self.rx.is_some() {
            return;
        }
        self.log.clear();
        self.log_seen = 0;
        self.log("[bench] sweep started (20 trials, about 30-60s)");
        let opts = self.run_options();
        let tier = self.settings.tier.clone();
        let (tx, rx) = channel::<JobEvent>();
        let emitter = Emitter::new(tx, waker);
        self.rx = Some(rx);
        self.running = true;
        self.progress = 0.0;
        thread::spawn(move || run_benchmark(opts, tier, emitter));
    }

    fn run_options(&self) -> RunOptions {
        let (pw, ph, pfps, pdur) = match &self.probed {
            Some(p) => (p.width, p.height, p.fps, p.duration),
            None => (0, 0, 0.0, 0.0),
        };
        let width = {
            let v = Self::parse_u32(&self.settings.width);
            if v > 0 { v } else { pw }
        };
        let height = {
            let v = Self::parse_u32(&self.settings.height);
            if v > 0 { v } else { ph }
        };
        let fps = {
            let v = Self::parse_f64(&self.settings.fps);
            if v > 0.0 { v } else { pfps }
        };
        RunOptions {
            input: self.settings.input.clone(),
            output: self.output_path(),
            dll: self.settings.dll.clone(),
            bridge: self.settings.bridge.clone(),
            ffmpeg: self
                .detected
                .ffmpeg
                .clone()
                .unwrap_or_else(|| "ffmpeg".into()),
            ffprobe: self
                .detected
                .ffprobe
                .clone()
                .unwrap_or_else(|| "ffprobe".into()),
            gpu: if self.settings.gpu_override {
                self.settings.gpu.clone()
            } else {
                String::new()
            },
            tmp_dir: self.settings.tmp_dir.clone(),
            width,
            height,
            fps,
            duration: pdur,
            multiplier: self.settings.multiplier,
            interp_height: Self::parse_u32(&self.settings.interp_height),
            upscale_to: if self.settings.upscale {
                self.effective_upscale_to()
            } else {
                0
            },
            // LSFG 4.0 is not implemented by the Windows fork backend yet.
            model: if !cfg!(windows) && self.settings.model == "4.0" {
                "4.0".to_string()
            } else {
                "3.1".to_string()
            },
            flow: self.settings.flow,
            interpolate: self.settings.interpolate,
            upscale: self.settings.upscale,
            performance: self.settings.performance,
            fp16: self.settings.fp16,
            audio: self.settings.audio,
            vaapi: self.settings.vaapi && cfg!(target_os = "linux"),
            shm: self.settings.shm && !cfg!(target_os = "macos"),
            sequential: self.settings.sequential && !cfg!(target_os = "macos"),
            gpu_decode: self.settings.gpu_decode && !cfg!(target_os = "macos"),
            scene_detect: self.settings.scene_detect,
            big_pipes: self.settings.big_pipes && !cfg!(target_os = "macos"),
            low_mem: if cfg!(target_os = "macos") {
                false
            } else if cfg!(windows) {
                self.settings.low_mem
            } else {
                true
            },
            gpu_upscale: self.settings.gpu_upscale && cfg!(target_os = "linux"),
            preview: self.settings.preview,
            preview_fps: Self::parse_u32(&self.settings.preview_fps),
        }
    }

}

impl App for LsfgApp {
    fn update(&mut self, app: &mut AppControl<'_>) {
        if self.pending_run {
            self.pending_run = false;
            self.start_run(app.waker());
        }
        if self.pending_bench {
            self.pending_bench = false;
            self.start_bench(app.waker());
        }
        if let Some(rx) = self.rx.take() {
            let mut finished = false;
            for ev in rx.try_iter() {
                match ev {
                    JobEvent::Log(line) => self.log(line),
                    JobEvent::Progress(p) => self.progress = p,
                    JobEvent::Preview(bytes) => {
                        if let Ok(bmp) = Bitmap::from_jpeg(&bytes) {
                            self.preview = Some(bmp);
                        }
                    }
                    JobEvent::BenchDone(rows) => {
                        self.progress = 1.0;
                        for r in &rows {
                            self.log(format!(
                                "[bench] {}p flow={} lowMem={} -> {:.1} fps",
                                if r.height == 0 { "full".to_string() } else { r.height.to_string() },
                                r.flow,
                                if r.low_mem { "on" } else { "off" },
                                r.fps
                            ));
                        }
                        if let Some(best) = rows.first() {
                            self.settings.interp_height = if best.height == 0 {
                                "0".to_string()
                            } else {
                                best.height.to_string()
                            };
                            self.settings.flow = best.flow as f32;
                            if !cfg!(windows) && !cfg!(target_os = "macos") {
                                self.settings.low_mem = best.low_mem;
                            }
                            self.log(format!(
                                "[bench] best applied: {}p flow={} lowMem={} -> {:.1} fps",
                                if best.height == 0 { "full".to_string() } else { best.height.to_string() },
                                best.flow,
                                if best.low_mem { "on" } else { "off" },
                                best.fps
                            ));
                        }
                        finished = true;
                    }
                    JobEvent::Done(path) => {
                        self.progress = 1.0;
                        self.log(format!("[done] {path}"));
                        finished = true;
                    }
                    JobEvent::Failed(msg) => {
                        self.log(format!("[error] {msg}"));
                        finished = true;
                    }
                }
            }
            if !finished {
                self.rx = Some(rx);
            } else {
                self.running = false;
            }
        }
        if self.resource_on && self.mon_rx.is_none() {
            let (tx, rx) = channel::<String>();
            let waker = app.waker();
            thread::spawn(move || loop {
                let line = backend::resource_line();
                if tx.send(line).is_err() {
                    break;
                }
                waker.wake();
                thread::sleep(std::time::Duration::from_secs(1));
            });
            self.mon_rx = Some(rx);
        }
        if !self.resource_on {
            self.mon_rx = None;
        }
        if let Some(rx) = &self.mon_rx {
            for line in rx.try_iter() {
                self.resource_text = line;
            }
        }
        if app.windows().is_empty() {
            app.quit();
        }
    }

    fn ui(&mut self, ui: &mut Ui<'_>) {
        if let Some([path]) = ui.file_dialog_result("input") {
            self.settings.input = path.to_string_lossy().into_owned();
            self.output_edited = false;
            self.do_probe();
        }
        if let Some([path]) = ui.file_dialog_result("folder") {
            self.settings.folder = path.to_string_lossy().into_owned();
        }
        if let Some([path]) = ui.file_dialog_result("tmpdir") {
            self.settings.tmp_dir = path.to_string_lossy().into_owned();
        }

        let is_mac = cfg!(target_os = "macos");
        let encoder_badge = if is_mac {
            "VideoToolbox encode"
        } else if self.settings.vaapi {
            "VA-API encode"
        } else {
            "CPU encode (x264)"
        };

        ui.row().fill().gap(0).children(|ui| {
          ui.scroll().w(Sizing::Percent(0.45)).min_w(340).h_fill().p(24).gap(14).children(|ui| {
            ui.heading("lsfg-vfi");
            ui.text(encoder_badge).muted();

            ui.card().children(|ui| {
            ui.heading("Video");
            ui.row().w_fill().gap(8).children(|ui| {
                ui.text_input(&mut self.settings.input)
                    .placeholder("/path/to/video.mp4")
                    .w_fill();
                if ui.button("Browse").clicked() {
                    ui.show_file_dialog(
                        "input",
                        FileDialog::open_file()
                            .title("Select video")
                            .filter("Video", &["mp4", "mkv", "webm", "avi", "mov", "m4v"]),
                    );
                }
            });
            if let Some(p) = &self.probed {
                ui.text(format!(
                    "Source: {}x{} @ {:.3} fps",
                    p.width, p.height, p.fps
                ))
                .muted();
            }
            ui.flow().gap(12).children(|ui| {
                ui.checkbox(&mut self.settings.interpolate, "Interpolate frames (lsfg)");
                ui.checkbox(&mut self.settings.upscale, "Upscale output");
            });

            });

            ui.card().children(|ui| {
            ui.heading("Output");
            ui.row().w_fill().gap(8).children(|ui| {
                ui.text_input(&mut self.settings.folder)
                    .placeholder("Output folder")
                    .w_fill();
                if ui.button("Choose").clicked() {
                    ui.show_file_dialog(
                        "folder",
                        FileDialog::open_folder().title("Select output folder"),
                    );
                }
            });
            ui.row().w_fill().gap(8).children(|ui| {
                ui.text_input(&mut self.settings.tmp_dir)
                    .placeholder("Temp folder (default: home)")
                    .w_fill();
                if ui.button("Choose").clicked() {
                    ui.show_file_dialog(
                        "tmpdir",
                        FileDialog::open_folder().title("Select temporary folder"),
                    );
                }
            });
            ui.text_input(&mut self.settings.output_name)
                .placeholder("Output filename (auto)");
            ui.text(format!("Output: {}", self.output_path())).muted();
            });

            ui.card().children(|ui| {
            ui.heading("Frame generation");
            ui.flow().gap(12).children(|ui| {
                ui.text("Multiplier");
                ui.select(&mut self.settings.multiplier, &MULTIPLIERS);
                ui.text("Resolution");
                let mut ih = Self::parse_u32(&self.settings.interp_height);
                ui.select(&mut ih, &INTERP_HEIGHTS);
                self.settings.interp_height = ih.to_string();
            });
            ui.flow().gap(8).children(|ui| {
                ui.text("Model");
                let models = model_options();
                let disabled = ["4.0".to_string()];
                let sel = ui.select(&mut self.settings.model, &models);
                if cfg!(windows) {
                    sel.disabled_options(&disabled);
                }
            });
            if cfg!(windows) {
                ui.text("LSFG 4.0 is not available on Windows yet; the Windows backend still runs 3.1.")
                    .muted();
            } else if self.settings.model == "4.0" {
                ui.text("LSFG 4.0: better quality (camera motion, occlusion, UI edges) but the first frame costs ~60% more; it wins at 4x and above. Performance mode is not available in 4.0. HDR color options need lsfg-vk 2.1.0.")
                    .muted();
            }
            ui.flow().gap(8).children(|ui| {
                ui.text("Width");
                ui.text_input(&mut self.settings.width).placeholder("auto").w(90);
                ui.text("Height");
                ui.text_input(&mut self.settings.height).placeholder("auto").w(90);
                ui.text("FPS");
                ui.text_input(&mut self.settings.fps).placeholder("auto").w(80);
                if ui.button("Probe").clicked() {
                    self.do_probe();
                }
            });
            ui.row().gap(8).children(|ui| {
                ui.text("Flow");
                let slider = ui.slider(&mut self.settings.flow, 0.25..=1.0).w(240);
                if slider.changed() {
                    self.flow_text = format!("{:.2}", self.settings.flow);
                }
                let input = ui.text_input(&mut self.flow_text).placeholder("0.50").w(70);
                if input.submitted() {
                    if let Ok(v) = self.flow_text.trim().parse::<f32>() {
                        self.settings.flow = v.clamp(0.25, 1.0);
                    }
                    self.flow_text = format!("{:.2}", self.settings.flow);
                }
            });
            if self.settings.upscale {
                ui.row().gap(8).children(|ui| {
                    ui.text("Upscale to");
                    let mut ut = self.effective_upscale_to();
                    let disabled: Vec<u32> = match &self.probed {
                        Some(p) => UPSCALE_TOS
                            .iter()
                            .map(|(v, _)| *v)
                            .filter(|v| *v <= p.height)
                            .collect(),
                        None => Vec::new(),
                    };
                    ui.select(&mut ut, &UPSCALE_TOS)
                        .disabled_options(&disabled);
                    self.settings.upscale_to = ut.to_string();
                });
            }

            });

            ui.card().children(|ui| {
            ui.heading("Options");
            ui.flow().gap(12).children(|ui| {
                ui.checkbox(&mut self.settings.performance, "Performance mode")
                    .disabled(self.settings.model == "4.0");
                ui.checkbox(&mut self.settings.audio, "Copy audio");
                ui.checkbox(&mut self.settings.scene_detect, "Scene detection");
            });
            ui.flow().gap(12).children(|ui| {
                if cfg!(target_os = "linux") {
                    ui.checkbox(&mut self.settings.vaapi, "GPU encode (VA-API)");
                    ui.checkbox(&mut self.settings.gpu_upscale, "GPU upscale (VA-API)");
                }
                if !is_mac {
                    ui.checkbox(&mut self.settings.shm, "Shared memory (input)");
                    ui.checkbox(&mut self.settings.sequential, "Sequential stages");
                }
                ui.checkbox(&mut self.settings.preview, "Live preview (CPU)");
            });
            if self.settings.preview {
                ui.row().gap(8).children(|ui| {
                    ui.text("Preview fps");
                    let mut pf = Self::parse_u32(&self.settings.preview_fps);
                    if pf == 0 {
                        pf = 15;
                    }
                    ui.select(&mut pf, &PREVIEW_FPS);
                    self.settings.preview_fps = pf.to_string();
                });
            }
            ui.flow().gap(12).children(|ui| {
                ui.checkbox(&mut self.settings.remember_input, "Remember last video");
                if !cfg!(windows) {
                    ui.checkbox(&mut self.resource_on, "App resource usage");
                }
            });
            if self.resource_on && !self.resource_text.is_empty() {
                ui.text(self.resource_text.clone()).muted();
            }

            });

            ui.card().children(|ui| {
            ui.heading("Benchmark");
            ui.flow().gap(8).children(|ui| {
                ui.select(&mut self.settings.tier, &tier_options());
                if ui.button("Find best settings").clicked() {
                    let waker = ui.waker();
                    self.start_bench(waker);
                }
            });
            ui.text("Tests a 3-second sample across 20 settings — about 30–60s. The winner is applied automatically.")
                .muted();

            });

            if !cfg!(windows) {
            ui.card().children(|ui| {
            ui.heading("Advanced");
            ui.flow().gap(12).children(|ui| {
                ui.checkbox(&mut self.settings.fp16, "FP16 (unstable on iGPU)");
                if !is_mac {
                    ui.checkbox(&mut self.settings.gpu_decode, "GPU decode + scale");
                    ui.checkbox(&mut self.settings.big_pipes, "Large pipe buffers");
                }
                ui.checkbox(&mut self.settings.gpu_override, "Custom GPU");
            });
            if self.settings.gpu_override {
                ui.text_input(&mut self.settings.gpu)
                    .placeholder("Vulkan GPU (name or PCI id)");
            }
            });
            }

            ui.card().children(|ui| {
            ui.heading("Engine");
            for line in self.check_lines() {
                ui.text(line).muted();
            }
            ui.text_input(&mut self.settings.dll)
                .placeholder("lsfg-vk.dll / Lossless.dll path");
            ui.text_input(&mut self.settings.bridge)
                .placeholder("bridge binary path");
            if let Some(src) = &self.detected.lsfg_src {
                ui.text(format!("lsfg-vk source: {src}")).muted().truncate();
            }
            if ui.button("Re-detect").clicked() {
                self.detected = backend::detect();
                if self.settings.dll.is_empty() {
                    self.settings.dll = self.detected.dll.clone().unwrap_or_default();
                }
                if self.settings.bridge.is_empty() {
                    self.settings.bridge = self.detected.bridge.clone().unwrap_or_default();
                }
                self.log("[detect] refreshed");
            }
            });

          });

          ui.column().w_fill().h_fill().p(16).gap(10).children(|ui| {
            ui.progress(self.progress);
            ui.row().gap(8).children(|ui| {
                if ui.button("Generate").primary().clicked() {
                    let waker = ui.waker();
                    self.start_run(waker);
                }
                if ui.button("Stop").clicked() && self.running {
                    self.log("[run] stopping...");
                    kill_pids(&self.pids);
                }
            });
            if self.settings.preview {
                if let Some(bmp) = &self.preview {
                    ui.image(bmp).size(420, 236);
                }
            }
            ui.text("Log").muted();
            let lines = self.log.clone();
            let jump = lines.len() != self.log_seen;
            self.log_seen = lines.len();
            let (_, log_area) = ui.scroll().fill().p(8).gap(2).bordered().rounded_md().bg_surface().children_with_response(|ui| {
                for line in &lines {
                    ui.text(line.clone());
                }
            });
            if jump {
                ui.scroll_to_end(&log_area);
            }
          });
        });

        if self.saved_snapshot.as_ref() != Some(&self.settings) {
            let mut to_save = self.settings.clone();
            if !self.settings.remember_input {
                to_save.input = String::new();
            }
            settings::save(&to_save);
            self.saved_snapshot = Some(self.settings.clone());
        }
    }
}

impl LsfgApp {
    fn do_probe(&mut self) {
        if self.settings.input.trim().is_empty() {
            return;
        }
        match probe(&self.settings.input, self.detected.ffprobe.clone()) {
            Ok(info) => {
                self.settings.width = info.width.to_string();
                self.settings.height = info.height.to_string();
                self.settings.fps = format!("{}", info.fps);
                self.log(format!(
                    "[probe] {}x{} @ {:.3} fps, {:.1}s",
                    info.width, info.height, info.fps, info.duration
                ));
                let ut = Self::parse_u32(&self.settings.upscale_to);
                if ut <= info.height {
                    let first_higher = UPSCALE_TOS
                        .iter()
                        .map(|(v, _)| *v)
                        .find(|v| *v > info.height)
                        .unwrap_or(2160);
                    self.settings.upscale_to = first_higher.to_string();
                    self.log(format!(
                        "[probe] upscale set to {first_higher}p (must exceed source height)"
                    ));
                }
                self.probed = Some(info);
            }
            Err(e) => self.log(format!("[probe] failed: {e}")),
        }
    }

    fn check_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        let dll = &self.settings.dll;
        lines.push(format!(
            "DLL {}",
            if backend::exists(dll) { "found" } else { "missing" }
        ));
        lines.push(format!(
            "bridge {}",
            if backend::exists(&self.settings.bridge) {
                "built"
            } else {
                "not built"
            }
        ));
        lines.push(format!(
            "ffmpeg {}",
            if self.detected.ffmpeg.is_some() { "found" } else { "missing" }
        ));
        lines.push(format!(
            "ffprobe {}",
            if self.detected.ffprobe.is_some() { "found" } else { "missing" }
        ));
        lines.push(format!(
            "Vulkan 1.4 host-image-copy {}",
            if self.detected.vulkan14 { "available" } else { "unavailable (staging copy)" }
        ));
        if !cfg!(target_os = "macos") && !cfg!(windows) {
            lines.push(format!(
                "VA-API {}",
                if self.detected.vaapi {
                    "available"
                } else {
                    "unavailable (CPU encode)"
                }
            ));
        }
        lines
    }
}

fn main() -> Result<(), cpui::Error> {
    let detected = backend::detect();
    let mut app_settings = settings::load().unwrap_or_default();
    // 3.1 is the default model; anything unrecognized falls back to it.
    if app_settings.model != "4.0" {
        app_settings.model = "3.1".to_string();
    }
    if app_settings.dll.is_empty() {
        app_settings.dll = detected.dll.clone().unwrap_or_default();
    }
    if app_settings.bridge.is_empty() {
        app_settings.bridge = detected.bridge.clone().unwrap_or_default();
    }
    if !cfg!(windows) && !cfg!(target_os = "macos") {
        app_settings.vaapi = detected.vaapi;
        app_settings.low_mem = detected.low_mem;
    }
    let flow_text_init = format!("{:.2}", app_settings.flow);
    let mut app = LsfgApp {
        settings: app_settings,
        saved_snapshot: None,
        detected,
        probed: None,
        rx: None,
        pending_run: false,
        pending_bench: false,
        running: false,
        pids: Arc::new(Mutex::new(Vec::new())),
        progress: 0.0,
        log: Vec::new(),
        preview: None,
        mon_rx: None,
        flow_text: flow_text_init,
        log_seen: 0,
        resource_on: !cfg!(windows) && !cfg!(target_os = "macos"),
        resource_text: String::new(),
        output_edited: false,
    };
    app.log("[bridge] lsfg-vfi (CPUI) started");
    if std::env::var_os("LSFG_CPUI_AUTORUN").is_some() {
        app.pending_run = true;
    }
    cpui::run(
        Options::new("lsfg-vfi").size(1100, 760).appearance(Appearance::Dark),
        app,
    )
}
