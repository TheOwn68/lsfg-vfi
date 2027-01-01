//! Backend logic ported from lsfg-vfi's Tauri `main.rs`:
//! detection, probing, the decode -> bridge -> encode pipeline
//! (pipes, input-shared-memory, and full-shared-memory sequential modes),
//! preview stills, and the settings benchmark sweep.

use cpui::Waker;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

pub type Pids = Arc<Mutex<Vec<i32>>>;

#[derive(Clone)]
pub struct Emitter {
    tx: Sender<JobEvent>,
    waker: Waker,
}

impl Emitter {
    pub fn new(tx: Sender<JobEvent>, waker: Waker) -> Self {
        Self { tx, waker }
    }
    pub fn log(&self, line: impl Into<String>) {
        self.emit(JobEvent::Log(line.into()));
    }
    pub fn progress(&self, p: f64) {
        self.emit(JobEvent::Progress(p.clamp(0.0, 1.0)));
    }
    fn emit(&self, ev: JobEvent) {
        let _ = self.tx.send(ev);
        self.waker.wake();
    }
}

#[derive(Debug)]
pub enum JobEvent {
    Log(String),
    Progress(f64),
    Preview(Vec<u8>),
    BenchDone(Vec<BenchResult>),
    Done(String),
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct Detected {
    pub dll: Option<String>,
    pub bridge: Option<String>,
    pub ffmpeg: Option<String>,
    pub ffprobe: Option<String>,
    pub vaapi: bool,
    pub vulkan14: bool,
    pub low_mem: bool,
    pub lsfg_src: Option<String>,
}

#[derive(Debug, Clone)]
pub struct VideoInfo {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub duration: f64,
    pub frames: u64,
    pub codec: String,
    pub pix_fmt: String,
}

#[derive(Debug, Clone)]
pub struct BenchResult {
    pub height: u32,
    pub flow: f64,
    pub low_mem: bool,
    pub fps: f64,
    /// Bridge-measured generation time per generated frame (ms), if reported.
    pub generate_ms: f64,
    pub performance: bool,
    /// Encode-only throughput (output fps while encoding), if reported.
    pub encode_fps: f64,
    pub gpu_upscale: bool,
    /// Shared-memory mode used for this trial (input or full sequential).
    pub shm: bool,
    pub mode: BenchMode,
    /// Whole-pipeline wall-clock throughput (includes decode/encode).
    pub wall_fps: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BenchMode {
    Pipes,
    InputShm,
    FullShm,
}

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub input: String,
    pub output: String,
    pub dll: String,
    pub bridge: String,
    pub ffmpeg: String,
    pub ffprobe: String,
    pub gpu: String,
    pub tmp_dir: String,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub duration: f64,
    pub multiplier: u32,
    pub interp_height: u32,
    pub upscale_to: u32,
    pub flow: f32,
    /// LSFG model: "3.1" (default) or "4.0".
    pub model: String,
    /// LSFG 4.0 color settings: bit depth ("8"/"10"/"16"), color space and
    /// transfer function identifiers understood by the bridge.
    pub bit_depth: String,
    pub color_space: String,
    pub transfer_function: String,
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
    pub preview_fps: u32,
    pub advanced_log: bool,
    pub watermark: bool,
}

/// Output format is derived from the input: GIF in, GIF out; anything
/// else encodes to MP4/H.264.
fn input_is_gif(path: &str) -> bool {
    Path::new(path)
        .extension()
        .map(|e| e.eq_ignore_ascii_case("gif"))
        .unwrap_or(false)
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn exists(path: &str) -> bool {
    !path.is_empty() && Path::new(path).exists()
}

fn command(program: &str) -> Command {
    Command::new(program)
}

pub fn which(name: &str) -> Option<String> {
    let path = std::env::var("PATH").unwrap_or_default();
    for dir in path.split([':', ';']) {
        let dir = dir.trim().trim_matches('"');
        if dir.is_empty() {
            continue;
        }
        let candidate = Path::new(dir).join(name);
        if candidate.exists() {
            return Some(candidate.to_string_lossy().into_owned());
        }
        #[cfg(windows)]
        {
            let exe = Path::new(dir).join(format!("{name}.exe"));
            if exe.exists() {
                return Some(exe.to_string_lossy().into_owned());
            }
        }
    }
    None
}

pub fn which_tool(name: &str) -> Option<String> {
    which(name).or_else(|| {
        ["/usr/local/bin", "/opt/homebrew/bin", "/usr/bin"]
            .iter()
            .map(|dir| Path::new(dir).join(name))
            .find(|candidate| candidate.exists())
            .map(|candidate| candidate.to_string_lossy().into_owned())
    })
}

fn config_dll() -> Option<String> {
    for file in [
        home().join(".config/lsfg-vk/conf.toml"),
        home().join(".config.bak/lsfg-vk/conf.toml"),
    ] {
        let Ok(text) = fs::read_to_string(file) else {
            continue;
        };
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with("dll") {
                if let (Some(a), Some(b)) = (line.find('"'), line.rfind('"')) {
                    if b > a {
                        let candidate = PathBuf::from(&line[a + 1..b]);
                        let dll = if candidate.file_name().and_then(|n| n.to_str())
                            == Some("lsfg-vk.dll")
                        {
                            candidate
                        } else {
                            #[cfg(windows)]
                            {
                                candidate
                            }
                            #[cfg(not(windows))]
                            {
                                candidate
                                    .parent()
                                    .unwrap_or(Path::new(""))
                                    .join("lsfg-vk.dll")
                            }
                        };
                        if dll.exists() {
                            return Some(dll.to_string_lossy().into_owned());
                        }
                    }
                }
            }
        }
    }
    None
}

fn find_lsfg_source() -> Option<String> {
    let mut candidates = vec![home().join("lsfg-vk/src"), home().join("lsfg-vk")];
    if let Ok(entries) = fs::read_dir(home()) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("lsfg-vk") {
                let base = entry.path();
                for sub in ["src-debug/lsfg-vk", "src", "."] {
                    let candidate = base.join(sub);
                    if candidate.join("lsfg-vk-pipeline").exists() {
                        candidates.push(candidate);
                    }
                }
            }
        }
    }
    candidates
        .into_iter()
        .find(|p| p.exists())
        .map(|p| p.to_string_lossy().into_owned())
}

fn vaapi_works(ffmpeg: &Option<String>) -> bool {
    let Some(ffmpeg) = ffmpeg else { return false };
    if cfg!(target_os = "macos") {
        return false;
    }
    let Ok(entries) = fs::read_dir("/dev/dri") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("renderD") {
            continue;
        }
        let device = format!("vaapi=va:{}", entry.path().display());
        let result = command(ffmpeg)
            .args([
                "-v", "error",
                "-init_hw_device", &device,
                "-f", "lavfi", "-i", "color=c=black:s=1920x1080:r=1",
                "-frames:v", "1", "-vf", "format=nv12,hwupload", "-f", "null", "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .output();
        if let Ok(output) = result {
            if output.status.success() {
                return true;
            }
        }
    }
    false
}

#[cfg(windows)]
fn vulkan_host_copy(bridge: &Option<String>) -> bool {
    let Some(bridge) = bridge else { return false };
    let Ok(output) = command(bridge).arg("--vulkan-check").output() else {
        return false;
    };
    String::from_utf8_lossy(&output.stdout).contains("host-copy=1")
}

#[cfg(not(windows))]
fn vulkan_host_copy(_bridge: &Option<String>) -> bool {
    let Some(vulkaninfo) = which_tool("vulkaninfo") else {
        return false;
    };
    let Ok(output) = command(&vulkaninfo).output() else {
        return false;
    };
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .any(|line| line.contains("hostImageCopy") && line.contains("true"))
}

fn find_bridge() -> Option<String> {
    if let Ok(explicit) = std::env::var("LSFG_BRIDGE") {
        if exists(&explicit) {
            return Some(explicit);
        }
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            candidates.push(parent.join("binaries/bridge"));
            candidates.push(parent.join("binaries/bridge.exe"));
            candidates.push(parent.join("bridge"));
            candidates.push(parent.join("bridge.exe"));
            candidates.push(parent.join("../Resources/binaries/bridge"));
            candidates.push(parent.join("build/bridge"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("build/bridge"));
        candidates.push(cwd.join("binaries/bridge"));
        candidates.push(cwd.join("binaries/bridge.exe"));
        candidates.push(cwd.join("bridge"));
        candidates.push(cwd.join("bridge.exe"));
    }
    candidates.push(PathBuf::from(
        "/home/owwohlfarth/Documents/Default Project/lsfg-vfi/build/bridge",
    ));
    candidates
        .into_iter()
        .find(|p| p.exists())
        .map(|p| p.to_string_lossy().into_owned())
}

pub fn detect() -> Detected {
    let from_config = config_dll();
    #[allow(unused_mut)]
    let mut candidates = vec![
        home().join(".local/share/Steam/steamapps/common/Lossless Scaling/lsfg-vk.dll"),
        home().join(".steam/steam/steamapps/common/Lossless Scaling/lsfg-vk.dll"),
        home().join("Steam/steamapps/common/Lossless Scaling/lsfg-vk.dll"),
        home().join(".var/app/com.valvesoftware.Steam/data/Steam/steamapps/common/Lossless Scaling/lsfg-vk.dll"),
        home().join(".var/app/com.valvesoftware.Steam/.local/share/Steam/steamapps/common/Lossless Scaling/lsfg-vk.dll"),
        PathBuf::from("/opt/Steam/steamapps/common/Lossless Scaling/lsfg-vk.dll"),
        PathBuf::from("/opt/Lossless Scaling/lsfg-vk.dll"),
    ];
    #[cfg(target_os = "macos")]
    {
        candidates.push(home().join("lsfg-vfi-test/Lossless.dll"));
        candidates.push(home().join("lsfg-vfi-test/lsfg-vk.dll"));
    }
    #[cfg(windows)]
    {
        let mut roots = vec![
            "C:/Program Files (x86)".to_string(),
            "C:/Program Files".to_string(),
        ];
        for key in ["ProgramFiles(x86)", "ProgramFiles"] {
            if let Ok(v) = std::env::var(key) {
                if !v.is_empty() {
                    roots.push(v);
                }
            }
        }
        for root in roots {
            let dir = PathBuf::from(root).join("Steam/steamapps/common/Lossless Scaling");
            candidates.push(dir.join("Lossless.dll"));
            candidates.push(dir.join("lsfg-vk.dll"));
        }
    }
    let dll = from_config.or_else(|| {
        candidates
            .into_iter()
            .find(|p| p.exists())
            .map(|p| p.to_string_lossy().into_owned())
    });
    let bridge = find_bridge();
    let ffmpeg = which_tool("ffmpeg");
    Detected {
        dll,
        bridge: bridge.clone(),
        ffmpeg: ffmpeg.clone(),
        ffprobe: which_tool("ffprobe"),
        vaapi: vaapi_works(&ffmpeg),
        vulkan14: vulkan_host_copy(&bridge),
        low_mem: if cfg!(target_os = "macos") {
            false
        } else {
            fs::read_to_string("/proc/meminfo")
                .ok()
                .and_then(|text| {
                    text.lines()
                        .find(|l| l.starts_with("MemAvailable:"))
                        .and_then(|l| l.split_whitespace().nth(1))
                        .and_then(|v| v.parse::<u64>().ok())
                })
                .map(|kb| kb < 4 * 1024 * 1024)
                .unwrap_or(false)
        },
        lsfg_src: find_lsfg_source(),
    }
}


fn proc_ticks_rss(pid: u32) -> Option<(u64, u64)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    let rest: Vec<&str> = stat[close + 1..].split_whitespace().collect();
    // rest[0]=state(3), rest[1]=ppid(4), utime is field 14, stime field 15.
    let utime: u64 = rest.get(11)?.parse().ok()?;
    let stime: u64 = rest.get(12)?.parse().ok()?;
    let statm = fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
    let resident_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    Some((utime + stime, resident_pages * 4))
}

fn proc_ppid(pid: u32) -> Option<u32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    stat[close + 1..].split_whitespace().nth(1)?.parse().ok()
}

fn app_pids() -> Vec<u32> {
    let me = std::process::id();
    let mut pids = vec![me];
    if let Ok(entries) = fs::read_dir("/proc") {
        let proc_pids: Vec<u32> = entries
            .flatten()
            .filter_map(|e| e.file_name().to_string_lossy().parse::<u32>().ok())
            .collect();
        let mut frontier = vec![me];
        for _ in 0..2 {
            let mut next = Vec::new();
            for pid in &proc_pids {
                let pid = *pid;
                if pids.contains(&pid) {
                    continue;
                }
                if let Some(ppid) = proc_ppid(pid) {
                    if frontier.contains(&ppid) {
                        next.push(pid);
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            pids.extend(next.iter().copied());
            frontier = next;
        }
    }
    pids
}

pub fn app_resource_line() -> String {
    let me = std::process::id();
    let all = app_pids();
    let children: Vec<u32> = all.iter().copied().filter(|&p| p != me).collect();
    let sample = |pids: &[u32]| -> (u64, u64) {
        pids.iter()
            .filter_map(|&pid| proc_ticks_rss(pid))
            .fold((0u64, 0u64), |(t, r), (pt, pr)| (t + pt, r + pr))
    };
    let (app_t1, _) = sample(&[me]);
    let (pipe_t1, _) = sample(&children);
    let start = Instant::now();
    thread::sleep(Duration::from_millis(150));
    let elapsed = start.elapsed().as_secs_f64().max(0.001);
    let (app_t2, app_rss) = sample(&[me]);
    let (pipe_t2, pipe_rss) = sample(&children);
    let cores = std::thread::available_parallelism()
        .map(|n| n.get() as f64)
        .unwrap_or(1.0)
        .max(1.0);
    let pct = |a: u64, b: u64| (b.saturating_sub(a) as f64) / (100.0 * elapsed) * 100.0 / cores;
    format!(
        "App CPU avg {:.0}% · RAM {:.2} GB\nPipeline CPU avg {:.0}% · RAM {:.2} GB",
        pct(app_t1, app_t2),
        app_rss as f64 / 1048576.0,
        pct(pipe_t1, pipe_t2),
        pipe_rss as f64 / 1048576.0,
    )
}

pub fn resource_line() -> String {
    app_resource_line()
}

pub fn probe(path: &str, ffprobe: Option<String>) -> Result<VideoInfo, String> {
    let ffprobe = ffprobe
        .filter(|s| !s.is_empty())
        .or_else(|| which_tool("ffprobe"))
        .unwrap_or_else(|| "ffprobe".into());
    let output = command(&ffprobe)
        .args([
            "-v", "error", "-select_streams", "v:0",
            "-show_entries", "stream=width,height,r_frame_rate,nb_frames,codec_name,pix_fmt:format=duration",
            "-of", "json", path,
        ])
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let stream = &json["streams"][0];
    let width = stream["width"].as_u64().unwrap_or(0) as u32;
    let height = stream["height"].as_u64().unwrap_or(0) as u32;
    let rate = stream["r_frame_rate"].as_str().unwrap_or("30/1");
    let fps = match rate.split_once('/') {
        Some((a, b)) => {
            let num: f64 = a.parse().unwrap_or(30.0);
            let den: f64 = b.parse().unwrap_or(1.0);
            if den > 0.0 { num / den } else { 30.0 }
        }
        None => 30.0,
    };
    let duration = json["format"]["duration"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0.0);
    let frames = stream["nb_frames"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    Ok(VideoInfo {
        width,
        height,
        fps,
        duration,
        frames,
        codec: stream["codec_name"].as_str().unwrap_or("?").to_string(),
        pix_fmt: stream["pix_fmt"].as_str().unwrap_or("?").to_string(),
    })
}

fn upscale_dims(opts: &RunOptions) -> (u32, u32) {
    let h = opts.upscale_to - (opts.upscale_to % 2);
    let w = ((opts.width as f64 * h as f64 / opts.height.max(1) as f64).round() as u32) / 2 * 2;
    (w, h)
}

fn upscale_filter(opts: &RunOptions, scaled: bool) -> String {
    if opts.upscale && opts.upscale_to > 0 {
        let (w, h) = upscale_dims(opts);
        format!("scale={w}:{h}:flags=lanczos,")
    } else if opts.interpolate && scaled {
        format!("scale={}:{}:flags=lanczos,", opts.width, opts.height)
    } else {
        String::new()
    }
}

fn clean_stale_shm(extra: &str) {
    let mut dirs = vec!["/dev/shm".to_string(), home().to_string_lossy().into_owned()];
    if !extra.is_empty() {
        dirs.push(extra.to_string());
    }
    let now = SystemTime::now();
    for dir in dirs {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("lsfg-vfi-") || !name.ends_with(".raw") {
                continue;
            }
            if let (Ok(meta), Ok(modified)) = (entry.metadata(), entry.metadata().and_then(|m| m.modified())) {
                if let Ok(age) = now.duration_since(modified) {
                    if meta.is_file() && age > Duration::from_secs(30 * 60) {
                        let _ = fs::remove_file(entry.path());
                    }
                }
            }
        }
    }
}

fn register_pids(pids: &Pids, children: &[&Child]) {
    if let Ok(mut guard) = pids.lock() {
        guard.clear();
        for child in children {
            guard.push(child.id() as i32);
        }
    }
}

/// Open a finished video in the OS default player. On success returns
/// the opener that worked (for logging); on failure an error string
/// including the opener's own stderr where available.
pub fn open_in_default_player(path: &str) -> Result<String, String> {
    if cfg!(windows) {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "start", "", path]);
        c.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?;
        return Ok("cmd start".to_string());
    }
    if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("open");
        c.arg(path);
        c.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?;
        return Ok("open".to_string());
    }
    // Linux: AppImage runtime env (bundled LD_LIBRARY_PATH, mount
    //point PATH entries) can break host opener tools silently, so
    // strip them and prefer host binaries by absolute path. Try each
    // opener with a short validation window: exit 0 or still-running
    // (player launched and waiting) counts as success; a quick
    // nonzero exit falls through to the next candidate.
    let clean_path = std::env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .filter(|p| !p.contains(".mount_") && !p.contains("squashfs-root"))
        .collect::<Vec<_>>()
        .join(":");
    let candidates: &[&[&str]] = &[
        &["/usr/bin/xdg-open"],
        &["xdg-open"],
        &["/usr/bin/gio", "open"],
        &["gio", "open"],
        &["kde-open"],
        &["mpv"],
    ];
    let mut last_err = String::new();
    for cand in candidates {
        let mut cmd = std::process::Command::new(cand[0]);
        cmd.args(&cand[1..])
            .arg(path)
            .env_remove("LD_LIBRARY_PATH")
            .env_remove("LD_PRELOAD")
            .env_remove("APPDIR")
            .env_remove("APPIMAGE")
            .env_remove("ARGV0")
            .env_remove("OWD")
            .env("PATH", &clean_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                last_err = e.to_string();
                continue;
            }
        };
        let deadline = Instant::now() + Duration::from_millis(1500);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if status.success() {
                        return Ok(cand.join(" "));
                    }
                    let mut detail = String::new();
                    if let Some(mut se) = child.stderr.take() {
                        let _ = se.read_to_string(&mut detail);
                    }
                    let detail = detail.trim();
                    last_err = if detail.is_empty() {
                        format!("{} exited with {status}", cand[0])
                    } else {
                        format!("{} exited with {status}: {}", cand[0], detail)
                    };
                    break;
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        // Still running: player launched detached.
                        return Ok(cand.join(" "));
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                Err(e) => {
                    last_err = e.to_string();
                    break;
                }
            }
        }
    }
    Err(if last_err.is_empty() {
        "no opener available".to_string()
    } else {
        last_err
    })
}

pub fn kill_pids(pids: &Pids) {
    let list: Vec<i32> = pids.lock().map(|g| g.clone()).unwrap_or_default();
    for pid in list {
        #[cfg(unix)]
        {
            let _ = Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        #[cfg(windows)]
        {
            let _ = Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = pid;
        }
    }
}

/// How frames are represented on the ffmpeg side of the bridge pipes.
/// ffmpeg has no packed A2B10G10R10 format and cannot convert to
/// rgbaf16le here, so for 10/16-bit the ffmpeg stages use rgba64le and
/// Rust threads pack/unpack between ffmpeg and the bridge.
#[derive(Debug, Clone, Copy, PartialEq)]
enum PipeConvert {
    None,
    Pack10,
    Pack16f,
}

#[derive(Debug, Clone, Copy)]
struct PipeFormat {
    /// `-pix_fmt` for the ffmpeg decode/encode stages.
    ffmpeg_fmt: &'static str,
    /// Bytes per pixel in the ffmpeg-stage frames.
    ffmpeg_bpp: usize,
    /// Bytes per pixel in the bridge frames (what the bridge reads/writes).
    bridge_bpp: usize,
    convert: PipeConvert,
}

impl PipeFormat {
    fn rgba() -> Self {
        Self { ffmpeg_fmt: "rgba", ffmpeg_bpp: 4, bridge_bpp: 4, convert: PipeConvert::None }
    }
    fn is_plain_rgba(&self) -> bool {
        self.convert == PipeConvert::None
    }
}

fn effective_pipe_format(model: &str, bit_depth: &str, interpolate: bool) -> PipeFormat {
    // The Windows bridge only does 8-bit 3.1; LSFG 4.0 color needs the
    // Linux lsfg-vk 2.1.0 bridge.
    if !interpolate || model != "4.0" || cfg!(windows) {
        return PipeFormat::rgba();
    }
    match bit_depth {
        "10" => PipeFormat {
            ffmpeg_fmt: "rgba64le", ffmpeg_bpp: 8, bridge_bpp: 4,
            convert: PipeConvert::Pack10,
        },
        "16" => PipeFormat {
            ffmpeg_fmt: "rgba64le", ffmpeg_bpp: 8, bridge_bpp: 8,
            convert: PipeConvert::Pack16f,
        },
        _ => PipeFormat::rgba(),
    }
}

fn f32_to_f16(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32 - 112;
    let mant = bits & 0x7fffff;
    if exp >= 31 {
        return sign | 0x7c00;
    }
    if exp <= 0 {
        if exp < -10 {
            return sign;
        }
        let m = mant | 0x800000;
        let shift = (14 - exp) as u32;
        let half_mant = (m >> shift) as u16;
        let rem = m & ((1u32 << shift) - 1);
        let round = (rem > (1u32 << (shift - 1))) as u16;
        return sign | (half_mant + round);
    }
    let half_mant = (mant >> 13) as u16;
    let rem = mant & 0x1fff;
    let round = (rem > 0x1000) as u16;
    sign | ((exp as u16) << 10) | (half_mant + round)
}

fn f16_to_f32(h: u16) -> f32 {
    let sign = ((h as u32) << 16) & 0x8000_0000;
    let exp = ((h >> 10) & 0x1f) as i32;
    let mant = (h & 0x3ff) as u32;
    let bits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            // Subnormal half: normalize.
            let mut e = -14i32;
            let mut m = mant;
            while m & 0x400 == 0 {
                m <<= 1;
                e -= 1;
            }
            sign | (((e + 127) as u32) << 23) | ((m & !0x400) << 13)
        }
    } else if exp == 31 {
        sign | (0xff << 23) | (mant << 13)
    } else {
        sign | (((exp - 15 + 127) as u32) << 23) | (mant << 13)
    };
    f32::from_bits(bits)
}

fn read_exact_frame<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<bool> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    if filled == 0 {
        return Ok(false);
    }
    if filled < buf.len() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated raw frame"));
    }
    Ok(true)
}

/// Packing direction: ffmpeg rgba64le frames -> bridge frames.
fn copy_frames_pack<R: Read, W: Write>(
    reader: &mut R, writer: &mut W, pixels: usize, mode: PipeConvert,
) -> io::Result<()> {
    let mut src = vec![0u8; pixels * 8];
    let mut dst = vec![0u8; pixels * if mode == PipeConvert::Pack10 { 4 } else { 8 }];
    while read_exact_frame(reader, &mut src)? {
        match mode {
            PipeConvert::Pack10 => {
                for i in 0..pixels {
                    let s = i * 8;
                    let chan = |c: usize| -> u32 {
                        (u16::from_le_bytes([src[s + c * 2], src[s + c * 2 + 1]]) >> 6) as u32
                    };
                    // A2B10G10R10: alpha keeps only its top 2 bits.
                    let packed = (((chan(3) >> 8) & 0x3) << 30)
                        | (chan(2) << 20) | (chan(1) << 10) | chan(0);
                    dst[i * 4..i * 4 + 4].copy_from_slice(&packed.to_le_bytes());
                }
            }
            PipeConvert::Pack16f => {
                for i in 0..pixels * 4 {
                    let v = u16::from_le_bytes([src[i * 2], src[i * 2 + 1]]);
                    let half = f32_to_f16(v as f32 / 65535.0);
                    dst[i * 2..i * 2 + 2].copy_from_slice(&half.to_le_bytes());
                }
            }
            PipeConvert::None => unreachable!(),
        }
        writer.write_all(&dst)?;
    }
    writer.flush()
}

/// Unpacking direction: bridge frames -> ffmpeg rgba64le frames.
fn copy_frames_unpack<R: Read, W: Write>(
    reader: &mut R, writer: &mut W, pixels: usize, mode: PipeConvert,
) -> io::Result<()> {
    let mut src = vec![0u8; pixels * if mode == PipeConvert::Pack10 { 4 } else { 8 }];
    let mut dst = vec![0u8; pixels * 8];
    while read_exact_frame(reader, &mut src)? {
        match mode {
            PipeConvert::Pack10 => {
                for i in 0..pixels {
                    let p = u32::from_le_bytes([
                        src[i * 4], src[i * 4 + 1], src[i * 4 + 2], src[i * 4 + 3],
                    ]);
                    let chans = [p & 0x3ff, (p >> 10) & 0x3ff, (p >> 20) & 0x3ff, (p >> 30) & 0x3];
                    // Alpha is 2 bits in A2B10G10R10; scale it back to full range.
                    let vals = [chans[0] << 6, chans[1] << 6, chans[2] << 6,
                                chans[3] * 0x5555];
                    for (c, v) in vals.iter().enumerate() {
                        let s = i * 8 + c * 2;
                        dst[s..s + 2].copy_from_slice(&(*v as u16).to_le_bytes());
                    }
                }
            }
            PipeConvert::Pack16f => {
                for i in 0..pixels * 4 {
                    let half = u16::from_le_bytes([src[i * 2], src[i * 2 + 1]]);
                    let v = (f16_to_f32(half).clamp(0.0, 1.0) * 65535.0).round() as u16;
                    dst[i * 2..i * 2 + 2].copy_from_slice(&v.to_le_bytes());
                }
            }
            PipeConvert::None => unreachable!(),
        }
        writer.write_all(&dst)?;
    }
    writer.flush()
}

/// Copy a pipe with a frame-scale buffer. `io::copy`'s default 8 KB
/// buffer means hundreds of tiny reads/writes per video frame, which
/// shows up directly in the bridge's write timing.
fn copy_buffered<R: Read, W: Write>(reader: &mut R, writer: &mut W) -> io::Result<u64> {
    let mut buf = vec![0u8; 1 << 20];
    let mut total: u64 = 0;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        writer.write_all(&buf[..n])?;
        total += n as u64;
    }
    writer.flush()?;
    Ok(total)
}

/// Copy a raw-frame pipe while counting complete frames, so upscale-only
/// mode (no bridge) still reports progress and logs every 30 frames.
fn copy_frames_counted<R: io::Read, W: io::Write>(
    reader: &mut R,
    writer: &mut W,
    frame_bytes: usize,
    emitter: &Emitter,
    total_frames: f64,
    label: &str,
) -> Result<(), String> {
    let mut buf = vec![0u8; frame_bytes];
    let mut count: u64 = 0;
    let started = Instant::now();
    loop {
        let mut filled = 0usize;
        while filled < buf.len() {
            match reader.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
        if filled == 0 {
            break;
        }
        if filled < buf.len() {
            return Err(format!(
                "truncated raw frame from decode ({filled}/{} bytes)",
                buf.len()
            ));
        }
        writer
            .write_all(&buf)
            .map_err(|e| format!("writing frame to encoder: {e}"))?;
        count += 1;
        if total_frames > 0.0 {
            emitter.progress(count as f64 / total_frames);
        }
        if count.is_multiple_of(30) {
            let secs = started.elapsed().as_secs_f64().max(0.001);
            emitter.log(format!(
                "[bridge] {count} frames, {:.4} fps",
                count as f64 / secs
            ));
            let _ = label;
        }
    }
    writer.flush().map_err(|e| format!("flushing encoder pipe: {e}"))?;
    Ok(())
}

fn spawn_stderr(child: &mut Child, emitter: Emitter, prefix: &str, total_frames: f64) {
    if let Some(stderr) = child.stderr.take() {
        let prefix = prefix.to_string();
        thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                let line = line.trim();
                if prefix == "bridge" && line.starts_with("[bridge] ") && line.contains(" frames,") {
                    if let Some(n) = line
                        .trim_start_matches("[bridge] ")
                        .split_whitespace()
                        .next()
                        .and_then(|v| v.parse::<f64>().ok())
                    {
                        if total_frames > 0.0 {
                            emitter.progress(n / total_frames);
                        }
                    }
                }
                // Benign container warning (e.g. MP4s with a dangling
                // chapter track reference): not actionable, keep the
                // GUI log clean.
                if line.contains("Referenced QT chapter track not found") {
                    continue;
                }
                let lower = line.to_lowercase();
                let is_error = line.starts_with('[')
                    || lower.contains("error")
                    || lower.contains("failed");
                if !line.is_empty() && (prefix == "bridge" || is_error) {
                    emitter.log(line.to_string());
                }
            }
        });
    }
}

fn preview_path() -> PathBuf {
    std::env::temp_dir().join(format!("lsfg-vfi-preview-{}.jpg", std::process::id()))
}

fn preview_encode_args(opts: &RunOptions, iw: u32, ih: u32, out_fps: f64,
                       scaled: bool, input: &str) -> Vec<String> {
    let upscale = upscale_filter(opts, scaled);
    let wm = if opts.watermark {
        match find_watermark_font().filter(|_| ffmpeg_has_drawtext(&opts.ffmpeg)) {
            Some(font) => watermark_segment(&font, ih),
            None => String::new(),
        }
    } else {
        String::new()
    };
    let (uw, uh) = upscale_dims(opts);
    let vaapi_ok = opts.vaapi && uw <= 4096 && uh <= 4096 && iw <= 4096 && ih <= 4096;
    let main_filter = if vaapi_ok && opts.gpu_upscale && opts.upscale && opts.upscale_to > 0 {
        format!("{wm}format=nv12,hwupload,scale_vaapi=w={uw}:h={uh}")
    } else if vaapi_ok {
        format!("{upscale}{wm}format=nv12,hwupload")
    } else {
        format!("{upscale}{wm}format=yuv420p")
    };
    let rate = if opts.preview_fps == 0 { 15 } else { opts.preview_fps };
    let filter = format!(
        "[0:v]split=2[main][prev];[main]{main_filter}[vout];[prev]scale=854:480,fps={rate},format=yuvj420p[vprev]"
    );
    let mut a: Vec<String> = vec![
        "-v".into(), "error".into(),
        "-progress".into(), "pipe:2".into(), "-nostats".into(),
        "-stats_period".into(), "0.1".into(),
    ];
    if opts.vaapi {
        a.extend([
            "-init_hw_device".into(), "vaapi=va:/dev/dri/renderD128".into(),
            "-filter_hw_device".into(), "va".into(),
        ]);
    }
    a.extend([
        "-f".into(), "rawvideo".into(), "-pix_fmt".into(), "rgba".into(),
        "-s".into(), format!("{iw}x{ih}"),
        "-r".into(), out_fps.to_string(),
        "-i".into(), input.to_string(),
    ]);
    if opts.audio {
        a.extend(["-i".into(), opts.input.clone()]);
    }
    a.extend(["-filter_complex".into(), filter, "-map".into(), "[vout]".into()]);
    if opts.vaapi && !cfg!(target_os = "macos") {
        a.extend(["-c:v".into(), "h264_vaapi".into(), "-qp".into(), "20".into()]);
        if opts.low_mem {
            a.extend(["-low_power".into(), "1".into()]);
        }
    } else if cfg!(target_os = "macos") {
        a.extend([
            "-c:v".into(), "h264_videotoolbox".into(),
            "-allow_sw".into(), "1".into(),
        ]);
    } else {
        a.extend([
            "-c:v".into(), "libx264".into(),
            "-preset".into(), if cfg!(windows) { "ultrafast" } else { "fast" }.into(),
            "-crf".into(), "18".into(),
        ]);
    }
    if opts.audio {
        a.extend(["-map".into(), "1:a:0?".into(), "-c:a".into(), "copy".into()]);
    }
    a.extend([
        "-y".into(), opts.output.clone(),
        "-map".into(), "[vprev]".into(),
        "-c:v".into(), "mjpeg".into(), "-q:v".into(), "5".into(),
        "-update".into(), "1".into(),
        "-y".into(), preview_path().to_string_lossy().into_owned(),
    ]);
    a
}

fn encode_video_args(opts: &RunOptions, video_filter: &str) -> Vec<String> {
    if opts.vaapi && !cfg!(target_os = "macos") {
        let mut v = vec![
            "-vf".to_string(), video_filter.to_string(),
            "-c:v".to_string(), "h264_vaapi".to_string(),
            "-qp".to_string(), "20".to_string(),
        ];
        if opts.low_mem {
            v.extend(["-low_power".to_string(), "1".to_string()]);
        }
        v
    } else if cfg!(target_os = "macos") {
        vec![
            "-vf".to_string(), video_filter.to_string(),
            "-c:v".to_string(), "h264_videotoolbox".to_string(),
            "-allow_sw".to_string(), "1".to_string(),
        ]
    } else {
        vec![
            "-vf".to_string(), video_filter.to_string(),
            "-c:v".to_string(), "libx264".to_string(),
            "-preset".to_string(),
            if cfg!(windows) { "ultrafast" } else { "fast" }.to_string(),
            "-crf".to_string(), "18".to_string(),
        ]
    }
}

pub fn run_pipeline(opts: RunOptions, emitter: Emitter, pids: Pids) {
    let output = opts.output.clone();
    let started = Instant::now();
    match run_pipeline_inner(opts, &emitter, &pids) {
        Ok(()) => {
            // Done carries the pure output path (used by "Open video");
            // the elapsed time goes in its own log line.
            emitter.log(format!("[done] {output} in {:.1}s", started.elapsed().as_secs_f64()));
            emitter.emit(JobEvent::Done(output));
        }
        Err(e) => emitter.emit(JobEvent::Failed(e)),
    }
}

#[cfg(target_os = "linux")]
fn linux_os_line() -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Ok(text) = fs::read_to_string("/etc/os-release") {
        for line in text.lines() {
            if let Some(v) = line.strip_prefix("PRETTY_NAME=") {
                parts.push(v.trim_matches('"').to_string());
                break;
            }
        }
    }
    if let Ok(kernel) = fs::read_to_string("/proc/sys/kernel/osrelease") {
        parts.push(format!("kernel {}", kernel.trim()));
    }
    if parts.is_empty() { "Linux".to_string() } else { parts.join(" | ") }
}

#[cfg(target_os = "linux")]
fn linux_cpu_line() -> String {
    let mut name = String::new();
    if let Ok(text) = fs::read_to_string("/proc/cpuinfo") {
        for line in text.lines() {
            if line.starts_with("model name") {
                if let Some((_, v)) = line.split_once(':') {
                    name = v.trim().to_string();
                }
                break;
            }
        }
    }
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(0);
    if name.is_empty() {
        format!("{threads} threads")
    } else {
        format!("{name} ({threads} threads)")
    }
}

#[cfg(target_os = "linux")]
fn linux_ram_line() -> String {
    if let Ok(text) = fs::read_to_string("/proc/meminfo") {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                if let Some(kb) = rest.split_whitespace().next().and_then(|v| v.parse::<u64>().ok()) {
                    return format!("{:.1} GB", kb as f64 / 1048576.0);
                }
            }
        }
    }
    String::new()
}

fn vulkan_gpu_line() -> String {
    let Some(vulkaninfo) = which_tool("vulkaninfo") else {
        return String::new();
    };
    let Ok(output) = command(&vulkaninfo).arg("--summary").output() else {
        return String::new();
    };
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        if let Some((_, v)) = line.split_once('=') {
            if line.contains("deviceName") {
                return v.trim().to_string();
            }
        }
    }
    String::new()
}

fn on_off(v: bool) -> &'static str {
    if v { "on" } else { "off" }
}

/// Advanced-log block printed at the start of a run: computer specs,
/// video specs, and the effective run settings. File names only (no
/// paths) so logs can be shared as-is.
#[allow(clippy::too_many_arguments)]
fn log_advanced_log(
    emitter: &Emitter,
    opts: &RunOptions,
    interp_w: u32,
    interp_h: u32,
    encode_w: u32,
    encode_h: u32,
    frame_fps: f64,
    frame_count: u64,
    frame_duration: f64,
    pipe_format: PipeFormat,
    mode_label: &str,
) {
    let log = |s: String| emitter.log(format!("[advanced] {s}"));
    let _threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(0);
    log("=== system ===".to_string());
    #[cfg(target_os = "linux")]
    {
        log(format!("OS: {}", linux_os_line()));
        log(format!("CPU: {}", linux_cpu_line()));
        let ram = linux_ram_line();
        if !ram.is_empty() {
            log(format!("RAM: {ram}"));
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        #[cfg(windows)]
        {
            let cpu = std::env::var("PROCESSOR_IDENTIFIER").unwrap_or_default();
            log(format!("OS: Windows | CPU: {cpu} ({_threads} threads)"));
        }
        #[cfg(not(windows))]
        {
            log(format!(
                "OS: {} | CPU: {} threads",
                std::env::consts::OS, _threads
            ));
        }
    }
    let gpu = vulkan_gpu_line();
    if !gpu.is_empty() {
        log(format!("GPU (Vulkan): {gpu}"));
    }
    if let Ok(out) = command(&opts.ffmpeg).arg("-version").output() {
        let text = String::from_utf8_lossy(&out.stdout);
        if let Some(first) = text.lines().next() {
            log(format!("ffmpeg: {}", first.trim()));
        }
    }
    log("=== video ===".to_string());
    let file_name = Path::new(&opts.input)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| opts.input.clone());
    match probe(&opts.input, Some(opts.ffprobe.clone())) {
        Ok(info) => log(format!(
            "file: {file_name} | {}x{} @ {:.3} fps | {} frames | {:.1}s | {} {}",
            info.width, info.height, info.fps, info.frames, info.duration,
            info.codec, info.pix_fmt
        )),
        Err(_) => log(format!(
            "file: {file_name} | {}x{} @ {frame_fps} fps | {frame_count} frames | {frame_duration:.1}s",
            opts.width, opts.height
        )),
    }
    let target_fps = if opts.interpolate {
        frame_fps * opts.multiplier as f64
    } else {
        frame_fps
    };
    log("=== run settings ===".to_string());
    log(format!(
        "interpolate: {} | model: {} | multiplier: {}x | flow: {:.2} | performance: {} | fp16: {}",
        on_off(opts.interpolate), opts.model,
        if opts.interpolate { opts.multiplier } else { 1 },
        opts.flow, on_off(opts.performance), on_off(opts.fp16)
    ));
    log(format!(
        "color: bit-depth {} | color-space {} | transfer {} | ffmpeg pix_fmt {} ({} bytes/px)",
        opts.bit_depth, opts.color_space, opts.transfer_function,
        pipe_format.ffmpeg_fmt, pipe_format.ffmpeg_bpp
    ));
    log(format!(
        "sizes: process {}x{} -> encode {}x{} @ {target_fps} fps | upscale-to: {} | output: {}",
        interp_w, interp_h, encode_w, encode_h, opts.upscale_to,
        if input_is_gif(&opts.input) { "gif" } else { "mp4" }
    ));
    log(format!(
        "pipeline: {mode_label} | vaapi: {} | gpu-decode: {} | gpu-upscale: {} | scene-detect: {} | big-pipes: {} | audio: {} | preview: {} | watermark: {}",
        on_off(opts.vaapi), on_off(opts.gpu_decode), on_off(opts.gpu_upscale),
        on_off(opts.scene_detect), on_off(opts.big_pipes),
        on_off(opts.audio), on_off(opts.preview), on_off(opts.watermark)
    ));
}

fn ffmpeg_has_drawtext(ffmpeg: &str) -> bool {
    let Ok(out) = command(ffmpeg).args(["-hide_banner", "-filters"]).output() else {
        return false;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().any(|l| l.contains(" drawtext "))
}

fn find_watermark_font() -> Option<String> {
    #[cfg(windows)]
    let candidates: &[&str] = &[
        r"C:\Windows\Fonts\arial.ttf",
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\calibri.ttf",
    ];
    #[cfg(target_os = "macos")]
    let candidates: &[&str] = &[
        "/System/Library/Fonts/Supplemental/Arial.ttf",
        "/System/Library/Fonts/Supplemental/Helvetica.ttc",
        "/Library/Fonts/Arial.ttf",
        "/System/Library/Fonts/SFNS.ttf",
    ];
    #[cfg(all(not(windows), not(target_os = "macos")))]
    let candidates: &[&str] = &[
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/TTF/liberation/LiberationSans-Regular.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
        "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
        "/usr/share/fonts/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/TTF/NotoSans-Regular.ttf",
        "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
    ];
    for c in candidates {
        if Path::new(c).exists() {
            return Some((*c).to_string());
        }
    }
    // Fallback: first real font found under the system font tree
    // (depth-limited, preferring common sans families by filename).
    #[cfg(not(windows))]
    {
        fn walk(dir: &Path, depth: u32, found: &mut Vec<String>) {
            if depth == 0 {
                return;
            }
            let Ok(entries) = fs::read_dir(dir) else { return };
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, depth - 1, found);
                } else if let Some(ext) = p.extension().and_then(|x| x.to_str()) {
                    if ext.eq_ignore_ascii_case("ttf") || ext.eq_ignore_ascii_case("otf") {
                        found.push(p.to_string_lossy().into_owned());
                    }
                }
            }
        }
        let mut fonts: Vec<String> = Vec::new();
        walk(Path::new("/usr/share/fonts"), 3, &mut fonts);
        for pref in ["DejaVuSans", "LiberationSans", "NotoSans", "FreeSans"] {
            if let Some(f) = fonts.iter().find(|f| f.contains(pref)) {
                return Some(f.clone());
            }
        }
        return fonts.into_iter().next();
    }
    #[cfg(windows)]
    None
}

/// Semi-transparent bottom-right "lsfg-vfi" text segment (with trailing
/// comma) for splicing into a software-frame section of a filter chain.
fn watermark_segment(font: &str, frame_h: u32) -> String {
    // Sized relative to the picture (about 1/8 of frame height) and
    // inset from the corner so it sits on the video, not the edge.
    let fs = (frame_h / 8).clamp(24, 144);
    let margin = (fs / 2).max(16);
    let border = (fs / 4).max(4);
    let esc = font
        .replace('\\', "/")
        .replace(':', "\\:")
        .replace('\'', "\\'");
    format!(
        "drawtext=fontfile='{esc}':text='lsfg-vfi':fontsize={fs}:fontcolor=white@0.65:box=1:boxcolor=black@0.3:boxborderw={border}:x=w-text_w-{margin}:y=h-text_h-{margin},"
    )
}

fn run_pipeline_inner(opts_owned: RunOptions, emitter: &Emitter, pids: &Pids) -> Result<(), String> {
    let mut opts = opts_owned;
    let mut required = vec![("input", opts.input.as_str())];
    if opts.interpolate {
        required.push(("DLL", opts.dll.as_str()));
        required.push(("bridge", opts.bridge.as_str()));
    }
    for (name, path) in required {
        if !exists(path) {
            return Err(format!("{name} not found: {path}"));
        }
    }

    if opts.width == 0 || opts.height == 0 {
        match probe(&opts.input, Some(opts.ffprobe.clone())) {
            Ok(info) => {
                if opts.width == 0 {
                    opts.width = info.width;
                }
                if opts.height == 0 {
                    opts.height = info.height;
                }
                emitter.log(format!(
                    "[probe] {}x{} @ {:.3} fps",
                    info.width, info.height, info.fps
                ));
            }
            Err(e) => return Err(format!("probe failed: {e}")),
        }
    }

    let interp_h = if opts.interp_height > 0 && opts.interp_height < opts.height {
        opts.interp_height - (opts.interp_height % 2)
    } else {
        opts.height
    };
    let interp_w = if interp_h == opts.height {
        opts.width
    } else {
        (opts.width as f64 * interp_h as f64 / opts.height.max(1) as f64).round() as u32 / 2 * 2
    };
    let scaled = opts.interpolate && interp_h != opts.height;
    let (encode_w, encode_h) = if opts.interpolate {
        (interp_w, interp_h)
    } else {
        (opts.width, opts.height)
    };
    // Decode must emit frames at the size the next stage expects: the
    // interpolation size when interpolating, otherwise the encode size.
    // (Using interp_* here in upscale-only mode made GPU decode shrink
    // frames while the encoder still expected full-size raw frames.)
    let (decode_w, decode_h) = if opts.interpolate {
        (interp_w, interp_h)
    } else {
        (encode_w, encode_h)
    };

    clean_stale_shm(&opts.tmp_dir);
    let (frame_fps, frame_duration, frame_count) =
        if opts.duration > 0.0 && opts.fps > 0.0 {
            (opts.fps, opts.duration, (opts.duration * opts.fps).round().max(1.0) as u64)
        } else {
            match probe(&opts.input, Some(opts.ffprobe.clone())) {
                Ok(info) => {
                    let fps = if opts.fps > 0.0 { opts.fps } else { info.fps };
                    let dur = if opts.duration > 0.0 { opts.duration } else { info.duration };
                    let fc = if info.frames > 0 {
                        info.frames
                    } else {
                        (dur * fps).round().max(1.0) as u64
                    };
                    (fps, dur, fc)
                }
                Err(_) => (opts.fps, opts.duration, 0),
            }
        };
    let _ = frame_duration;
    let total_frames = frame_count as f64;
    // 10/16-bit frames are packed/unpacked by Rust threads between the
    // ffmpeg stages (rgba64le) and the bridge, which only works in pipe
    // mode — the shared-memory file path feeds the bridge directly.
    let pipe_format = effective_pipe_format(&opts.model, &opts.bit_depth, opts.interpolate);
    if !pipe_format.is_plain_rgba() && (opts.shm || opts.sequential) {
        emitter.log(format!(
            "[bridge] {}-bit color needs pipe mode — shared memory disabled",
            opts.bit_depth
        ));
    }
    let input_bytes = frame_count * interp_w as u64 * interp_h as u64
        * pipe_format.bridge_bpp as u64;
    let output_bytes = input_bytes * opts.multiplier as u64;

    let full_shm = opts.interpolate && opts.sequential && pipe_format.is_plain_rgba();
    let input_shm = opts.interpolate && opts.shm && !full_shm && frame_count > 0
        && pipe_format.is_plain_rgba();
    let (mut shm_in, mut shm_out) = (String::new(), String::new());
    if full_shm || input_shm {
        let tag = format!(
            "{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
        );
        #[cfg(not(windows))]
        let dir = if cfg!(target_os = "macos") {
            if !opts.tmp_dir.is_empty() {
                PathBuf::from(&opts.tmp_dir)
            } else {
                home()
            }
        } else if !opts.tmp_dir.is_empty() {
            PathBuf::from(&opts.tmp_dir)
        } else {
            PathBuf::from("/dev/shm")
        };
        #[cfg(windows)]
        let dir = if !opts.tmp_dir.is_empty() {
            PathBuf::from(&opts.tmp_dir)
        } else {
            home()
        };
        let candidate_in = dir.join(format!("lsfg-vfi-in-{tag}.raw"));
        let candidate_in_s = candidate_in.to_string_lossy().into_owned();
        let candidate_out = if full_shm {
            dir.join(format!("lsfg-vfi-out-{tag}.raw"))
        } else {
            PathBuf::new()
        };
        let candidate_out_s = if full_shm {
            candidate_out.to_string_lossy().into_owned()
        } else {
            String::new()
        };
        let reserve = |path: &Path, bytes: u64| -> Result<(), String> {
            #[cfg(not(windows))]
            {
                let file = fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(false)
                    .open(path)
                    .map_err(|e| format!("{}: {}", path.display(), e))?;
                file.set_len(bytes).map_err(|e| format!("{}: {}", path.display(), e))
            }
            #[cfg(windows)]
            {
                let _ = bytes;
                fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(path)
                    .map(|_| ())
                    .map_err(|e| format!("{}: {}", path.display(), e))
            }
        };
        let alloc = reserve(&candidate_in, input_bytes)
            .and_then(|_| {
                if full_shm {
                    reserve(&candidate_out, output_bytes)
                } else {
                    Ok(())
                }
            });
        match alloc {
            Ok(()) => {
                shm_in = candidate_in_s;
                shm_out = candidate_out_s;
                emitter.log(format!(
                    "[bridge] shared memory: {} ({} MB in)",
                    if full_shm { "input+output" } else { "input" },
                    input_bytes / 1048576
                ));
            }
            Err(detail) => {
                let _ = fs::remove_file(&candidate_in);
                if full_shm {
                    let _ = fs::remove_file(&candidate_out);
                }
                emitter.log(format!(
                    "[bridge] shared memory allocation failed ({detail}) — using pipes"
                ));
            }
        }
    }

    if opts.advanced_log {
        let mode_label = if !shm_in.is_empty() && !shm_out.is_empty() {
            "shared memory (sequential)"
        } else if !shm_in.is_empty() {
            "shared memory input + pipes"
        } else if opts.interpolate {
            "pipes"
        } else {
            "pipes (upscale only)"
        };
        log_advanced_log(
            emitter, &opts, interp_w, interp_h, encode_w, encode_h,
            frame_fps, frame_count, frame_duration, pipe_format, mode_label,
        );
    }

    let target_fps = if opts.interpolate {
        frame_fps * opts.multiplier as f64
    } else {
        frame_fps
    };
    let model_40 = opts.model == "4.0";
    let mut bridge_args: Vec<String> = vec![
        "--dll".into(), opts.dll.clone(),
        "--width".into(), interp_w.to_string(),
        "--height".into(), interp_h.to_string(),
        "--flow".into(), opts.flow.to_string(),
        "--multiplier".into(), opts.multiplier.to_string(),
        "--model".into(), opts.model.clone(),
        // LSFG 4.0 has no performance mode.
        if opts.performance && !model_40 { "--performance".into() } else { "--no-performance".into() },
        if opts.fp16 { "--fp16".into() } else { "--no-fp16".into() },
    ];
    // Color args exist only in newer bridges and only mean something
    // for model 4.0. Sending them to a 3.1 run breaks older bridges
    // ("Unknown argument: --bit-depth", issue #19), so only pass them
    // when 4.0 is actually selected.
    if model_40 {
        bridge_args.push("--bit-depth".into());
        bridge_args.push(opts.bit_depth.clone());
        bridge_args.push("--color-space".into());
        bridge_args.push(opts.color_space.clone());
        bridge_args.push("--transfer-function".into());
        bridge_args.push(opts.transfer_function.clone());
    }
    if opts.big_pipes {
        bridge_args.push("--big-pipes".into());
    }
    if opts.scene_detect {
        bridge_args.push("--scene-detect".into());
    }
    if opts.advanced_log {
        bridge_args.push("--advanced-log".into());
    }
    if !opts.gpu.is_empty() {
        bridge_args.push("--gpu".into());
        bridge_args.push(opts.gpu.clone());
    }
    if !shm_in.is_empty() {
        bridge_args.push("--shm-in".into());
        bridge_args.push(shm_in.clone());
        bridge_args.push("--frame-count".into());
        bridge_args.push(frame_count.to_string());
        if !shm_out.is_empty() {
            bridge_args.push("--shm-out".into());
            bridge_args.push(shm_out.clone());
        }
    }

    let mut decode_args: Vec<String> = vec![];
    // Software-only codecs (e.g. GIF's palette frames) cannot go
    // through VA-API hwupload ("Function not implemented"); probe the
    // codec and fall back to CPU decode for those.
    let gpu_decode = opts.gpu_decode && cfg!(target_os = "linux") && pipe_format.is_plain_rgba() && {
        match probe(&opts.input, Some(opts.ffprobe.clone())) {
            Ok(info) if info.codec == "gif" || info.pix_fmt == "pal8" => {
                emitter.log(format!(
                    "[bridge] GPU decode unavailable for {} codec; using CPU decode",
                    info.codec
                ));
                false
            }
            _ => true,
        }
    };
    if gpu_decode {
        decode_args.extend([
            "-v".into(), "error".into(), "-y".into(),
            "-hwaccel".into(), "vaapi".into(),
            "-hwaccel_device".into(), "/dev/dri/renderD128".into(),
            "-hwaccel_output_format".into(), "vaapi".into(),
            "-i".into(), opts.input.clone(),
            "-vf".into(), format!("scale_vaapi=w={decode_w}:h={decode_h}:mode=hq,hwdownload,format={}", pipe_format.ffmpeg_fmt),
        ]);
    } else {
        decode_args.extend([
            "-v".into(), "error".into(),
            "-progress".into(), "pipe:2".into(), "-nostats".into(),
            "-stats_period".into(), "0.1".into(),
            "-y".into(), "-i".into(), opts.input.clone(),
        ]);
        let mut filters: Vec<String> = Vec::new();
        if scaled {
            filters.push(format!(
                "scale={decode_w}:{decode_h}:flags={}",
                if interp_h <= 540 { "neighbor" } else { "bicubic" }
            ));
        } else if !opts.interpolate && (decode_w != opts.width || decode_h != opts.height) {
            filters.push(format!("scale={decode_w}:{decode_h}"));
        }
        if !filters.is_empty() {
            decode_args.extend(["-vf".into(), filters.join(",")]);
        }
    }
    decode_args.extend([
        "-f".into(), "rawvideo".into(),
        "-pix_fmt".into(), pipe_format.ffmpeg_fmt.into(),
        if !shm_in.is_empty() { shm_in.clone() } else { "-".into() },
    ]);

    let mut encode_args: Vec<String> = vec![
        "-v".into(), "error".into(),
        "-progress".into(), "pipe:2".into(), "-nostats".into(),
        "-stats_period".into(), "0.1".into(),
    ];
    let is_gif = input_is_gif(&opts.input);
    let (pre_w, pre_h) = if opts.upscale && opts.upscale_to > encode_h {
        upscale_dims(&opts)
    } else {
        (encode_w, encode_h)
    };
    if opts.vaapi && !cfg!(target_os = "macos") && !is_gif && pre_w <= 4096 && pre_h <= 4096 {
        encode_args.extend([
            "-init_hw_device".into(), "vaapi=va:/dev/dri/renderD128".into(),
            "-filter_hw_device".into(), "va".into(),
        ]);
    }
    encode_args.extend([
        "-f".into(), "rawvideo".into(),
        "-pix_fmt".into(), pipe_format.ffmpeg_fmt.into(),
        "-s".into(), format!("{encode_w}x{encode_h}"),
        "-r".into(), format!("{target_fps}"),
        "-i".into(), if !shm_out.is_empty() { shm_out.clone() } else { "-".into() },
    ]);
    if opts.audio && !is_gif {
        encode_args.extend(["-i".into(), opts.input.clone()]);
    }
    // is_gif derived above from the input extension.
    // GIF export: build a palette from the source (first 300 frames at
    // output size) for paletteuse; fall back to direct rgb8 if that
    // fails. Palette path is cleaned up at the end of the run.
    let gif_palette: Option<String> = if is_gif {
        let palette_path = std::env::temp_dir()
            .join(format!("lsfg-vfi-palette-{}.png", std::process::id()));
        let palette_s = palette_path.to_string_lossy().into_owned();
        let (pw, ph) = if opts.upscale && opts.upscale_to > encode_h {
            upscale_dims(&opts)
        } else {
            (encode_w, encode_h)
        };
        let st = command(&opts.ffmpeg)
            .args([
                "-v", "error", "-y",
                "-i", &opts.input,
                "-frames:v", "300",
                "-vf", &format!("scale={pw}:{ph}:flags=lanczos,palettegen=stats_mode=diff"),
                &palette_s,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        match st {
            Ok(s) if s.success() && palette_path.exists() => Some(palette_s),
            _ => {
                emitter.log("[bridge] gif palette generation failed; using direct rgb8 conversion".to_string());
                None
            }
        }
    } else {
        None
    };
    let upscale = upscale_filter(&opts, scaled);
    // VA-API encoders commonly cap at 4096x4096 (e.g. Intel UHD 620
    // reports exactly that); outputs above that (e.g. 8K upscale)
    // must fall back to CPU encode or ffmpeg fails to open the encoder.
    let (enc_out_w, enc_out_h) = if opts.upscale && opts.upscale_to > encode_h {
        upscale_dims(&opts)
    } else {
        (encode_w, encode_h)
    };
    let vaapi_over_limit = enc_out_w > 4096 || enc_out_h > 4096;
    let vaapi_encode = opts.vaapi && !vaapi_over_limit;
    if vaapi_over_limit && opts.vaapi && !is_gif {
        emitter.log(format!(
            "[bridge] output {enc_out_w}x{enc_out_h} exceeds VA-API encode limit (4096); using CPU encode"
        ));
    }
    let gpu_scale = vaapi_encode && opts.gpu_upscale && opts.upscale && opts.upscale_to > 0
        && !cfg!(target_os = "macos");
    // Optional semi-transparent "lsfg-vfi" watermark, burned in on
    // software frames before any hwupload. Missing font/filter means
    // skip with a warning, never fail the encode.
    let watermark_seg = if opts.watermark {
        match find_watermark_font().filter(|_| ffmpeg_has_drawtext(&opts.ffmpeg)) {
            Some(font) => {
                emitter.log("[bridge] watermark: lsfg-vfi (bottom-right)".to_string());
                watermark_segment(&font, encode_h)
            }
            None => {
                emitter.log("[bridge] watermark requested but no usable font/drawtext available; skipping".to_string());
                String::new()
            }
        }
    } else {
        String::new()
    };
    let wm = watermark_seg.as_str();
    let video_filter = if gpu_scale {
        let (w, h) = upscale_dims(&opts);
        format!("{wm}format=nv12,hwupload,scale_vaapi=w={w}:h={h}")
    } else if vaapi_encode && !cfg!(target_os = "macos") {
        format!("{upscale}{wm}format=nv12,hwupload")
    } else {
        format!("{upscale}{wm}format=yuv420p")
    };
    if is_gif {
        let (out_w, out_h) = if opts.upscale && opts.upscale_to > encode_h {
            upscale_dims(&opts)
        } else {
            (encode_w, encode_h)
        };
        let mut gf = String::new();
        if out_w != encode_w || out_h != encode_h {
            gf.push_str(&format!("scale={out_w}:{out_h}:flags=lanczos,"));
        }
        gf.push_str(wm);
        if let Some(p) = &gif_palette {
            // paletteuse takes the palette as a second input stream
            // (input 1; audio is skipped for GIF), so this needs a
            // filter_complex rather than a simple -vf chain.
            encode_args.extend([
                "-i".into(), p.clone(),
            ]);
            encode_args.extend([
                "-filter_complex".into(), format!("[0:v]{gf}paletteuse[vout]"),
                "-map".into(), "[vout]".into(),
                "-c:v".into(), "gif".into(),
                "-loop".into(), "0".into(),
            ]);
        } else {
            gf.push_str("format=rgb8");
            encode_args.extend([
                "-vf".into(), gf,
                "-c:v".into(), "gif".into(),
                "-loop".into(), "0".into(),
            ]);
        }
    } else {
        let enc_opts = if vaapi_over_limit {
        let mut o = opts.clone();
        o.vaapi = false;
        o
    } else {
        opts.clone()
    };
    encode_args.extend(encode_video_args(&enc_opts, &video_filter));
    }
    if opts.audio && !is_gif {
        encode_args.extend([
            "-map".into(), "0:v:0".into(),
            "-map".into(), "1:a:0?".into(),
            "-c:a".into(), "copy".into(),
        ]);
    }
    encode_args.extend(["-y".into(), opts.output.clone()]);

    let preview_stop = Arc::new(AtomicBool::new(false));
    // The preview encoder reads bridge output directly, so it cannot be
    // used with the 10/16-bit packing threads in between. GIF export
    // also skips the preview path (its encode is MP4-oriented).
    if opts.preview && shm_in.is_empty() && pipe_format.is_plain_rgba() && !is_gif {
        let input = if shm_out.is_empty() { "-" } else { shm_out.as_str() };
        encode_args = preview_encode_args(&opts, encode_w, encode_h, target_fps, scaled, input);
        let _ = fs::remove_file(preview_path());
        let stop = Arc::clone(&preview_stop);
        let em = emitter.clone();
        // Poll at the configured preview fps (the old fixed 500ms
        // poll capped visible updates at ~2 fps regardless of the
        // setting). Skip torn reads: a complete JPEG ends in FF D9.
        let preview_fps = if opts.preview_fps == 0 { 15 } else { opts.preview_fps };
        let interval = Duration::from_millis((1000 / preview_fps).max(16) as u64);
        thread::spawn(move || {
            let mut last: Vec<u8> = Vec::new();
            while !stop.load(Ordering::SeqCst) {
                thread::sleep(interval);
                if let Ok(bytes) = fs::read(preview_path()) {
                    let complete = bytes.len() >= 2 && bytes[bytes.len() - 2..] == [0xFF, 0xD9];
                    if complete && !bytes.is_empty() && bytes != last {
                        last = bytes.clone();
                        em.emit(JobEvent::Preview(bytes));
                    }
                }
            }
        });
    }

    let result = (|| -> Result<(), String> {
        if !shm_in.is_empty() && !shm_out.is_empty() {
            // Full shared memory: sequential stages.
            let run_seq = |prog: &str, args: &Vec<String>, prefix: &str| -> Result<(), String> {
                let output = command(prog)
                    .args(args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .output()
                    .map_err(|e| format!("{prefix}: {e}"))?;
                if output.status.success() {
                    Ok(())
                } else {
                    let err = String::from_utf8_lossy(&output.stderr).into_owned();
                    emitter.log(format!("[{prefix}] {err}"));
                    Err(format!("{prefix} exited with {}", output.status))
                }
            };
            run_seq(&opts.ffmpeg, &decode_args, "decode")?;
            run_seq(&opts.bridge, &bridge_args, "bridge")?;
            run_seq(&opts.ffmpeg, &encode_args, "encode")?;
            return Ok(());
        }

        if !shm_in.is_empty() {
            // Input shared memory: decode fills file, bridge streams to encoder.
            let mut decode = command(&opts.ffmpeg).args(&decode_args)
                .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped())
                .spawn().map_err(|e| format!("decode: {e}"))?;
            let mut bridge = command(&opts.bridge).args(&bridge_args)
                .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
                .spawn().map_err(|e| format!("bridge: {e}"))?;
            let mut encode = command(&opts.ffmpeg).args(&encode_args)
                .stdin(Stdio::piped()).stderr(Stdio::piped())
                .spawn().map_err(|e| format!("encode: {e}"))?;
            register_pids(pids, &[&decode, &bridge, &encode]);
            spawn_stderr(&mut decode, emitter.clone(), "decode", total_frames);
            spawn_stderr(&mut bridge, emitter.clone(), "bridge", total_frames);
            spawn_stderr(&mut encode, emitter.clone(), "encode", total_frames);
            let mut bout = bridge.stdout.take().ok_or("bridge stdout missing")?;
            let mut ein = encode.stdin.take().ok_or("encode stdin missing")?;
            let pipe = thread::spawn(move || {
                let _ = copy_buffered(&mut bout, &mut ein);
            });
            let ds = decode.wait().map_err(|e| e.to_string())?;
            let bs = bridge.wait().map_err(|e| e.to_string())?;
            let es = encode.wait().map_err(|e| e.to_string())?;
            let _ = pipe.join();
            if !ds.success() {
                return Err(format!("decode exited with {ds}"));
            }
            if !bs.success() {
                return Err(format!("bridge exited with {bs}"));
            }
            if !es.success() {
                return Err(format!("encode exited with {es}"));
            }
            return Ok(());
        }

        // Pipe mode: decode -> bridge -> encode (or decode -> encode).
        let mut decode = command(&opts.ffmpeg).args(&decode_args)
            .stdout(Stdio::piped()).stderr(Stdio::piped())
            .spawn().map_err(|e| format!("ffmpeg decode: {e}"))?;

        if !opts.interpolate {
            let mut encode = command(&opts.ffmpeg)
                .args(&encode_args)
                .stdin(Stdio::piped()).stderr(Stdio::piped())
                .spawn().map_err(|e| format!("encode: {e}"))?;
            register_pids(pids, &[&decode, &encode]);
            spawn_stderr(&mut decode, emitter.clone(), "decode", total_frames);
            spawn_stderr(&mut encode, emitter.clone(), "upscale", total_frames);
            let mut dout = decode.stdout.take().ok_or("decode stdout missing")?;
            let mut ein = encode.stdin.take().ok_or("encode stdin missing")?;
            let pipe_emitter = emitter.clone();
            let frame_bytes = (encode_w as usize)
                .saturating_mul(encode_h as usize)
                .saturating_mul(4);
            let pipe = thread::spawn(move || {
                copy_frames_counted(
                    &mut dout,
                    &mut ein,
                    frame_bytes,
                    &pipe_emitter,
                    total_frames,
                    "upscale",
                )
            });
            let ds = decode.wait().map_err(|e| e.to_string())?;
            let es = encode.wait().map_err(|e| e.to_string())?;
            let pipe_result = pipe.join().unwrap_or_else(|_| Err("upscale pipe thread panicked".to_string()));
            if let Err(e) = pipe_result {
                return Err(format!("decode->encode pipe failed: {e}"));
            }
            if !ds.success() {
                return Err(format!("decode exited with {ds}"));
            }
            if !es.success() {
                return Err(format!("encode exited with {es}"));
            }
            return Ok(());
        }

        let mut bridge = command(&opts.bridge).args(&bridge_args)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
            .spawn().map_err(|e| format!("bridge: {e}"))?;
        let mut encode = command(&opts.ffmpeg).args(&encode_args)
            .stdin(Stdio::piped()).stderr(Stdio::piped())
            .spawn().map_err(|e| format!("encode: {e}"))?;
        register_pids(pids, &[&decode, &bridge, &encode]);
        spawn_stderr(&mut decode, emitter.clone(), "decode", total_frames);
        spawn_stderr(&mut bridge, emitter.clone(), "bridge", total_frames);
        spawn_stderr(&mut encode, emitter.clone(), "encode", total_frames);

        let mut dout = decode.stdout.take().ok_or("decode stdout missing")?;
        let mut bin = bridge.stdin.take().ok_or("bridge stdin missing")?;
        let convert = pipe_format.convert;
        let pixels = interp_w as usize * interp_h as usize;
        let pipe1 = thread::spawn(move || {
            if convert == PipeConvert::None {
                let _ = copy_buffered(&mut dout, &mut bin);
            } else {
                let _ = copy_frames_pack(&mut dout, &mut bin, pixels, convert);
            }
        });
        let mut bout = bridge.stdout.take().ok_or("bridge stdout missing")?;
        let mut ein = encode.stdin.take().ok_or("encode stdin missing")?;
        let pipe2 = thread::spawn(move || {
            if convert == PipeConvert::None {
                let _ = copy_buffered(&mut bout, &mut ein);
            } else {
                let _ = copy_frames_unpack(&mut bout, &mut ein, pixels, convert);
            }
        });
        let ds = decode.wait().map_err(|e| e.to_string())?;
        let bs = bridge.wait().map_err(|e| e.to_string())?;
        let es = encode.wait().map_err(|e| e.to_string())?;
        let _ = pipe1.join();
        let _ = pipe2.join();
        if !ds.success() {
            return Err(format!("decode exited with {ds}"));
        }
        if !bs.success() {
            return Err(format!("bridge exited with {bs}"));
        }
        if !es.success() {
            return Err(format!("encode exited with {es}"));
        }
        Ok(())
    })();

    preview_stop.store(true, Ordering::SeqCst);
    if let Ok(mut guard) = pids.lock() {
        guard.clear();
    }
    let _ = fs::remove_file(&shm_in);
    let _ = fs::remove_file(&shm_out);
    if let Some(p) = &gif_palette {
        let _ = fs::remove_file(p);
    }
    result
}

#[derive(Clone)]
struct BenchOpts {
    input: String,
    dll: String,
    bridge: String,
    ffmpeg: String,
    width: u32,
    height: u32,
    fps: f64,
    multiplier: u32,
    model: String,
    bit_depth: String,
    color_space: String,
    transfer_function: String,
    performance: bool,
    fp16: bool,
    vaapi: bool,
    gpu_upscale: bool,
    shm: bool,
    sequential: bool,
    low_mem: bool,
    upscale: bool,
    upscale_to: u32,
    seconds: f64,
}

fn wait_child_timeout(
    child: &mut Child,
    label: &str,
    stop: &AtomicBool,
) -> Result<std::process::ExitStatus, String> {
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        if stop.load(Ordering::SeqCst) {
            let _ = child.kill();
            return Err("cancelled".to_string());
        }
        if let Some(s) = child.try_wait().map_err(|e| e.to_string())? {
            return Ok(s);
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            return Err(format!("{label} timed out"));
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn clear_pids(pids: &Pids) {
    if let Ok(mut guard) = pids.lock() {
        guard.clear();
    }
}

#[allow(clippy::too_many_arguments)] // one param per trial dimension
fn bench_one(opts: &BenchOpts, height: u32, flow: f64, low_mem: bool,
             performance: bool, gpu_upscale: bool, mode: BenchMode,
             index: usize, pids: &Pids, stop: &Arc<AtomicBool>) -> Result<BenchResult, String> {
    if stop.load(Ordering::SeqCst) {
        return Err("cancelled".to_string());
    }
    let ih = if height > 0 && height < opts.height {
        height - height % 2
    } else {
        opts.height
    };
    let iw = if ih == opts.height {
        opts.width
    } else {
        ((opts.width as f64 * ih as f64 / opts.height.max(1) as f64).round() as u32) / 2 * 2
    };
    let scaled = ih != opts.height;
    // Encode target: source dims, or the user's Upscale-to size when
    // upscale is selected, so bench encode timing matches real runs.
    let (enc_w, enc_h) = if opts.upscale && opts.upscale_to > ih {
        let uh = opts.upscale_to - opts.upscale_to % 2;
        let uw = ((opts.width as f64 * uh as f64 / opts.height.max(1) as f64).round() as u32) / 2 * 2;
        (uw, uh)
    } else {
        (opts.width, opts.height)
    };
    let enc_scaled = enc_w != iw || enc_h != ih;
    let out_fps = opts.fps * opts.multiplier as f64;
    let pipe_format = effective_pipe_format(&opts.model, &opts.bit_depth, true);
    let out = std::env::temp_dir().join(format!("lsfg-vfi-bench-{}-{index}.mp4", std::process::id()));
    let out_s = out.to_string_lossy().into_owned();
    let shm_in = std::env::temp_dir().join(format!("lsfg-vfi-bench-{}-{index}-in.raw", std::process::id()));
    let shm_out = std::env::temp_dir().join(format!("lsfg-vfi-bench-{}-{index}-out.raw", std::process::id()));
    let shm_in_s = shm_in.to_string_lossy().into_owned();
    let shm_out_s = shm_out.to_string_lossy().into_owned();
    let frame_bytes = iw as usize * ih as usize * pipe_format.ffmpeg_bpp;

    let mut dargs: Vec<String> = vec![
        "-v".into(), "error".into(),
        "-t".into(), opts.seconds.to_string(),
        "-i".into(), opts.input.clone(),
    ];
    if scaled {
        dargs.extend([
            "-vf".into(),
            format!("scale={iw}:{ih}:flags={}", if ih <= 540 { "neighbor" } else { "bicubic" }),
        ]);
    }
    // Decode always writes rawvideo to stdout; in SHM modes the bench
    // redirects that stdout to the input file (the main pipeline's
    // filename-output form would need -y and a second open of the file).
    dargs.extend(["-f".into(), "rawvideo".into(), "-pix_fmt".into(), pipe_format.ffmpeg_fmt.into(), "-".into()]);

    let mut bargs: Vec<String> = vec![
        "--dll".into(), opts.dll.clone(),
        "--width".into(), iw.to_string(),
        "--height".into(), ih.to_string(),
        "--flow".into(), flow.to_string(),
        "--multiplier".into(), opts.multiplier.to_string(),
        "--model".into(), opts.model.clone(),
        // LSFG 4.0 has no performance mode. Otherwise the trial's
        // performance setting (swept in the Options phase) applies.
        if opts.model == "4.0" || !performance { "--no-performance".into() } else { "--performance".into() },
        // FP16 lives in Advanced/Experimental: not swept, but respect
        // the user's current setting so the timing matches their runs.
        if opts.fp16 { "--fp16".into() } else { "--no-fp16".into() },
        // Note: no --advanced-log here — bench metrics parse the
        // rounded Done/timing lines fine, and older bridges reject
        // unknown arguments outright (issue #19).
    ];
    if opts.model == "4.0" {
        bargs.push("--bit-depth".into());
        bargs.push(opts.bit_depth.clone());
        bargs.push("--color-space".into());
        bargs.push(opts.color_space.clone());
        bargs.push("--transfer-function".into());
        bargs.push(opts.transfer_function.clone());
    }

    let mut eargs: Vec<String> = vec![
        "-v".into(), "error".into(),
        // Progress on stderr: final block's speed/out_time give an
        // encode-only throughput (see encode_fps below).
        "-progress".into(), "pipe:2".into(), "-nostats".into(),
        "-f".into(), "rawvideo".into(), "-pix_fmt".into(), pipe_format.ffmpeg_fmt.into(),
        "-s".into(), format!("{iw}x{ih}"),
        "-r".into(), out_fps.to_string(),
        "-i".into(), if mode == BenchMode::FullShm { shm_out_s.clone() } else { "-".into() },
    ];
    if cfg!(target_os = "macos") {
        eargs.extend([
            "-vf".into(),
            if enc_scaled {
                format!("scale={enc_w}:{enc_h}:flags=lanczos,format=yuv420p")
            } else {
                "format=yuv420p".into()
            },
            "-c:v".into(), "h264_videotoolbox".into(),
            "-allow_sw".into(), "1".into(),
        ]);
    } else if cfg!(windows) || !opts.vaapi {
        // Software encode when VA-API is off (or unavailable): respect
        // the user's Options setting instead of forcing GPU encode.
        eargs.extend([
            "-vf".into(),
            if enc_scaled {
                format!("scale={enc_w}:{enc_h}:flags=lanczos,format=yuv420p")
            } else {
                "format=yuv420p".into()
            },
            "-c:v".into(), "libx264".into(),
            "-preset".into(), "ultrafast".into(),
            "-crf".into(), "18".into(),
        ]);
    } else {
        eargs.extend([
            "-init_hw_device".into(), "vaapi=va:/dev/dri/renderD128".into(),
            "-filter_hw_device".into(), "va".into(),
            "-vf".into(), if gpu_upscale && enc_scaled {
                format!("format=nv12,hwupload,scale_vaapi=w={enc_w}:h={enc_h}")
            } else if enc_scaled {
                format!("scale={enc_w}:{enc_h}:flags=lanczos,format=nv12,hwupload")
            } else {
                "format=nv12,hwupload".to_string()
            },
            "-c:v".into(), "h264_vaapi".into(), "-qp".into(), "20".into(),
        ]);
        if low_mem {
            eargs.extend(["-low_power".into(), "1".into()]);
        }
    }
    eargs.extend(["-y".into(), out_s]);

    let started = Instant::now();
    let pixels = iw as usize * ih as usize;
    let convert = pipe_format.convert;
    let spawn_enc_log = |encode: &mut Child| {
        encode.stderr.take().map(|mut serr| {
            thread::spawn(move || {
                let mut s = String::new();
                let _ = serr.read_to_string(&mut s);
                s
            })
        })
    };
    let (ds, bs, es, log, enc_log) = if mode == BenchMode::Pipes {
        let mut decode = command(&opts.ffmpeg).args(&dargs)
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()
            .map_err(|e| format!("decode: {e}"))?;
        let mut bridge = command(&opts.bridge).args(&bargs)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()
            .map_err(|e| format!("bridge: {e}"))?;
        let mut encode = command(&opts.ffmpeg).args(&eargs)
            .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()
            .map_err(|e| format!("encode: {e}"))?;
        let enc_log_thread = spawn_enc_log(&mut encode);
        register_pids(pids, &[&decode, &bridge, &encode]);

        let mut dout = decode.stdout.take().ok_or("decode stdout missing")?;
        let mut bin = bridge.stdin.take().ok_or("bridge stdin missing")?;
        let in_pipe = thread::spawn(move || {
            if convert == PipeConvert::None {
                let _ = copy_buffered(&mut dout, &mut bin);
            } else {
                let _ = copy_frames_pack(&mut dout, &mut bin, pixels, convert);
            }
        });
        let mut bout = bridge.stdout.take().ok_or("bridge stdout missing")?;
        let mut ein = encode.stdin.take().ok_or("encode stdin missing")?;
        let out_pipe = thread::spawn(move || {
            if convert == PipeConvert::None {
                let _ = copy_buffered(&mut bout, &mut ein);
            } else {
                let _ = copy_frames_unpack(&mut bout, &mut ein, pixels, convert);
            }
        });

        let mut berr = bridge.stderr.take().ok_or("bridge stderr missing")?;
        let log_thread = thread::spawn(move || {
            let mut log = String::new();
            let _ = berr.read_to_string(&mut log);
            log
        });

        let deadline = Instant::now() + Duration::from_secs(180);
        let (ds, bs, es) = loop {
            if stop.load(Ordering::SeqCst) {
                let _ = decode.kill();
                let _ = bridge.kill();
                let _ = encode.kill();
                clear_pids(pids);
                return Err("cancelled".to_string());
            }
            let ds = decode.try_wait().map_err(|e| e.to_string())?;
            let bs = bridge.try_wait().map_err(|e| e.to_string())?;
            let es = encode.try_wait().map_err(|e| e.to_string())?;
            if let (Some(ds), Some(bs), Some(es)) = (ds, bs, es) {
                break (ds, bs, es);
            }
            if es.is_some() {
                let _ = decode.kill();
                let _ = bridge.kill();
                let _ = encode.kill();
                let early = log_thread.join().unwrap_or_default();
                return Err(format!(
                    "benchmark pipeline stopped early (decode {}, bridge {}, encode {}): {}",
                    ds.is_some(), bs.is_some(), es.is_some(), early.trim()
                ));
            }
            if Instant::now() > deadline {
                let _ = decode.kill();
                let _ = bridge.kill();
                let _ = encode.kill();
                return Err(format!(
                    "benchmark pipeline timed out (decode {}, bridge {}, encode {})",
                    ds.is_some(), bs.is_some(), es.is_some()
                ));
            }
            thread::sleep(Duration::from_millis(50));
        };
        let log = log_thread.join().unwrap_or_default();
        let enc_log = enc_log_thread
            .map(|t| t.join().unwrap_or_default())
            .unwrap_or_default();
        let _ = in_pipe.join();
        let _ = out_pipe.join();
        (ds, bs, es, log, enc_log)
    } else {
        // SHM modes: decode to the input file first (like the main
        // pipeline), then run the bridge from it. Plain RGBA only —
        // callers never select these modes for 10/16-bit pipe formats.
        let shm_file = fs::File::create(&shm_in)
            .map_err(|e| format!("shm input create: {e}"))?;
        let mut decode = command(&opts.ffmpeg).args(&dargs)
            .stdin(Stdio::null()).stdout(Stdio::from(shm_file)).stderr(Stdio::null()).spawn()
            .map_err(|e| format!("decode: {e}"))?;
        register_pids(pids, &[&decode]);
        let ds0 = wait_child_timeout(&mut decode, "decode", stop)?;
        let nframes = fs::metadata(&shm_in)
            .map(|m| m.len() / frame_bytes.max(1) as u64)
            .unwrap_or(0);
        if nframes == 0 {
            let _ = fs::remove_file(&shm_in);
            return Err("benchmark decode produced no frames for shm mode".to_string());
        }
        bargs.push("--shm-in".into());
        bargs.push(shm_in_s.clone());
        bargs.push("--frame-count".into());
        bargs.push(nframes.to_string());
        if mode == BenchMode::FullShm {
            bargs.push("--shm-out".into());
            bargs.push(shm_out_s.clone());
            let mut bridge = command(&opts.bridge).args(&bargs)
                .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()
                .map_err(|e| format!("bridge: {e}"))?;
            let mut berr = bridge.stderr.take().ok_or("bridge stderr missing")?;
            let log_thread = thread::spawn(move || {
                let mut s = String::new();
                let _ = berr.read_to_string(&mut s);
                s
            });
            register_pids(pids, &[&bridge]);
            let bs0 = wait_child_timeout(&mut bridge, "bridge", stop)?;
            let log = log_thread.join().unwrap_or_default();
            let mut encode = command(&opts.ffmpeg).args(&eargs)
                .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()
                .map_err(|e| format!("encode: {e}"))?;
            let enc_log_thread = spawn_enc_log(&mut encode);
            register_pids(pids, &[&encode]);
            let es0 = wait_child_timeout(&mut encode, "encode", stop)?;
            let enc_log = enc_log_thread
                .map(|t| t.join().unwrap_or_default())
                .unwrap_or_default();
            (ds0, bs0, es0, log, enc_log)
        } else {
            let mut bridge = command(&opts.bridge).args(&bargs)
                .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()
                .map_err(|e| format!("bridge: {e}"))?;
            let mut encode = command(&opts.ffmpeg).args(&eargs)
                .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()
                .map_err(|e| format!("encode: {e}"))?;
            let enc_log_thread = spawn_enc_log(&mut encode);
            let mut berr = bridge.stderr.take().ok_or("bridge stderr missing")?;
            let log_thread = thread::spawn(move || {
                let mut s = String::new();
                let _ = berr.read_to_string(&mut s);
                s
            });
            let mut bout = bridge.stdout.take().ok_or("bridge stdout missing")?;
            let mut ein = encode.stdin.take().ok_or("encode stdin missing")?;
            let out_pipe = thread::spawn(move || {
                let _ = copy_buffered(&mut bout, &mut ein);
            });
            register_pids(pids, &[&bridge, &encode]);
            let bs0 = wait_child_timeout(&mut bridge, "bridge", stop)?;
            let es0 = wait_child_timeout(&mut encode, "encode", stop)?;
            let _ = out_pipe.join();
            let log = log_thread.join().unwrap_or_default();
            let enc_log = enc_log_thread
                .map(|t| t.join().unwrap_or_default())
                .unwrap_or_default();
            (ds0, bs0, es0, log, enc_log)
        }
    };
    let secs = started.elapsed().as_secs_f64().max(0.001);
    let _ = fs::remove_file(&out);
    let _ = fs::remove_file(&shm_in);
    let _ = fs::remove_file(&shm_out);
    if !ds.success() || !bs.success() || !es.success() {
        return Err(format!(
            "benchmark pipeline failed (decode {ds}, bridge {bs}, encode {es}): {}",
            log.trim()
        ));
    }
    // Prefer the bridge's own numbers over wall-clock: its "Done" line
    // excludes process spawn / Vulkan init, and its [timing] line reports
    // generation time per generated frame — the quantity the sweep is
    // actually choosing settings for. Wall-clock (decode+encode+spawn
    // included) is only a fallback.
    let mut out_frames: Option<u64> = None;
    let mut bridge_secs: Option<f64> = None;
    let mut generate_ms: Option<f64> = None;
    for line in log.lines() {
        if line.contains("Done:") && line.contains("output frames") {
            out_frames = line
                .split(", ")
                .nth(1)
                .and_then(|s| s.split_whitespace().next())
                .and_then(|s| s.parse::<u64>().ok())
                .or(out_frames);
            if let Some(pos) = line.rfind("output frames in ") {
                bridge_secs = line[pos + "output frames in ".len()..]
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<f64>().ok())
                    .or(bridge_secs);
            }
        }
        if line.contains("[timing]") {
            if let Some(pos) = line.find("generate ") {
                if let Some(v) = line[pos + "generate ".len()..]
                    .split('m')
                    .next()
                    .and_then(|s| s.trim().parse::<f64>().ok())
                {
                    generate_ms = Some(v);
                }
            }
        }
    }
    let out_frames = out_frames
        .unwrap_or_else(|| (opts.fps * opts.seconds * opts.multiplier as f64).round() as u64);
    let fps = match bridge_secs {
        Some(s) if s > 0.0 => out_frames as f64 / s,
        _ => out_frames as f64 / secs,
    };
    // Encode-only throughput from ffmpeg's final progress block:
    // encode wall time = media time / speed. 0.0 if unreported.
    let mut encode_fps = 0.0f64;
    {
        let mut speed: Option<f64> = None;
        let mut out_time_ms: Option<f64> = None;
        for line in enc_log.lines() {
            if let Some(v) = line.strip_prefix("speed=") {
                speed = v.trim_end_matches('x').trim().parse::<f64>().ok().or(speed);
            } else if let Some(v) = line.strip_prefix("out_time_ms=") {
                out_time_ms = v.trim().parse::<f64>().ok().or(out_time_ms);
            }
        }
        if let (Some(sp), Some(ms)) = (speed, out_time_ms) {
            if sp > 0.0 && ms > 0.0 {
                let encode_wall = (ms / 1_000_000.0) / sp;
                if encode_wall > 0.0 {
                    encode_fps = out_frames as f64 / encode_wall;
                }
            }
        }
    }
    clear_pids(pids);
    Ok(BenchResult {
        height,
        flow,
        low_mem,
        fps,
        generate_ms: generate_ms.unwrap_or(0.0),
        performance,
        encode_fps,
        gpu_upscale,
        shm: mode != BenchMode::Pipes,
        mode,
        wall_fps: out_frames as f64 / secs,
    })
}

/// Upscale-only mode (Interpolate off): there is no generation stage,
/// so bench the decode -> upscale -> encode pipe directly and pick the
/// faster GPU-upscale setting. The interpolation sweep would otherwise
/// silently benchmark a mode the user is not running.
fn bench_upscale_only(
    opts: &RunOptions,
    emitter: &Emitter,
    pids: &Pids,
    stop: &Arc<AtomicBool>,
) -> Result<Vec<BenchResult>, String> {
    let (uw, uh) = if opts.upscale && opts.upscale_to > opts.height {
        let uh = opts.upscale_to - opts.upscale_to % 2;
        let uw = ((opts.width as f64 * uh as f64 / opts.height.max(1) as f64).round() as u32) / 2 * 2;
        (uw, uh)
    } else {
        (opts.width, opts.height)
    };
    let seconds = 3.0f64;
    let expected_frames = (opts.fps * seconds).round() as u64;
    let mut trials: Vec<bool> = vec![opts.gpu_upscale];
    if opts.vaapi && cfg!(target_os = "linux") && uw <= 4096 && uh <= 4096 {
        trials.push(!opts.gpu_upscale);
    }
    let mut best: Option<BenchResult> = None;
    for (i, gpu_upscale) in trials.iter().enumerate() {
        if stop.load(Ordering::SeqCst) {
            clear_pids(pids);
            return Err("cancelled".to_string());
        }
        let gpu_upscale = *gpu_upscale;
        let out = std::env::temp_dir()
            .join(format!("lsfg-vfi-bench-upscale-{}-{i}.mp4", std::process::id()));
        let out_s = out.to_string_lossy().into_owned();
        let dargs: Vec<String> = vec![
            "-v".into(), "error".into(),
            "-t".into(), seconds.to_string(),
            "-i".into(), opts.input.clone(),
            "-f".into(), "rawvideo".into(), "-pix_fmt".into(), "rgba".into(), "-".into(),
        ];
        let mut eargs: Vec<String> = vec![
            "-v".into(), "error".into(),
            "-progress".into(), "pipe:2".into(), "-nostats".into(),
        ];
        if opts.vaapi && !cfg!(target_os = "macos") && !cfg!(windows) && uw <= 4096 && uh <= 4096 {
            eargs.extend([
                "-init_hw_device".into(), "vaapi=va:/dev/dri/renderD128".into(),
                "-filter_hw_device".into(), "va".into(),
            ]);
        }
        eargs.extend([
            "-f".into(), "rawvideo".into(), "-pix_fmt".into(), "rgba".into(),
            "-s".into(), format!("{}x{}", opts.width, opts.height),
            "-r".into(), opts.fps.to_string(),
            "-i".into(), "-".into(),
        ]);
        let enc_scaled = uw != opts.width || uh != opts.height;
        if opts.vaapi && cfg!(target_os = "linux") && uw <= 4096 && uh <= 4096 {
            let filter = if gpu_upscale && enc_scaled {
                format!("format=nv12,hwupload,scale_vaapi=w={uw}:h={uh}")
            } else if enc_scaled {
                format!("scale={uw}:{uh}:flags=lanczos,format=nv12,hwupload")
            } else {
                "format=nv12,hwupload".to_string()
            };
            eargs.extend(["-vf".into(), filter, "-c:v".into(), "h264_vaapi".into(), "-qp".into(), "20".into()]);
            if opts.low_mem {
                eargs.extend(["-low_power".into(), "1".into()]);
            }
        } else if cfg!(target_os = "macos") {
            let filter = if enc_scaled {
                format!("scale={uw}:{uh}:flags=lanczos,format=yuv420p")
            } else {
                "format=yuv420p".to_string()
            };
            eargs.extend(["-vf".into(), filter, "-c:v".into(), "h264_videotoolbox".into(), "-allow_sw".into(), "1".into()]);
        } else {
            let filter = if enc_scaled {
                format!("scale={uw}:{uh}:flags=lanczos,format=yuv420p")
            } else {
                "format=yuv420p".to_string()
            };
            eargs.extend(["-vf".into(), filter, "-c:v".into(), "libx264".into(), "-preset".into(), "ultrafast".into(), "-crf".into(), "18".into()]);
        }
        eargs.extend(["-y".into(), out_s]);

        let started = Instant::now();
        let mut decode = command(&opts.ffmpeg).args(&dargs)
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()
            .map_err(|e| format!("decode: {e}"))?;
        let mut encode = command(&opts.ffmpeg).args(&eargs)
            .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()
            .map_err(|e| format!("encode: {e}"))?;
        let enc_log_thread = encode.stderr.take().map(|mut serr| {
            thread::spawn(move || {
                let mut s = String::new();
                let _ = serr.read_to_string(&mut s);
                s
            })
        });
        register_pids(pids, &[&decode, &encode]);
        let mut dout = decode.stdout.take().ok_or("decode stdout missing")?;
        let mut ein = encode.stdin.take().ok_or("encode stdin missing")?;
        let frame_bytes = opts.width as usize * opts.height as usize * 4;
        let pipe_emitter = emitter.clone();
        let total = seconds * opts.fps;
        let pipe = thread::spawn(move || {
            copy_frames_counted(&mut dout, &mut ein, frame_bytes, &pipe_emitter, total, "upscale")
        });
        let ds = decode.wait().map_err(|e| e.to_string())?;
        let es = encode.wait().map_err(|e| e.to_string())?;
        let pipe_result = pipe.join().unwrap_or_else(|_| Err("upscale pipe thread panicked".to_string()));
        let enc_log = enc_log_thread
            .map(|t| t.join().unwrap_or_default())
            .unwrap_or_default();
        let secs = started.elapsed().as_secs_f64().max(0.001);
        let _ = fs::remove_file(&out);
        clear_pids(pids);
        if stop.load(Ordering::SeqCst) {
            return Err("cancelled".to_string());
        }
        if let Err(e) = pipe_result {
            emitter.log(format!("[bench] upscale-only gpuUp={} FAILED ({e}); continuing", if gpu_upscale { "on" } else { "off" }));
            continue;
        }
        if !ds.success() || !es.success() {
            emitter.log(format!("[bench] upscale-only gpuUp={} FAILED (decode {ds}, encode {es}); continuing", if gpu_upscale { "on" } else { "off" }));
            continue;
        }
        let wall_fps = expected_frames as f64 / secs;
        let mut encode_fps = 0.0f64;
        {
            let mut speed: Option<f64> = None;
            let mut out_time_ms: Option<f64> = None;
            for line in enc_log.lines() {
                if let Some(v) = line.strip_prefix("speed=") {
                    speed = v.trim_end_matches('x').trim().parse::<f64>().ok().or(speed);
                } else if let Some(v) = line.strip_prefix("out_time_ms=") {
                    out_time_ms = v.trim().parse::<f64>().ok().or(out_time_ms);
                }
            }
            if let (Some(sp), Some(ms)) = (speed, out_time_ms) {
                if sp > 0.0 && ms > 0.0 {
                    let encode_wall = (ms / 1_000_000.0) / sp;
                    if encode_wall > 0.0 {
                        encode_fps = expected_frames as f64 / encode_wall;
                    }
                }
            }
        }
        emitter.log(format!(
            "[bench] upscale-only gpuUp={} -> {:.1} fps wall (enc {:.1} fps, target {}x{})",
            if gpu_upscale { "on" } else { "off" }, wall_fps, encode_fps, uw, uh
        ));
        let r = BenchResult {
            height: 0,
            flow: opts.flow as f64,
            low_mem: opts.low_mem,
            fps: wall_fps,
            generate_ms: 0.0,
            performance: opts.performance,
            encode_fps,
            gpu_upscale,
            shm: false,
            mode: BenchMode::Pipes,
            wall_fps,
        };
        if best.as_ref().map(|b| r.wall_fps > b.wall_fps).unwrap_or(true) {
            best = Some(r);
        }
    }
    match best {
        Some(r) => Ok(vec![r]),
        None => Err("upscale-only benchmark failed (all trials)".into()),
    }
}

pub fn run_benchmark(opts: RunOptions, tier: String, emitter: Emitter, pids: Pids, stop: Arc<AtomicBool>) {
    let result = (|| -> Result<Vec<BenchResult>, String> {
        let mut required = vec![("input", opts.input.as_str())];
        if opts.interpolate {
            required.push(("DLL", opts.dll.as_str()));
            required.push(("bridge", opts.bridge.as_str()));
        }
        for (name, path) in required {
            if !exists(path) {
                return Err(format!("{name} not found: {path}"));
            }
        }
        if opts.width == 0 || opts.height == 0 || opts.fps <= 0.0 {
            return Err("probe the video first".into());
        }
        if !opts.interpolate {
            emitter.log("[bench] Interpolate is off: benchmarking upscale-only mode".to_string());
            return bench_upscale_only(&opts, &emitter, &pids, &stop);
        }
        let bo = BenchOpts {
            input: opts.input.clone(),
            dll: opts.dll.clone(),
            bridge: opts.bridge.clone(),
            ffmpeg: opts.ffmpeg.clone(),
            width: opts.width,
            height: opts.height,
            fps: opts.fps,
            multiplier: opts.multiplier,
            model: opts.model.clone(),
            bit_depth: opts.bit_depth.clone(),
            color_space: opts.color_space.clone(),
            transfer_function: opts.transfer_function.clone(),
            performance: opts.performance,
            fp16: opts.fp16,
            vaapi: opts.vaapi,
            gpu_upscale: opts.gpu_upscale,
            shm: opts.shm,
            sequential: opts.sequential,
            // LowMem is not swept: on Linux it is effectively always on
            // (see run_options), so bench at the user's effective value.
            low_mem: opts.low_mem,
            upscale: opts.upscale,
            upscale_to: opts.upscale_to,
            seconds: 3.0,
        };
        // Base pipeline mode for the grid: respect the user's SHM /
        // sequential settings (plain formats only, like the main
        // pipeline). Flip trials below vary it at the fastest config.
        let base_mode = if !effective_pipe_format(&bo.model, &bo.bit_depth, true).is_plain_rgba() {
            BenchMode::Pipes
        } else if bo.sequential {
            BenchMode::FullShm
        } else if bo.shm {
            BenchMode::InputShm
        } else {
            BenchMode::Pipes
        };
        // Tier selection is relative to measured performance, not fixed
        // resolution/flow floors (which were tuned for a weak iGPU):
        // a config "meets realtime" if its measured output fps reaches
        // the required fps (source fps x multiplier). Auto/quality
        // then pick the highest-quality config that meets realtime, so
        // stronger GPUs keep full resolution/high flow automatically.
        let target_fps = opts.fps * opts.multiplier as f64;
        // Performance mode trades quality for speed, so the quality
        // tier must never run (or apply) it, whatever the checkbox says.
        let sweep_performance = tier.as_str() != "quality" && bo.performance;
        // Warmup: first bridge start eats shader/context setup that would
        // otherwise be charged to whichever combo runs first. Discarded.
        emitter.log("[bench] warmup (discarded)...".to_string());
        {
            let mut warm = bo.clone();
            warm.seconds = 1.0;
            match bench_one(&warm, 480, 0.5, warm.low_mem, warm.performance, warm.gpu_upscale, base_mode, 9999, &pids, &stop) {
                Ok(_) => emitter.log("[bench] warmup done".to_string()),
                Err(e) => emitter.log(format!("[bench] warmup failed ({e}); continuing")),
            }
        }
        // Dedupe heights that resolve to the same process height for this
        // source (e.g. 720 and full on a 720p video are the same trial).
        let mut heights: Vec<u32> = Vec::new();
        let mut seen_ih: Vec<u32> = Vec::new();
        for h in [480u32, 540, 720, 0] {
            let ih = if h > 0 && h < opts.height { h - h % 2 } else { opts.height };
            if !seen_ih.contains(&ih) {
                seen_ih.push(ih);
                heights.push(if ih == opts.height { 0 } else { h });
            }
        }
        let flows = [0.25f64, 0.5, 0.75, 1.0];
        // Planned trials: sweep + perf flip + gpu-upscale/shm flips + re-checks (up to 4).
        let total_trials = (heights.len() * flows.len() + 7) as f64;
        let mut done_trials = 0usize;
        let mut report = |emitter: &Emitter| {
            done_trials += 1;
            emitter.progress(done_trials as f64 / total_trials);
        };
        let label = |r: &BenchResult| {
            format!(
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
            )
        };
        let mut results: Vec<BenchResult> = Vec::new();
        let mut index = 0usize;
        for height in &heights {
            for flow in flows {
                if stop.load(Ordering::SeqCst) {
                    return Err("cancelled".to_string());
                }
                match bench_one(&bo, *height, flow, bo.low_mem, sweep_performance, bo.gpu_upscale, base_mode, index, &pids, &stop) {
                    Ok(r) => {
                        emitter.log(label(&r));
                        results.push(r);
                    }
                    Err(e) => emitter.log(format!(
                        "[bench] {}p flow={} FAILED ({e}); continuing",
                        if *height == 0 { "full".to_string() } else { height.to_string() },
                        flow
                    )),
                }
                report(&emitter);
                index += 1;
            }
        }
        // Options phase: Performance mode is the one main-section
        // performance toggle (Options card) not covered by the grid
        // above. Try the opposite setting at the fastest measured
        // config so far (3.1 only; 4.0 has no performance mode).
        // Preference settings (multiplier, model, color, upscale,
        // audio, scene-detect, SHM, preview) and the Advanced card
        // (FP16, GPU decode, big pipes, custom GPU) are not swept.
        if bo.model != "4.0" && tier.as_str() != "quality" {
            if let Some(fastest) = results
                .iter()
                .max_by(|a, b| a.fps.partial_cmp(&b.fps).unwrap_or(std::cmp::Ordering::Equal))
                .cloned()
            {
                let alt = !fastest.performance;
                if stop.load(Ordering::SeqCst) {
                    return Err("cancelled".to_string());
                }
                match bench_one(&bo, fastest.height, fastest.flow, fastest.low_mem, alt, fastest.gpu_upscale, fastest.mode, index, &pids, &stop) {
                    Ok(r2) => {
                        emitter.log(label(&r2));
                        results.push(r2);
                    }
                    Err(e) => emitter.log(format!(
                        "[bench] performance={} trial FAILED ({e}); continuing",
                        if alt { "on" } else { "off" }
                    )),
                }
                report(&emitter);
                index += 1;
            }
        }
        // Options phase 2: flip GPU upscale and shared-memory mode at
        // the fastest measured config. GPU upscale only affects the
        // encode stage (judged via wall/encode fps in the pick
        // tiebreaks); SHM affects decode/bridge overlap (wall fps).
        // Sequential full-SHM is a deliberate user choice, not flipped.
        if let Some(fastest) = results
            .iter()
            .max_by(|a, b| a.fps.partial_cmp(&b.fps).unwrap_or(std::cmp::Ordering::Equal))
            .cloned()
        {
            let bo_enc_h = if bo.upscale && bo.upscale_to > 0 { bo.upscale_to } else { bo.height };
            let fastest_ih = if fastest.height == 0 { bo.height } else { fastest.height };
            let scaled = bo_enc_h > fastest_ih;
            if bo.vaapi && cfg!(target_os = "linux") && scaled {
                let alt_gpu = !fastest.gpu_upscale;
                if stop.load(Ordering::SeqCst) {
                    return Err("cancelled".to_string());
                }
                match bench_one(&bo, fastest.height, fastest.flow, fastest.low_mem,
                                fastest.performance, alt_gpu, fastest.mode, index, &pids, &stop) {
                    Ok(r2) => {
                        emitter.log(label(&r2));
                        results.push(r2);
                    }
                    Err(e) => emitter.log(format!(
                        "[bench] gpu-upscale={} trial FAILED ({e}); continuing",
                        if alt_gpu { "on" } else { "off" }
                    )),
                }
                report(&emitter);
                index += 1;
            }
            if effective_pipe_format(&bo.model, &bo.bit_depth, true).is_plain_rgba()
                && base_mode != BenchMode::FullShm
            {
                let alt_mode = if fastest.mode == BenchMode::InputShm {
                    BenchMode::Pipes
                } else {
                    BenchMode::InputShm
                };
                if stop.load(Ordering::SeqCst) {
                    return Err("cancelled".to_string());
                }
                match bench_one(&bo, fastest.height, fastest.flow, fastest.low_mem,
                                fastest.performance, fastest.gpu_upscale, alt_mode, index, &pids, &stop) {
                    Ok(r2) => {
                        emitter.log(label(&r2));
                        results.push(r2);
                    }
                    Err(e) => emitter.log(format!(
                        "[bench] shm trial ({alt_mode:?}) FAILED ({e}); continuing"
                    )),
                }
                report(&emitter);
                index += 1;
            }
        }
        // Quality tier still restricts to full resolution at high flow;
        // speed/auto consider every measured config and let the
        // realtime-relative pick below decide.
        let mut eligible: Vec<BenchResult> = results
            .into_iter()
            .filter(|r| tier.as_str() != "quality" || (r.height == 0 && r.flow >= 0.75))
            .collect();
        if eligible.is_empty() {
            return Err("no config met this quality floor".into());
        }
        let eff_height = |r: &BenchResult| if r.height == 0 { opts.height } else { r.height };
        // Index of the tier's pick: fastest for speed; highest quality
        // (effective height, then flow) among realtime-meeting configs
        // for auto/quality; fastest overall if none meet realtime.
        let pick_best = |pool: &[BenchResult]| -> usize {
            let fastest = pool
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.fps.partial_cmp(&b.1.fps).unwrap_or(std::cmp::Ordering::Equal))
                .map(|(i, _)| i)
                .unwrap_or(0);
            if tier.as_str() == "speed" {
                return fastest;
            }
            let quality_pick = pool
                .iter()
                .enumerate()
                .filter(|(_, r)| r.fps >= target_fps)
                .max_by(|a, b| {
                    // Height, then flow, then prefer performance-off
                    // (higher quality) on ties, then raw fps.
                    (eff_height(a.1), (a.1.flow * 100.0) as u32, !a.1.performance)
                        .cmp(&(eff_height(b.1), (b.1.flow * 100.0) as u32, !b.1.performance))
                        // Same quality settings: the variant with the
                        // better whole-pipeline wall throughput wins
                        // (this is what GPU-upscale/SHM flips affect).
                        .then_with(|| a.1.wall_fps.partial_cmp(&b.1.wall_fps).unwrap_or(std::cmp::Ordering::Equal))
                        .then_with(|| a.1.fps.partial_cmp(&b.1.fps).unwrap_or(std::cmp::Ordering::Equal))
                })
                .map(|(i, _)| i);
            quality_pick.unwrap_or(fastest)
        };
        // Re-check candidates once more and average the two runs, so a
        // single noisy trial (thermal, background load) can't win:
        // the top 3 by fps plus the pick they would currently produce.
        let mut by_fps: Vec<usize> = (0..eligible.len()).collect();
        by_fps.sort_by(|&a, &b| {
            eligible[b].fps.partial_cmp(&eligible[a].fps).unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut recheck: Vec<usize> = by_fps.into_iter().take(3).collect();
        let pick = pick_best(&eligible);
        if !recheck.contains(&pick) {
            recheck.push(pick);
        }
        for i in recheck {
            let (h, f, lm) = (eligible[i].height, eligible[i].flow, eligible[i].low_mem);
            if stop.load(Ordering::SeqCst) {
                return Err("cancelled".to_string());
            }
            match bench_one(&bo, h, f, lm, eligible[i].performance, eligible[i].gpu_upscale, eligible[i].mode, index, &pids, &stop) {
                Ok(r2) => {
                    eligible[i].fps = (eligible[i].fps + r2.fps) / 2.0;
                    eligible[i].generate_ms = (eligible[i].generate_ms + r2.generate_ms) / 2.0;
                    eligible[i].encode_fps = (eligible[i].encode_fps + r2.encode_fps) / 2.0;
                    eligible[i].wall_fps = (eligible[i].wall_fps + r2.wall_fps) / 2.0;
                    emitter.log(format!(
                        "[bench] re-check {}p flow={} lowMem={} -> {:.1} fps (avg {:.1})",
                        if h == 0 { "full".to_string() } else { h.to_string() },
                        f,
                        if lm { "on" } else { "off" },
                        r2.fps,
                        eligible[i].fps
                    ));
                }
                Err(e) => emitter.log(format!("[bench] re-check failed ({e}); keeping first run")),
            }
            report(&emitter);
            index += 1;
        }
        // Best pick first (the UI applies rows[0]), rest by fps desc.
        let best_idx = pick_best(&eligible);
        let best = eligible.remove(best_idx);
        eligible.sort_by(|a, b| b.fps.partial_cmp(&a.fps).unwrap_or(std::cmp::Ordering::Equal));
        let mut ranked = vec![best];
        ranked.extend(eligible);
        ranked.truncate(8);
        Ok(ranked)
    })();
    clear_pids(&pids);
    match result {
        Ok(rows) => emitter.emit(JobEvent::BenchDone(rows)),
        Err(e) if e == "cancelled" => {
            emitter.log("[bench] stopped by user".to_string());
            emitter.emit(JobEvent::Failed("benchmark stopped".to_string()));
        }
        Err(e) => emitter.emit(JobEvent::Failed(format!("benchmark: {e}"))),
    }
}
