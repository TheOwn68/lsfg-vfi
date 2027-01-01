//! lsfg-vfi GUI on CPUI (native Rust, CPU-rendered; no WebView).
//! Port of the Tauri GUI in ../../lsfg-vfi. Linux-first; Windows/macOS
//! encode variants are behind cfg branches in backend.rs.

mod backend;
mod settings;

use backend::{
    kill_pids, open_in_default_player, probe, run_benchmark, run_pipeline, Detected, Emitter,
    JobEvent, Pids, RunOptions, VideoInfo,
};
use cpui::{App, AppControl, Appearance, Bitmap, Color, FileDialog, Options, Place, Sizing, Theme, Tone, Ui, Waker};
use settings::Settings;
use std::path::Path;
use std::sync::mpsc::{channel, Receiver};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// How long the pointer must rest on a setting before its help popup appears.
const TOOLTIP_DELAY: Duration = Duration::from_millis(800);

/// Show `text` on `response` only after the pointer has rested there for
/// [`TOOLTIP_DELAY`]. Unlike `.tooltip(..)`, the delay is explicit on every
/// showing; there is no warm-cache shortcut.
fn delayed_tooltip(ui: &mut Ui<'_>, response: &cpui::Response, text: impl std::fmt::Display) {
    ui.tooltip_with(response, text).delay(TOOLTIP_DELAY);
}



const MULTIPLIERS: [(u32, &str); 7] = [
    (2, "2×"),
    (3, "3×"),
    (4, "4×"),
    (5, "5×"),
    (6, "6×"),
    (7, "7×"),
    (8, "8×"),
];
const INTERP_HEIGHTS: [(u32, &str); 5] = [
    (0, "Full res"),
    (480, "480p"),
    (540, "540p"),
    (720, "720p"),
    (1080, "1080p"),
];
const THEMES: [(&str, &str); 2] = [
    ("dark", "Dark"),
    ("light", "Light"),
];
const LAYOUTS: [(&str, &str); 2] = [
    ("minimal", "Minimal"),
    ("advanced", "Advanced"),
];
const MODELS: [(&str, &str); 2] = [
    ("3.1", "LSFG 3.1 (default)"),
    ("4.0", "LSFG 4.0 (better quality)"),
];
const BIT_DEPTHS: [(&str, &str); 3] = [
    ("8", "8-bit RGBA8"),
    ("10", "10-bit A2B10G10R10"),
    ("16", "16-bit RGBA16 float"),
];
const COLOR_SPACES: [(&str, &str); 4] = [
    ("srgb", "sRGB"),
    ("hdr10", "HDR10 / BT.2020"),
    ("scrgb", "Extended sRGB (scRGB)"),
    ("dcip3", "DCI-P3"),
];
const TRANSFER_FUNCTIONS: [(&str, &str); 6] = [
    ("srgb", "sRGB"),
    ("linear", "Linear"),
    ("hdr10-pq", "HDR10 PQ"),
    ("hdr10-hlg", "HDR10 HLG"),
    ("scrgbnl", "scRGBnl"),
    ("dcip3", "DCI-P3 / gamma 2.6"),
];
const UPSCALE_TOS: [(u32, &str); 5] = [
    (720, "720p"),
    (1080, "1080p"),
    (1440, "1440p"),
    (2160, "4K (2160p)"),
    (4320, "8K (4320p)"),
];
const PREVIEW_FPS: [(u32, &str); 6] = [
    (5, "5"), (10, "10"), (15, "15"), (20, "20"), (25, "25"), (30, "30"),
];
const TIERS: [(&str, &str); 3] = [
    ("speed", "Speed — fastest"),
    ("auto", "Auto — best quality at full fps"),
    ("quality", "Quality — full res"),
];

fn model_options() -> [(String, &'static str); 2] {
    [
        (MODELS[0].0.to_string(), MODELS[0].1),
        (MODELS[1].0.to_string(), MODELS[1].1),
    ]
}

fn string_options<const N: usize>(items: [(&'static str, &'static str); N]) -> [(String, &'static str); N] {
    std::array::from_fn(|i| (items[i].0.to_string(), items[i].1))
}

fn tier_options() -> [(String, &'static str); 3] {
    [
        (TIERS[0].0.to_string(), TIERS[0].1),
        (TIERS[1].0.to_string(), TIERS[1].1),
        (TIERS[2].0.to_string(), TIERS[2].1),
    ]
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
    bench_stop: Arc<AtomicBool>,
    /// Pending queue paths (excluding the one currently processing).
    queue: Vec<String>,
    queue_current: Option<String>,
    last_output: Option<String>,
    run_failed: bool,
    scale_calibrated: bool,
    queue_text: String,
    queue_saved_output_name: Option<String>,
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

    /// Best known source height: live probe if available, else the
    /// saved Height field (covers settings remembered from a prior
    /// session, where no probe has run yet this launch).
    fn source_height(&self) -> u32 {
        self.probed
            .as_ref()
            .map(|p| p.height)
            .filter(|h| *h > 0)
            .unwrap_or_else(|| Self::parse_u32(&self.settings.height))
    }

    fn effective_upscale_to(&self) -> u32 {
        let ut = Self::parse_u32(&self.settings.upscale_to);
        let source_h = self.source_height();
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

    fn spawn_run(&mut self, waker: &Waker, clear_log: bool) {
        if self.rx.is_some() {
            return;
        }
        if clear_log {
            self.log.clear();
            self.log_seen = 0;
        }
        self.log("[run] starting");
        self.last_output = None;
        self.run_failed = false;
        self.bench_stop.store(false, Ordering::SeqCst);
        let opts = self.run_options();
        let (tx, rx) = channel::<JobEvent>();
        let emitter = Emitter::new(tx, waker.clone());
        self.rx = Some(rx);
        self.running = true;
        self.progress = 0.0;
        let pids = Arc::clone(&self.pids);
        thread::spawn(move || run_pipeline(opts, emitter, pids));
    }

    fn queue_add(&mut self, path: String) {
        let path = path.trim().to_string();
        if path.is_empty() {
            return;
        }
        if self.queue.contains(&path) || self.queue_current.as_deref() == Some(path.as_str()) {
            self.log(format!("[queue] already queued/processing: {path}"));
            return;
        }
        self.queue.push(path);
    }

    /// Pop the next pending item, make it the current input, and start
    /// it. Returns false when the queue is drained (restoring any saved
    /// custom output name). Probe failures skip to the following item.
    fn start_next_queue_item(&mut self, waker: &Waker, clear_log: bool) -> bool {
        while let Some(item) = self.queue.first().cloned() {
            self.queue.remove(0);
            match backend::probe(&item, None) {
                Ok(info) => {
                    let name = Path::new(&item)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| item.clone());
                    self.settings.input = item.clone();
                    self.queue_current = Some(item);
                    // Per-file auto output names during queue runs.
                    self.settings.output_name.clear();
                    self.settings.width = info.width.to_string();
                    self.settings.height = info.height.to_string();
                    self.settings.fps = info.fps.to_string();
                    self.probed = Some(info);
                    self.log(format!(
                        "[queue] processing {name} ({} remaining)",
                        self.queue.len()
                    ));
                    self.spawn_run(waker, clear_log);
                    return true;
                }
                Err(e) => {
                    self.log(format!("[queue] skipping {item}: probe failed: {e}"));
                }
            }
        }
        self.queue_current = None;
        if let Some(saved) = self.queue_saved_output_name.take() {
            self.settings.output_name = saved;
        }
        false
    }

    fn start_run(&mut self, waker: Waker) {
        if self.rx.is_some() {
            return;
        }
        if self.queue_current.is_none() && !self.queue.is_empty() {
            if self.queue_saved_output_name.is_none() {
                self.queue_saved_output_name = Some(std::mem::take(&mut self.settings.output_name));
            }
            if self.start_next_queue_item(&waker, true) {
                return;
            }
        }
        self.spawn_run(&waker, true);
    }

    fn start_bench(&mut self, waker: Waker) {
        if self.rx.is_some() {
            return;
        }
        self.log.clear();
        self.log_seen = 0;
        self.log("[bench] sweep started (warmup + trials + re-checks, about 1-2 min)");
        let opts = self.run_options();
        let tier = self.settings.tier.clone();
        let (tx, rx) = channel::<JobEvent>();
        let emitter = Emitter::new(tx, waker);
        self.rx = Some(rx);
        self.running = true;
        self.progress = 0.0;
        self.bench_stop.store(false, Ordering::SeqCst);
        let pids = Arc::clone(&self.pids);
        let stop = Arc::clone(&self.bench_stop);
        thread::spawn(move || run_benchmark(opts, tier, emitter, pids, stop));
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
        let output = {
            let p = self.output_path();
            // Auto format: GIF input exports as GIF, everything else MP4.
            let is_gif = Path::new(&self.settings.input)
                .extension()
                .map(|e| e.eq_ignore_ascii_case("gif"))
                .unwrap_or(false);
            if is_gif {
                Path::new(&p).with_extension("gif").to_string_lossy().into_owned()
            } else {
                p
            }
        };
        RunOptions {
            input: self.settings.input.clone(),
            output,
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
            bit_depth: match self.settings.bit_depth.as_str() {
                "10" => "10".to_string(),
                "16" => "16".to_string(),
                _ => "8".to_string(),
            },
            color_space: match self.settings.color_space.as_str() {
                "hdr10" => "hdr10".to_string(),
                "scrgb" => "scrgb".to_string(),
                "dcip3" => "dcip3".to_string(),
                _ => "srgb".to_string(),
            },
            transfer_function: match self.settings.transfer_function.as_str() {
                "linear" => "linear".to_string(),
                "hdr10-pq" => "hdr10-pq".to_string(),
                "hdr10-hlg" => "hdr10-hlg".to_string(),
                "scrgbnl" => "scrgbnl".to_string(),
                "dcip3" => "dcip3".to_string(),
                _ => "srgb".to_string(),
            },
            flow: self.settings.flow,
            interpolate: self.settings.interpolate,
            upscale: self.settings.upscale,
            performance: self.settings.performance,
            fp16: self.settings.fp16,
            audio: self.settings.audio,
            vaapi: self.settings.vaapi && cfg!(target_os = "linux"),
            shm: self.settings.shm && !cfg!(target_os = "macos"),
            // Sequential (full-SHM) mode is no longer exposed in the
            // UI; the backend path remains but is never selected.
            sequential: false,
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
            advanced_log: self.settings.advanced_log,
            watermark: self.settings.watermark,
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
                                "[bench] {}p flow={} lowMem={} perf={} gpuUp={} shm={} -> {:.1} fps (gen {:.1} ms, enc {:.1} fps)",
                                if r.height == 0 { "full".to_string() } else { r.height.to_string() },
                                r.flow,
                                if r.low_mem { "on" } else { "off" },
                                if r.performance { "on" } else { "off" },
                                if r.gpu_upscale { "on" } else { "off" },
                                if r.shm { "on" } else { "off" },
                                r.fps,
                                r.generate_ms,
                                r.encode_fps
                            ));
                        }
                        if let Some(best) = rows.first() {
                            // Upscale-only bench results only carry a
                            // gpu_upscale verdict; don't touch the
                            // interpolation settings in that mode.
                            if self.settings.interpolate {
                                self.settings.interp_height = if best.height == 0 {
                                    "0".to_string()
                                } else {
                                    best.height.to_string()
                                };
                                self.settings.flow = best.flow as f32;
                                if !cfg!(windows) && !cfg!(target_os = "macos") {
                                    self.settings.low_mem = best.low_mem;
                                }
                                if self.settings.model != "4.0" {
                                    self.settings.performance = best.performance;
                                }
                                if !cfg!(target_os = "macos") {
                                    self.settings.shm = best.shm;
                                }
                            }
                            if cfg!(target_os = "linux") {
                                self.settings.gpu_upscale = best.gpu_upscale;
                            }
                            self.log(format!(
                                "[bench] best applied: {}p flow={} lowMem={} perf={} gpuUp={} shm={} -> {:.1} fps",
                                if best.height == 0 { "full".to_string() } else { best.height.to_string() },
                                best.flow,
                                if best.low_mem { "on" } else { "off" },
                                if best.performance { "on" } else { "off" },
                                if best.gpu_upscale { "on" } else { "off" },
                                if best.shm { "on" } else { "off" },
                                best.fps
                            ));
                        }
                        finished = true;
                    }
                    JobEvent::Done(path) => {
                        self.progress = 1.0;
                        self.run_failed = false;
                        // Backend already logged "[done] <path> in Ns".
                        self.last_output = Some(path);
                        finished = true;
                    }
                    JobEvent::Failed(msg) => {
                        self.run_failed = true;
                        self.log(format!("[error] {msg}"));
                        finished = true;
                    }
                }
            }
            if !finished {
                self.rx = Some(rx);
            } else {
                self.running = false;
                // Queue auto-advance: after a queue item finishes (or
                // fails), start the next one unless the user pressed
                // Stop (bench_stop is also set by the Stop button).
                if self.queue_current.is_some() {
                    if self.bench_stop.load(Ordering::SeqCst) {
                        self.queue_current = None;
                        if let Some(saved) = self.queue_saved_output_name.take() {
                            self.settings.output_name = saved;
                        }
                        self.log(format!(
                            "[queue] stopped by user ({} remaining)",
                            self.queue.len()
                        ));
                        self.bench_stop.store(false, Ordering::SeqCst);
                    } else if !self.start_next_queue_item(&app.waker(), false) {
                        self.log("[queue] done".to_string());
                    }
                }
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
        // One-time scale calibration for the forced-X11 AppRun case:
        // XWayland-reported scale differs from the compositor's, which
        // makes the whole UI render larger/smaller than native
        // Wayland. Normalize effective scale to 1.0 (zoom = 1/scale),
        // matching the native Wayland appearance on any display.
        if !self.scale_calibrated {
            self.scale_calibrated = true;
            if std::env::var_os("LSFG_FORCE_X11").is_some() {
                let z = (1.0 / ui.scale_factor().max(0.25)).clamp(0.5, 2.0);
                ui.set_zoom(z);
                if std::env::var_os("LSFG_CPUI_DEBUG").is_some() {
                    eprintln!("[scale-dbg] calibrated zoom={z} (scale_factor={})", ui.scale_factor());
                }
            }
        }
        // Drag-and-drop: first dropped file becomes the input, any
        // additional files go to the queue.
        if !ui.dropped_files().is_empty() {
            self.log(format!("[run] received {} dropped file(s)", ui.dropped_files().len()));
            let dropped: Vec<String> = ui
                .dropped_files()
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            if let Some(first) = dropped.first().cloned() {
                self.settings.input = first;
                self.output_edited = false;
                self.do_probe();
            }
            for extra in dropped.iter().skip(1) {
                self.queue_add(extra.clone());
            }
        }
        if let Some([path]) = ui.file_dialog_result("input") {
            self.settings.input = path.to_string_lossy().into_owned();
            self.output_edited = false;
            self.do_probe();
        }
        if let Some([path]) = ui.file_dialog_result("queue-add") {
            self.queue_add(path.to_string_lossy().into_owned());
        }
        if let Some([path]) = ui.file_dialog_result("folder") {
            self.settings.folder = path.to_string_lossy().into_owned();
        }
        if let Some([path]) = ui.file_dialog_result("tmpdir") {
            self.settings.tmp_dir = path.to_string_lossy().into_owned();
        }
        if let Some([path]) = ui.file_dialog_result("export-log") {
            let text = self.log.join("\n");
            match std::fs::write(path, format!("{text}\n")) {
                Ok(()) => self.log(format!("[log] exported to {}", path.display())),
                Err(e) => self.log(format!("[log] export failed: {e}")),
            }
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
                let input_resp = ui.text_input(&mut self.settings.input)
                    .placeholder("/path/to/video.mp4")
                    .w_fill()
                    .response();
                delayed_tooltip(ui, &input_resp, "Input video file to interpolate.");
                if input_resp.submitted() {
                    self.do_probe();
                }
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
                let interpolate_resp = ui.checkbox(&mut self.settings.interpolate, "Interpolate frames (lsfg)").response();
                delayed_tooltip(ui, &interpolate_resp, "Generate intermediate frames with LSFG between each pair of source frames. Off leaves the frame rate unchanged.");
                let upscale_resp = ui.checkbox(&mut self.settings.upscale, "Upscale output").response();
                delayed_tooltip(ui, &upscale_resp, "Scale the encoded output up after interpolation.");
            });

            let queue_heading_resp = ui.heading("Queue").response();
            delayed_tooltip(ui, &queue_heading_resp, "Add videos to process one after another with the current settings. Press Generate to start; each finished video automatically starts the next.");
            if let Some(cur) = &self.queue_current {
                let name = Path::new(cur)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| cur.clone());
                ui.text(format!("Processing: {name}")).muted().truncate_middle();
            }
            let mut remove_idx: Option<usize> = None;
            for i in 0..self.queue.len() {
                let item = self.queue[i].clone();
                let name = Path::new(&item)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| item.clone());
                ui.row().gap(8).children(|ui| {
                    ui.text(format!("{}. {name}", i + 1)).truncate_middle();
                    if ui.button("Remove").clicked() {
                        remove_idx = Some(i);
                    }
                });
            }
            if let Some(idx) = remove_idx {
                self.queue.remove(idx);
            }
            if self.queue.is_empty() && self.queue_current.is_none() {
                ui.text("Queue empty — add a video below.").muted();
            }
            ui.row().w_fill().gap(8).children(|ui| {
                let queue_resp = ui.text_input(&mut self.queue_text)
                    .placeholder("/path/to/video.mp4")
                    .w_fill()
                    .response();
                delayed_tooltip(ui, &queue_resp, "Type or paste a video path, then press Add (or Browse).");
                if ui.button("Browse").clicked() {
                    ui.show_file_dialog(
                        "queue-add",
                        FileDialog::open_file()
                            .title("Add video to queue")
                            .filter("Video", &["mp4", "mkv", "webm", "avi", "mov", "m4v"]),
                    );
                }
                if ui.button("Add").clicked() {
                    let p = std::mem::take(&mut self.queue_text);
                    self.queue_add(p);
                }
            });
            if !self.queue.is_empty() {
                ui.flow().gap(8).children(|ui| {
                    if ui.button("Clear queue").clicked() {
                        self.queue.clear();
                    }
                });
            }

            });

            ui.card().children(|ui| {
            ui.heading("Appearance");
            ui.flow().gap(12).children(|ui| {
                ui.text("Layout");
                let layout_resp = ui.select(&mut self.settings.layout, &string_options(LAYOUTS)).response();
                delayed_tooltip(ui, &layout_resp, "Layout: Minimal hides the Benchmark, Advanced and Engine sections and the temp folder picker; Advanced shows everything. Your choice is saved when the app closes.");
                ui.text("Theme");
                let theme_resp = ui.select(&mut self.settings.theme, &string_options(THEMES)).response();
                delayed_tooltip(ui, &theme_resp, "Dark or Light UI theme, applied immediately.");
                if theme_resp.changed() {
                    let (light, dark) = app_themes();
                    ui.set_themes(light, dark);
                    ui.set_appearance(if self.settings.theme == "light" {
                        Appearance::Light
                    } else {
                        Appearance::Dark
                    });
                }
            });
            });

            ui.card().children(|ui| {
            ui.heading("Output");
            ui.row().w_fill().gap(8).children(|ui| {
                let folder_resp = ui.text_input(&mut self.settings.folder)
                    .placeholder("Output folder")
                    .w_fill()
                    .response();
                delayed_tooltip(ui, &folder_resp, "Folder where the finished video is written.");
                if ui.button("Choose").clicked() {
                    ui.show_file_dialog(
                        "folder",
                        FileDialog::open_folder().title("Select output folder"),
                    );
                }
            });
            if self.settings.layout != "minimal" {
            ui.row().w_fill().gap(8).children(|ui| {
                let tmp_resp = ui.text_input(&mut self.settings.tmp_dir)
                    .placeholder("Temp folder (default: home)")
                    .w_fill()
                    .response();
                delayed_tooltip(ui, &tmp_resp, "Folder for large temporary raw-frame files; mainly used when shared memory is too small.");
                if ui.button("Choose").clicked() {
                    ui.show_file_dialog(
                        "tmpdir",
                        FileDialog::open_folder().title("Select temporary folder"),
                    );
                }
            });
            }
            let output_name_resp = ui.text_input(&mut self.settings.output_name)
                .placeholder("Output filename (auto)")
                .response();
            delayed_tooltip(ui, &output_name_resp, "Output file name. Leave empty to use the input name with _lsfg.mp4 added, or type a full path to override the output folder.");
            ui.text(format!("Output: {}", self.output_path())).muted();
            });

            ui.card().children(|ui| {
            ui.heading("Frame generation");
            ui.flow().gap(12).children(|ui| {
                ui.text("Multiplier");
                let multiplier_resp = ui.select(&mut self.settings.multiplier, &MULTIPLIERS).response();
                delayed_tooltip(ui, &multiplier_resp, "How many output frames per input frame (2x doubles the frame rate).");
                ui.text("Resolution");
                let mut ih = Self::parse_u32(&self.settings.interp_height);
                let resolution_resp = ui.select(&mut ih, &INTERP_HEIGHTS).response();
                delayed_tooltip(ui, &resolution_resp, "Resolution frames are generated at; lower is faster, then upscaled on output.");
                self.settings.interp_height = ih.to_string();
            });
            ui.flow().gap(8).children(|ui| {
                ui.text("Model");
                let models = model_options();
                let disabled = ["4.0".to_string()];
                let model_resp = ui.select(&mut self.settings.model, &models).response();
                delayed_tooltip(ui, &model_resp, "LSFG generation model. 3.1 is the default; 4.0 improves quality but costs more on the first frame.");
                if cfg!(windows) {
                    // disabled_options was on the Select element; the model
                    // value itself is still forced to 3.1 on Windows in
                    // run_options(), so this stays a visual hint only.
                    let _ = &disabled;
                }
            });
            if cfg!(windows) {
                ui.text("LSFG 4.0 is not available on Windows yet; the Windows backend still runs 3.1.")
                    .muted();
            } else if self.settings.model == "4.0" {
                ui.text("LSFG 4.0: better quality (camera motion, occlusion, UI edges) but the first frame costs ~60% more; it wins at 4x and above. Performance mode is not available in 4.0.")
                    .muted();
                ui.flow().gap(8).children(|ui| {
                    ui.text("Bit depth");
                    let bit_depth_resp = ui.select(&mut self.settings.bit_depth, &string_options(BIT_DEPTHS)).response();
                    delayed_tooltip(ui, &bit_depth_resp, "Bit depth of the generator's input and output images. 8-bit is the fast default.");
                    ui.text("Color space");
                    let color_space_resp = ui.select(&mut self.settings.color_space, &string_options(COLOR_SPACES)).response();
                    delayed_tooltip(ui, &color_space_resp, "Color space the generator assumes. For HDR games this is usually scRGB, or HDR10 (Rec. 2020) when the game offers HDR10.");
                    ui.text("Transfer");
                    let transfer_resp = ui.select(&mut self.settings.transfer_function, &string_options(TRANSFER_FUNCTIONS)).response();
                    delayed_tooltip(ui, &transfer_resp, "Transfer function paired with the color space. For HDR10 use PQ; for scRGB use Linear or scRGBnl.");
                });
            }
            ui.flow().gap(8).children(|ui| {
                ui.text("Flow");
                let slider = ui.slider(&mut self.settings.flow, 0.25..=1.0).w_fill().response();
                delayed_tooltip(ui, &slider, "Flow scale: how much motion the generator expects. Lower is faster; 0.5 is the default.");
                if slider.changed() {
                    self.flow_text = format!("{:.2}", self.settings.flow);
                }
                let input = ui.text_input(&mut self.flow_text).placeholder("0.50").w(70).response();
                delayed_tooltip(ui, &input, "Flow scale value (0.25–1.0). Type a number and press Enter.");
                if input.submitted() {
                    if let Ok(v) = self.flow_text.trim().parse::<f32>() {
                        self.settings.flow = v.clamp(0.25, 1.0);
                    }
                    self.flow_text = format!("{:.2}", self.settings.flow);
                }
                ui.text("0.25 - 1.00").muted();
            });
            if self.settings.upscale {
                ui.row().gap(8).children(|ui| {
                    ui.text("Upscale to");
                    let mut ut = self.effective_upscale_to();
                    // Only heights strictly above the source are
                    // selectable; at/under source height isn't offered.
                    let source_h = self.source_height();
                    let allowed: Vec<(u32, &str)> = if source_h > 0 {
                        UPSCALE_TOS
                            .iter()
                            .copied()
                            .filter(|(v, _)| *v > source_h)
                            .collect()
                    } else {
                        UPSCALE_TOS.to_vec()
                    };
                    if allowed.is_empty() {
                        ui.text("Source is already at the highest option").muted();
                    } else {
                        let upscale_resp = ui.select(&mut ut, &allowed).response();
                        delayed_tooltip(ui, &upscale_resp, "Height the finished video is scaled up to; only heights above the source can be chosen.");
                        self.settings.upscale_to = ut.to_string();
                    }
                });
            }

            });

            ui.card().children(|ui| {
            ui.heading("Options");
            ui.flow().gap(12).children(|ui| {
                let performance_resp = ui.checkbox(&mut self.settings.performance, "Performance mode")
                    .disabled(self.settings.model == "4.0").response();
                delayed_tooltip(ui, &performance_resp, "Performance shader variants: faster generation at slightly lower quality. Not available in LSFG 4.0.");
                if cfg!(target_os = "linux") {
                    let vaapi_resp = ui.checkbox(&mut self.settings.vaapi, "GPU encode").response();
                    delayed_tooltip(ui, &vaapi_resp, "Encode on the GPU using VA-API (Linux only); usually faster than software x264.");
                    let gpu_upscale_resp = ui.checkbox(&mut self.settings.gpu_upscale, "GPU upscale").response();
                    delayed_tooltip(ui, &gpu_upscale_resp, "Perform output upscaling on the GPU using VA-API (Linux only, needs GPU encode).");
                }
                if !is_mac {
                    let shm_resp = ui.checkbox(&mut self.settings.shm, "Shared memory (input)").response();
                    delayed_tooltip(ui, &shm_resp, "Decode into a shared input file so decode, generation and encode overlap.");
                }
            });
            ui.separator();
            ui.flow().gap(12).children(|ui| {
                let audio_resp = ui.checkbox(&mut self.settings.audio, "Copy audio").response();
                delayed_tooltip(ui, &audio_resp, "Copy the source audio track unchanged into the output video.");
                let scene_resp = ui.checkbox(&mut self.settings.scene_detect, "Scene detection").response();
                delayed_tooltip(ui, &scene_resp, "Hold the current frame across a cut instead of interpolating, avoiding ghosting.");
                let preview_resp = ui.checkbox(&mut self.settings.preview, "Live preview").response();
                delayed_tooltip(ui, &preview_resp, "Show a low-frame-rate preview still while generating (CPU-rendered).");
                let watermark_resp = ui.checkbox(&mut self.settings.watermark, "lsfg-vfi watermark").response();
                delayed_tooltip(ui, &watermark_resp, "Burn a small semi-transparent 'lsfg-vfi' text watermark into the bottom-right corner of output frames.");
            });
            if self.settings.preview {
                ui.row().gap(8).children(|ui| {
                    ui.text("Preview fps");
                    let mut pf = Self::parse_u32(&self.settings.preview_fps);
                    if pf == 0 {
                        pf = 15;
                    }
                    let preview_fps_resp = ui.select(&mut pf, &PREVIEW_FPS).response();
                    delayed_tooltip(ui, &preview_fps_resp, "Frames per second shown in the live preview.");
                    self.settings.preview_fps = pf.to_string();
                });
            }
            ui.flow().gap(12).children(|ui| {
                let remember_input_resp = ui.checkbox(&mut self.settings.remember_input, "Remember last video").response();
                delayed_tooltip(ui, &remember_input_resp, "Restore the last input video on the next launch.");
                if !cfg!(windows) {
                    let resource_resp = ui.checkbox(&mut self.resource_on, "App resource usage").response();
                    delayed_tooltip(ui, &resource_resp, "Show this app's own CPU and RAM use (including its ffmpeg/bridge children) next to the log.");
                }
            });
            });



            if self.settings.layout != "minimal" {
            ui.card().children(|ui| {
            ui.heading("Benchmark");
            ui.flow().gap(8).children(|ui| {
                let tier_opts = tier_options();
                let tier_resp = ui.select(&mut self.settings.tier, &tier_opts).response();
                delayed_tooltip(ui, &tier_resp, "Benchmark goal. Speed picks the fastest measured config; Auto picks the highest quality config that still reaches your output fps on your GPU (full resolution/high flow if it can); Quality restricts to full resolution at flow 0.75+ with Performance mode off.");
                if ui.button("Find best settings").clicked() {
                    let waker = ui.waker();
                    self.start_bench(waker);
                }
            });
            ui.text("Tests a 3-second sample across 20 settings — about 30–60s. The winner is applied automatically.")
                .muted();

            });
            }
            if self.settings.layout != "minimal" && !cfg!(windows) && !cfg!(target_os = "macos") {
            ui.card().children(|ui| {
            ui.heading("Advanced");
            ui.flow().gap(12).children(|ui| {
                let fp16_resp = ui.checkbox(&mut self.settings.fp16, "FP16 (unstable on iGPU)").response();
                delayed_tooltip(ui, &fp16_resp, "Use half-precision shaders. Faster on some GPUs, but known to crash (device lost) on Intel iGPUs — leave off unless you have tested it.");
                if !is_mac {
                    let gpu_decode_resp = ui.checkbox(&mut self.settings.gpu_decode, "GPU decode + scale").response();
                    delayed_tooltip(ui, &gpu_decode_resp, "Decode and scale on the GPU with VA-API (Linux only).");
                    let big_pipes_resp = ui.checkbox(&mut self.settings.big_pipes, "Large pipe buffers").response();
                    delayed_tooltip(ui, &big_pipes_resp, "Enlarge the pipe buffers between stages (Linux only).");
                }
                let gpu_override_resp = ui.checkbox(&mut self.settings.gpu_override, "Custom GPU").response();
                delayed_tooltip(ui, &gpu_override_resp, "Use a specific Vulkan GPU (by name or PCI id) instead of auto-detection.");
            });
            if self.settings.gpu_override {
                let gpu_resp = ui.text_input(&mut self.settings.gpu)
                    .placeholder("Vulkan GPU (name or PCI id)")
                    .response();
                delayed_tooltip(ui, &gpu_resp, "Vulkan device name (e.g. Intel(R) UHD Graphics 620) or PCI id (e.g. 8086:3e9b).");
            }
            ui.flow().gap(8).children(|ui| {
                ui.text("Width");
                let width_resp = ui.text_input(&mut self.settings.width).placeholder("auto").w(90).response();
                delayed_tooltip(ui, &width_resp, "Output width in pixels. Leave auto to use the probed source width.");
                ui.text("Height");
                let height_resp = ui.text_input(&mut self.settings.height).placeholder("auto").w(90).response();
                delayed_tooltip(ui, &height_resp, "Output height in pixels. Leave auto to use the probed source height.");
                ui.text("FPS");
                let fps_resp = ui.text_input(&mut self.settings.fps).placeholder("auto").w(80).response();
                delayed_tooltip(ui, &fps_resp, "Source frame rate. Leave auto to use the probed value; output is fps × multiplier.");
                let probe_resp = ui.button("Probe").response();
                delayed_tooltip(ui, &probe_resp, "Read width, height and frame rate from the input video with ffprobe.");
                if probe_resp.clicked() {
                    self.do_probe();
                }
            });

            });
            }

            if self.settings.layout != "minimal" {
            ui.card().children(|ui| {
            ui.heading("Engine");
            // In the universal Engine card (not the Linux/mac-only
            // Advanced card) so Windows gets the toggle too.
            ui.flow().gap(12).children(|ui| {
                let advanced_log_resp = ui.checkbox(&mut self.settings.advanced_log, "Advanced log").response();
                delayed_tooltip(ui, &advanced_log_resp, "At the start of every run's log, print your computer specs, the video specs, the model in use (including the 4.0 bit-depth/color settings), and the effective run settings like multiplier and shared-memory mode.");
            });
            for line in self.check_lines() {
                ui.text(line).muted();
            }
            let dll_resp = ui.text_input(&mut self.settings.dll)
                .placeholder("lsfg-vk.dll / Lossless.dll path")
                .response();
            delayed_tooltip(ui, &dll_resp, "Path to your own lsfg-vk.dll (Linux) or Lossless.dll (Windows). Never bundled.");
            let bridge_resp = ui.text_input(&mut self.settings.bridge)
                .placeholder("bridge binary path")
                .response();
            delayed_tooltip(ui, &bridge_resp, "Path to the bridge executable that talks to lsfg-vk.");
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
            }
          });

          ui.column().w_fill().h_fill().p(16).gap(10).children(|ui| {
            if self.settings.preview {
                if let Some(bmp) = &self.preview {
                    ui.image(bmp).size(420, 236);
                }
            }
            ui.row().w_fill().gap(8).children(|ui| {
                if self.settings.layout != "minimal" {
                    ui.text("Log").muted();
                }
                ui.spacer();
                if self.resource_on && !self.resource_text.is_empty() {
                    ui.text(self.resource_text.clone()).muted();
                }
            });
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
            // Floating Copy button inside the log rectangle's
            // bottom-right corner (always visible, both layouts).
            // Export log lives in the bottom button row instead.
            {
                let rect = log_area.rect();
                let est_w: f32 = 44.0;
                let est_h: f32 = 40.0;
                let ox = (rect.x + rect.w - est_w - 4.0).max(rect.x + 4.0);
                let oy = (rect.y + rect.h - est_h - 8.0).max(rect.y + 4.0);
                ui.overlay(Place::At(ox, oy))
                    .p(4)
                    .bg_surface()
                    .bordered()
                    .rounded_md()
                    .children(|ui| {
                        ui.row().gap(8).children(|ui| {
                            ui.copy_button(self.log.join("\n"));
                        });
                    });
            }
            let bar = ui.progress(self.progress);
            if self.run_failed {
                bar.tone(Tone::Danger);
            } else if self.last_output.is_some() {
                bar.tone(Tone::Success);
            } else {
                drop(bar);
            }
            ui.row().w_fill().gap(8).children(|ui| {
                let generate_resp = ui.button("Generate").primary().response();
                delayed_tooltip(ui, &generate_resp, "Start interpolation with the current settings.");
                if generate_resp.clicked() {
                    let waker = ui.waker();
                    self.start_run(waker);
                }
                let stop_resp = ui.button("Stop").response();
                delayed_tooltip(ui, &stop_resp, "Stop the running job.");
                if stop_resp.clicked() && self.running {
                    self.log("[run] stopping...");
                    // Benchmarks poll this flag between/within trials;
                    // pipelines just get their children killed below.
                    self.bench_stop.store(true, Ordering::SeqCst);
                    kill_pids(&self.pids);
                }
                if let Some(out_path) = self.last_output.clone() {
                    let open_resp = ui.button("Open video").response();
                    delayed_tooltip(ui, &open_resp, "Open the finished video in your default player.");
                    if open_resp.clicked() {
                        // Only failures are logged; a successful launch
                        // (player window opening) is visible enough.
                        if let Err(e) = open_in_default_player(&out_path) {
                            self.log(format!("[run] open video failed: {e}"));
                        }
                    }
                }
                ui.spacer();
                if self.settings.layout != "minimal" {
                    let export_resp = ui.button("Export log…").response();
                    delayed_tooltip(ui, &export_resp, "Save the current log to a text file.");
                    if export_resp.clicked() {
                        ui.show_file_dialog(
                            "export-log",
                            FileDialog::save_file()
                                .file_name("lsfg-vfi-log.txt")
                                .filter("Text", &["txt"]),
                        );
                    }
                }
            });
          });
        });

        // Keep the persisted copy in sync with runtime-only toggles
        // that live outside Settings (resource usage readout).
        self.settings.resource_usage = self.resource_on;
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

fn app_themes() -> (Theme, Theme) {
    let mut dark = Theme::dark();
    dark.tooltip = Color::hex(0x27272a);
    dark.tooltip_foreground = Color::hex(0xf4f4f5);
    (Theme::light(), dark)
}

fn main() -> Result<(), cpui::Error> {
    let detected = backend::detect();
    let mut app_settings = settings::load().unwrap_or_default();
    // 3.1 is the default model; anything unrecognized falls back to it.
    if app_settings.model != "4.0" {
        app_settings.model = "3.1".to_string();
    }
    // "balanced" was the pre-1.6 name for the auto tier; anything
    // unrecognized (including the old value) falls back to auto.
    if !matches!(app_settings.tier.as_str(), "speed" | "auto" | "quality") {
        app_settings.tier = "auto".to_string();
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
    let resource_on_init =
        app_settings.resource_usage && !cfg!(windows) && !cfg!(target_os = "macos");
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
        bench_stop: Arc::new(AtomicBool::new(false)),
        queue: Vec::new(),
        queue_current: None,
        last_output: None,
        run_failed: false,
        scale_calibrated: false,
        queue_text: String::new(),
        queue_saved_output_name: None,
        progress: 0.0,
        log: Vec::new(),
        preview: None,
        mon_rx: None,
        flow_text: flow_text_init,
        log_seen: 0,
        resource_on: resource_on_init,
        resource_text: String::new(),
        output_edited: false,
    };
    app.log("[bridge] lsfg-vfi (CPUI) started");
    // Probe a remembered input up front so height-dependent UI
    // (e.g. Upscale-to options) is correct from the first frame.
    if !app.settings.input.trim().is_empty() {
        app.do_probe();
    }
    if std::env::var_os("LSFG_CPUI_AUTORUN").is_some() {
        app.pending_run = true;
    }
    // Optional headless/scripted queue seeding (PATH-like separator).
    if let Some(q) = std::env::var_os("LSFG_CPUI_QUEUE") {
        for p in std::env::split_paths(&q) {
            app.queue_add(p.to_string_lossy().into_owned());
        }
    }
    if std::env::var_os("LSFG_CPUI_BENCH").is_some() {
        app.pending_bench = true;
    }
    // Stock grey dark/light themes (Appearance setting), both
    // registered so the Theme selector can switch live. Dark also
    // gets dark tooltips (CPUI's stock dark theme uses a light
    // tooltip popup, hard to read over the dark UI).
    let dark = app.settings.theme != "light";
    let (light_theme, dark_theme) = app_themes();
    // Zoom calibration for the forced-X11 AppRun case happens on the
    // first ui() frame (see scale_calibrated there).
    cpui::run(
        Options::new("lsfg-vfi")
            .size(1100, 760)
            .appearance(if dark { Appearance::Dark } else { Appearance::Light })
            .themes(light_theme, dark_theme),
        app,
    )
}
