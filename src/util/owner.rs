//! Ownership of config, log and cache files created with a preserved user home.
use std::fs::{self, File};
use std::io;
use std::path::Path;

pub(crate) fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

#[cfg(unix)]
pub(crate) fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

pub(crate) fn io_context(path: &Path, operation: &str, error: io::Error) -> anyhow::Error {
    let message = format!("cannot {operation} {}", path.display());
    #[cfg(unix)]
    let message = if error.kind() == io::ErrorKind::PermissionDenied {
        use std::os::unix::fs::MetadataExt;
        let refused = path
            .ancestors()
            .find_map(|p| Some((p, fs::metadata(p).ok()?.uid())));
        // SAFETY: geteuid has no preconditions.
        match refused.filter(|(_, uid)| *uid != unsafe { libc::geteuid() }) {
            Some((p, uid)) => {
                let owner = if uid == 0 {
                    "root".into()
                } else {
                    format!("uid {uid}")
                };
                if p == path {
                    format!("{message} (owned by {owner})")
                } else {
                    format!("{message} ({} is owned by {owner})", p.display())
                }
            }
            None => message,
        }
    } else {
        message
    };
    anyhow::Error::new(error).context(message)
}

pub(crate) fn create_dir_all(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    if is_root() && !dir.is_dir() {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let mut ancestor = dir;
        let handle = loop {
            match fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY)
                .open(ancestor)
            {
                Ok(handle) => break handle,
                Err(e) if e.kind() == io::ErrorKind::NotFound && ancestor != parent(ancestor) => {
                    if ancestor.is_symlink() {
                        return Err(e);
                    }
                    ancestor = parent(ancestor);
                }
                Err(e) => return Err(e),
            }
        };
        let owner = handle.metadata()?;
        // SAFETY: getegid has no preconditions.
        if owner.uid() != 0 || owner.gid() != unsafe { libc::getegid() } {
            let suffix = dir.strip_prefix(ancestor).unwrap_or(dir);
            // Create as the owner. There is no post-mkdir chown that could
            // transfer an existing directory swapped into a user-writable tree.
            return mkdir_as_owner(&handle, suffix, owner.uid(), owner.gid());
        }
    }
    fs::create_dir_all(dir)
}

#[cfg(unix)]
fn mkdir_as_owner(parent_dir: &File, suffix: &Path, uid: u32, gid: u32) -> io::Result<()> {
    use std::os::{fd::AsRawFd, unix::process::CommandExt};
    use std::process::Command;
    // Search only system-managed directories. NixOS exposes coreutils in
    // its system profile, and the caller's PATH may contain untrusted tools.
    let mut cmd = Command::new("mkdir");
    cmd.arg("-p")
        .arg(Path::new(".").join(suffix))
        .uid(uid)
        .gid(gid)
        .env_clear()
        .env(
            "PATH",
            "/bin:/usr/bin:/run/current-system/sw/bin:/system/bin",
        );
    let fd = parent_dir.as_raw_fd();
    // SAFETY: the handle lives through output(), and fchdir is async-signal-safe.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fchdir(fd) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let output = cmd.output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileUse {
    Config,
    NewConfig,
    Log,
}

/// Open without truncating. Config callers secure the open descriptor before writing.
pub(crate) fn open(path: &Path, usage: FileUse) -> io::Result<File> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).append(usage == FileUse::Log);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        if is_root() {
            return open_as_root(path, usage);
        }
        if usage != FileUse::Log {
            opts.mode(0o600);
        }
    }
    opts.create(true)
        .create_new(usage == FileUse::NewConfig)
        .open(path)
}

#[cfg(unix)]
fn open_as_root(path: &Path, usage: FileUse) -> io::Result<File> {
    use rustix::fs::{CWD, Mode, OFlags, openat};
    use rustix::io::Errno;
    use std::borrow::Cow;
    use std::os::unix::ffi::OsStrExt;
    let mut path = Cow::Borrowed(path);
    let flags = OFlags::WRONLY
        | OFlags::CLOEXEC
        | if usage == FileUse::Log {
            OFlags::APPEND
        } else {
            OFlags::empty()
        };
    // Resolve a dangling file symlink to its actual creation directory. A
    // concurrent unlink/recreate is retried without falling back to O_CREAT
    // on an existing path. Bound retries just like ordinary symlink traversal.
    for _ in 0..40 {
        let dir = File::from(openat(
            CWD,
            parent(&path),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let name = path
            .file_name()
            .filter(|name| {
                path.as_os_str().as_bytes().rsplit(|b| *b == b'/').next() == Some(name.as_bytes())
            })
            .ok_or(io::ErrorKind::InvalidInput)?;
        match openat(
            &dir,
            name,
            flags | OFlags::CREATE | OFlags::EXCL,
            if usage == FileUse::Log {
                Mode::from_bits_truncate(0o666)
            } else {
                Mode::RUSR | Mode::WUSR
            },
        ) {
            Ok(fd) => {
                let file = File::from(fd);
                if let Err(error) = inherit_owner(&file, &dir) {
                    tracing::warn!(
                        "could not preserve ownership of {}: {error}",
                        path.display()
                    );
                }
                return Ok(file);
            }
            Err(Errno::EXIST) if usage != FileUse::NewConfig => {}
            Err(e) => return Err(e.into()),
        }
        match openat(&dir, name, flags, Mode::empty()) {
            Ok(fd) => return Ok(File::from(fd)),
            Err(Errno::NOENT) => match rustix::fs::readlinkat(&dir, name, Vec::new()) {
                Ok(target) => {
                    path = Cow::Owned(
                        parent(&path).join(std::ffi::OsStr::from_bytes(target.to_bytes())),
                    );
                }
                Err(Errno::NOENT | Errno::INVAL) => {}
                Err(e) => return Err(e.into()),
            },
            Err(e) => return Err(e.into()),
        }
    }
    Err(io::Error::from_raw_os_error(libc::ELOOP))
}

/// Both descriptors identify objects already opened by the caller. Only call
/// for a newly created file, before publishing data to it.
#[cfg(unix)]
pub(crate) fn inherit_owner(new: &File, directory: &File) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, fchown};
    let wanted = directory.metadata()?;
    let actual = new.metadata()?;
    if (actual.uid(), actual.gid()) != (wanted.uid(), wanted.gid()) {
        fchown(new, Some(wanted.uid()), Some(wanted.gid()))?;
    }
    Ok(())
}
