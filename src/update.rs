//! Update notifications (enabled by the `updates` feature).
//!
//! Checks GitHub releases for a newer version on a background thread and, for
//! interactive CLI runs, prints a notice to stderr. The TUI banner is wired in
//! Phase 3. Ported from ttl, with xfr's `v`-prefix fix.

use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use update_informer::registry::GitHub;

/// How nbox was installed (best guess), so the notice suggests the right upgrade
/// command. Container is detected first (the shipped image is a release binary at
/// a generic path, but `docker pull` is the right upgrade, not the binary URL).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallMethod {
    Homebrew,
    Cargo,
    Container,
    Binary,
}

impl InstallMethod {
    /// Detect the install method: a container marker first, then the executable
    /// path (lowercased once so casing/`Cellar` quirks don't matter), else the
    /// downloaded-binary fallback.
    pub fn detect() -> Self {
        if in_container() {
            return Self::Container;
        }

        let exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.canonicalize().ok());

        let Some(path) = exe else {
            return Self::Binary;
        };
        let path = path.to_string_lossy().to_lowercase();

        if path.contains("homebrew") || path.contains("cellar") {
            Self::Homebrew
        } else if path.contains(".cargo/bin") {
            Self::Cargo
        } else {
            Self::Binary
        }
    }

    /// The upgrade command/URL appropriate for this install method.
    pub fn update_command(self) -> &'static str {
        match self {
            Self::Homebrew => "brew upgrade nbox",
            Self::Cargo => "cargo install nbox",
            Self::Container => "docker pull ghcr.io/lance0/nbox",
            Self::Binary => "github.com/lance0/nbox/releases",
        }
    }
}

/// Whether nbox is running inside a container (Docker writes `/.dockerenv`,
/// Podman writes `/run/.containerenv`). Cheap existence checks; both are absent
/// off-Linux and on a bare host, so this falls through to the path heuristics.
fn in_container() -> bool {
    std::path::Path::new("/.dockerenv").exists()
        || std::path::Path::new("/run/.containerenv").exists()
}

/// Spawn a background thread that checks GitHub for a newer release.
///
/// A daily disk cache is shared between CLI and TUI checks.
pub fn spawn_check() -> Receiver<Option<String>> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let _ = tx.send(check_for_update());
    });
    rx
}

/// Check GitHub for a newer version, returning `Some(version)` if available.
///
/// On Unix nbox owns its version file, so a root-owned legacy shared cache
/// cannot prevent refreshes. Other platforms use update-informer's cache.
pub fn check_for_update() -> Option<String> {
    #[cfg(unix)]
    {
        let dir = dirs::cache_dir()?.join("nbox");
        cached_update(&dir, || query_github(Duration::ZERO))
            .ok()
            .flatten()
    }
    #[cfg(not(unix))]
    query_github(Duration::from_secs(86_400))
}

fn query_github(interval: Duration) -> Option<String> {
    use update_informer::Check;
    update_informer::new(GitHub, "lance0/nbox", env!("CARGO_PKG_VERSION"))
        .interval(interval)
        .check_version()
        .ok()
        .flatten()
        .map(|v| v.to_string())
}

#[cfg(unix)]
fn cached_update(
    dir: &std::path::Path,
    fetch: impl FnOnce() -> Option<String>,
) -> std::io::Result<Option<String>> {
    use crate::util::owner;
    use rustix::fs::{self, AtFlags, FlockOperation, Mode, OFlags};
    use rustix::io::Errno;
    use std::fs::File;
    use std::io::{Read, Seek, Write};

    const NAME: &str = "latest-version";
    let current = env!("CARGO_PKG_VERSION");
    owner::create_dir_all(dir)?;
    let directory = File::from(fs::open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    // CLI and TUI can start a check at the same time. Wait for an in-flight
    // refresh so the second worker reads the freshly populated cache instead of
    // returning `None` and hiding the TUI banner.
    loop {
        match fs::flock(&directory, FlockOperation::LockExclusive) {
            Ok(()) => break,
            Err(Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
    let flags = OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let stale = match fs::openat(&directory, NAME, flags | OFlags::RDONLY, Mode::empty()) {
        Ok(fd) => {
            let file = File::from(fd);
            let meta = file.metadata()?;
            if !meta.is_file() {
                return Ok(None);
            }
            if meta.len() <= 256
                && meta.modified()?.elapsed().unwrap_or_default() < Duration::from_secs(86_400)
            {
                let mut buf = Vec::new();
                file.take(256).read_to_end(&mut buf)?;
                if let Ok(value) = std::str::from_utf8(&buf)
                    && let Ok(available) = semver::Version::parse(value.trim())
                {
                    let installed =
                        semver::Version::parse(current).expect("Cargo package version is semver");
                    return Ok((available > installed).then(|| format!("v{available}")));
                }
            }
            true
        }
        // Even an unreadable version file can be replaced by the owner of
        // the cache directory after a filesystem refused an earlier chown.
        Err(Errno::ACCESS) => true,
        Err(Errno::NOENT) => false,
        Err(e) => return Err(e.into()),
    };
    if stale {
        // The old inode might also be linked outside the cache. Update only an
        // exclusively created inode under the directory we locked.
        fs::unlinkat(&directory, NAME, AtFlags::empty())?;
    }
    let mut file = File::from(fs::openat(
        &directory,
        NAME,
        flags | OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
        Mode::RUSR | Mode::WUSR,
    )?);
    if owner::is_root()
        && let Err(error) = owner::inherit_owner(&file, &directory)
    {
        tracing::warn!("could not preserve ownership of the nbox update cache: {error}");
    }
    file.write_all(current.as_bytes())?;
    // Match update-informer's first-run policy: seed the cache and wait a day.
    // A failed request also leaves a fresh timestamp, limiting retry traffic.
    if stale && let Some(version) = fetch() {
        file.rewind()?;
        file.set_len(0)?;
        file.write_all(version.trim_start_matches('v').as_bytes())?;
        return Ok(Some(version));
    }
    Ok(None)
}

/// If a result is ready and stderr is an interactive terminal (and not `--json`),
/// print an update notice. Non-blocking beyond a short grace period.
pub fn maybe_print_notice(rx: Receiver<Option<String>>, json: bool) {
    use is_terminal::IsTerminal;

    if json || !std::io::stderr().is_terminal() {
        return;
    }
    if let Ok(Some(version)) = rx.recv_timeout(Duration::from_millis(150)) {
        print_update_notice(&version);
    }
}

/// Print an update notice to stderr as an ASCII box (width-stable across terminals).
pub fn print_update_notice(new_version: &str) {
    // xfr fix: strip a leading `v` so we never render `v -> vv0.2.0`.
    let new_version = new_version.strip_prefix('v').unwrap_or(new_version);
    let current = env!("CARGO_PKG_VERSION");
    let command = InstallMethod::detect().update_command();

    let version_line = format!("Update available: {current} -> {new_version}");
    let command_line = format!("Run: {command}");
    let width = version_line.len().max(command_line.len()) + 4;

    eprintln!();
    eprintln!("\x1b[33m+{}+\x1b[0m", "-".repeat(width));
    eprintln!(
        "\x1b[33m|\x1b[0m  {version_line:<inner$}\x1b[33m|\x1b[0m",
        inner = width - 2
    );
    eprintln!(
        "\x1b[33m|\x1b[0m  {command_line:<inner$}\x1b[33m|\x1b[0m",
        inner = width - 2
    );
    eprintln!("\x1b[33m+{}+\x1b[0m", "-".repeat(width));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn update_cache_refreshes_once_and_ignores_shared_cache_ownership() {
        use std::{fs, time::SystemTime};
        let cache = tempfile::tempdir().unwrap();
        let legacy = cache.path().join("update-informer-rs");
        fs::create_dir(&legacy).unwrap();
        let dir = cache.path().join("nbox");
        let cached = dir.join("latest-version");
        assert_eq!(
            cached_update(&dir, || panic!("first run seeds the cache")).unwrap(),
            None
        );
        let previous = cache.path().join("previous");
        fs::hard_link(&cached, &previous).unwrap();
        let old = SystemTime::now() - Duration::from_secs(90_000);
        fs::File::open(&cached).unwrap().set_modified(old).unwrap();
        assert_eq!(
            cached_update(&dir, || Some("v42.0.0".into()))
                .unwrap()
                .as_deref(),
            Some("v42.0.0")
        );
        assert_eq!(
            fs::read_to_string(previous).unwrap(),
            env!("CARGO_PKG_VERSION")
        );
        assert_eq!(
            cached_update(&dir, || panic!("fresh cache"))
                .unwrap()
                .as_deref(),
            Some("v42.0.0")
        );
        assert_eq!(fs::read_dir(&legacy).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn update_cache_waits_for_inflight_refresh() {
        use std::{
            fs,
            sync::{Arc, Barrier},
            thread,
            time::SystemTime,
        };
        let cache = tempfile::tempdir().unwrap();
        let dir = cache.path().join("nbox");
        let cached = dir.join("latest-version");
        assert_eq!(
            cached_update(&dir, || panic!("first run seeds")).unwrap(),
            None
        );
        let old = SystemTime::now() - Duration::from_secs(90_000);
        fs::File::open(&cached).unwrap().set_modified(old).unwrap();

        let entered_fetch = Arc::new(Barrier::new(2));
        let entered_clone = Arc::clone(&entered_fetch);
        let dir_first = dir.clone();
        let first = thread::spawn(move || {
            cached_update(&dir_first, || {
                entered_clone.wait();
                // Hold the lock briefly so the second worker contends on `flock`.
                thread::sleep(Duration::from_millis(50));
                Some("v42.0.0".into())
            })
            .unwrap()
        });

        entered_fetch.wait();
        let second = cached_update(&dir, || {
            panic!("contending worker must read refreshed cache")
        })
        .unwrap();
        assert_eq!(first.join().unwrap().as_deref(), Some("v42.0.0"));
        assert_eq!(second.as_deref(), Some("v42.0.0"));
    }

    #[cfg(unix)]
    #[test]
    fn update_cache_recovers_from_invalid_utf8() {
        use std::fs;
        let cache = tempfile::tempdir().unwrap();
        let dir = cache.path().join("nbox");
        fs::create_dir(&dir).unwrap();
        let cached = dir.join("latest-version");
        fs::write(&cached, [0xff_u8, 0xfe]).unwrap();
        assert_eq!(
            cached_update(&dir, || Some("v42.0.0".into()))
                .unwrap()
                .as_deref(),
            Some("v42.0.0")
        );
        assert_eq!(fs::read_to_string(&cached).unwrap(), "42.0.0");
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires root"]
    fn as_root_cache_uses_the_users_directory() {
        use std::{
            fs,
            os::unix::fs::{MetadataExt, chown},
        };
        assert!(crate::util::owner::is_root());
        let tmp = tempfile::tempdir().unwrap();
        chown(tmp.path(), Some(65534), Some(65533)).unwrap();
        let legacy = tmp.path().join("update-informer-rs");
        fs::create_dir(&legacy).unwrap();
        let dir = tmp.path().join("nbox");
        cached_update(&dir, || panic!("first run")).unwrap();
        for p in [&dir, &dir.join("latest-version")] {
            let m = fs::metadata(p).unwrap();
            assert_eq!((m.uid(), m.gid()), (65534, 65533));
        }
        assert_eq!(fs::metadata(legacy).unwrap().uid(), 0);
    }

    #[test]
    fn install_commands_reference_nbox() {
        assert_eq!(
            InstallMethod::Homebrew.update_command(),
            "brew upgrade nbox"
        );
        assert_eq!(InstallMethod::Cargo.update_command(), "cargo install nbox");
        assert_eq!(
            InstallMethod::Container.update_command(),
            "docker pull ghcr.io/lance0/nbox"
        );
        assert!(
            InstallMethod::Binary
                .update_command()
                .contains("github.com/lance0/nbox")
        );
    }
}
