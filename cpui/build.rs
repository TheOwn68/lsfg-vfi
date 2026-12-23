fn main() {
    let target = std::env::var("TARGET").unwrap_or_default();
    if !target.contains("windows") {
        return;
    }
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    let rc = format!("{manifest_dir}/windows/app.rc");
    let out_dir = std::env::var("OUT_DIR").unwrap_or_default();
    let obj = format!("{out_dir}/app.o");
    // Only the GNU toolchain can embed the icon cross-compile style we use;
    // on MSVC the resource compiler name differs, so warn and skip there.
    if !target.contains("gnu") {
        println!("cargo:warning=lsfg-vfi-cpui icon embedding skipped for non-gnu Windows target");
        return;
    }
    let windres = if std::process::Command::new("x86_64-w64-mingw32-windres")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
    {
        "x86_64-w64-mingw32-windres"
    } else {
        "windres"
    };
    let ok = std::process::Command::new(windres)
        .args([&rc, "-O", "coff", "-o", &obj])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        println!("cargo:rustc-link-arg={obj}");
        println!("cargo:rerun-if-changed={rc}");
        println!("cargo:rerun-if-changed={manifest_dir}/windows/icon.ico");
    } else {
        println!("cargo:warning=windres failed; building without embedded icon");
    }
}
