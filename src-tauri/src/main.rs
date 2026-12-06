#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use tauri::{Manager, State};

// Child processes launched from the GUI must not steal the desktop with
// console windows on Windows.
#[cfg(windows)]
fn no_console(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
}

#[cfg(not(windows))]
fn no_console(_: &mut Command) {}

fn command<S: AsRef<std::ffi::OsStr>>(program: S) -> Command {
    let mut c = std::process::Command::new(program);
    no_console(&mut c);
    c
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Job {
    running: bool,
    lines: Vec<String>,
    error: Option<String>,
    done: bool,
}

impl Job {
    fn new() -> Self {
        Self { running: true, lines: Vec::new(), error: None, done: false }
    }
    fn push(job: &Arc<Mutex<Self>>, text: String) {
        if let Ok(mut job) = job.lock() {
            job.lines.push(text);
            // Keep all lines so the GUI can track progress by index on long
            // videos (a 10-min clip produces thousands of progress lines).
            if job.lines.len() > 100000 {
                job.lines.remove(0);
            }
        }
    }
}

#[derive(Default)]
struct AppState {
    jobs: Mutex<HashMap<String, Arc<Mutex<Job>>>>,
    children: Mutex<HashMap<String, Vec<Arc<Mutex<Child>>>>>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Detected {
    dll: Option<String>,
    dll_source: Option<String>,
    lsfg_src: Option<String>,
    bridge: Option<String>,
    ffmpeg: Option<String>,
    ffprobe: Option<String>,
    gpu: String,
    vaapi: bool,
    low_mem: bool,
    /// Windows only: Vulkan 1.4 host-image-copy available on the selected GPU.
    vulkan14: bool,
}

#[cfg(windows)]
fn vulkan_host_copy(bridge: &Option<String>) -> bool {
    let Some(bridge) = bridge else { return false; };
    let Ok(output) = command(bridge).arg("--vulkan-check").output() else { return false; };
    String::from_utf8_lossy(&output.stdout).contains("host-copy=1")
}

#[cfg(not(windows))]
fn vulkan_host_copy(_bridge: &Option<String>) -> bool {
    let Ok(output) = command("vulkaninfo").output() else { return false; };
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines().any(|line| line.contains("hostImageCopy") && line.contains("true"))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RunOptions {
    input: String,
    output: String,
    dll: String,
    bridge: String,
    ffmpeg: String,
    width: u32,
    height: u32,
    fps: f64,
    multiplier: u32,
    flow: f64,
    performance: bool,
    fp16: bool,
    gpu: String,
    audio: bool,
    vaapi: bool,
    interp_height: u32,
    shm: bool,
    duration: f64,
    sequential: bool,
    gpu_decode: bool,
    tmp_dir: String,
    scene_detect: bool,
    big_pipes: bool,
    low_mem: bool,
    #[serde(default)]
    preview: bool,
    #[serde(default)]
    preview_fps: u32,
    #[serde(default)]
    upscale_to: u32,
    #[serde(default = "default_true")]
    interpolate: bool,
    #[serde(default)]
    upscale: bool,
    #[serde(default)]
    gpu_upscale: bool,
}

fn default_true() -> bool { true }

// Generate at the interpolation resolution, then scale straight to the
// chosen output resolution. When upscaling is off, the old behaviour scales
// back to the source resolution only.
fn upscale_dims(opts: &RunOptions) -> (u32, u32) {
    let h = opts.upscale_to - (opts.upscale_to % 2);
    let w = ((opts.width as f64 * h as f64 / opts.height as f64).round() as u32) / 2 * 2;
    (w, h)
}

fn upscale_filter(opts: &RunOptions, scaled: bool) -> String {
    if opts.upscale && opts.upscale_to > 0 {
        let (w, h) = upscale_dims(opts);
        format!("scale={}:{}:flags=lanczos,", w, h)
    } else if opts.interpolate && scaled {
        format!("scale={}:{}:flags=lanczos,", opts.width, opts.height)
    } else {
        String::new()
    }
}

#[derive(Serialize)]
struct VideoInfo {
    width: u32,
    height: u32,
    fps: f64,
    duration: f64,
}

const LOG_MAX_BYTES: u64 = 1024 * 1024;

fn debug_log(line: &str) {
    fn rotate(path: &Path) {
        let Ok(meta) = fs::metadata(path) else { return };
        if meta.len() <= LOG_MAX_BYTES {
            return;
        }
        let backup = path.with_extension("log.1");
        let _ = fs::rename(path, &backup);
    }

    if let Some(home) = env::var_os("HOME") {
        let path = PathBuf::from(home).join(".lsfg-vfi.log");
        rotate(&path);
        if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(file, "{}", line);
        }
    }
}

fn home() -> PathBuf {
    #[cfg(windows)]
    {
        // Windows GUI processes have no HOME by default; USERPROFILE is the
        // real home. Falling back to "/" produced /lsfg-vfi-*.raw (access denied).
        PathBuf::from(
            env::var("USERPROFILE")
                .or_else(|_| env::var("HOME"))
                .unwrap_or_else(|_| "C:\\".into()),
        )
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(env::var("HOME").unwrap_or_else(|_| "/".into()))
    }
}

fn exists(path: &str) -> bool {
    Path::new(path).exists()
}

fn which(name: &str) -> Option<String> {
    let path = env::var("PATH").unwrap_or_default();
    // Windows uses ';' and .exe, Unix uses ':'.
    for dir in path.split(|c| c == ':' || c == ';') {
        let dir = dir.trim().trim_matches('"');
        if dir.is_empty() { continue; }
        let mut candidates = vec![Path::new(dir).join(name)];
        #[cfg(windows)]
        { candidates.push(Path::new(dir).join(format!("{}.exe", name))); }
        for candidate in candidates {
            if candidate.exists() {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }
    }
    None
}

fn config_dll() -> Option<String> {
    for file in [
        home().join(".config/lsfg-vk/conf.toml"),
        home().join(".config.bak/lsfg-vk/conf.toml"),
    ] {
        let Ok(text) = fs::read_to_string(file) else { continue };
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with("dll") {
                if let (Some(a), Some(b)) = (line.find('"'), line.rfind('"')) {
                    if b > a {
                        let candidate = PathBuf::from(&line[a + 1..b]);
                        // Linux needs the v2 lsfg-vk.dll. On Windows the
                        // pipeline reads shaders from Lossless.dll directly,
                        // so accept that path as-is.
                        let dll = if candidate.file_name().and_then(|n| n.to_str())
                            == Some("lsfg-vk.dll")
                        {
                            candidate
                        } else {
                            #[cfg(windows)]
                            { candidate }
                            #[cfg(not(windows))]
                            { candidate.parent().unwrap_or(Path::new("")).join("lsfg-vk.dll") }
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

fn clean_stale_shm(extra: &str) {
    let mut dirs = vec!["/dev/shm".to_string(), home().to_string_lossy().into_owned()];
    if !extra.is_empty() {
        dirs.push(extra.to_string());
    }
    let now = std::time::SystemTime::now();
    for dir in dirs {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("lsfg-vfi-") || !name.ends_with(".raw") {
                continue;
            }
            if let (Ok(meta), Ok(modified)) = (entry.metadata(), entry.metadata().and_then(|m| m.modified())) {
                if let Ok(age) = now.duration_since(modified) {
                    if meta.is_file() && age > std::time::Duration::from_secs(30 * 60) {
                        let _ = fs::remove_file(entry.path());
                    }
                }
            }
        }
    }
}

#[cfg(unix)]
fn shm_free() -> u64 {
    unsafe {
        let mut stat: libc::statfs = std::mem::zeroed();
        if libc::statfs("/dev/shm\0".as_ptr() as *const _, &mut stat) != 0 {
            return 0;
        }
        stat.f_bsize as u64 * stat.f_bavail as u64
    }
}

#[cfg(windows)]
fn shm_free() -> u64 {
    // Windows has no /dev/shm, but raw-file shared transport lives in the
    // user's temp/home directory. Report that volume's free space so the
    // full_shm / input_shm size checks work there too.
    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            directory: *const u16,
            free_available: *mut u64,
            total: *mut u64,
            total_free: *mut u64,
        ) -> i32;
    }
    use std::os::windows::ffi::OsStrExt;
    let dir = if !std::env::var("TMP").unwrap_or_default().is_empty() {
        PathBuf::from(std::env::var("TMP").unwrap_or_default())
    } else {
        home()
    };
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut free = 0;
    let mut total = 0;
    let mut total_free = 0;
    unsafe {
        if GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, &mut total_free) != 0 {
            free
        } else {
            0
        }
    }
}

fn vaapi_works(ffmpeg: &Option<String>) -> bool {
    let Some(ffmpeg) = ffmpeg else { return false };
    let Ok(entries) = fs::read_dir("/dev/dri") else { return false };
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

fn find_lsfg_source() -> Option<String> {
    if let Ok(src) = env::var("LSFG_SRC") {
        if exists(&src) {
            return Some(src);
        }
    }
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

#[tauri::command]
fn detect(app: tauri::AppHandle) -> Detected {
    let from_config = config_dll();
    let mut candidates = vec![
        home().join(".local/share/Steam/steamapps/common/Lossless Scaling/lsfg-vk.dll"),
        home().join(".steam/steam/steamapps/common/Lossless Scaling/lsfg-vk.dll"),
        home().join("Steam/steamapps/common/Lossless Scaling/lsfg-vk.dll"),
        home().join(".var/app/com.valvesoftware.Steam/data/Steam/steamapps/common/Lossless Scaling/lsfg-vk.dll"),
        home().join(".var/app/com.valvesoftware.Steam/.local/share/Steam/steamapps/common/Lossless Scaling/lsfg-vk.dll"),
        PathBuf::from("/opt/Steam/steamapps/common/Lossless Scaling/lsfg-vk.dll"),
        PathBuf::from("/opt/Lossless Scaling/lsfg-vk.dll"),
    ];
    #[cfg(windows)]
    {
        let mut roots = vec![
            "C:/Program Files (x86)".to_string(),
            "C:/Program Files".to_string(),
        ];
        for key in ["ProgramFiles(x86)", "ProgramFiles"] {
            if let Ok(v) = env::var(key) {
                if !v.is_empty() { roots.push(v); }
            }
        }
        for root in roots {
            let dir = PathBuf::from(root).join("Steam/steamapps/common/Lossless Scaling");
            // The Windows fork bridge reads shaders from Lossless.dll.
            candidates.push(dir.join("Lossless.dll"));
            candidates.push(dir.join("lsfg-vk.dll"));
        }
    }
    let dll = from_config.clone().or_else(|| {
        candidates
            .into_iter()
            .find(|p| p.exists())
            .map(|p| p.to_string_lossy().into_owned())
    });

    let bundled = app
        .path()
        .resource_dir()
        .ok()
        .and_then(|p| {
            p.join("binaries/bridge.exe")
                .exists()
                .then(|| p.join("binaries/bridge.exe"))
                .or_else(|| p.join("bridge.exe").exists().then(|| p.join("bridge.exe")))
                .or_else(|| p.join("binaries/bridge").exists().then(|| p.join("binaries/bridge")))
                .or_else(|| p.join("bridge").exists().then(|| p.join("bridge")))
        })
        .map(|p| p.to_string_lossy().into_owned());

    let bridge = bundled.or_else(|| {
        let dir = env::current_dir().ok()?;
        for name in ["build/bridge.exe", "bridge.exe", "build/bridge"] {
            let local = dir.join(name);
            if local.exists() { return Some(local.to_string_lossy().into_owned()); }
        }
        None
    });

    let result = Detected {
        dll: dll.clone(),
        dll_source: from_config.map(|_| "lsfg-vk config".to_string()).or_else(|| Some("known Steam path".to_string())),
        lsfg_src: find_lsfg_source(),
        bridge: bridge.clone(),
        ffmpeg: which("ffmpeg"),
        ffprobe: which("ffprobe"),
        gpu: env::var("LSFG_GPU").unwrap_or_default(),
        vaapi: vaapi_works(&which("ffmpeg")),
        vulkan14: vulkan_host_copy(&bridge),
        low_mem: fs::read_to_string("/proc/meminfo").ok().and_then(|text| {
            text.lines().find(|l| l.starts_with("MemAvailable:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<u64>().ok())
        }).map(|kb| kb < 4 * 1024 * 1024).unwrap_or(false),
    };
    debug_log(&format!(
        "detect: dll={:?} bridge={:?} ffmpeg={:?}",
        result.dll, result.bridge, result.ffmpeg
    ));
    result
}

#[tauri::command]
fn probe(path: String, ffprobe: Option<String>) -> Result<VideoInfo, String> {
    let ffprobe = ffprobe.filter(|s| !s.is_empty())
        .or_else(|| which("ffprobe"))
        .unwrap_or_else(|| "ffprobe".into());
    let output = command(ffprobe)
        .args([
            "-v", "error", "-select_streams", "v:0",
            "-show_entries", "stream=width,height,r_frame_rate:format=duration",
            "-of", "json", &path,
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
    let fps = if let Some((a, b)) = rate.split_once('/') {
        let num: f64 = a.parse().unwrap_or(30.0);
        let den: f64 = b.parse().unwrap_or(1.0);
        if den > 0.0 { num / den } else { 30.0 }
    } else {
        30.0
    };
    let duration = json["format"]["duration"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0.0);
    Ok(VideoInfo { width, height, fps, duration })
}

fn read_stderr(child: &mut Child, job: Arc<Mutex<Job>>, prefix: &str) {
    if let Some(stderr) = child.stderr.take() {
        let prefix = prefix.to_string();
        thread::spawn(move || {
            let reader = io::BufReader::new(stderr);
            for line in reader.lines().flatten() {
                let line = line.trim();
                let is_error = line.starts_with('[')
                    || line.to_lowercase().contains("error")
                    || line.to_lowercase().contains("failed");
                if !line.is_empty() && (prefix == "bridge" || is_error) {
                    Job::push(&job, line.to_string());
                }
            }
        });
    }
}

fn run_pipeline(opts: RunOptions, job: Arc<Mutex<Job>>, state: &AppState, id: &str) -> Result<(), String> {
    // Upscale-only never launches lsfg, so no DLL or bridge is required.
    let mut required = vec![("input", opts.input.as_str())];
    if opts.interpolate {
        required.push(("DLL", opts.dll.as_str()));
        required.push(("bridge", opts.bridge.as_str()));
    }
    for (name, path) in required {
        if !exists(path) {
            return Err(format!("{} not found: {}", name, path));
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
        (opts.width as f64 * interp_h as f64 / opts.height as f64).round() as u32 / 2 * 2
    };
    let scaled = opts.interpolate && interp_h != opts.height;
    // With interpolation off, the decoder passes source-resolution frames
    // straight through — the encoder must expect that size, not the
    // interpolation size.
    let (encode_w, encode_h) = if opts.interpolate {
        (interp_w, interp_h)
    } else {
        (opts.width, opts.height)
    };

    clean_stale_shm(&opts.tmp_dir);
    // The UI sends 0 duration when auto-probe hasn't run yet; with shm that
    // makes frame_count 1 and truncates the output to a single frame. Probe
    // the source ourselves whenever duration/fps look unusable.
    let (frame_fps, frame_duration) = if opts.duration > 0.0 && opts.fps > 0.0 {
        (opts.fps, opts.duration)
    } else {
        match probe(opts.input.clone(), None) {
            Ok(info) => (
                if opts.fps > 0.0 { opts.fps } else { info.fps },
                if opts.duration > 0.0 { opts.duration } else { info.duration },
            ),
            Err(_) => (opts.fps, opts.duration),
        }
    };
    let frame_count = (frame_duration * frame_fps).round().max(1.0) as u64;
    let input_bytes = frame_count * interp_w as u64 * interp_h as u64 * 4;
    let output_bytes = input_bytes * opts.multiplier as u64;
    let free = shm_free();
    // Shared input only is the fast mode: decode writes a raw file, the
    // bridge streams generated frames straight to the encoder, so all three
    // stages overlap. Full shared files (input+output) force sequential
    // stages and only help when CPU/GPU contention is worse than overlap.
    let full_shm = opts.interpolate && opts.sequential;
    let input_shm = opts.interpolate && opts.shm && !full_shm
        && free > input_bytes.saturating_mul(2);
    let (mut shm_in, mut shm_out) = (String::new(), String::new());
    if full_shm || input_shm {
        let tag = format!("{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default().as_millis());
        // Linux: /dev/shm when it fits, otherwise a real-disk temp folder.
        // Windows: no /dev/shm — use the user's temp folder or home directly.
        #[cfg(not(windows))]
        let dir = if free > (input_bytes + output_bytes).saturating_mul(11) / 10 {
            PathBuf::from("/dev/shm")
        } else {
            if !opts.tmp_dir.is_empty() {
                PathBuf::from(&opts.tmp_dir)
            } else {
                home()
            }
        };
        #[cfg(windows)]
        let dir = if !opts.tmp_dir.is_empty() {
            PathBuf::from(&opts.tmp_dir)
        } else {
            home()
        };
        let candidate_in = dir.join(format!("lsfg-vfi-in-{}.raw", tag));
        let candidate_in = candidate_in.to_string_lossy().into_owned();
        let candidate_out = if full_shm {
            dir.join(format!("lsfg-vfi-out-{}.raw", tag))
                .to_string_lossy().into_owned()
        } else {
            String::new()
        };
        // On Linux, pre-allocate so tmpfs quota failures happen here, not
        // midway through decoding. On Windows the raw files live on a real
        // disk: ffmpeg truncates/grows the input and our bridge grows the
        // output, so preallocation is unnecessary and set_len can fail on
        // network/removable volumes. Just verify the paths can be created.
        #[cfg(not(windows))]
        let reserve = |path: &str, bytes: u64| -> Result<(), String> {
            match fs::OpenOptions::new().create(true).write(true).open(path) {
                Ok(file) => file.set_len(bytes).map_err(|e| format!("{}: {}", path, e)),
                Err(e) => Err(format!("{}: {}", path, e)),
            }
        };
        #[cfg(windows)]
        let reserve = |path: &str, _bytes: u64| -> Result<(), String> {
            fs::OpenOptions::new().create(true).write(true).truncate(true).open(path)
                .map(|_| ()).map_err(|e| format!("{}: {}", path, e))
        };
        let alloc_result = reserve(&candidate_in, input_bytes)
            .and_then(|_| if candidate_out.is_empty() { Ok(()) } else { reserve(&candidate_out, output_bytes) });
        if alloc_result.is_ok() {
            shm_in = candidate_in;
            shm_out = candidate_out;
            Job::push(&job, format!("[bridge] shared memory: {} ({} MB in, {} MB free)",
                if full_shm { "input+output" } else { "input" },
                input_bytes / 1048576, free / 1048576));
        } else {
            let detail = alloc_result.unwrap_err();
            let _ = fs::remove_file(&candidate_in);
            let _ = fs::remove_file(&candidate_out);
            Job::push(&job, format!("[bridge] shared memory allocation failed ({}) — using pipes", detail));
        }
    }

    let target_fps = if opts.interpolate {
        opts.fps * opts.multiplier as f64
    } else {
        opts.fps
    };
    let mut bridge_args: Vec<String> = vec![
        "--dll".into(), opts.dll.clone(),
        "--width".into(), interp_w.to_string(),
        "--height".into(), interp_h.to_string(),
        "--flow".into(), opts.flow.to_string(),
        "--multiplier".into(), opts.multiplier.to_string(),
        if opts.performance { "--performance".into() } else { "--no-performance".into() },
        if opts.fp16 { "--fp16".into() } else { "--no-fp16".into() },
    ];
    if opts.big_pipes { bridge_args.push("--big-pipes".into()); }
    if opts.scene_detect { bridge_args.push("--scene-detect".into()); }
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
    if opts.gpu_decode {
        decode_args.extend([
            "-v".into(), "error".into(),
            "-y".into(),
            "-hwaccel".into(), "vaapi".into(),
            "-hwaccel_device".into(), "/dev/dri/renderD128".into(),
            "-hwaccel_output_format".into(), "vaapi".into(),
            "-i".into(), opts.input.clone(),
            "-vf".into(), format!(
                "scale_vaapi=w={}:h={}:mode=hq,hwdownload,format=rgba", interp_w, interp_h),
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
            filters.push(format!("scale={}:{}:flags={}",
                interp_w, interp_h,
                if interp_h <= 540 { "neighbor" } else { "bicubic" }));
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
    if opts.vaapi {
        encode_args.extend([
            "-init_hw_device".into(), "vaapi=va:/dev/dri/renderD128".into(),
            "-filter_hw_device".into(), "va".into(),
        ]);
    }
    encode_args.extend([
        "-f".into(), "rawvideo".into(),
        "-pix_fmt".into(), "rgba".into(),
        "-s".into(), format!("{}x{}", encode_w, encode_h),
        "-r".into(), format!("{}", target_fps),
        "-i".into(), if !shm_out.is_empty() { shm_out.clone() } else { "-".into() },
    ]);
    // Audio input must be declared before output options like -vf / -map.
    if opts.audio {
        encode_args.extend(["-i".into(), opts.input.clone()]);
    }
    let upscale = upscale_filter(&opts, scaled);
    let gpu_scale = opts.vaapi && opts.gpu_upscale && opts.upscale && opts.upscale_to > 0;
    let video_filter = if gpu_scale {
        let (w, h) = upscale_dims(&opts);
        format!("format=nv12,hwupload,scale_vaapi=w={}:h={}", w, h)
    } else if opts.vaapi {
        format!("{}format=nv12,hwupload", upscale)
    } else {
        format!("{}format=yuv420p", upscale)
    };
    if opts.vaapi {
        encode_args.extend([
            "-vf".into(), video_filter,
            "-c:v".into(), "h264_vaapi".into(),
            "-qp".into(), "20".into(),
        ]);
        if opts.low_mem {
            encode_args.extend(["-low_power".into(), "1".into()]);
        }
    } else {
        encode_args.extend([
            "-vf".into(), video_filter,
            "-c:v".into(), "libx264".into(),
            "-preset".into(), if cfg!(windows) { "ultrafast" } else { "fast" }.into(),
            "-crf".into(), "18".into(),
        ]);
    }
    if opts.audio {
        encode_args.extend([
            "-map".into(), "0:v:0".into(),
            "-map".into(), "1:a:0?".into(),
            "-c:a".into(), "copy".into(),
        ]);
    }
    encode_args.extend(["-y".into(), opts.output.clone()]);

    if opts.preview && shm_in.is_empty() {
        // Replace the single-output encode with a split: main file + CPU
        // preview still. Nothing changes for the default pipeline.
        let input = if shm_out.is_empty() { "-" } else { shm_out.as_str() };
        encode_args = preview_encode_args(&opts, encode_w, encode_h, target_fps, scaled, input);
        let _ = fs::remove_file(preview_path());
    }

    if !shm_in.is_empty() && !shm_out.is_empty() {
        // Full shared memory: sequential stages, each as fast as possible.
        let run_seq = |cmd: &str, args: &Vec<String>, prefix: &str| -> Result<(), String> {
            let output = command(cmd)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .map_err(|e| format!("{}: {}", prefix, e))?;
            // Decode/encode stderr is drained but not shown — only the
            // bridge's generation progress appears in the log.
            let _ = String::from_utf8_lossy(&output.stderr);
            if output.status.success() {
                Ok(())
            } else {
                Err(format!("{} exited with {}", prefix, output.status))
            }
        };
        let result = (|| -> Result<(), String> {
            if opts.sequential {
                run_seq(&opts.ffmpeg, &decode_args, "decode")?;
                run_seq(&opts.bridge, &bridge_args, "bridge")?;
            } else {
                // Decode and generate overlap: the bridge polls the shared
                // input file and starts on each frame as it is written.
                let mut decode = command(&opts.ffmpeg)
                    .args(&decode_args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .spawn()
                    .map_err(|e| format!("decode: {}", e))?;
                let mut bridge = command(&opts.bridge)
                    .args(&bridge_args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .spawn()
                    .map_err(|e| format!("bridge: {}", e))?;
                let dstatus = decode.wait().map_err(|e| e.to_string())?;
                let bstatus = bridge.wait().map_err(|e| e.to_string())?;
                if !dstatus.success() {
                    return Err(format!("decode exited with {}", dstatus));
                }
                if !bstatus.success() {
                    return Err(format!("bridge exited with {}", bstatus));
                }
            }
            run_seq(&opts.ffmpeg, &encode_args, "encode")?;
            Ok(())
        })();
        let _ = fs::remove_file(&shm_in);
        let _ = fs::remove_file(&shm_out);
        return result;
    }

    if !shm_in.is_empty() && shm_out.is_empty() {
        // Decode, bridge and encode all run concurrently on separate cores.
        // Decode fills the shared file while the bridge maps frames as they
        // arrive and the encoder consumes the bridge's streamed output.
        let result = (|| -> Result<(), String> {
            let mut decode = command(&opts.ffmpeg)
                .args(&decode_args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("decode: {}", e))?;
            let mut bridge = command(&opts.bridge)
                .args(&bridge_args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("bridge: {}", e))?;
            let mut encode = command(&opts.ffmpeg)
                .args(&encode_args)
                .stdin(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("encode: {}", e))?;

            read_stderr(&mut decode, job.clone(), "decode");
            read_stderr(&mut bridge, job.clone(), "bridge");
            read_stderr(&mut encode, job.clone(),
                if opts.interpolate { "encode" } else { "upscale" });

            let mut bout = bridge.stdout.take().unwrap();
            let mut ein = encode.stdin.take().unwrap();
            let pipe = thread::spawn(move || {
                let _ = io::copy(&mut bout, &mut ein);
            });
            let dstatus = decode.wait().map_err(|e| e.to_string())?;
            let bstatus = bridge.wait().map_err(|e| e.to_string())?;
            let estatus = encode.wait().map_err(|e| e.to_string())?;
            let _ = pipe.join();
            if !dstatus.success() {
                return Err(format!("decode exited with {}", dstatus));
            }
            if !bstatus.success() {
                return Err(format!("bridge exited with {}", bstatus));
            }
            if !estatus.success() {
                return Err(format!("encode exited with {}", estatus));
            }
            Ok(())
        })();
        let _ = fs::remove_file(&shm_in);
        return result;
    }

    let mut decode = command(&opts.ffmpeg)
        .args(&decode_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("ffmpeg decode: {}", e))?;

    // With interpolation off, decoded frames go straight to the encoder —
    // the bridge never runs. That makes upscale-only a pure scale + encode.
    let mut bridge_opt = if opts.interpolate {
        Some(
            command(&opts.bridge)
                .args(&bridge_args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("bridge: {}", e))?,
        )
    } else {
        None
    };

    let mut encode = command(&opts.ffmpeg)
        .args(&encode_args)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("ffmpeg encode: {}", e))?;

    // Conveyor belt 1: decode -> bridge, or decode -> encode when no lsfg.
    let mut dout = decode.stdout.take().unwrap();
    let pipe1 = if let Some(bridge) = bridge_opt.as_mut() {
        let mut bin = bridge.stdin.take().unwrap();
        Some(thread::spawn(move || { let _ = io::copy(&mut dout, &mut bin); }))
    } else {
        // Upscale-only: count raw frames as they flow to the encoder so the
        // log reports exact 30-frame milestones, like the bridge does.
        let mut ein = encode.stdin.take().unwrap();
        let job = job.clone();
        let frame_bytes = opts.width as u64 * opts.height as u64 * 4;
        let started = std::time::Instant::now();
        Some(thread::spawn(move || {
            let mut buf = [0u8; 64 * 1024];
            let mut total = 0u64;
            let mut next = 30u64;
            loop {
                match dout.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if ein.write_all(&buf[..n]).is_err() { break; }
                        total += n as u64;
                        while total >= next * frame_bytes {
                            let fps = next as f64
                                / started.elapsed().as_secs_f64().max(0.001);
                            Job::push(&job,
                                format!("[upscale] {} frames, {:.1} fps", next, fps));
                            next += 30;
                        }
                    }
                    Err(_) => break,
                }
            }
        }))
    };

    // Conveyor belt 2: bridge -> encode (only when lsfg is running).
    let pipe2 = bridge_opt.as_mut().map(|bridge| {
        let mut bout = bridge.stdout.take().unwrap();
        let mut ein = encode.stdin.take().unwrap();
        thread::spawn(move || { let _ = io::copy(&mut bout, &mut ein); })
    });

    read_stderr(&mut decode, job.clone(), "decode");
    if let Some(bridge) = bridge_opt.as_mut() {
        read_stderr(bridge, job.clone(), "bridge");
    }
    read_stderr(&mut encode, job.clone(), "encode");

    // Wrap children so Stop can kill them while this thread waits on encode.
    let decode = Arc::new(Mutex::new(decode));
    let encode = Arc::new(Mutex::new(encode));
    let mut kids = vec![decode.clone(), encode.clone()];
    if let Some(bridge) = bridge_opt {
        kids.push(Arc::new(Mutex::new(bridge)));
    }
    if let Ok(mut map) = state.children.lock() {
        map.insert(id.to_string(), kids);
    }

    let status = {
        let mut enc = encode.lock().map_err(|e| e.to_string())?;
        enc.wait().map_err(|e| e.to_string())?
    };
    if let Some(p) = pipe1 { let _ = p.join(); }
    if let Some(p) = pipe2 { let _ = p.join(); }
    let _ = state.children.lock().map(|mut m| m.remove(id));

    if status.success() {
        Ok(())
    } else {
        Err(format!("ffmpeg encode exited with status {}", status))
    }
}

static NEXT_JOB: AtomicU64 = AtomicU64::new(0);

// --- local live preview ---------------------------------------------------
// Opt-in CPU branch: one ffmpeg command splits the raw frames, sends them to
// the normal encoder and to a small MJPEG still that the GUI polls. The GPU
// keeps doing lsfg; the CPU only downscales + JPEG-encodes a few frames.

fn preview_path() -> PathBuf {
    env::temp_dir().join(format!("lsfg-vfi-preview-{}.jpg", std::process::id()))
}

fn preview_encode_args(opts: &RunOptions, iw: u32, ih: u32, out_fps: f64,
                       scaled: bool, input: &str) -> Vec<String> {
    let upscale = upscale_filter(&opts, scaled);
    let main_filter = if opts.vaapi && opts.gpu_upscale && opts.upscale && opts.upscale_to > 0 {
        let (w, h) = upscale_dims(&opts);
        format!("format=nv12,hwupload,scale_vaapi=w={}:h={}", w, h)
    } else if opts.vaapi {
        format!("{}format=nv12,hwupload", upscale)
    } else {
        format!("{}format=yuv420p", upscale)
    };
    let rate = if opts.preview_fps == 0 { 15 } else { opts.preview_fps };
    let filter = format!(
        "[0:v]split=2[main][prev];[main]{}[vout];[prev]scale=854:480,fps={},format=yuvj420p[vprev]",
        main_filter, rate);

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
        "-s".into(), format!("{}x{}", iw, ih),
        "-r".into(), out_fps.to_string(),
        "-i".into(), input.to_string(),
    ]);
    if opts.audio {
        a.extend(["-i".into(), opts.input.clone()]);
    }
    a.extend(["-filter_complex".into(), filter,
              "-map".into(), "[vout]".into()]);
    if opts.vaapi {
        a.extend(["-c:v".into(), "h264_vaapi".into(), "-qp".into(), "20".into()]);
        if opts.low_mem { a.extend(["-low_power".into(), "1".into()]); }
    } else {
        a.extend(["-c:v".into(), "libx264".into(),
                  "-preset".into(), if cfg!(windows) { "ultrafast" } else { "fast" }.into(),
                  "-crf".into(), "18".into()]);
    }
    if opts.audio {
        a.extend(["-map".into(), "1:a:0?".into(), "-c:a".into(), "copy".into()]);
    }
    a.extend(["-y".into(), opts.output.clone(),
              "-map".into(), "[vprev]".into(),
              "-c:v".into(), "mjpeg".into(), "-q:v".into(), "5".into(),
              "-update".into(), "1".into(), "-y".into(),
              preview_path().to_string_lossy().into_owned()]);
    a
}

fn base64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(T[(b0 >> 2) as usize] as char);
        out.push(T[(((b0 & 3) << 4) | (b1 >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 { T[(((b1 & 15) << 2) | (b2 >> 6)) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[(b2 & 63) as usize] as char } else { '=' });
    }
    out
}

#[tauri::command]
fn preview() -> Option<String> {
    let data = fs::read(preview_path()).ok()?;
    Some(base64_encode(&data))
}

// --- benchmark -------------------------------------------------------------
// Sweeps the real decode → bridge → encode pipeline on a short sample and
// returns the fastest configs at the requested quality floor. Runs on a Tauri
// worker thread so the UI stays responsive.

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BenchOptions {
    input: String,
    dll: String,
    bridge: String,
    ffmpeg: String,
    width: u32,
    height: u32,
    fps: f64,
    multiplier: u32,
    tier: String,
    seconds: f64,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct BenchResult {
    height: u32,
    flow: f64,
    low_mem: bool,
    seconds: f64,
    fps: f64,
    out_frames: u64,
}

fn bench_one(opts: &BenchOptions, height: u32, flow: f64, low_mem: bool,
             index: usize) -> Result<BenchResult, String> {
    let ih = if height > 0 && height < opts.height { height - height % 2 } else { opts.height };
    let iw = if ih == opts.height {
        opts.width
    } else {
        ((opts.width as f64 * ih as f64 / opts.height as f64).round() as u32) / 2 * 2
    };
    let scaled = ih != opts.height;
    let out_fps = opts.fps * opts.multiplier as f64;
    let out = env::temp_dir().join(format!("lsfg-vfi-bench-{}-{}.mp4", std::process::id(), index));
    let out_s = out.to_string_lossy().into_owned();

    let mut dargs: Vec<String> = vec![
        "-v".into(), "error".into(),
        "-t".into(), opts.seconds.to_string(),
        "-i".into(), opts.input.clone(),
    ];
    if scaled {
        dargs.extend([
            "-vf".into(),
            format!("scale={}:{}:flags={}", iw, ih, if ih <= 540 { "neighbor" } else { "bicubic" }),
        ]);
    }
    dargs.extend(["-f".into(), "rawvideo".into(), "-pix_fmt".into(), "rgba".into(), "-".into()]);

    let bargs: Vec<String> = vec![
        "--dll".into(), opts.dll.clone(),
        "--width".into(), iw.to_string(),
        "--height".into(), ih.to_string(),
        "--flow".into(), flow.to_string(),
        "--multiplier".into(), opts.multiplier.to_string(),
        "--performance".into(), "--no-fp16".into(),
    ];

    let mut eargs: Vec<String> = vec![
        "-v".into(), "error".into(),
        "-f".into(), "rawvideo".into(), "-pix_fmt".into(), "rgba".into(),
        "-s".into(), format!("{}x{}", iw, ih),
        "-r".into(), out_fps.to_string(),
        "-i".into(), "-".into(),
    ];
    #[cfg(windows)]
    {
        // Windows has no VA-API: use the same software x264 path as the app.
        let vf = if scaled {
            format!("scale={}:{}:flags=lanczos,format=yuv420p", opts.width, opts.height)
        } else {
            "format=yuv420p".to_string()
        };
        eargs.extend([
            "-vf".into(), vf,
            "-c:v".into(), "libx264".into(),
            "-preset".into(), "ultrafast".into(),
            "-crf".into(), "18".into(),
        ]);
    }
    #[cfg(not(windows))]
    {
        eargs.extend([
            "-init_hw_device".into(), "vaapi=va:/dev/dri/renderD128".into(),
            "-filter_hw_device".into(), "va".into(),
            "-vf".into(), format!("{}format=nv12,hwupload",
                if scaled { format!("scale={}:{}:flags=lanczos,", opts.width, opts.height) }
                else { String::new() }),
            "-c:v".into(), "h264_vaapi".into(), "-qp".into(), "20".into(),
        ]);
        if low_mem { eargs.extend(["-low_power".into(), "1".into()]); }
    }
    eargs.extend(["-y".into(), out_s]);

    let started = std::time::Instant::now();
    let mut decode = command(&opts.ffmpeg).args(&dargs)
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()
        .map_err(|e| format!("decode: {}", e))?;
    let mut bridge = command(&opts.bridge).args(&bargs)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()
        .map_err(|e| format!("bridge: {}", e))?;
    let mut encode = command(&opts.ffmpeg).args(&eargs)
        .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
        .map_err(|e| format!("encode: {}", e))?;

    // Two conveyor belts: decode → bridge and bridge → encode. Missing either
    // one fills the pipe and deadlocks all three processes.
    let mut dout = decode.stdout.take().unwrap();
    let mut bin = bridge.stdin.take().unwrap();
    let in_pipe = thread::spawn(move || { let _ = io::copy(&mut dout, &mut bin); });
    let mut bout = bridge.stdout.take().unwrap();
    let mut ein = encode.stdin.take().unwrap();
    let out_pipe = thread::spawn(move || { let _ = io::copy(&mut bout, &mut ein); });

    let mut berr = bridge.stderr.take().unwrap();
    let log_thread = thread::spawn(move || {
        let mut log = String::new();
        let _ = berr.read_to_string(&mut log);
        log
    });

    // Never block the UI forever on a failed stage. Poll with a deadline and
    // kill the pipeline if one process refuses to exit.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(180);
    let (ds, bs, es) = loop {
        let ds = decode.try_wait().map_err(|e| e.to_string())?;
        let bs = bridge.try_wait().map_err(|e| e.to_string())?;
        let es = encode.try_wait().map_err(|e| e.to_string())?;
        if let (Some(ds), Some(bs), Some(es)) = (ds, bs, es) {
            break (ds, bs, es);
        }
        // Decode and bridge can both finish before FFmpeg drains the last
        // encoded frames — that is normal. Only the encoder exiting early
        // means a broken pipe; kill the survivors instead of hanging forever.
        if es.is_some() {
            let _ = decode.kill();
            let _ = bridge.kill();
            let _ = encode.kill();
            let early_log = log_thread.join().unwrap_or_default();
            return Err(format!(
                "benchmark pipeline stopped early (decode {}, bridge {}, encode {}): {}",
                ds.is_some(), bs.is_some(), es.is_some(), early_log.trim()));
        }
        if std::time::Instant::now() > deadline {
            let _ = decode.kill();
            let _ = bridge.kill();
            let _ = encode.kill();
            return Err(format!(
                "benchmark pipeline timed out (decode {}, bridge {}, encode {})",
                ds.is_some(), bs.is_some(), es.is_some()));
        }
        thread::sleep(std::time::Duration::from_millis(50));
    };
    let log = log_thread.join().unwrap_or_default();
    let _ = in_pipe.join();
    let _ = out_pipe.join();
    let secs = started.elapsed().as_secs_f64().max(0.001);
    let _ = fs::remove_file(&out);

    if !ds.success() || !bs.success() || !es.success() {
        return Err(format!("benchmark pipeline failed (decode {}, bridge {}, encode {}): {}",
            ds, bs, es, log.trim()));
    }
    let out_frames = log.lines().find_map(|l| {
        if l.contains("Done:") && l.contains("output frames") {
            l.split(", ").nth(1)
                .and_then(|s| s.split_whitespace().next())
                .and_then(|s| s.parse::<u64>().ok())
        } else { None }
    }).unwrap_or_else(|| (opts.fps * opts.seconds * opts.multiplier as f64).round() as u64);

    Ok(BenchResult {
        height, flow, low_mem, seconds: secs,
        fps: out_frames as f64 / secs, out_frames,
    })
}

#[tauri::command]
async fn benchmark(opts: BenchOptions) -> Result<Vec<BenchResult>, String> {
    // The sweep spawns ffmpeg/bridge and waits tens of seconds — keep it off
    // the UI thread so the window stays responsive while it runs.
    tauri::async_runtime::spawn_blocking(move || benchmark_blocking(opts)).await
        .map_err(|e| e.to_string())?
}

fn benchmark_blocking(opts: BenchOptions) -> Result<Vec<BenchResult>, String> {
    for (name, path) in [
        ("input", opts.input.as_str()),
        ("DLL", opts.dll.as_str()),
        ("bridge", opts.bridge.as_str()),
    ] {
        if !exists(path) { return Err(format!("{} not found: {}", name, path)); }
    }
    if opts.width == 0 || opts.height == 0 || opts.fps <= 0.0 {
        return Err("probe the video first".into());
    }

    let (min_flow, min_height, full_only) = match opts.tier.as_str() {
        "speed" => (0.25f64, 480u32, false),
        "quality" => (0.75f64, opts.height, true),
        _ => (0.50f64, 540u32, false),
    };
    let mut results: Vec<BenchResult> = Vec::new();
    let mut index = 0usize;
    for height in [480u32, 540, 720, 0] {
        for flow in [0.25f64, 0.5, 0.75, 1.0] {
            results.push(bench_one(&opts, height, flow, false, index)?);
            index += 1;
        }
    }
    // Re-test the best few with low-power encode.
    let mut top = results.clone();
    top.sort_by(|a, b| b.fps.partial_cmp(&a.fps).unwrap_or(std::cmp::Ordering::Equal));
    for r in top.into_iter().take(4) {
        results.push(bench_one(&opts, r.height, r.flow, true, index)?);
        index += 1;
    }

    let mut eligible: Vec<BenchResult> = results.into_iter().filter(|r| {
        r.flow >= min_flow &&
        if full_only { r.height == 0 } else { r.height == 0 || r.height >= min_height }
    }).collect();
    eligible.sort_by(|a, b| b.fps.partial_cmp(&a.fps).unwrap_or(std::cmp::Ordering::Equal));
    if eligible.is_empty() { return Err("no config met this quality floor".into()); }
    eligible.truncate(8);
    Ok(eligible)
}

#[cfg(test)]
mod preview_tests {
    use super::*;

    #[test]
    fn preview_serves_jpeg_as_base64() {
        fs::write(preview_path(), b"abc").expect("write preview");
        assert_eq!(preview(), Some("YWJj".to_string()));
        let _ = fs::remove_file(preview_path());
    }
}

#[cfg(test)]
mod bench_tests {
    use super::*;

    // Skipped unless BENCH_TEST_INPUT is set — needs a real video, DLL and bridge.
    #[test]
    fn benchmark_runs_real_pipeline() {
        let Ok(input) = env::var("BENCH_TEST_INPUT") else { return; };
        let dll = env::var("BENCH_TEST_DLL").unwrap_or_default();
        let opts = BenchOptions {
            input, dll,
            bridge: env::var("BENCH_TEST_BRIDGE").unwrap_or_else(|_| "../build/bridge".into()),
            ffmpeg: "ffmpeg".into(),
            width: 1920, height: 1080, fps: 24.0, multiplier: 2,
            tier: "balanced".into(), seconds: 1.0,
        };
        let rows = benchmark_blocking(opts).expect("benchmark failed");
        assert!(!rows.is_empty(), "no eligible configs");
        assert!(rows[0].fps > 0.0, "zero fps");
        println!("best: {}p flow={} lowMem={} fps={:.1}",
            rows[0].height, rows[0].flow, rows[0].low_mem, rows[0].fps);
    }
}

#[tauri::command]
fn run(opts: RunOptions, state: State<'_, Arc<AppState>>) -> Result<String, String> {
    debug_log(&format!(
        "run: input={} output={} dll={} bridge={} ffmpeg={} {}x{} x{} flow={}",
        opts.input, opts.output, opts.dll, opts.bridge, opts.ffmpeg,
        opts.width, opts.height, opts.multiplier, opts.flow
    ));
    let id = format!("job-{}", NEXT_JOB.fetch_add(1, Ordering::SeqCst) + 1);
    let job = Arc::new(Mutex::new(Job::new()));
    if let Ok(mut jobs) = state.jobs.lock() {
        jobs.insert(id.clone(), job.clone());
    }
    let job2 = job.clone();
    let state = Arc::clone(&state);
    let id2 = id.clone();
    let started = std::time::Instant::now();
    thread::spawn(move || {
        match run_pipeline(opts, job2.clone(), &state, &id2) {
            Ok(()) => {
                Job::push(&job2, format!("Done in {:.1}s", started.elapsed().as_secs_f64()));
                if let Ok(mut j) = job2.lock() { j.running = false; j.done = true; }
            }
            Err(e) => {
                Job::push(&job2, format!("ERROR: {}", e));
                if let Ok(mut j) = job2.lock() { j.running = false; j.error = Some(e); }
            }
        }
    });
    Ok(id)
}

#[tauri::command]
fn status(job: String, state: State<'_, Arc<AppState>>) -> Result<Job, String> {
    let jobs = state.jobs.lock().map_err(|e| e.to_string())?;
    let Some(arc) = jobs.get(&job) else {
        debug_log(&format!("status: unknown job {}", job));
        return Err(format!("unknown job: {}", job));
    };
    let j = arc.lock().map_err(|e| e.to_string())?;
    debug_log(&format!("status: {} lines={} running={}", job, j.lines.len(), j.running));
    Ok(j.clone())
}

#[tauri::command]
fn stop(job: String, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    debug_log(&format!("stop: {}", job));
    let children = state
        .children
        .lock()
        .map_err(|e| e.to_string())?
        .remove(&job)
        .ok_or("unknown or finished job")?;
    for child in children {
        if let Ok(mut c) = child.lock() {
            let _ = c.kill();
        }
    }
    if let Ok(jobs) = state.jobs.lock() {
        if let Some(j) = jobs.get(&job) {
            if let Ok(mut job) = j.lock() {
                job.running = false;
                job.error = Some("Stopped by user".to_string());
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
fn powershell_dialog(script: &str) -> Option<String> {
    let output = command("powershell")
        .args(["-NoProfile", "-STA", "-Command", script])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!path.is_empty()).then_some(path)
}

#[tauri::command]
#[cfg(not(windows))]
fn pick() -> Option<String> {
    let output = command("zenity")
        .args(["--file-selection", "--title=Select video"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!path.is_empty()).then_some(path)
}

#[tauri::command]
#[cfg(windows)]
fn pick() -> Option<String> {
    powershell_dialog(
        "Add-Type -AssemblyName System.Windows.Forms; \
         $d = New-Object System.Windows.Forms.OpenFileDialog; \
         $d.Title = 'Select video'; \
         $d.Filter = 'Video files|*.mp4;*.mkv;*.webm;*.avi;*.mov;*.m4v|All files|*.*'; \
         if ($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { Write-Output $d.FileName }")
}

#[tauri::command]
#[cfg(not(windows))]
fn pick_folder() -> Option<String> {
    let output = command("zenity")
        .args(["--file-selection", "--directory", "--title=Select output folder"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!path.is_empty()).then_some(path)
}

#[tauri::command]
#[cfg(windows)]
fn pick_folder() -> Option<String> {
    powershell_dialog(
        "Add-Type -AssemblyName System.Windows.Forms; \
         $d = New-Object System.Windows.Forms.FolderBrowserDialog; \
         $d.Description = 'Select output folder'; \
         if ($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { Write-Output $d.SelectedPath }")
}

#[tauri::command]
#[cfg(not(windows))]
fn open(path: String) {
    let _ = command("xdg-open").arg(path).spawn();
}

#[tauri::command]
#[cfg(windows)]
fn open(path: String) {
    let _ = command("explorer").arg(path).spawn();
}

// GPU busy % via intel_gpu_top JSON, when the kernel doesn't expose sysfs
// gpu_busy_percent. Requires cap_perfmon on intel_gpu_top.
#[cfg(unix)]
fn intel_gpu_top_busy() -> Option<f64> {
    let output = command("intel_gpu_top")
        .args(["-s", "100", "-n", "2", "-J", "-o", "-"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output().ok()?;
    if !output.status.success() { return None; }
    let text = String::from_utf8_lossy(&output.stdout);
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let sample = value.as_array()?.last()?.clone();
    let engines = sample.get("engines")?.as_object()?;
    let mut max_busy = 0.0f64;
    let mut saw = false;
    for engine in engines.values() {
        if let Some(busy) = engine.get("busy").and_then(|b| b.as_f64()) {
            saw = true;
            if busy > max_busy { max_busy = busy; }
        }
    }
    if saw { Some(max_busy) } else { None }
}

// Current system resource usage, for the log-footer readout.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ResourceStats {
    cpu_percent: f64,
    mem_used_kb: u64,
    mem_total_kb: u64,
    mem_percent: f64,
    gpu_percent: Option<f64>,
}

#[cfg(unix)]
fn cpu_times() -> (u64, u64) {
    let Ok(stat) = fs::read_to_string("/proc/stat") else { return (0, 0); };
    let Some(line) = stat.lines().next() else { return (0, 0); };
    let fields: Vec<u64> = line.split_whitespace()
        .skip(1).filter_map(|s| s.parse::<u64>().ok()).collect();
    let total: u64 = fields.iter().sum();
    let idle = fields.get(3).copied().unwrap_or(0) + fields.get(4).copied().unwrap_or(0);
    (total, idle)
}

#[tauri::command]
fn resources() -> ResourceStats {
    let mut out = ResourceStats {
        cpu_percent: 0.0, mem_used_kb: 0, mem_total_kb: 0,
        mem_percent: 0.0, gpu_percent: None,
    };

    #[cfg(unix)]
    {
        let (t1, i1) = cpu_times();
        thread::sleep(std::time::Duration::from_millis(120));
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
                    total_kb = rest.split_whitespace().next()
                        .and_then(|s| s.parse().ok()).unwrap_or(0);
                } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
                    avail_kb = rest.split_whitespace().next()
                        .and_then(|s| s.parse().ok()).unwrap_or(0);
                }
            }
            out.mem_total_kb = total_kb;
            out.mem_used_kb = total_kb.saturating_sub(avail_kb);
            if total_kb > 0 {
                out.mem_percent = out.mem_used_kb as f64 / total_kb as f64 * 100.0;
            }
        }

        // Intel i915 exposes GPU busy % in sysfs.
        if let Ok(cards) = fs::read_dir("/sys/class/drm") {
            for entry in cards.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.starts_with("card") || name.contains("renderD") { continue; }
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

#[cfg(all(test, unix))]
mod resource_tests {
    #[test]
    fn resources_reports_real_memory() {
        let r = super::resources();
        assert!(r.mem_total_kb > 0, "mem_total_kb");
        assert!(r.mem_used_kb <= r.mem_total_kb, "used <= total");
        assert!(r.mem_percent >= 0.0 && r.mem_percent <= 100.0, "mem_percent");
    }
}

#[tauri::command]
fn path_exists(path: String) -> bool { exists(&path) }

fn main() {
    debug_log("app starting");
    tauri::Builder::default()
        .manage(Arc::new(AppState::default()))
        .invoke_handler(tauri::generate_handler![detect, probe, run, benchmark, preview, status, stop, pick, pick_folder, open, resources, path_exists])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
