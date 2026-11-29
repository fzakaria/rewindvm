//! Installs or uninstalls a symlink to the bundled `rewind` CLI in a directory
//! (such as `~/.local/bin`, `/usr/local/bin`, or any user-chosen folder) and
//! ensures that directory is on the user's shell `PATH`, similar to VS Code's
//! "Install 'code' command in PATH".

use std::path::{Path, PathBuf};

/// Trailing marker appended to lines this app writes to a shell rc file so
/// updates are idempotent and uninstall removes only what we added.
const RC_MARKER: &str = "# Added by Rewind VM";

/// Standard macOS system paths already included by `/usr/libexec/path_helper`.
const SYSTEM_PATHS: [&str; 4] = ["/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin"];

/// Preset install destinations offered in the UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallPreset {
    /// `~/.local/bin` — user-local, no admin prompt; added to shell rc if needed.
    UserLocal,
    /// `/usr/local/bin` — system-wide, already in macOS `/etc/paths` (VS Code default).
    SystemLocal,
}

impl InstallPreset {
    pub fn dir(self) -> PathBuf {
        match self {
            InstallPreset::UserLocal => default_user_bin_dir(),
            InstallPreset::SystemLocal => PathBuf::from("/usr/local/bin"),
        }
    }
}

/// Returns `~/.local/bin` (falling back to `/usr/local/bin` if `HOME` is unset).
pub fn default_user_bin_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".local/bin"))
        .unwrap_or_else(|| PathBuf::from("/usr/local/bin"))
}

/// Current installation state of `rewind` in a destination directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallState {
    /// `<dir>/rewind` is a symlink pointing to `target`.
    Installed {
        link_path: PathBuf,
        target: PathBuf,
        matches_bundled: bool,
    },
    /// `<dir>/rewind` does not exist.
    NotInstalled { link_path: PathBuf },
    /// `<dir>/rewind` exists as a non-symlink file or directory.
    Occupied { link_path: PathBuf },
}

/// Result of installing the CLI into a directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallOutcome {
    pub link_path: PathBuf,
    pub target: PathBuf,
    /// Shell rc file updated with a PATH entry, or `None` if already on PATH.
    pub updated_rc: Option<PathBuf>,
    /// True when macOS administrator elevation was used.
    pub used_admin: bool,
}

/// Result of uninstalling the CLI from a directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UninstallOutcome {
    pub removed_link: Option<PathBuf>,
    pub cleaned_rc: Option<PathBuf>,
}

/// Inspects `<dir>/rewind` relative to `bundled_cli`.
pub fn inspect_install(dir: &Path, bundled_cli: &Path) -> InstallState {
    let link_path = dir.join("rewind");
    let Ok(meta) = std::fs::symlink_metadata(&link_path) else {
        return InstallState::NotInstalled { link_path };
    };
    if !meta.file_type().is_symlink() {
        return InstallState::Occupied { link_path };
    }
    let target = std::fs::read_link(&link_path).unwrap_or_default();
    let matches_bundled = paths_match(&target, bundled_cli);
    InstallState::Installed {
        link_path,
        target,
        matches_bundled,
    }
}

/// Finds an existing installed symlink across standard locations (`/usr/local/bin`
/// and `~/.local/bin`), returning its containing directory if found.
pub fn find_existing_install_dir(bundled_cli: &Path) -> Option<PathBuf> {
    for preset in [InstallPreset::UserLocal, InstallPreset::SystemLocal] {
        let dir = preset.dir();
        if matches!(
            inspect_install(&dir, bundled_cli),
            InstallState::Installed { .. }
        ) {
            return Some(dir);
        }
    }
    None
}

/// Installs `<dir>/rewind -> bundled_cli` and ensures `<dir>` is on the user's
/// shell `PATH`.
#[cfg(not(target_family = "wasm"))]
pub fn install_cli(dir: &Path, bundled_cli: &Path) -> Result<InstallOutcome, String> {
    if dir.as_os_str().is_empty() {
        return Err("install directory cannot be empty".into());
    }
    let target = std::fs::canonicalize(bundled_cli).unwrap_or_else(|_| bundled_cli.to_path_buf());
    if !target.is_file() {
        return Err(format!(
            "bundled rewind binary not found at {}",
            target.display()
        ));
    }

    let link_path = dir.join("rewind");
    if let Ok(meta) = std::fs::symlink_metadata(&link_path)
        && !meta.file_type().is_symlink()
    {
        return Err(format!(
            "{} already exists and is not a symlink; remove or move it first",
            link_path.display()
        ));
    }

    let used_admin = match create_symlink_direct(dir, &link_path, &target) {
        Ok(()) => false,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            #[cfg(target_os = "macos")]
            {
                create_symlink_macos_admin(dir, &link_path, &target)?;
                true
            }
            #[cfg(not(target_os = "macos"))]
            {
                return Err(format!(
                    "permission denied writing {}: {e}",
                    link_path.display()
                ));
            }
        }
        Err(e) => {
            return Err(format!("could not create {}: {e}", link_path.display()));
        }
    };

    let updated_rc = ensure_dir_in_shell_path(dir)?;
    Ok(InstallOutcome {
        link_path,
        target,
        updated_rc,
        used_admin,
    })
}

/// Removes `<dir>/rewind` (only if it is a symlink) and strips any matching
/// `# Added by Rewind VM` line from the user's shell rc file.
#[cfg(not(target_family = "wasm"))]
pub fn uninstall_cli(dir: &Path) -> Result<UninstallOutcome, String> {
    let link_path = dir.join("rewind");
    let removed_link = match std::fs::symlink_metadata(&link_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            match std::fs::remove_file(&link_path) {
                Ok(()) => Some(link_path),
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    #[cfg(target_os = "macos")]
                    {
                        remove_symlink_macos_admin(&link_path)?;
                        Some(link_path)
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        return Err(format!(
                            "permission denied removing {}: {e}",
                            link_path.display()
                        ));
                    }
                }
                Err(e) => {
                    return Err(format!("could not remove {}: {e}", link_path.display()));
                }
            }
        }
        Ok(_) => {
            return Err(format!(
                "{} is not a symlink; refusing to delete it",
                link_path.display()
            ));
        }
        Err(_) => None,
    };

    let cleaned_rc = remove_dir_from_shell_path()?;
    Ok(UninstallOutcome {
        removed_link,
        cleaned_rc,
    })
}

#[cfg(target_family = "wasm")]
pub fn install_cli(_dir: &Path, _bundled_cli: &Path) -> Result<InstallOutcome, String> {
    Err("CLI installation is only available in the desktop app".into())
}

#[cfg(target_family = "wasm")]
pub fn uninstall_cli(_dir: &Path) -> Result<UninstallOutcome, String> {
    Err("CLI uninstallation is only available in the desktop app".into())
}

fn paths_match(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

#[cfg(not(target_family = "wasm"))]
fn create_symlink_direct(dir: &Path, link_path: &Path, target: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    if std::fs::symlink_metadata(link_path).is_ok() {
        std::fs::remove_file(link_path)?;
    }
    std::os::unix::fs::symlink(target, link_path)
}

#[cfg(target_os = "macos")]
fn create_symlink_macos_admin(dir: &Path, link_path: &Path, target: &Path) -> Result<(), String> {
    let shell_cmd = format!(
        "mkdir -p {} && ln -sf {} {}",
        shell_quote(&dir.display().to_string()),
        shell_quote(&target.display().to_string()),
        shell_quote(&link_path.display().to_string()),
    );
    run_macos_admin_shell(&shell_cmd)
}

#[cfg(target_os = "macos")]
fn remove_symlink_macos_admin(link_path: &Path) -> Result<(), String> {
    let shell_cmd = format!("rm -f {}", shell_quote(&link_path.display().to_string()));
    run_macos_admin_shell(&shell_cmd)
}

#[cfg(target_os = "macos")]
fn run_macos_admin_shell(shell_cmd: &str) -> Result<(), String> {
    let escaped = applescript_escape(shell_cmd);
    let script = format!("do shell script \"{escaped}\" with administrator privileges");
    let out = std::process::Command::new("osascript")
        .args(["-e", &script])
        .output()
        .map_err(|e| format!("failed to run osascript: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if stderr.contains("User canceled") || stderr.contains("-128") {
        return Err("administrator authorization was canceled".into());
    }
    Err(if stderr.is_empty() {
        format!("osascript exited with {}", out.status)
    } else {
        stderr
    })
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(any(target_os = "macos", test))]
fn applescript_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Which shell profile file to update for the user's login shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShellKind {
    Zsh,
    Bash,
    Fish,
    Posix,
}

fn detect_shell(shell_env: Option<&str>, home: &Path) -> (ShellKind, PathBuf) {
    let name = shell_env
        .and_then(|s| Path::new(s).file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("zsh");
    match name {
        "zsh" => (ShellKind::Zsh, home.join(".zshrc")),
        "bash" => {
            let profile = home.join(".bash_profile");
            if profile.exists() || cfg!(target_os = "macos") {
                (ShellKind::Bash, profile)
            } else {
                (ShellKind::Bash, home.join(".bashrc"))
            }
        }
        "fish" => (ShellKind::Fish, home.join(".config/fish/config.fish")),
        _ => (ShellKind::Posix, home.join(".profile")),
    }
}

fn is_system_default_path(dir: &Path) -> bool {
    let s = dir.to_string_lossy();
    let trimmed = s.trim_end_matches('/');
    if SYSTEM_PATHS.contains(&trimmed) {
        return true;
    }
    if let Ok(etc_paths) = std::fs::read_to_string("/etc/paths")
        && etc_paths.lines().any(|l| l.trim().trim_end_matches('/') == trimmed)
    {
        return true;
    }
    false
}

/// Formats `dir` using `$HOME/...` when it lives under `home`, else its full path.
fn display_for_shell(dir: &Path, home: &Path) -> String {
    if let Ok(rel) = dir.strip_prefix(home) {
        if rel.as_os_str().is_empty() {
            return "$HOME".to_string();
        }
        return format!("$HOME/{}", rel.display());
    }
    dir.display().to_string()
}

fn format_path_line(kind: ShellKind, dir: &Path, home: &Path) -> String {
    let shown = display_for_shell(dir, home);
    match kind {
        ShellKind::Fish => format!("fish_add_path \"{shown}\" {RC_MARKER}"),
        ShellKind::Zsh | ShellKind::Bash | ShellKind::Posix => {
            format!("export PATH=\"{shown}:$PATH\" {RC_MARKER}")
        }
    }
}

/// Ensures `dir` is exported in the user's shell rc file (unless `dir` is a
/// macOS system default path or already referenced in the rc file).
#[cfg(not(target_family = "wasm"))]
fn ensure_dir_in_shell_path(dir: &Path) -> Result<Option<PathBuf>, String> {
    if is_system_default_path(dir) {
        return Ok(None);
    }
    let Some(home) = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    else {
        return Ok(None);
    };
    let shell_env = std::env::var("SHELL").ok();
    let (kind, rc_path) = detect_shell(shell_env.as_deref(), &home);
    ensure_dir_in_rc_file(kind, &rc_path, dir, &home)
}

fn ensure_dir_in_rc_file(
    kind: ShellKind,
    rc_path: &Path,
    dir: &Path,
    home: &Path,
) -> Result<Option<PathBuf>, String> {
    let existing = std::fs::read_to_string(rc_path).unwrap_or_default();
    let line = format_path_line(kind, dir, home);

    // Already managed by us for this exact directory?
    if existing.lines().any(|l| l.trim() == line) {
        return Ok(None);
    }

    // Check if the user already exports this directory in their rc file
    // (without our marker) so we don't add a duplicate PATH entry.
    let abs_str = dir.display().to_string();
    let home_str = display_for_shell(dir, home);
    let tilde_str = dir
        .strip_prefix(home)
        .ok()
        .map(|rel| format!("~/{}", rel.display()));
    let already_present = existing.lines().any(|raw| {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.contains(RC_MARKER) {
            return false;
        }
        trimmed.contains(&abs_str)
            || trimmed.contains(&home_str)
            || tilde_str.as_ref().is_some_and(|t| trimmed.contains(t))
    });

    // Replace any previous Rewind VM managed PATH line if user moved the CLI.
    let mut kept: Vec<&str> = existing
        .lines()
        .filter(|l| !l.contains(RC_MARKER))
        .collect();
    if !already_present {
        kept.push(&line);
    }

    let mut updated = kept.join("\n");
    if !updated.is_empty() {
        updated.push('\n');
    }

    if updated == existing {
        return Ok(None);
    }

    if let Some(parent) = rc_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
    }
    std::fs::write(rc_path, updated)
        .map_err(|e| format!("could not update {}: {e}", rc_path.display()))?;
    Ok(Some(rc_path.to_path_buf()))
}

#[cfg(not(target_family = "wasm"))]
fn remove_dir_from_shell_path() -> Result<Option<PathBuf>, String> {
    let Some(home) = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    else {
        return Ok(None);
    };
    let shell_env = std::env::var("SHELL").ok();
    let (_, rc_path) = detect_shell(shell_env.as_deref(), &home);
    remove_marker_from_rc_file(&rc_path)
}

fn remove_marker_from_rc_file(rc_path: &Path) -> Result<Option<PathBuf>, String> {
    let Ok(existing) = std::fs::read_to_string(rc_path) else {
        return Ok(None);
    };
    if !existing.contains(RC_MARKER) {
        return Ok(None);
    }
    let kept: Vec<&str> = existing
        .lines()
        .filter(|l| !l.contains(RC_MARKER))
        .collect();
    let mut updated = kept.join("\n");
    if !updated.is_empty() {
        updated.push('\n');
    }
    std::fs::write(rc_path, updated)
        .map_err(|e| format!("could not update {}: {e}", rc_path.display()))?;
    Ok(Some(rc_path.to_path_buf()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rc_file_update_is_idempotent_and_reversible() {
        let root = std::env::temp_dir().join(format!(
            "rewind-cli-install-test-{}",
            std::process::id()
        ));
        let home = root.join("home");
        let bin_dir = home.join(".local/bin");
        let rc = home.join(".zshrc");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(&rc, "export EDITOR=vim\n").unwrap();

        // First call adds the PATH line with $HOME notation and marker.
        let added = ensure_dir_in_rc_file(ShellKind::Zsh, &rc, &bin_dir, &home).unwrap();
        assert_eq!(added.as_deref(), Some(rc.as_path()));
        let content = std::fs::read_to_string(&rc).unwrap();
        assert!(content.contains("export PATH=\"$HOME/.local/bin:$PATH\" # Added by Rewind VM"));

        // Second call is a no-op.
        let again = ensure_dir_in_rc_file(ShellKind::Zsh, &rc, &bin_dir, &home).unwrap();
        assert_eq!(again, None);

        // Moving to a custom dir replaces our previous managed line cleanly.
        let custom = home.join("my tools/bin");
        let moved = ensure_dir_in_rc_file(ShellKind::Zsh, &rc, &custom, &home).unwrap();
        assert_eq!(moved.as_deref(), Some(rc.as_path()));
        let content = std::fs::read_to_string(&rc).unwrap();
        assert_eq!(content.matches(RC_MARKER).count(), 1);
        assert!(content.contains("export PATH=\"$HOME/my tools/bin:$PATH\" # Added by Rewind VM"));

        // Removing strips only our line and preserves existing content.
        let removed = remove_marker_from_rc_file(&rc).unwrap();
        assert_eq!(removed.as_deref(), Some(rc.as_path()));
        assert_eq!(std::fs::read_to_string(&rc).unwrap(), "export EDITOR=vim\n");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn existing_user_path_entry_is_not_duplicated() {
        let root = std::env::temp_dir().join(format!(
            "rewind-cli-install-dup-test-{}",
            std::process::id()
        ));
        let home = root.join("home");
        let bin_dir = home.join(".local/bin");
        let rc = home.join(".zshrc");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(&rc, "export PATH=\"$HOME/.local/bin:$PATH\"\n").unwrap();

        let added = ensure_dir_in_rc_file(ShellKind::Zsh, &rc, &bin_dir, &home).unwrap();
        assert_eq!(added, None);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn applescript_and_shell_escaping_handles_spaces_and_quotes() {
        assert_eq!(
            shell_quote("/Applications/Rewind VM.app/Contents/MacOS/rewind"),
            "'/Applications/Rewind VM.app/Contents/MacOS/rewind'"
        );
        assert_eq!(
            applescript_escape("ln -sf \"a\\b\""),
            "ln -sf \\\"a\\\\b\\\""
        );
    }
}
