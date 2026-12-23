// lsfg-vfi (CPUI build) Windows installer launcher.
//
// Embedded PowerShell script + UAC manifest. Starts elevated, resolves the
// interactive (non-admin) user so files land in the right profile, finds the
// Windows zip beside this exe (or downloads the latest release), extracts it,
// and runs the embedded installer with -NoWinget so dependencies are installed
// into the target user's app directory rather than the administrator profile.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const EMBEDDED_INSTALLER: &str = include_str!("install.ps1");
// The newest stable release may be Linux-only; scan recent releases for the
// first one that actually carries a Windows zip (including prereleases).
const API_RELEASES: &str = "https://api.github.com/repos/TheOwn68/lsfg-vfi/releases?per_page=20";

#[link(name = "kernel32")]
extern "system" {
    fn WTSGetActiveConsoleSessionId() -> u32;
}

#[link(name = "wtsapi32")]
extern "system" {
    fn WTSQuerySessionInformationW(
        server: *const u16,
        session: u32,
        info_class: u32,
        buffer: *mut *mut u16,
        bytes: *mut u32,
    ) -> i32;
    fn WTSFreeMemory(ptr: *mut u16);
}

const WTS_USER_NAME: u32 = 5;

fn run(program: &str, args: &[&str]) -> Result<Output, String> {
    Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("failed to run {}: {}", program, e))
}

fn interactive_profile() -> PathBuf {
    unsafe {
        let session = WTSGetActiveConsoleSessionId();
        let mut buffer: *mut u16 = std::ptr::null_mut();
        let mut bytes: u32 = 0;
        // Null server = local machine, WTSUserName = 5.
        if WTSQuerySessionInformationW(
            std::ptr::null(),
            session,
            WTS_USER_NAME,
            &mut buffer,
            &mut bytes,
        ) != 0
            && !buffer.is_null()
        {
            let name = std::slice::from_raw_parts(buffer, (bytes / 2) as usize);
            let user = String::from_utf16_lossy(name)
                .trim_end_matches('\0')
                .to_string();
            WTSFreeMemory(buffer);
            if !user.is_empty()
                && !user.contains('\\')
                && !user.contains('/')
                && !user.contains("..")
            {
                let profile = PathBuf::from("C:\\Users").join(&user);
                if profile.is_dir() {
                    return profile;
                }
            }
        }
    }
    env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("C:\\"))
}

fn has_tool(name: &str) -> bool {
    Command::new(name)
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn find_zip(dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if path.is_file()
            && name.to_lowercase().ends_with("-windows-x86_64.zip")
            && name.to_lowercase().starts_with("lsfg-vfi-")
        {
            return Some(path);
        }
    }
    None
}

fn windows_asset_url(json: &str) -> Option<String> {
    for part in json.split("\"browser_download_url\"").skip(1) {
        let mut chars = part.chars().skip_while(|c| *c != '"');
        if chars.next().is_none() {
            continue;
        }
        let url: String = chars.take_while(|c| *c != '"').collect();
        if url.to_lowercase().contains("windows-x86_64.zip") {
            return Some(url);
        }
    }
    None
}

fn download_zip(exe_dir: &Path) -> Result<PathBuf, String> {
    println!("[*] No Windows zip found beside install.exe; fetching latest release...");
    if !has_tool("curl.exe") {
        return Err("curl.exe not found; download the Windows zip manually and place it beside install.exe".into());
    }
    let api = run("curl.exe", &["-fsSL", "--max-time", "20", API_RELEASES])?;
    if !api.status.success() {
        return Err("could not query the GitHub release API".into());
    }
    let json = String::from_utf8_lossy(&api.stdout);
    let url = windows_asset_url(&json)
        .ok_or_else(|| "no recent release has a windows-x86_64.zip asset".to_string())?;
    let filename = url.rsplit('/').next().unwrap_or("lsfg-vfi-windows-x86_64.zip");
    let path = exe_dir.join(filename);
    println!("[*] Downloading {}", filename);
    let out = run(
        "curl.exe",
        &["-fL", "--retry", "2", "--max-time", "900", "-o", path.to_str().unwrap_or(filename), &url],
    )?;
    if !out.status.success() {
        return Err("download failed".into());
    }
    Ok(path)
}

fn find_source_dir(root: &Path, depth: u32) -> Option<PathBuf> {
    if root.join("lsfg-vfi-cpui.exe").is_file() && root.join("bridge.exe").is_file() {
        return Some(root.to_path_buf());
    }
    if depth == 0 {
        return None;
    }
    let entries = fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        if entry.path().is_dir() {
            if let Some(found) = find_source_dir(&entry.path(), depth - 1) {
                return Some(found);
            }
        }
    }
    None
}

fn extract_zip(zip: &Path, dest: &Path) -> Result<PathBuf, String> {
    if dest.exists() {
        let _ = fs::remove_dir_all(dest);
    }
    fs::create_dir_all(dest).map_err(|e| e.to_string())?;
    let ps = format!(
        "\u{FEFF}$ErrorActionPreference = 'Stop'\n$ProgressPreference = 'SilentlyContinue'\nExpand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force\n",
        zip.to_string_lossy().replace('\'', "''"),
        dest.to_string_lossy().replace('\'', "''"),
    );
    let script = dest.join("expand.ps1");
    fs::write(&script, ps.as_bytes()).map_err(|e| e.to_string())?;
    let out = run(
        "powershell",
        &["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", script.to_str().unwrap_or("expand.ps1")],
    )?;
    let failed = !out.status.success();
    let message = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let _ = fs::remove_file(&script);
    if failed {
        return Err(if message.is_empty() { "Expand-Archive failed".into() } else { message });
    }
    find_source_dir(dest, 3).ok_or_else(|| "no lsfg-vfi-cpui.exe/bridge.exe found in zip".into())
}

fn main() {
    println!("[*] lsfg-vfi installer (elevated launcher)");

    let exe = env::current_exe().expect("cannot locate install.exe");
    let exe_dir = exe.parent().unwrap_or(Path::new(".")).to_path_buf();

    let profile = interactive_profile();
    let install_dir = profile.join("AppData\\Local\\lsfg-vfi");
    let shortcut_dir = profile.join("AppData\\Roaming\\Microsoft\\Windows\\Start Menu\\Programs");
    println!("[*] Installing for user profile: {}", profile.display());

    let zip = match find_zip(&exe_dir) {
        Some(path) => path,
        None => match download_zip(&exe_dir) {
            Ok(path) => path,
            Err(e) => {
                eprintln!("[X] {}", e);
                std::process::exit(1);
            }
        },
    };

    let extract_dir = exe_dir.join(format!("lsfg-vfi-install-extract-{}", std::process::id()));
    let source = match extract_zip(&zip, &extract_dir) {
        Ok(path) => path,
        Err(e) => {
            eprintln!("[X] could not extract {}: {}", zip.display(), e);
            std::process::exit(1);
        }
    };
    println!("[*] Source: {}", source.display());

    let script_path: PathBuf = env::temp_dir().join(format!("lsfg-vfi-embedded-install-{}.ps1", std::process::id()));
    fs::write(&script_path, EMBEDDED_INSTALLER.as_bytes()).expect("cannot write embedded script");

    let mut args: Vec<OsString> = vec![
        "-NoProfile".into(),
        "-ExecutionPolicy".into(),
        "Bypass".into(),
        "-File".into(),
        script_path.as_os_str().to_os_string(),
        "-SourceDir".into(),
        source.as_os_str().to_os_string(),
        "-InstallDir".into(),
        install_dir.as_os_str().to_os_string(),
        "-ShortcutDir".into(),
        shortcut_dir.as_os_str().to_os_string(),
        "-NoWinget".into(),
    ];

    let status = Command::new("powershell")
        .args(&args)
        .status()
        .expect("cannot start PowerShell");
    let _ = fs::remove_file(&script_path);
    let _ = fs::remove_dir_all(&extract_dir);

    if !status.success() {
        eprintln!("[X] installer script failed with {}", status);
        std::process::exit(status.code().unwrap_or(1));
    }
    println!("[OK] install complete: {}", install_dir.display());
}
