//! Backend logic ported from lsfg-vfi's Tauri `main.rs`:
//! detection, probing, the decode -> bridge -> encode pipeline
//! (pipes, input-shared-memory, and full-shared-memory sequential modes),
//! preview stills, and the settings benchmark sweep.

use cpui::Waker;
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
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
}

#[derive(Debug, Clone)]
pub struct BenchResult {
    pub height: u32,
    pub flow: f64,
    pub low_mem: bool,
    pub seconds: f64,
    pub fps: f64,
    pub out_frames: u64,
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
    for dir in path.split(|c| c == ':' || c == ';') {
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

pub struct ResourceStats {
    pub cpu_percent: f64,
    pub mem_used_kb: u64,
    pub mem_total_kb: u64,
    pub mem_percent: f64,
    pub gpu_percent: Option<f64>,
}

#[cfg(unix)]
fn cpu_times() -> (u64, u64) {
    let Ok(stat) = fs::read_to_string("/proc/stat") else {
        return (0, 0);
    };
    let Some(line) = stat.lines().next() else {
        return (0, 0);
    };
    let fields: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|s| s.parse::<u64>().ok())
        .collect();
    let total: u64 = fields.iter().sum();
    let idle = fields.get(3).copied().unwrap_or(0) + fields.get(4).copied().unwrap_or(0);
    (total, idle)
}

fn intel_gpu_top_busy() -> Option<f64> {
    let output = command("intel_gpu_top")
        .args(["-s", "100", "-n", "2", "-J", "-o", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let sample = value.as_array()?.last()?.clone();
    let engines = sample.get("engines")?.as_object()?;
    let mut max_busy = 0.0f64;
    let mut saw = false;
    for engine in engines.values() {
        if let Some(busy) = engine.get("busy").and_then(|b| b.as_f64()) {
            saw = true;
            if busy > max_busy {
                max_busy = busy;
            }
        }
    }
    if saw {
        Some(max_busy)
    } else {
        None
    }
}

pub fn resource_stats() -> ResourceStats {
    let mut out = ResourceStats {
        cpu_percent: 0.0,
        mem_used_kb: 0,
        mem_total_kb: 0,
        mem_percent: 0.0,
        gpu_percent: None,
    };
    #[cfg(unix)]
    {
        let (t1, i1) = cpu_times();
        thread::sleep(Duration::from_millis(120));
        let (t2, i2) = cpu_times();
        let total = t2.saturating_sub(t1);
        let idle = i2.saturating_sub(i1);
        if total > 0 {
            out.cpu_percent = (total.saturating_sub(idle)) as f64 / total as f64 * 100.0;
        }
        if let Ok(meminfo) = fs::read_to_string("/proc/meminfo") {
            let mut total_kb = 0u64;
            let mut avail_kb = 0u64;
            for line in meminfo.lines() {
                if let Some(rest) = line.strip_prefix("MemTotal:") {
                    total_kb = rest.split_whitespace().next().and_then(|s| s.parse().ok()).unwrap_or(0);
                } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
                    avail_kb = rest.split_whitespace().next().and_then(|s| s.parse().ok()).unwrap_or(0);
                }
            }
            out.mem_total_kb = total_kb;
            out.mem_used_kb = total_kb.saturating_sub(avail_kb);
            if total_kb > 0 {
                out.mem_percent = out.mem_used_kb as f64 / total_kb as f64 * 100.0;
            }
        }
        if let Ok(cards) = fs::read_dir("/sys/class/drm") {
            for entry in cards.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.starts_with("card") || name.contains("renderD") {
                    continue;
                }
                let path = entry.path().join("device/gpu_busy_percent");
                if let Ok(text) = fs::read_to_string(&path) {
                    if let Ok(v) = text.trim().parse::<f64>() {
                        out.gpu_percent = Some(v);
                        break;
                    }
                }
            }
        }
        if out.gpu_percent.is_none() {
            out.gpu_percent = intel_gpu_top_busy();
        }
    }
    out
}

#[cfg(test)]
mod resource_tests {
    #[test]
    fn resource_stats_reports_real_memory() {
        let r = super::resource_stats();
        if cfg!(unix) && std::path::Path::new("/proc/meminfo").exists() {
            assert!(r.mem_total_kb > 0, "mem_total_kb");
            assert!(r.mem_used_kb <= r.mem_total_kb, "used <= total");
            assert!((0.0..=100.0).contains(&r.mem_percent), "mem_percent");
        }
        assert!(super::resource_line().contains("CPU"));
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
            "-show_entries", "stream=width,height,r_frame_rate,nb_frames:format=duration",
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

fn spawn_stderr(child: &mut Child, emitter: Emitter, prefix: &str, total_frames: f64) {
    if let Some(stderr) = child.stderr.take() {
        let prefix = prefix.to_string();
        thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().flatten() {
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
    let main_filter = if opts.vaapi && opts.gpu_upscale && opts.upscale && opts.upscale_to > 0 {
        let (w, h) = upscale_dims(opts);
        format!("format=nv12,hwupload,scale_vaapi=w={w}:h={h}")
    } else if opts.vaapi {
        format!("{upscale}format=nv12,hwupload")
    } else {
        format!("{upscale}format=yuv420p")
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
        Ok(()) => emitter.emit(JobEvent::Done(format!(
            "{output} in {:.1}s",
            started.elapsed().as_secs_f64()
        ))),
        Err(e) => emitter.emit(JobEvent::Failed(e)),
    }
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
    let input_bytes = frame_count * interp_w as u64 * interp_h as u64 * 4;
    let output_bytes = input_bytes * opts.multiplier as u64;

    let full_shm = opts.interpolate && opts.sequential;
    let input_shm = opts.interpolate && opts.shm && !full_shm && frame_count > 0;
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
    if opts.big_pipes {
        bridge_args.push("--big-pipes".into());
    }
    if opts.scene_detect {
        bridge_args.push("--scene-detect".into());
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
    if opts.gpu_decode && cfg!(target_os = "linux") {
        decode_args.extend([
            "-v".into(), "error".into(), "-y".into(),
            "-hwaccel".into(), "vaapi".into(),
            "-hwaccel_device".into(), "/dev/dri/renderD128".into(),
            "-hwaccel_output_format".into(), "vaapi".into(),
            "-i".into(), opts.input.clone(),
            "-vf".into(), format!("scale_vaapi=w={interp_w}:h={interp_h}:mode=hq,hwdownload,format=rgba"),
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
                "scale={interp_w}:{interp_h}:flags={}",
                if interp_h <= 540 { "neighbor" } else { "bicubic" }
            ));
        }
        if !filters.is_empty() {
            decode_args.extend(["-vf".into(), filters.join(",")]);
        }
    }
    decode_args.extend([
        "-f".into(), "rawvideo".into(),
        "-pix_fmt".into(), "rgba".into(),
        if !shm_in.is_empty() { shm_in.clone() } else { "-".into() },
    ]);

    let mut encode_args: Vec<String> = vec![
        "-v".into(), "error".into(),
        "-progress".into(), "pipe:2".into(), "-nostats".into(),
        "-stats_period".into(), "0.1".into(),
    ];
    if opts.vaapi && !cfg!(target_os = "macos") {
        encode_args.extend([
            "-init_hw_device".into(), "vaapi=va:/dev/dri/renderD128".into(),
            "-filter_hw_device".into(), "va".into(),
        ]);
    }
    encode_args.extend([
        "-f".into(), "rawvideo".into(),
        "-pix_fmt".into(), "rgba".into(),
        "-s".into(), format!("{encode_w}x{encode_h}"),
        "-r".into(), format!("{target_fps}"),
        "-i".into(), if !shm_out.is_empty() { shm_out.clone() } else { "-".into() },
    ]);
    if opts.audio {
        encode_args.extend(["-i".into(), opts.input.clone()]);
    }
    let upscale = upscale_filter(&opts, scaled);
    let gpu_scale = opts.vaapi && opts.gpu_upscale && opts.upscale && opts.upscale_to > 0
        && !cfg!(target_os = "macos");
    let video_filter = if gpu_scale {
        let (w, h) = upscale_dims(&opts);
        format!("format=nv12,hwupload,scale_vaapi=w={w}:h={h}")
    } else if opts.vaapi && !cfg!(target_os = "macos") {
        format!("{upscale}format=nv12,hwupload")
    } else {
        format!("{upscale}format=yuv420p")
    };
    encode_args.extend(encode_video_args(&opts, &video_filter));
    if opts.audio {
        encode_args.extend([
            "-map".into(), "0:v:0".into(),
            "-map".into(), "1:a:0?".into(),
            "-c:a".into(), "copy".into(),
        ]);
    }
    encode_args.extend(["-y".into(), opts.output.clone()]);

    let preview_stop = Arc::new(AtomicBool::new(false));
    if opts.preview && shm_in.is_empty() {
        let input = if shm_out.is_empty() { "-" } else { shm_out.as_str() };
        encode_args = preview_encode_args(&opts, encode_w, encode_h, target_fps, scaled, input);
        let _ = fs::remove_file(preview_path());
        let stop = Arc::clone(&preview_stop);
        let em = emitter.clone();
        thread::spawn(move || {
            let mut last: Vec<u8> = Vec::new();
            while !stop.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(500));
                if let Ok(bytes) = fs::read(preview_path()) {
                    if !bytes.is_empty() && bytes != last {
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
            let mut bout = bridge.stdout.take().unwrap();
            let mut ein = encode.stdin.take().unwrap();
            let pipe = thread::spawn(move || {
                let _ = io::copy(&mut bout, &mut ein);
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
                .args(&encode_args_without_audio_map(&opts, &encode_args))
                .stdin(Stdio::piped()).stderr(Stdio::piped())
                .spawn().map_err(|e| format!("encode: {e}"))?;
            register_pids(pids, &[&decode, &encode]);
            spawn_stderr(&mut decode, emitter.clone(), "decode", total_frames);
            spawn_stderr(&mut encode, emitter.clone(), "upscale", total_frames);
            let mut dout = decode.stdout.take().unwrap();
            let mut ein = encode.stdin.take().unwrap();
            let pipe = thread::spawn(move || {
                let _ = io::copy(&mut dout, &mut ein);
            });
            let ds = decode.wait().map_err(|e| e.to_string())?;
            let es = encode.wait().map_err(|e| e.to_string())?;
            let _ = pipe.join();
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

        let mut dout = decode.stdout.take().unwrap();
        let mut bin = bridge.stdin.take().unwrap();
        let pipe1 = thread::spawn(move || {
            let _ = io::copy(&mut dout, &mut bin);
        });
        let mut bout = bridge.stdout.take().unwrap();
        let mut ein = encode.stdin.take().unwrap();
        let pipe2 = thread::spawn(move || {
            let _ = io::copy(&mut bout, &mut ein);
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
    result
}

fn encode_args_without_audio_map(opts: &RunOptions, args: &[String]) -> Vec<String> {
    // Upscale-only keeps the same encode args (audio input is input #1).
    let _ = opts;
    args.to_vec()
}

struct BenchOpts {
    input: String,
    dll: String,
    bridge: String,
    ffmpeg: String,
    width: u32,
    height: u32,
    fps: f64,
    multiplier: u32,
    tier: String,
    model: String,
    seconds: f64,
}

fn bench_one(opts: &BenchOpts, height: u32, flow: f64, low_mem: bool,
             index: usize) -> Result<BenchResult, String> {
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
    let out_fps = opts.fps * opts.multiplier as f64;
    let out = std::env::temp_dir().join(format!("lsfg-vfi-bench-{}-{index}.mp4", std::process::id()));
    let out_s = out.to_string_lossy().into_owned();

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
    dargs.extend(["-f".into(), "rawvideo".into(), "-pix_fmt".into(), "rgba".into(), "-".into()]);

    let bargs: Vec<String> = vec![
        "--dll".into(), opts.dll.clone(),
        "--width".into(), iw.to_string(),
        "--height".into(), ih.to_string(),
        "--flow".into(), flow.to_string(),
        "--multiplier".into(), opts.multiplier.to_string(),
        "--model".into(), opts.model.clone(),
        // LSFG 4.0 has no performance mode.
        if opts.model == "4.0" { "--no-performance".into() } else { "--performance".into() },
        "--no-fp16".into(),
    ];

    let mut eargs: Vec<String> = vec![
        "-v".into(), "error".into(),
        "-f".into(), "rawvideo".into(), "-pix_fmt".into(), "rgba".into(),
        "-s".into(), format!("{iw}x{ih}"),
        "-r".into(), out_fps.to_string(),
        "-i".into(), "-".into(),
    ];
    if cfg!(target_os = "macos") {
        eargs.extend([
            "-vf".into(),
            if scaled {
                format!("scale={}:{}:flags=lanczos,format=yuv420p", opts.width, opts.height)
            } else {
                "format=yuv420p".into()
            },
            "-c:v".into(), "h264_videotoolbox".into(),
            "-allow_sw".into(), "1".into(),
        ]);
    } else if cfg!(windows) {
        eargs.extend([
            "-vf".into(),
            if scaled {
                format!("scale={}:{}:flags=lanczos,format=yuv420p", opts.width, opts.height)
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
            "-vf".into(), format!("{}format=nv12,hwupload",
                if scaled { format!("scale={}:{}:flags=lanczos,", opts.width, opts.height) } else { String::new() }),
            "-c:v".into(), "h264_vaapi".into(), "-qp".into(), "20".into(),
        ]);
        if low_mem {
            eargs.extend(["-low_power".into(), "1".into()]);
        }
    }
    eargs.extend(["-y".into(), out_s]);

    let started = Instant::now();
    let mut decode = command(&opts.ffmpeg).args(&dargs)
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()
        .map_err(|e| format!("decode: {e}"))?;
    let mut bridge = command(&opts.bridge).args(&bargs)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()
        .map_err(|e| format!("bridge: {e}"))?;
    let mut encode = command(&opts.ffmpeg).args(&eargs)
        .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
        .map_err(|e| format!("encode: {e}"))?;

    let mut dout = decode.stdout.take().unwrap();
    let mut bin = bridge.stdin.take().unwrap();
    let in_pipe = thread::spawn(move || {
        let _ = io::copy(&mut dout, &mut bin);
    });
    let mut bout = bridge.stdout.take().unwrap();
    let mut ein = encode.stdin.take().unwrap();
    let out_pipe = thread::spawn(move || {
        let _ = io::copy(&mut bout, &mut ein);
    });

    let mut berr = bridge.stderr.take().unwrap();
    let log_thread = thread::spawn(move || {
        let mut log = String::new();
        let _ = berr.read_to_string(&mut log);
        log
    });

    let deadline = Instant::now() + Duration::from_secs(180);
    let (ds, bs, es) = loop {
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
    let _ = in_pipe.join();
    let _ = out_pipe.join();
    let secs = started.elapsed().as_secs_f64().max(0.001);
    let _ = fs::remove_file(&out);
    if !ds.success() || !bs.success() || !es.success() {
        return Err(format!(
            "benchmark pipeline failed (decode {ds}, bridge {bs}, encode {es}): {}",
            log.trim()
        ));
    }
    let out_frames = log.lines().find_map(|l| {
        if l.contains("Done:") && l.contains("output frames") {
            l.split(", ").nth(1)
                .and_then(|s| s.split_whitespace().next())
                .and_then(|s| s.parse::<u64>().ok())
        } else {
            None
        }
    }).unwrap_or_else(|| (opts.fps * opts.seconds * opts.multiplier as f64).round() as u64);
    Ok(BenchResult {
        height,
        flow,
        low_mem,
        seconds: secs,
        fps: out_frames as f64 / secs,
        out_frames,
    })
}

pub fn run_benchmark(opts: RunOptions, tier: String, emitter: Emitter) {
    let result = (|| -> Result<Vec<BenchResult>, String> {
        for (name, path) in [
            ("input", opts.input.as_str()),
            ("DLL", opts.dll.as_str()),
            ("bridge", opts.bridge.as_str()),
        ] {
            if !exists(path) {
                return Err(format!("{name} not found: {path}"));
            }
        }
        if opts.width == 0 || opts.height == 0 || opts.fps <= 0.0 {
            return Err("probe the video first".into());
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
            tier: tier.clone(),
            model: opts.model.clone(),
            seconds: 3.0,
        };
        let (min_flow, min_height, full_only) = match tier.as_str() {
            "speed" => (0.25f64, 480u32, false),
            "quality" => (0.75f64, opts.height, true),
            _ => (0.50f64, 540u32, false),
        };
        let mut results: Vec<BenchResult> = Vec::new();
        let mut index = 0usize;
        for height in [480u32, 540, 720, 0] {
            for flow in [0.25f64, 0.5, 0.75, 1.0] {
                let r = bench_one(&bo, height, flow, false, index)?;
                emitter.log(format!(
                    "[bench] {}p flow={} lowMem={} -> {:.1} fps",
                    if r.height == 0 { "full".to_string() } else { r.height.to_string() },
                    r.flow,
                    if r.low_mem { "on" } else { "off" },
                    r.fps
                ));
                results.push(r);
                index += 1;
            }
        }
        let mut top = results.clone();
        top.sort_by(|a, b| b.fps.partial_cmp(&a.fps).unwrap_or(std::cmp::Ordering::Equal));
        for r in top.into_iter().take(4) {
            let r2 = bench_one(&bo, r.height, r.flow, true, index)?;
            emitter.log(format!(
                "[bench] {}p flow={} lowMem=on -> {:.1} fps",
                if r2.height == 0 { "full".to_string() } else { r2.height.to_string() },
                r2.flow,
                r2.fps
            ));
            results.push(r2);
            index += 1;
        }
        let mut eligible: Vec<BenchResult> = results
            .into_iter()
            .filter(|r| {
                r.flow >= min_flow
                    && if full_only {
                        r.height == 0
                    } else {
                        r.height == 0 || r.height >= min_height
                    }
            })
            .collect();
        eligible.sort_by(|a, b| b.fps.partial_cmp(&a.fps).unwrap_or(std::cmp::Ordering::Equal));
        if eligible.is_empty() {
            return Err("no config met this quality floor".into());
        }
        eligible.truncate(8);
        Ok(eligible)
    })();
    match result {
        Ok(rows) => emitter.emit(JobEvent::BenchDone(rows)),
        Err(e) => emitter.emit(JobEvent::Failed(format!("benchmark: {e}"))),
    }
}
