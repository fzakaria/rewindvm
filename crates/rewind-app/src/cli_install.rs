//! Installs or uninstalls a symlink to the bundled `rewind` CLI in a directory
//! (such as `/usr/local/bin`, `~/.local/bin`, or any user-chosen folder),
//! similar to VS Code's "Install 'code' command in PATH".
//!
//! Never mutates user shell dotfiles (`.zshrc`, `.bash_profile`, `config.fish`).
//! For `/usr/local/bin` (already in macOS `/etc/paths`) the symlink works
//! immediately; for directories not yet on `PATH`, callers receive a shell-quoted
//! snippet to copy or add to their profile.

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Standard macOS system paths already included by `/usr/libexec/path_helper`.
const SYSTEM_PATHS: [&str; 4] = ["/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin"];

/// Preset install destinations offered in the UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallPreset {
    /// `/usr/local/bin` — system-wide, already in macOS `/etc/paths` (VS Code default).
    SystemLocal,
    /// `~/.local/bin` — user-local, no admin prompt.
    UserLocal,
}

impl InstallPreset {
    pub fn dir(self) -> PathBuf {
        match self {
            InstallPreset::SystemLocal => PathBuf::from("/usr/local/bin"),
            InstallPreset::UserLocal => default_user_bin_dir(),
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
        owned_by_rewind: bool,
    },
    /// `<dir>/rewind` does not exist.
    NotInstalled { link_path: PathBuf },
    /// `<dir>/rewind` exists as a non-symlink file or directory.
    Occupied { link_path: PathBuf },
}

/// Whether a directory is already on `PATH`, needs a shell snippet, or cannot
/// be represented as a single POSIX `PATH` entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathStatus {
    /// Already in `/etc/paths` or the current `PATH`.
    OnPath,
    /// Not on `PATH`; shell-quoted command to add it.
    AddSnippet(String),
    /// Cannot be represented cleanly in shell `PATH` (e.g. contains `:` or newline).
    Unrepresentable(String),
}

/// Result of installing the CLI symlink into a directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallOutcome {
    pub dir: PathBuf,
    pub link_path: PathBuf,
    pub target: PathBuf,
    /// Whether `dir` is on `PATH`, needs a copyable export command, or is unrepresentable.
    pub path_status: PathStatus,
    /// True when macOS administrator elevation was used.
    pub used_admin: bool,
}

/// Result of uninstalling the CLI symlink from a directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UninstallOutcome {
    pub removed_link: Option<PathBuf>,
}

/// POSIX single-quote escaping safe for arbitrary filesystem paths (including
/// spaces, apostrophes, `$`, backticks, quotes, and backslashes).
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Fish single-quote escaping (`'` -> `\'`, `\` -> `\\`).
fn fish_quote(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// Resolves a symlink target returned by `read_link` relative to `link_path`'s
/// parent directory when the stored target is relative.
fn resolve_link_target(link_path: &Path, raw_target: &Path) -> PathBuf {
    if raw_target.is_absolute() {
        raw_target.to_path_buf()
    } else {
        link_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .join(raw_target)
    }
}

/// Returns true when `path` points to a `rewind` binary inside a `Rewind VM.app`
/// or `Rewind.app` macOS application bundle.
pub fn is_rewind_bundle_target(path: &Path) -> bool {
    let check = |p: &Path| {
        let mut comps = p.components().rev();
        let Some(Component::Normal(exe)) = comps.next() else {
            return false;
        };
        let Some(Component::Normal(macos)) = comps.next() else {
            return false;
        };
        let Some(Component::Normal(contents)) = comps.next() else {
            return false;
        };
        let Some(Component::Normal(bundle)) = comps.next() else {
            return false;
        };
        exe == "rewind"
            && macos == "MacOS"
            && contents == "Contents"
            && matches!(bundle.to_str(), Some("Rewind VM.app") | Some("Rewind.app"))
    };
    if check(path) {
        return true;
    }
    std::fs::canonicalize(path).is_ok_and(|c| check(&c))
}

/// Returns an explanatory message if `bundled_cli` resides inside a mounted
/// disk image (`/Volumes/...` on a read-only mount) or macOS App Translocation
/// path, where creating a CLI symlink would become dangling after eject/quit.
pub fn ephemeral_bundle_reason(bundled_cli: &Path) -> Option<String> {
    let resolved = std::fs::canonicalize(bundled_cli).unwrap_or_else(|_| bundled_cli.to_path_buf());
    let display = resolved.display().to_string();
    if display.contains("/AppTranslocation/") {
        return Some(
            "Rewind VM.app is running from a temporary App Translocation path. Move Rewind VM.app into /Applications, open it from there, and install the CLI again."
                .to_string(),
        );
    }
    #[cfg(target_os = "macos")]
    {
        if is_read_only_mounted_volume(&resolved) {
            return Some(format!(
                "Rewind VM.app is running directly from a mounted disk image ({}). Drag Rewind VM.app into /Applications, open it from there, and install the CLI again.",
                resolved
                    .ancestors()
                    .find(|p| p.extension().and_then(|e| e.to_str()) == Some("app"))
                    .unwrap_or(&resolved)
                    .display()
            ));
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn is_read_only_mounted_volume(path: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;

    if !path.starts_with("/Volumes/") {
        return false;
    }
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `cpath` is a valid NUL-terminated path and `stat` is a valid
    // mutable `libc::statfs` buffer.
    let rc = unsafe { libc::statfs(cpath.as_ptr(), &mut stat) };
    if rc != 0 {
        return false;
    }
    (stat.f_flags & (libc::MNT_RDONLY as u32)) != 0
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
    let raw_target = std::fs::read_link(&link_path).unwrap_or_default();
    let resolved_target = resolve_link_target(&link_path, &raw_target);
    let matches_bundled = paths_match(&resolved_target, bundled_cli);
    let owned_by_rewind = matches_bundled || is_rewind_bundle_target(&resolved_target);
    InstallState::Installed {
        link_path,
        target: resolved_target,
        matches_bundled,
        owned_by_rewind,
    }
}

/// Finds an existing Rewind VM–managed symlink across standard locations
/// (`/usr/local/bin` and `~/.local/bin`), preferring an exact match for
/// `bundled_cli` and never matching unrelated package-manager symlinks.
pub fn find_existing_install_dir(bundled_cli: &Path) -> Option<PathBuf> {
    let presets = [InstallPreset::SystemLocal.dir(), InstallPreset::UserLocal.dir()];
    for dir in &presets {
        if matches!(
            inspect_install(dir, bundled_cli),
            InstallState::Installed {
                matches_bundled: true,
                ..
            }
        ) {
            return Some(dir.clone());
        }
    }
    for dir in &presets {
        if matches!(
            inspect_install(dir, bundled_cli),
            InstallState::Installed {
                owned_by_rewind: true,
                ..
            }
        ) {
            return Some(dir.clone());
        }
    }
    None
}

/// Returns whether `dir` is already on `PATH`, needs a copyable shell-quoted
/// export snippet, or cannot be represented as a single `PATH` entry.
pub fn path_status_for_dir(dir: &Path) -> PathStatus {
    let abs = match resolve_install_dir(dir) {
        Ok(p) => p,
        Err(reason) => return PathStatus::Unrepresentable(reason),
    };
    if is_already_on_path(&abs) {
        return PathStatus::OnPath;
    }
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let shell_env = std::env::var("SHELL").ok();
    format_path_status(shell_env.as_deref(), &abs, home.as_deref())
}

fn format_path_status(shell_env: Option<&str>, dir: &Path, home: Option<&Path>) -> PathStatus {
    let abs = dir.display().to_string();
    if abs.contains('\n') || abs.contains('\r') || abs.contains('\0') {
        return PathStatus::Unrepresentable(
            "directory path contains a newline or NUL byte and cannot be added to PATH".into(),
        );
    }
    let shell = shell_env
        .and_then(|s| Path::new(s).file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("zsh");
    let is_fish = shell == "fish";
    if !is_fish && abs.contains(':') {
        return PathStatus::Unrepresentable(
            "directory path contains ':' and cannot be represented as a single POSIX PATH entry; choose another directory"
                .into(),
        );
    }

    let rel_under_home = home
        .and_then(|h| dir.strip_prefix(h).ok())
        .map(|r| r.display().to_string());
    // Exclude `!` as well because interactive zsh expands history inside double quotes.
    let safe_dq = |s: &str| {
        !s.chars()
            .any(|c| matches!(c, '$' | '`' | '"' | '\\' | '!' | '\n' | '\r' | '\0'))
    };

    if is_fish {
        let arg = match rel_under_home {
            Some(ref rel) if rel.is_empty() => "\"$HOME\"".to_string(),
            Some(ref rel) if safe_dq(rel) => format!("\"$HOME/{rel}\""),
            Some(ref rel) => format!("\"$HOME\"{}", fish_quote(&format!("/{rel}"))),
            None => fish_quote(&abs),
        };
        PathStatus::AddSnippet(format!("fish_add_path --path {arg}"))
    } else {
        let expr = match rel_under_home {
            Some(ref rel) if rel.is_empty() => "\"$HOME:$PATH\"".to_string(),
            Some(ref rel) if safe_dq(rel) => format!("\"$HOME/{rel}:$PATH\""),
            Some(ref rel) => format!("\"$HOME\"{}:\"$PATH\"", shell_quote(&format!("/{rel}"))),
            None => format!("{}:\"$PATH\"", shell_quote(&abs)),
        };
        PathStatus::AddSnippet(format!("export PATH={expr}"))
    }
}

fn is_already_on_path(dir: &Path) -> bool {
    let trimmed = dir.to_string_lossy().trim_end_matches('/').to_string();
    if SYSTEM_PATHS.contains(&trimmed.as_str()) {
        return true;
    }
    if let Ok(etc_paths) = std::fs::read_to_string("/etc/paths")
        && etc_paths
            .lines()
            .any(|l| l.trim().trim_end_matches('/') == trimmed)
    {
        return true;
    }
    if let Some(path_var) = std::env::var_os("PATH")
        && std::env::split_paths(&path_var).any(|entry| paths_match(&entry, dir))
    {
        return true;
    }
    false
}

/// Resolves a possibly-relative install directory into an absolute path while
/// preserving OS symlink traversal semantics for `..` components.
fn resolve_install_dir(dir: &Path) -> Result<PathBuf, String> {
    if dir.as_os_str().is_empty() {
        return Err("install directory cannot be empty".into());
    }
    let abs = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("could not resolve current directory: {e}"))?
            .join(dir)
    };
    Ok(resolve_preserving_symlinks(&abs))
}

fn resolve_preserving_symlinks(abs: &Path) -> PathBuf {
    let mut cur = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::Prefix(p) => cur.push(p.as_os_str()),
            Component::RootDir => cur.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if let Ok(canon) = std::fs::canonicalize(&cur) {
                    cur = canon;
                }
                cur.pop();
            }
            Component::Normal(seg) => {
                cur.push(seg);
            }
        }
    }
    cur
}

/// Installs `<dir>/rewind -> bundled_cli`.
#[cfg(not(target_family = "wasm"))]
pub fn install_cli(dir: &Path, bundled_cli: &Path) -> Result<InstallOutcome, String> {
    let abs_dir = resolve_install_dir(dir)?;
    if let Some(reason) = ephemeral_bundle_reason(bundled_cli) {
        return Err(reason);
    }

    let target = std::fs::canonicalize(bundled_cli).unwrap_or_else(|_| bundled_cli.to_path_buf());
    if !target.is_file() {
        return Err(format!(
            "bundled rewind binary not found at {}",
            target.display()
        ));
    }

    let link_path = abs_dir.join("rewind");
    let existing_raw_target = match std::fs::symlink_metadata(&link_path) {
        Ok(meta) if !meta.file_type().is_symlink() => {
            return Err(format!(
                "{} already exists and is not a symlink; remove or move it first",
                link_path.display()
            ));
        }
        Ok(_) => {
            let raw = std::fs::read_link(&link_path)
                .map_err(|e| format!("could not read {}: {e}", link_path.display()))?;
            let resolved = resolve_link_target(&link_path, &raw);
            if !paths_match(&resolved, &target) && !is_rewind_bundle_target(&resolved) {
                return Err(format!(
                    "{} points to {} (not managed by Rewind VM); remove it first before installing here",
                    link_path.display(),
                    resolved.display()
                ));
            }
            Some(raw)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(format!("could not inspect {}: {e}", link_path.display()));
        }
    };

    let used_admin = match create_symlink_direct(
        &abs_dir,
        &link_path,
        &target,
        existing_raw_target.as_deref(),
    ) {
        Ok(()) => false,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(format!(
                "{} already exists and changed or is not a symlink; remove or move it first",
                link_path.display()
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            #[cfg(target_os = "macos")]
            {
                create_symlink_macos_admin(
                    &abs_dir,
                    &link_path,
                    &target,
                    existing_raw_target.as_deref(),
                )?;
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

    let path_status = path_status_for_dir(&abs_dir);
    Ok(InstallOutcome {
        dir: abs_dir,
        link_path,
        target,
        path_status,
        used_admin,
    })
}

/// Removes `<dir>/rewind` (only if it is a symlink owned by Rewind VM).
#[cfg(not(target_family = "wasm"))]
pub fn uninstall_cli(dir: &Path, bundled_cli: &Path) -> Result<UninstallOutcome, String> {
    let abs_dir = resolve_install_dir(dir)?;
    let link_path = abs_dir.join("rewind");

    let removed_link = match std::fs::symlink_metadata(&link_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let raw_target = std::fs::read_link(&link_path).map_err(|e| {
                format!("could not read symlink {}: {e}", link_path.display())
            })?;
            let resolved_target = resolve_link_target(&link_path, &raw_target);
            if !paths_match(&resolved_target, bundled_cli)
                && !is_rewind_bundle_target(&resolved_target)
            {
                return Err(format!(
                    "{} points to {} (not managed by Rewind VM); refusing to remove it",
                    link_path.display(),
                    resolved_target.display()
                ));
            }
            match remove_symlink_direct(&link_path, &raw_target) {
                Ok(()) => Some(link_path),
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    #[cfg(target_os = "macos")]
                    {
                        remove_symlink_macos_admin(&link_path, &raw_target)?;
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
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(format!("could not inspect {}: {e}", link_path.display()));
        }
    };

    Ok(UninstallOutcome { removed_link })
}

#[cfg(target_family = "wasm")]
pub fn install_cli(_dir: &Path, _bundled_cli: &Path) -> Result<InstallOutcome, String> {
    Err("CLI installation is only available in the desktop app".into())
}

#[cfg(target_family = "wasm")]
pub fn uninstall_cli(_dir: &Path, _bundled_cli: &Path) -> Result<UninstallOutcome, String> {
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
fn create_symlink_direct(
    dir: &Path,
    link_path: &Path,
    target: &Path,
    expected_existing_raw: Option<&Path>,
) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    match std::os::unix::fs::symlink(target, link_path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let Some(expected_raw) = expected_existing_raw else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "destination appeared while installing",
                ));
            };
            let meta = std::fs::symlink_metadata(link_path)?;
            if !meta.file_type().is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "destination exists and is not a symlink",
                ));
            }
            let current_raw = std::fs::read_link(link_path)?;
            if current_raw != expected_raw {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "destination symlink changed while installing",
                ));
            }
            static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_link = dir.join(format!(".rewind.link.{}.{seq}", std::process::id()));
            std::os::unix::fs::symlink(target, &tmp_link)?;
            if let Err(err) = std::fs::rename(&tmp_link, link_path) {
                let _ = std::fs::remove_file(&tmp_link);
                return Err(err);
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}

#[cfg(not(target_family = "wasm"))]
fn remove_symlink_direct(link_path: &Path, expected_raw: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(link_path)?;
    if !meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "destination is no longer a symlink",
        ));
    }
    let current_raw = std::fs::read_link(link_path)?;
    if current_raw != expected_raw {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "symlink target changed before removal",
        ));
    }
    std::fs::remove_file(link_path)
}

#[cfg(target_os = "macos")]
fn create_symlink_macos_admin(
    dir: &Path,
    link_path: &Path,
    target: &Path,
    expected_existing_raw: Option<&Path>,
) -> Result<(), String> {
    let q_dir = shell_quote(&dir.display().to_string());
    let q_link = shell_quote(&link_path.display().to_string());
    let q_target = shell_quote(&target.display().to_string());
    let shell_cmd = match expected_existing_raw {
        None => format!(
            "mkdir -p {q_dir} && if [ -e {q_link} ] || [ -L {q_link} ]; then echo 'destination appeared during authorization' >&2; exit 1; fi && ln -s {q_target} {q_link}"
        ),
        Some(expected_raw) => {
            // Use an exclusively created private staging directory (`mktemp -d`)
            // so we never remove any pre-existing scratch file.
            let q_expected = shell_quote(&expected_raw.display().to_string());
            let q_template = shell_quote(&format!("{}/.rewind-link.XXXXXX", dir.display()));
            format!(
                "mkdir -p {q_dir} && if [ ! -L {q_link} ]; then echo 'destination is no longer a symlink' >&2; exit 1; fi && if [ \"$(readlink {q_link})\" != {q_expected} ]; then echo 'symlink target changed during authorization' >&2; exit 1; fi && TMP=$(mktemp -d {q_template}) && trap 'rm -rf \"$TMP\"' EXIT && ln -s {q_target} \"$TMP/rewind\" && mv -f \"$TMP/rewind\" {q_link}"
            )
        }
    };
    run_macos_admin_shell(&shell_cmd)
}

#[cfg(target_os = "macos")]
fn remove_symlink_macos_admin(link_path: &Path, expected_raw: &Path) -> Result<(), String> {
    let q_link = shell_quote(&link_path.display().to_string());
    let q_expected = shell_quote(&expected_raw.display().to_string());
    let shell_cmd = format!(
        "if [ ! -L {q_link} ]; then echo 'destination is not a symlink' >&2; exit 1; fi && if [ \"$(readlink {q_link})\" != {q_expected} ]; then echo 'symlink target changed during authorization' >&2; exit 1; fi && rm {q_link}"
    );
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

#[cfg(any(target_os = "macos", test))]
fn applescript_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "rewind-cli-install-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn path_snippet_quotes_special_chars_and_uses_fish_path_flag() {
        let home = Path::new("/Users/alice");
        assert_eq!(
            format_path_status(Some("/bin/zsh"), &home.join(".local/bin"), Some(home)),
            PathStatus::AddSnippet("export PATH=\"$HOME/.local/bin:$PATH\"".into())
        );
        assert_eq!(
            format_path_status(Some("/bin/zsh"), &home.join("my $dir/bin"), Some(home)),
            PathStatus::AddSnippet("export PATH=\"$HOME\"'/my $dir/bin':\"$PATH\"".into())
        );
        assert_eq!(
            format_path_status(Some("/bin/zsh"), &home.join("bin!hist"), Some(home)),
            PathStatus::AddSnippet("export PATH=\"$HOME\"'/bin!hist':\"$PATH\"".into())
        );
        assert_eq!(
            format_path_status(Some("/bin/bash"), Path::new("/opt/O'Brien/bin"), Some(home)),
            PathStatus::AddSnippet("export PATH='/opt/O'\\''Brien/bin':\"$PATH\"".into())
        );
        assert_eq!(
            format_path_status(
                Some("/opt/homebrew/bin/fish"),
                &home.join("my $dir/bin"),
                Some(home)
            ),
            PathStatus::AddSnippet("fish_add_path --path \"$HOME\"'/my $dir/bin'".into())
        );
        assert!(matches!(
            format_path_status(Some("/bin/zsh"), Path::new("/tmp/a:b"), Some(home)),
            PathStatus::Unrepresentable(_)
        ));
    }

    #[test]
    fn symlink_parent_traversal_and_relative_cli_symlink_resolution() {
        let root = temp_root("symlink-resolve");
        let real_work = root.join("work/project");
        let link_dir = root.join("entry/link");
        std::fs::create_dir_all(&real_work).unwrap();
        std::fs::create_dir_all(link_dir.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&real_work, &link_dir).unwrap();

        let resolved = resolve_preserving_symlinks(&link_dir.join("../bin"));
        assert_eq!(
            resolved,
            std::fs::canonicalize(root.join("work")).unwrap().join("bin")
        );

        let bin_dir = root.join("bin");
        let app_dir = root.join("app");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&app_dir).unwrap();
        let cli = app_dir.join("rewind");
        std::fs::write(&cli, b"").unwrap();
        std::os::unix::fs::symlink("../app/rewind", bin_dir.join("rewind")).unwrap();
        assert!(matches!(
            inspect_install(&bin_dir, &cli),
            InstallState::Installed {
                matches_bundled: true,
                owned_by_rewind: true,
                ..
            }
        ));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn uninstall_refuses_foreign_symlink_and_installs_cleanly() {
        let root = temp_root("install-uninstall");
        let bin_dir = root.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let foreign = root.join("homebrew/bin/rewind");
        let bundled = root.join("Rewind VM.app/Contents/MacOS/rewind");
        std::fs::create_dir_all(foreign.parent().unwrap()).unwrap();
        std::fs::create_dir_all(bundled.parent().unwrap()).unwrap();
        std::fs::write(&foreign, b"").unwrap();
        std::fs::write(&bundled, b"").unwrap();

        let link = bin_dir.join("rewind");
        std::os::unix::fs::symlink(&foreign, &link).unwrap();
        let err = uninstall_cli(&bin_dir, &bundled).unwrap_err();
        assert!(err.contains("not managed by Rewind VM"), "unexpected: {err}");
        assert!(std::fs::symlink_metadata(&link).is_ok());

        // Replace with bundled CLI symlink and uninstall cleanly.
        std::fs::remove_file(&link).unwrap();
        let out = install_cli(&bin_dir, &bundled).unwrap();
        assert_eq!(out.link_path, link);
        assert!(matches!(out.path_status, PathStatus::AddSnippet(_)));
        let un = uninstall_cli(&bin_dir, &bundled).unwrap();
        assert_eq!(un.removed_link.as_deref(), Some(link.as_path()));
        assert!(std::fs::symlink_metadata(&link).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn applescript_and_shell_escaping_handles_spaces_and_quotes() {
        assert_eq!(
            shell_quote("/Applications/Rewind VM.app/Contents/MacOS/rewind"),
            "'/Applications/Rewind VM.app/Contents/MacOS/rewind'"
        );
        assert_eq!(
            shell_quote("/Users/O'Brien/rewind.sock"),
            "'/Users/O'\\''Brien/rewind.sock'"
        );
        assert_eq!(
            applescript_escape("ln -sf \"a\\b\""),
            "ln -sf \\\"a\\\\b\\\""
        );
    }
}
