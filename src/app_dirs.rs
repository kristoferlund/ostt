//! Application directory helpers following XDG Base Directory Specification.
//!
//! All path construction for ostt's data, config, log, and runtime directories goes here.
//! Callers should not build these paths inline.

use std::path::{Path, PathBuf};

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
}

/// Returns the directory in the XDG variable `name`. The specification has
/// empty and relative values ignored.
fn xdg_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
}

/// Returns `~/.local/share/ostt` (XDG_DATA_HOME/ostt if set).
///
/// This is where model files, recordings, history, and the daemon socket live.
pub(crate) fn data_dir() -> PathBuf {
    if let Some(xdg) = xdg_dir("XDG_DATA_HOME") {
        return xdg.join("ostt");
    }
    home_dir()
        .unwrap_or_else(|| PathBuf::from("~"))
        .join(".local")
        .join("share")
        .join("ostt")
}

/// Creates `dir` so that only this user can enter it, or makes an existing
/// one so. ostt keeps dictations, recordings, credentials and logs in such
/// directories: another local account must not read them, whatever the
/// umask, even through files whose own mode would let it.
///
/// # Errors
/// - If the directory cannot be created or its mode changed
/// - If it, or a symlink to it, belongs to another user, who could change it
pub(crate) fn private_dir(dir: &Path) -> std::io::Result<()> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        match std::fs::DirBuilder::new().mode(0o700).create(dir) {
            Err(err) if err.kind() != std::io::ErrorKind::AlreadyExists => return Err(err),
            _ => {}
        }
        // SAFETY: geteuid has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        // A symlink, such as one from a dotfiles repository, must be this
        // user's as well as the directory it leads to: in the temporary
        // folder another user could otherwise point it anywhere.
        let link = std::fs::symlink_metadata(dir)?;
        let metadata = std::fs::metadata(dir)?;
        if link.uid() != euid || metadata.uid() != euid || !metadata.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("{} is not a directory of your own", dir.display()),
            ));
        }
        if metadata.mode() & 0o077 != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(dir)?;
    Ok(())
}

/// Waits until no other ostt process is changing `path`, then keeps others
/// waiting until the returned lock is dropped. Hold it from reading the file
/// until its replacement is saved, or a change saved in between is lost.
///
/// The lock is on the directory, as saving replaces the file itself. Some
/// network file systems cannot lock a directory; the change is then made
/// without a lock rather than refused.
#[must_use = "the lock ends when this is dropped"]
pub(crate) fn lock_for_edit(path: &Path) -> Option<std::fs::File> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let lock = std::fs::File::open(dir).and_then(|dir| dir.lock().map(|()| dir));
    lock.inspect_err(|err| tracing::warn!("Could not lock {}: {err}", dir.display()))
        .ok()
}

/// Writes `path` readable only by its owner: the content goes to a new 0600
/// file beside it, which then replaces it in one rename. It is never readable
/// by others whatever the umask, and someone who opened an older, readable
/// file does not see it through that.
pub(crate) fn write_private(path: &Path, content: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(content)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|err| err.error)?;
    Ok(())
}

/// Like [`write_private`], but follows an existing symlink so dotfiles setups
/// that symlink `ostt.toml` keep their link intact while still replacing the
/// target atomically with a 0600 file.
pub(crate) fn write_private_preserving_symlink(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let target = match std::fs::canonicalize(path) {
        Ok(resolved) => resolved,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => path.to_path_buf(),
        Err(err) => return Err(err),
    };
    write_private(&target, content)
}

/// Makes everything ostt creates from here on readable only by this user,
/// whatever the umask it was started with, and makes the data, config and log
/// directories private before any command reads or writes them. What older
/// versions left readable there, such as model URLs that can be signed,
/// recordings and logs, is restricted too.
///
/// # Errors
/// - If a directory cannot be created or made private, or is another user's
/// - If something in one, of this user's, cannot be restricted
pub(crate) fn make_private() -> anyhow::Result<()> {
    // SAFETY: umask has no preconditions and cannot fail.
    #[cfg(unix)]
    unsafe {
        libc::umask(0o077);
    }
    let data = data_dir();
    private_dir(&data)?;
    let config = config_dir();
    private_dir(&config)?;
    for dir in [data, config, log_dir()?] {
        restrict_contents(&dir)?;
    }
    // The config can hold API keys. It can be a link into a dotfiles folder
    // others can enter, so the file it leads to is restricted too.
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let config = config_dir().join("ostt.toml");
        if let Ok(metadata) = std::fs::metadata(&config) {
            // SAFETY: geteuid has no preconditions and cannot fail.
            if metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o077 != 0 {
                std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600))?;
            }
        }
    }
    Ok(())
}

/// Removes group and other access from everything of this user's inside
/// `dir`, at any depth. Links are left alone, and not followed: what they lead
/// to is not ostt's. Something removed meanwhile, such as an old recording,
/// is skipped.
#[cfg(unix)]
fn restrict_contents(dir: &Path) -> std::io::Result<()> {
    use std::io::ErrorKind::NotFound;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    // SAFETY: geteuid has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    let entries = match std::fs::read_dir(dir) {
        Err(err) if err.kind() == NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let path = entry?.path();
        let metadata = match std::fs::symlink_metadata(&path) {
            Err(err) if err.kind() == NotFound => continue,
            metadata => metadata?,
        };
        if metadata.file_type().is_symlink() || metadata.uid() != euid {
            continue;
        }
        if metadata.mode() & 0o077 != 0 {
            let mode = std::fs::Permissions::from_mode(metadata.mode() & 0o700);
            match std::fs::set_permissions(&path, mode) {
                Err(err) if err.kind() == NotFound => continue,
                result => result?,
            }
        }
        if metadata.is_dir() {
            restrict_contents(&path)?;
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn restrict_contents(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Returns the data directory and ensures it exists, private to this user.
pub(crate) fn private_data_dir() -> std::io::Result<PathBuf> {
    let dir = data_dir();
    private_dir(&dir)?;
    Ok(dir)
}

/// Returns the recordings directory and ensures it exists, inside the
/// private data directory.
pub(crate) fn recordings_dir() -> Result<PathBuf, anyhow::Error> {
    let dir = private_data_dir()?.join("recordings");
    private_dir(&dir)?;
    Ok(dir)
}

/// Returns `~/.config/ostt` (XDG_CONFIG_HOME/ostt if set).
pub(crate) fn config_dir() -> PathBuf {
    if let Some(xdg) = xdg_dir("XDG_CONFIG_HOME") {
        return xdg.join("ostt");
    }
    home_dir()
        .unwrap_or_else(|| PathBuf::from("~"))
        .join(".config")
        .join("ostt")
}

/// Returns `~/.config/ostt/ostt.toml` and ensures the parent directory
/// exists, private to this user: the config can hold API keys and keywords.
///
/// # Errors
/// - If the home directory cannot be determined
/// - If the config directory cannot be created or made private
pub(crate) fn config_path() -> Result<PathBuf, std::io::Error> {
    let dir = config_dir();
    private_dir(&dir)?;
    Ok(dir.join("ostt.toml"))
}

/// Returns `~/.local/state/ostt` (XDG_STATE_HOME/ostt if set) and ensures it
/// exists, private to this user.
///
/// This is where log files are written. At debug level they hold transcripts.
///
/// # Errors
/// - If the home directory cannot be determined
/// - If the directory cannot be created or made private
pub(crate) fn log_dir() -> Result<PathBuf, anyhow::Error> {
    let dir = state_dir()?;
    private_dir(&dir)?;
    Ok(dir)
}

fn state_dir() -> Result<PathBuf, anyhow::Error> {
    if let Some(xdg) = xdg_dir("XDG_STATE_HOME") {
        return Ok(xdg.join("ostt"));
    }
    Ok(home_dir()
        .ok_or_else(|| anyhow::anyhow!("Could not determine home directory"))?
        .join(".local")
        .join("state")
        .join("ostt"))
}

/// Returns the per-user runtime directory for transient files.
///
/// On Linux this follows XDG_RUNTIME_DIR when it is set to a non-empty absolute
/// path (per the XDG Base Directory Specification). Otherwise it falls back to
/// the system temp directory with a per-user name; [`private_dir`] refuses it
/// if another user created it first.
pub(crate) fn runtime_dir() -> PathBuf {
    runtime_dir_from(std::env::var_os("XDG_RUNTIME_DIR").as_deref())
}

fn runtime_dir_from(xdg_runtime_dir: Option<&std::ffi::OsStr>) -> PathBuf {
    if let Some(xdg) = xdg_runtime_dir {
        let path = Path::new(xdg);
        if !xdg.is_empty() && path.is_absolute() {
            return path.join("ostt");
        }
    }

    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        std::env::temp_dir().join(format!("ostt-{euid}"))
    }

    #[cfg(not(unix))]
    {
        let user = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| {
                home_dir()
                    .and_then(|home| {
                        home.file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                    })
                    .unwrap_or_else(|| "unknown".to_string())
            });

        std::env::temp_dir().join(format!("ostt-{user}"))
    }
}

/// Returns the active recorder PID file path.
pub(crate) fn recording_pid_path() -> PathBuf {
    runtime_dir().join("recording.pid")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    // Recordings, logs and model URLs an older ostt left readable are
    // restricted, at any depth; what a link leads to is not ostt's to change.
    #[test]
    fn contents_left_readable_are_restricted_but_links_are_not_followed() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("ostt");
        let models = dir.join("models");
        std::fs::create_dir_all(&models).unwrap();
        let state = models.join("models.json");
        let recording = dir.join("recording.mp3");
        let elsewhere = root.path().join("elsewhere.txt");
        for file in [&state, &recording, &elsewhere] {
            std::fs::write(file, b"x").unwrap();
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        std::fs::set_permissions(&models, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.join("link")).unwrap();

        restrict_contents(&dir).unwrap();

        assert_eq!(mode(&models), 0o700);
        assert_eq!(mode(&state), 0o600);
        assert_eq!(mode(&recording), 0o600);
        assert_eq!(mode(&elsewhere), 0o644);
    }

    #[test]
    fn private_dirs_are_created_and_tightened_for_their_owner_only() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("share").join("ostt");
        private_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        private_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
    }

    /// Joined as they are, an empty or relative value put the config, API
    /// keys and history in whatever folder ostt was started from.
    #[test]
    fn empty_or_relative_xdg_directories_are_ignored() {
        let _guard = crate::transcription::local_models::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let home = tempfile::tempdir().unwrap();
        let names = ["HOME", "XDG_DATA_HOME", "XDG_CONFIG_HOME", "XDG_STATE_HOME"];
        let previous = names.map(std::env::var_os);
        std::env::set_var("HOME", home.path());
        let found = ["", "relative", "/xdg"].map(|value| {
            for name in &names[1..] {
                std::env::set_var(name, value);
            }
            (data_dir(), config_dir(), state_dir().unwrap())
        });
        for (name, value) in names.iter().zip(previous) {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }

        let default = (
            home.path().join(".local/share/ostt"),
            home.path().join(".config/ostt"),
            home.path().join(".local/state/ostt"),
        );
        let set = PathBuf::from("/xdg/ostt");
        assert_eq!(
            found,
            [default.clone(), default, (set.clone(), set.clone(), set)]
        );
    }

    #[test]
    fn runtime_dir_ignores_empty_or_relative_xdg_runtime_dir() {
        use std::ffi::OsStr;

        let fallback = runtime_dir_from(None);
        assert!(fallback.is_absolute());
        assert_eq!(runtime_dir_from(Some(OsStr::new(""))), fallback);
        assert_eq!(runtime_dir_from(Some(OsStr::new("relative/dir"))), fallback);
        assert_eq!(
            runtime_dir_from(Some(OsStr::new("/run/user/1000"))),
            PathBuf::from("/run/user/1000/ostt")
        );
    }
}
