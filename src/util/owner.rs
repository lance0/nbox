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
    use rustix::fs::{Mode, OFlags, mkdirat, openat};
    use rustix::io::Errno;
    use std::ffi::CString;
    use std::io::Read;
    use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Component;

    let mut components = Vec::new();
    for component in suffix.components() {
        match component {
            Component::Normal(part) => {
                components.push(
                    CString::new(part.as_bytes())
                        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?,
                );
            }
            Component::ParentDir => components.push(CString::from(c"..")),
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::from(io::ErrorKind::InvalidInput));
            }
        }
    }
    if components.is_empty() {
        return Ok(());
    }

    let mut fds = [-1; 2];
    // SAFETY: `fds` is a valid 2-element array for `pipe(2)`.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `pipe(2)` succeeded and returned two newly opened descriptors.
    let (mut read_end, write_end) =
        unsafe { (File::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for fd in [read_end.as_raw_fd(), write_end.as_raw_fd()] {
        // SAFETY: `fd` is a valid descriptor owned by this function.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }

    let parent_fd = parent_dir.as_raw_fd();
    let read_fd = read_end.as_raw_fd();
    let write_fd = write_end.as_raw_fd();

    // Create directories in a forked child that drops credentials and runs only
    // async-signal-safe syscalls. This avoids both post-mkdir chown races and
    // any external `mkdir` executable dependency (e.g. NixOS, Guix, or scratch
    // containers).
    // SAFETY: The child invokes only async-signal-safe syscalls and exits via `_exit`.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }
    if pid == 0 {
        // SAFETY: In the forked child, only async-signal-safe syscalls and
        // reads of pre-allocated `components` occur before `_exit`.
        unsafe {
            let _ = libc::close(read_fd);
            let fail = |errno: i32| -> ! {
                let bytes = errno.to_ne_bytes();
                let _ = libc::write(write_fd, bytes.as_ptr().cast(), bytes.len());
                let _ = libc::close(write_fd);
                libc::_exit(1);
            };
            // Drop supplementary groups when permitted; unprivileged user
            // namespaces may deny `setgroups` with EPERM.
            if libc::setgroups(0, std::ptr::null()) != 0 {
                let err = io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(libc::EIO);
                if err != libc::EPERM {
                    fail(err);
                }
            }
            if libc::setgid(gid) != 0 {
                fail(
                    io::Error::last_os_error()
                        .raw_os_error()
                        .unwrap_or(libc::EIO),
                );
            }
            if libc::setuid(uid) != 0 {
                fail(
                    io::Error::last_os_error()
                        .raw_os_error()
                        .unwrap_or(libc::EIO),
                );
            }
            let mut cur_fd = parent_fd;
            let mut owns_cur = false;
            for name in &components {
                let dir = BorrowedFd::borrow_raw(cur_fd);
                if name.as_bytes() != b".."
                    && let Err(err) = mkdirat(dir, name.as_c_str(), Mode::from_bits_truncate(0o777))
                    && err != Errno::EXIST
                {
                    fail(err.raw_os_error());
                }
                let next_fd = match openat(
                    dir,
                    name.as_c_str(),
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                ) {
                    Ok(fd) => fd.into_raw_fd(),
                    Err(err) => fail(err.raw_os_error()),
                };
                if owns_cur {
                    let _ = libc::close(cur_fd);
                }
                cur_fd = next_fd;
                owns_cur = true;
            }
            if owns_cur {
                let _ = libc::close(cur_fd);
            }
            let _ = libc::close(write_fd);
            libc::_exit(0);
        }
    }

    drop(write_end);
    let mut err_bytes = Vec::new();
    let read_res = read_end.read_to_end(&mut err_bytes);
    drop(read_end);

    let mut status = 0;
    loop {
        // SAFETY: `pid` is our direct child and `status` is a valid out-pointer.
        let waited = unsafe { libc::waitpid(pid, &raw mut status, 0) };
        if waited >= 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }

    read_res?;
    if let Ok(raw) = <[u8; 4]>::try_from(err_bytes.as_slice()) {
        return Err(io::Error::from_raw_os_error(i32::from_ne_bytes(raw)));
    }
    if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0 {
        Ok(())
    } else {
        Err(io::Error::other(
            "directory creation helper exited unexpectedly",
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{OpenOptionsExt, symlink};

    fn open_dir(path: &Path) -> File {
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(path)
            .unwrap()
    }

    #[test]
    fn mkdir_as_owner_creates_nested_and_dash_dirs_without_external_binary() {
        // SAFETY: geteuid/getegid have no preconditions.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        let tmp = tempfile::tempdir().unwrap();
        let parent = open_dir(tmp.path());

        mkdir_as_owner(&parent, Path::new("a/b/-dash/c"), uid, gid).unwrap();
        assert!(tmp.path().join("a/b/-dash/c").is_dir());

        // Idempotent when directories already exist.
        mkdir_as_owner(&parent, Path::new("a/b/-dash/c"), uid, gid).unwrap();
    }

    #[test]
    fn mkdir_as_owner_rejects_file_and_symlink_obstacles() {
        // SAFETY: geteuid/getegid have no preconditions.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        let tmp = tempfile::tempdir().unwrap();
        let parent = open_dir(tmp.path());

        fs::write(tmp.path().join("blocker"), b"").unwrap();
        let err = mkdir_as_owner(&parent, Path::new("blocker/sub"), uid, gid).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOTDIR));

        let real_dir = tmp.path().join("real");
        fs::create_dir(&real_dir).unwrap();
        symlink(&real_dir, tmp.path().join("link")).unwrap();
        let err = mkdir_as_owner(&parent, Path::new("link/sub"), uid, gid).unwrap_err();
        // POSIX allows either ENOTDIR (Linux) or ELOOP (macOS/BSD) for
        // `O_DIRECTORY | O_NOFOLLOW` on a symlink.
        assert!(matches!(
            err.raw_os_error(),
            Some(libc::ENOTDIR | libc::ELOOP)
        ));
        assert!(!real_dir.join("sub").exists());
    }
}
