//! Dependency-free Cargo build-script helper for embedding an ICO into a Windows MSVC binary.
//! Include from a build script with `#[path = "..."] mod embed;`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Compile `icon` as resource id 1 into `bin` and link the resulting `.res`.
/// No-op unless the target is Windows MSVC.
pub fn embed_icon(icon: &str, bin: &str) {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || !env::var("TARGET").unwrap_or_default().contains("-msvc")
    {
        return;
    }

    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR not set"));
    let crate_dir =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set"));
    let src = crate_dir.join(icon);
    let manifest = crate_dir.join("../../scripts/windows-application.manifest");
    println!("cargo:rerun-if-changed={}", src.display());
    println!("cargo:rerun-if-changed={}", manifest.display());

    // Use CWD-relative asset names so no path escaping is needed inside the RC file.
    fs::copy(&src, out.join("embed_icon.ico"))
        .unwrap_or_else(|e| panic!("failed to copy {}: {e}", src.display()));
    fs::copy(&manifest, out.join("windows-application.manifest"))
        .unwrap_or_else(|e| panic!("failed to copy {}: {e}", manifest.display()));

    let name = env::var("CARGO_PKG_NAME").unwrap_or_default();
    let version = env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let nums = version_numbers(&version);
    let rc_file = out.join(format!("embed_{}.rc", safe(bin)));
    let res = out.join(format!("embed_{}.res", safe(bin)));
    let text = format!(
        "1 ICON \"embed_icon.ico\"\n\
         1 24 \"windows-application.manifest\"\n\
         1 VERSIONINFO\n\
         FILEVERSION {nums}\nPRODUCTVERSION {nums}\n\
         FILEFLAGSMASK 0x3fL\nFILEFLAGS 0x0L\nFILEOS 0x40004L\nFILETYPE 0x1L\nFILESUBTYPE 0x0L\n\
         BEGIN\nBLOCK \"StringFileInfo\"\nBEGIN\nBLOCK \"040904b0\"\nBEGIN\n\
         VALUE \"FileDescription\", \"{name}\"\n\
         VALUE \"FileVersion\", \"{version}\"\n\
         VALUE \"ProductVersion\", \"{version}\"\n\
         END\nEND\nBLOCK \"VarFileInfo\"\nBEGIN\nVALUE \"Translation\", 0x409, 1200\nEND\nEND\n",
        nums = nums,
        name = escape(&name),
        version = escape(&version),
    );
    fs::write(&rc_file, text).unwrap_or_else(|e| panic!("failed to write RC file: {e}"));

    let rc_exe =
        find_rc().unwrap_or_else(|| panic!("rc.exe not found; set RC or install the Windows SDK"));
    let status = Command::new(&rc_exe)
        .current_dir(&out)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res)
        .arg(&rc_file)
        .status()
        .unwrap_or_else(|e| panic!("failed to run {}: {e}", rc_exe.display()));
    if !status.success() {
        panic!("rc.exe failed with {status}");
    }

    println!("cargo:rustc-link-arg-bin={bin}=/MANIFEST:NO");
    println!("cargo:rustc-link-arg-bin={bin}={}", res.display());
}

fn find_rc() -> Option<PathBuf> {
    ["RC", "RC_EXE"]
        .iter()
        .filter_map(env::var_os)
        .map(PathBuf::from)
        .find(|p| p.is_file())
        .or_else(|| {
            let dir = env::var("WindowsSdkDir").ok()?;
            let ver = env::var("WindowsSDKVersion").ok()?;
            let p = Path::new(&dir)
                .join("bin")
                .join(ver.trim_end_matches(['\\', '/']))
                .join(host_arch())
                .join("rc.exe");
            p.is_file().then_some(p)
        })
        .or_else(latest_sdk_rc)
        .or_else(|| {
            let path = env::var_os("PATH")?;
            env::split_paths(&path)
                .map(|d| d.join("rc.exe"))
                .find(|p| p.is_file())
        })
}

fn latest_sdk_rc() -> Option<PathBuf> {
    let base = env::var_os("ProgramFiles(x86)")
        .map(PathBuf::from)
        .or_else(|| env::var_os("ProgramFiles").map(PathBuf::from))?;
    let root = base.join("Windows Kits").join("10").join("bin");
    let mut dirs: Vec<(Vec<u32>, PathBuf)> = fs::read_dir(root)
        .ok()?
        .filter_map(|e| {
            let e = e.ok()?;
            let n = e.file_name().into_string().ok()?;
            if !n.starts_with("10.") {
                return None;
            }
            let v = n.split('.').map(|x| x.parse().unwrap_or(0)).collect();
            let rc = e.path().join(host_arch()).join("rc.exe");
            rc.is_file().then_some((v, rc))
        })
        .collect();
    dirs.sort_by(|a, b| b.0.cmp(&a.0));
    dirs.into_iter().next().map(|(_, p)| p)
}

fn host_arch() -> &'static str {
    let h = env::var("HOST").unwrap_or_default();
    if h.starts_with("x86_64") {
        "x64"
    } else if h.starts_with("aarch64") {
        "arm64"
    } else {
        "x86"
    }
}

fn version_numbers(v: &str) -> String {
    let mut p: Vec<u16> = v
        .split(['-', '+'])
        .next()
        .unwrap_or("")
        .split('.')
        .map(|x| x.parse().unwrap_or(0))
        .take(4)
        .collect();
    p.resize(4, 0);
    p.iter().map(u16::to_string).collect::<Vec<_>>().join(",")
}

fn safe(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}
