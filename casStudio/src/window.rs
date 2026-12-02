//! Abertura da janela: navegador Chromium em modo aplicativo (perfil proprio) ou navegador padrao.

use std::path::{Path, PathBuf};
use std::process::Stdio;

fn exists(p: PathBuf) -> Option<PathBuf> {
    p.is_file().then_some(p)
}

#[cfg(windows)]
fn candidates() -> Vec<PathBuf> {
    let mut v = Vec::new();
    let rel = [
        r"Microsoft\Edge\Application\msedge.exe",
        r"Google\Chrome\Application\chrome.exe",
        r"BraveSoftware\Brave-Browser\Application\brave.exe",
    ];
    for r in rel {
        for var in ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"] {
            if let Some(base) = std::env::var_os(var) {
                v.push(PathBuf::from(base).join(r));
            }
        }
    }
    v
}

#[cfg(target_os = "macos")]
fn candidates() -> Vec<PathBuf> {
    let apps = [
        "Google Chrome.app/Contents/MacOS/Google Chrome",
        "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        "Chromium.app/Contents/MacOS/Chromium",
        "Brave Browser.app/Contents/MacOS/Brave Browser",
    ];
    let mut v: Vec<PathBuf> = apps.iter().map(|a| Path::new("/Applications").join(a)).collect();
    v.extend(apps.iter().map(|a| crate::store::home_dir().join("Applications").join(a)));
    v
}

#[cfg(not(any(windows, target_os = "macos")))]
fn candidates() -> Vec<PathBuf> {
    let names = ["google-chrome", "google-chrome-stable", "chromium", "chromium-browser", "microsoft-edge", "brave-browser"];
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut v = Vec::new();
    for n in names {
        for d in std::env::split_paths(&path) {
            v.push(d.join(n));
        }
    }
    v
}

pub fn find_browser() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("CASSTUDIO_BROWSER").filter(|v| !v.is_empty()) {
        return exists(PathBuf::from(p));
    }
    candidates().into_iter().find_map(exists)
}

/// Argumentos do Chromium em modo aplicativo.
pub fn app_args(url: &str, profile: &Path) -> Vec<String> {
    vec![
        format!("--app={url}"),
        format!("--user-data-dir={}", profile.display()),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        "--window-size=1400,900".into(),
    ]
}

#[allow(clippy::large_enum_variant)]
pub enum Opened {
    /// Navegador Chromium proprio: encerrar o casstudio quando este processo terminar.
    App(tokio::process::Child),
    /// Navegador padrao (nao ha processo para acompanhar).
    Default,
}

fn quiet(cmd: &mut std::process::Command) -> &mut std::process::Command {
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

pub fn open_default(url: &str) -> std::io::Result<()> {
    #[cfg(windows)]
    let mut c = {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "start", "", url]);
        c
    };
    #[cfg(target_os = "macos")]
    let mut c = {
        let mut c = std::process::Command::new("open");
        c.arg(url);
        c
    };
    #[cfg(not(any(windows, target_os = "macos")))]
    let mut c = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(url);
        c
    };
    quiet(&mut c).spawn().map(|_| ())
}

pub fn open(url: &str, config_dir: &Path) -> std::io::Result<Opened> {
    if let Some(b) = find_browser() {
        let profile = config_dir.join("browser-profile");
        std::fs::create_dir_all(&profile)?;
        let mut c = std::process::Command::new(b);
        c.args(app_args(url, &profile));
        quiet(&mut c);
        let mut tc = tokio::process::Command::from(c);
        tc.kill_on_drop(false);
        return tc.spawn().map(Opened::App);
    }
    open_default(url)?;
    Ok(Opened::Default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argumentos_do_modo_aplicativo() {
        let a = app_args("http://127.0.0.1:1/?t=x", Path::new("/p"));
        assert_eq!(a[0], "--app=http://127.0.0.1:1/?t=x");
        assert!(a.iter().any(|x| x.starts_with("--user-data-dir=") && x.contains("p")));
        for f in ["--no-first-run", "--no-default-browser-check", "--window-size=1400,900"] {
            assert!(a.iter().any(|x| x == f), "{f}");
        }
    }
}
