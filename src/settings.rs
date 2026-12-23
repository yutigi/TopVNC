use std::fs;
use std::io;
#[cfg(any(target_os = "windows", target_os = "linux"))]
use std::io::Write;
use std::path::PathBuf;
#[cfg(any(target_os = "windows", target_os = "linux"))]
use std::process::{Command, Stdio};

use crate::ui::Config;

fn directory() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(not(target_os = "windows"))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")));
    base.filter(|path| path.is_absolute())
        .map(|base| base.join("TopVNC"))
}

pub fn viewer_cert_dir() -> Option<PathBuf> {
    directory().map(|dir| dir.join(topvnc::transport::LOCAL_CERT_DIR))
}

#[cfg(target_os = "windows")]
fn protected_password(password: &str, protect: bool) -> io::Result<String> {
    let code = if protect {
        "Add-Type -AssemblyName System.Security; $bytes=[Text.Encoding]::UTF8.GetBytes([Console]::In.ReadToEnd()); [Console]::Out.Write([Convert]::ToBase64String([Security.Cryptography.ProtectedData]::Protect($bytes,$null,[Security.Cryptography.DataProtectionScope]::CurrentUser)))"
    } else {
        "Add-Type -AssemblyName System.Security; $bytes=[Convert]::FromBase64String([Console]::In.ReadToEnd()); [Console]::Out.Write([Text.Encoding]::UTF8.GetString([Security.Cryptography.ProtectedData]::Unprotect($bytes,$null,[Security.Cryptography.DataProtectionScope]::CurrentUser)))"
    };
    let mut child = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", code])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(password.as_bytes())?;
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "Windows could not protect the saved password: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    String::from_utf8(output.stdout).map_err(|_| io::Error::other("invalid password encoding"))
}

#[cfg(target_os = "linux")]
fn saved_password(host: &str, port: &str, password: Option<&str>) -> io::Result<String> {
    let mut command = Command::new("secret-tool");
    if password.is_some() {
        command.args(["store", "--label=TopVNC session"]);
    } else {
        command.arg("lookup");
    }
    command.args(["application", "topvnc", "host", host, "port", port]);
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    if let Some(password) = password {
        child.stdin.take().unwrap().write_all(password.as_bytes())?;
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(io::Error::other("system secret store is unavailable"));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_end_matches('\n')
        .to_owned())
}

pub fn load(config: &mut Config) {
    let Some(dir) = directory() else { return };
    if let Ok(saved) = fs::read_to_string(dir.join("zoom-shortcuts"))
        && let Ok(enabled) = saved.trim().parse()
    {
        config.zoom_shortcuts = enabled;
    }
    if let Ok(saved) = fs::read_to_string(dir.join("windows-key"))
        && let Ok(enabled) = saved.trim().parse()
    {
        config.windows_key = enabled;
    }
    if let Ok(saved) = fs::read_to_string(dir.join("clipboard"))
        && let Ok(shared) = saved.trim().parse()
    {
        config.clipboard = shared;
    }
    if let Ok(saved) = fs::read_to_string(dir.join("apps-view"))
        && let Some(view) = crate::window_picker::View::from_name(saved.trim())
    {
        config.apps_view = view;
    }
    let Ok(contents) = fs::read_to_string(dir.join("last-session")) else {
        return;
    };
    let mut lines = contents.lines();
    if lines.next() != Some("topvnc-session-1") {
        return;
    }
    let (Some(host), Some(port)) = (lines.next(), lines.next()) else {
        return;
    };
    if host.is_empty()
        || host.chars().any(char::is_whitespace)
        || port.parse::<u16>().ok().filter(|port| *port > 0).is_none()
    {
        return;
    }
    config.host = host.to_owned();
    config.port = port.to_owned();
    #[cfg(target_os = "windows")]
    if let Some(protected) = lines.next().filter(|value| !value.is_empty())
        && let Ok(password) = protected_password(protected, false)
    {
        config.password = password;
    }
    #[cfg(target_os = "linux")]
    if let Ok(password) = saved_password(host, port, None) {
        config.password = password;
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;

    #[test]
    fn password_is_protected_for_current_user() {
        let secret = "pássword 🔐";
        let encrypted = match protected_password(secret, true) {
            Ok(value) => value,
            Err(error) if error.to_string().contains("user profile loaded") => {
                eprintln!("DPAPI test skipped: sandbox user profile is unavailable");
                return;
            }
            Err(error) => panic!("DPAPI failed: {error}"),
        };
        assert!(!encrypted.contains(secret));
        assert_eq!(protected_password(&encrypted, false).unwrap(), secret);
    }
}

pub fn save(config: &Config) -> io::Result<()> {
    let dir = directory().ok_or_else(|| io::Error::other("settings directory unavailable"))?;
    fs::create_dir_all(&dir)?;
    #[cfg(target_os = "windows")]
    let password_result = protected_password(&config.password, true);
    #[cfg(target_os = "linux")]
    let password_result = saved_password(config.host.trim(), &config.port, Some(&config.password));
    #[cfg(target_os = "macos")]
    let password_result: io::Result<String> = Ok(String::new());
    let protected = if cfg!(target_os = "windows") {
        password_result.as_ref().map(String::as_str).unwrap_or("")
    } else {
        ""
    };
    fs::write(
        dir.join("last-session"),
        format!(
            "topvnc-session-1\n{}\n{}\n{}\n",
            config.host.trim(),
            config.port,
            protected
        ),
    )?;
    password_result.map(|_| ())
}

fn save_switch(name: &str, enabled: bool) -> io::Result<()> {
    let dir = directory().ok_or_else(|| io::Error::other("settings directory unavailable"))?;
    fs::create_dir_all(&dir)?;
    fs::write(dir.join(name), if enabled { "true" } else { "false" })
}

pub fn save_zoom_shortcuts(enabled: bool) -> io::Result<()> {
    save_switch("zoom-shortcuts", enabled)
}

pub fn save_windows_key(enabled: bool) -> io::Result<()> {
    save_switch("windows-key", enabled)
}

/// Hosts whose answer about sound is remembered; the oldest is forgotten.
const MAX_AUDIO_HOSTS: usize = 100;

fn audio_host(line: &str) -> Option<(&str, bool)> {
    let (choice, host) = line.split_once(' ')?;
    Some((host, choice == "on"))
}

fn audio_choice_in(saved: &str, host: &str) -> Option<bool> {
    saved
        .lines()
        .filter_map(audio_host)
        .find(|(known, _)| *known == host)
        .map(|(_, on)| on)
}

fn plays_audio_in(saved: &str, host: &str) -> bool {
    audio_choice_in(saved, host).unwrap_or(true)
}

fn with_audio_choice(saved: &str, host: &str, on: bool) -> String {
    let mut lines = saved
        .lines()
        .filter(|line| audio_host(line).is_some_and(|(known, _)| known != host))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    lines.push(format!("{} {host}", if on { "on" } else { "off" }));
    let oldest = lines.len().saturating_sub(MAX_AUDIO_HOSTS);
    lines[oldest..].join("\n") + "\n"
}

/// Whether to play the sound of `host`: yes, unless the user turned it off
/// for that host. The microphone is never remembered.
pub fn plays_audio(host: &str) -> bool {
    directory()
        .and_then(|dir| fs::read_to_string(dir.join("audio-hosts")).ok())
        .is_none_or(|saved| plays_audio_in(&saved, host))
}

pub fn save_audio_choice(host: &str, on: bool) -> io::Result<()> {
    let dir = directory().ok_or_else(|| io::Error::other("settings directory unavailable"))?;
    fs::create_dir_all(&dir)?;
    let path = dir.join("audio-hosts");
    let saved = fs::read_to_string(&path).unwrap_or_default();
    fs::write(path, with_audio_choice(&saved, host, on))
}

pub fn save_clipboard(shared: bool) -> io::Result<()> {
    save_switch("clipboard", shared)
}

/// Remember whether the APPS tab lists the host's windows or shows cards.
pub fn save_apps_view(view: crate::window_picker::View) -> io::Result<()> {
    let dir = directory().ok_or_else(|| io::Error::other("settings directory unavailable"))?;
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("apps-view"), view.name())
}

#[cfg(test)]
mod audio_tests {
    use super::*;

    #[test]
    fn sound_is_remembered_per_host_and_bounded() {
        let saved = with_audio_choice("", "pc:5900", true);
        assert_eq!(saved, "on pc:5900\n");
        let saved = with_audio_choice(&saved, "pc:5901", false);
        assert_eq!(audio_choice_in(&saved, "pc:5900"), Some(true));
        assert_eq!(audio_choice_in(&saved, "pc:5901"), Some(false));
        assert_eq!(audio_choice_in(&saved, "pc:590"), None);
        let saved = with_audio_choice(&saved, "pc:5900", false);
        assert_eq!(saved, "off pc:5901\noff pc:5900\n");
        // Sound plays unless it was turned off for this host.
        assert!(plays_audio_in("", "pc:5900"));
        assert!(plays_audio_in(&saved, "other:5900"));
        assert!(!plays_audio_in(&saved, "pc:5900"));
        // A damaged file turns nothing on.
        assert_eq!(audio_choice_in("yes pc:5900\non", "pc:5900"), Some(false));
        let mut saved = saved;
        for port in 0..200 {
            saved = with_audio_choice(&saved, &format!("pc:{port}"), true);
        }
        assert_eq!(saved.lines().count(), MAX_AUDIO_HOSTS);
        assert_eq!(audio_choice_in(&saved, "pc:199"), Some(true));
        assert_eq!(audio_choice_in(&saved, "pc:5900"), None);
    }
}
