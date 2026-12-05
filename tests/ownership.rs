//! Exercise CLI persistence across an actual Unix privilege boundary.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, chown, symlink};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

fn cli(home: &Path, cfg: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_nbox"));
    cmd.env_clear()
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .arg("--no-tui")
        .arg("--config")
        .arg(cfg);
    cmd
}

#[test]
fn failed_log_open_warns_on_stderr_and_keeps_json_output() {
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join("config.toml");
    fs::write(&cfg, "").unwrap();
    let out = cli(home.path(), &cfg)
        .arg("--log-file")
        .arg(cfg.join("log"))
        .args(["--json", "config", "path"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("logging to stderr only"));
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["path"], cfg.to_str().unwrap());
}

#[test]
#[ignore = "requires root"]
fn as_root_config_and_logs_remain_usable_by_the_config_owner() {
    assert_eq!(unsafe { libc::geteuid() }, 0);
    let id = |name| {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|v| *v != 0)
            .unwrap_or(65534)
    };
    let (uid, gid) = (id("SUDO_UID"), id("SUDO_GID"));
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o711)).unwrap();
    let home = tmp.path().join("home");
    fs::create_dir(&home).unwrap();
    chown(&home, Some(uid), Some(gid)).unwrap();
    let cfg = home.join(".config/nbox/config.toml");
    let log = home.join("logs/session.log");
    let init = cli(&home, &cfg)
        .arg("--log-file")
        .arg(&log)
        .args(["config", "init"])
        .output()
        .unwrap();
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    for path in [
        &home.join(".config"),
        &home.join(".config/nbox"),
        &cfg,
        &home.join("logs"),
        &log,
    ] {
        let m = fs::metadata(path).unwrap();
        assert_eq!((m.uid(), m.gid()), (uid, gid), "{}", path.display());
    }
    assert_eq!(cfg.metadata().unwrap().mode() & 0o7777, 0o600);
    let show = cli(&home, &cfg)
        .uid(uid)
        .gid(gid)
        .arg("--log-file")
        .arg(&log)
        .args(["config", "show"])
        .output()
        .unwrap();
    assert!(
        show.status.success(),
        "{}",
        String::from_utf8_lossy(&show.stderr)
    );
    assert!(!String::from_utf8_lossy(&show.stderr).contains("logging to stderr only"));

    let save = cli(&home, &cfg)
        .uid(uid)
        .gid(gid)
        .args(["profile", "add", "ordinary", "https://example.invalid"])
        .output()
        .unwrap();
    assert!(
        save.status.success(),
        "{}",
        String::from_utf8_lossy(&save.stderr)
    );
    assert!(
        fs::read_to_string(&cfg)
            .unwrap()
            .contains("[profiles.ordinary]")
    );
    assert_eq!(cfg.metadata().unwrap().mode() & 0o7777, 0o600);

    let old = tmp.path().join("old.log");
    fs::write(&old, b"log history\n").unwrap();
    let link = home.join("linked.log");
    symlink(&old, &link).unwrap();
    let again = cli(&home, &cfg)
        .arg("--log-file")
        .arg(&link)
        .args(["config", "init"])
        .output()
        .unwrap();
    assert!(again.status.success());
    assert!(link.is_symlink());
    assert_eq!(old.metadata().unwrap().uid(), 0);
    assert!(fs::read(&old).unwrap().starts_with(b"log history\n"));

    let legacy = home.join("legacy.toml");
    fs::write(&legacy, b"").unwrap();
    fs::set_permissions(&legacy, fs::Permissions::from_mode(0o600)).unwrap();
    let err = cli(&home, &legacy)
        .uid(uid)
        .gid(gid)
        .args(["config", "show"])
        .output()
        .unwrap();
    assert!(!err.status.success());
    let diagnostic = String::from_utf8_lossy(&err.stderr);
    assert!(
        diagnostic.contains("cannot read") && diagnostic.contains("(owned by root)"),
        "{diagnostic}"
    );
    fs::set_permissions(&legacy, fs::Permissions::from_mode(0o644)).unwrap();
    let failed = cli(&home, &legacy)
        .uid(uid)
        .gid(gid)
        .args(["profile", "add", "ordinary", "https://example.invalid"])
        .output()
        .unwrap();
    assert!(!failed.status.success());
    let diagnostic = String::from_utf8_lossy(&failed.stderr);
    assert!(
        diagnostic.contains("cannot save") && diagnostic.contains("(owned by root)"),
        "{diagnostic}"
    );
    assert_eq!(fs::read(&legacy).unwrap(), b"");
}
