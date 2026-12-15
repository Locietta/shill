//! `shill --doctor`: fast, read-only self-check for Windows dev environments and agent harnesses.

use std::path::{Path, PathBuf};

use crate::util::{display_path, env_var_os};

pub(crate) const ARG: &str = "--doctor";

const EXPECTED_TOOLS: &[&str] = &["grep", "sed", "diff", "make", "awk", "rg", "jq"];
const DEV_TOOLCHAINS: &[&str] = &[
    "git", "node", "npm", "python", "uv", "cargo", "go", "java", "dotnet", "docker",
];

pub(crate) fn run() -> ! {
    let report = collect_report();
    print!("{report}");
    std::process::exit(0);
}

fn collect_report() -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let exe = std::env::current_exe().ok();
    let _ = writeln!(
        out,
        "shill {} (brush {}, {})",
        env!("CARGO_PKG_VERSION"),
        brush_shell::productinfo::PRODUCT_VERSION,
        brush_shell::productinfo::PRODUCT_GIT_VERSION
    );
    if let Some(ref exe) = exe {
        let _ = writeln!(out, "  exe: {}", display_path(exe));
    }

    // Bundled tools directory
    let tools_dir = env_var_os("TOOLS_DIR")
        .map(PathBuf::from)
        .or_else(|| exe.as_ref()?.parent().map(|p| p.join("tools")))
        .filter(|d| is_dir(d));
    match tools_dir {
        Some(ref dir) => {
            let missing: Vec<&str> = EXPECTED_TOOLS
                .iter()
                .copied()
                .filter(|t| !is_file(&dir.join(format!("{t}.exe"))) && !is_file(&dir.join(t)))
                .collect();
            if missing.is_empty() {
                let _ = writeln!(out, "  tools: ok ({})", display_path(dir));
            } else {
                let _ = writeln!(
                    out,
                    "  tools: {} (missing: {})",
                    display_path(dir),
                    missing.join(", ")
                );
            }
        }
        None => {
            let _ = writeln!(
                out,
                "  tools: not found beside executable (coreutils still built in)"
            );
        }
    }

    // Active console code page (Windows)
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{GetConsoleCP, GetConsoleOutputCP};
        // SAFETY: plain Win32 query calls.
        let (in_cp, out_cp) = unsafe { (GetConsoleCP(), GetConsoleOutputCP()) };
        let _ = writeln!(out, "  console cp: in={in_cp} out={out_cp}");
    }

    // PATH / toolchains
    let path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    let path_exts = path_exts();
    let (have, missing): (Vec<&str>, Vec<&str>) = DEV_TOOLCHAINS
        .iter()
        .copied()
        .partition(|t| find_on_path(&path_dirs, &path_exts, t).is_some());
    let _ = writeln!(
        out,
        "  toolchains: {}",
        if have.is_empty() {
            "none".into()
        } else {
            have.join(", ")
        }
    );
    if !missing.is_empty() {
        let _ = writeln!(out, "  not on PATH: {}", missing.join(", "));
    }

    if let Some(bash) = find_on_path(&path_dirs, &path_exts, "bash") {
        let _ = writeln!(out, "  first bash on PATH: {}", display_path(&bash));
    }
    if let Some(py3) = find_on_path(&path_dirs, &path_exts, "python3") {
        let _ = writeln!(out, "  python3 on PATH: {}", display_path(&py3));
    } else if find_on_path(&path_dirs, &path_exts, "python").is_some() {
        let _ = writeln!(
            out,
            "  python3: falls back to `python` (SHILL_NO_ENV_DEFAULTS=1 disables)"
        );
    }

    #[cfg(windows)]
    {
        let program_files_x86 = std::env::var_os("ProgramFiles(x86)")
            .filter(|v| !v.is_empty())
            .map_or_else(|| PathBuf::from(r"C:\Program Files (x86)"), PathBuf::from);
        let vswhere = program_files_x86
            .join("Microsoft Visual Studio")
            .join("Installer")
            .join("vswhere.exe");
        let _ = writeln!(
            out,
            "  msvc-env: {}",
            if is_file(&vswhere) {
                "Visual Studio detected"
            } else {
                "Visual Studio not detected"
            }
        );
    }

    // Agent harness integrations
    let _ = writeln!(out, "  harnesses:");
    for (label, path, needle) in harness_configs() {
        let status = match std::fs::read_to_string(&path) {
            Ok(text) if text.to_ascii_lowercase().contains(needle) => "configured",
            Ok(_) => "present (not wired to shill)",
            Err(_) => "not found",
        };
        let _ = writeln!(out, "    {label:<18} {status} ({})", display_path(&path));
    }

    out
}

fn is_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file())
}

fn is_dir(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_dir())
}

fn path_exts() -> Vec<String> {
    if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
            .split(';')
            .filter(|e| !e.is_empty())
            .map(str::to_owned)
            .collect()
    } else {
        vec![String::new()]
    }
}

fn find_on_path(dirs: &[PathBuf], exts: &[String], name: &str) -> Option<PathBuf> {
    for dir in dirs {
        for ext in exts {
            let candidate = dir.join(format!("{name}{ext}"));
            if std::fs::metadata(&candidate).is_ok_and(|m| m.is_file() && m.len() > 0) {
                return Some(candidate);
            }
        }
    }
    None
}

fn harness_configs() -> Vec<(&'static str, PathBuf, &'static str)> {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from);
    let appdata = std::env::var_os("APPDATA").map(PathBuf::from);
    let mut items = Vec::new();
    if let Some(ref h) = home {
        items.push((
            "Claude Code",
            h.join(".claude").join("settings.json"),
            "shill",
        ));
        items.push(("Codex CLI", h.join(".codex").join("config.toml"), "shill"));
        items.push((
            "Gemini CLI",
            h.join(".gemini").join("settings.json"),
            "shill",
        ));
        items.push((
            "Antigravity MCP",
            h.join(".gemini").join("config").join("mcp_config.json"),
            "shill",
        ));
        items.push((
            "Antigravity hooks",
            h.join(".gemini").join("config").join("hooks.json"),
            "shill",
        ));
    }
    if let Some(ref a) = appdata {
        items.push((
            "Claude Desktop",
            a.join("Claude").join("claude_desktop_config.json"),
            "shill",
        ));
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_includes_version_and_sections() {
        let r = collect_report();
        assert!(r.starts_with("shill "), "{r}");
        assert!(r.contains("toolchains:"), "{r}");
        assert!(r.contains("harnesses:"), "{r}");
    }
}
