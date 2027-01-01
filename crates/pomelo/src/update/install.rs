use super::Package;
use crate::services::preferences::{ViewEntry, configuration_directory};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    process::Command,
};

const RESUME: &str = "POMELO_UPDATE_SESSION";

#[derive(Serialize, Deserialize)]
pub struct Session {
    pub views: Vec<ViewEntry>,
    pub tabs: Vec<(PathBuf, String)>,
    pub active: Option<usize>,
    pub font: Option<(PathBuf, u8)>,
    pub encoding: String,
}

// Pass only an opaque name through the environment. Large view snapshots can
// exceed both the recent-history limit and the OS command-line size limit.
const PREFIX: &str = "update-session-";
const MAX_SESSION: u64 = 256 * 1024 * 1024;

impl Session {
    pub fn read() -> Option<Self> {
        let token = std::env::var(RESUME).ok()?;
        Self::consume(&configuration_directory()?, &token).ok()
    }

    fn consume(root: &Path, token: &str) -> Result<Self> {
        use std::io::Read;
        let suffix = token.strip_prefix(PREFIX).context("invalid session")?;
        ensure!(
            !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_alphanumeric()),
            "invalid token"
        );
        let path = root.join(token);
        let file = std::fs::File::open(&path)?;
        let session = serde_json::from_reader(std::io::BufReader::new(file.take(MAX_SESSION + 1)))?;
        std::fs::remove_file(path)?;
        Ok(session)
    }

    fn persist(&self, root: &Path) -> Result<tempfile::TempPath> {
        use std::io::Write;
        let mut file = tempfile::Builder::new()
            .prefix(PREFIX)
            .rand_bytes(20)
            .tempfile_in(root)?;
        {
            let mut writer = std::io::BufWriter::new(&mut file);
            serde_json::to_writer(&mut writer, self)?;
            writer.flush()?;
        }
        ensure!(
            file.as_file().metadata()?.len() <= MAX_SESSION,
            "session too large"
        );
        file.as_file().sync_all()?;
        Ok(file.into_temp_path())
    }
}

pub fn install(package: Package, session: Session) -> Result<()> {
    ensure!(
        package.path.parent() == Some(package.directory.path()),
        "invalid staging path"
    );
    let exe = std::env::current_exe()?;
    let path =
        session.persist(&configuration_directory().context("missing configuration directory")?)?;
    let token = path
        .file_name()
        .and_then(|s| s.to_str())
        .context("invalid session name")?;
    platform(package, &exe, token)?;
    // The new process owns cleanup after a successful handoff.
    let _ = path.keep();
    Ok(())
}

#[cfg(unix)]
fn checked(command: &mut Command) -> Result<()> {
    command.env_remove(RESUME);
    ensure!(
        command.status()?.success(),
        "failed to run {:?}",
        command.get_program()
    );
    Ok(())
}

// Keep the old installation on the same filesystem until the new one starts.
#[cfg(unix)]
fn replace(
    old: &Path,
    staged: &Path,
    backup: &Path,
    launch: impl FnOnce() -> Result<()>,
) -> Result<()> {
    use std::fs::rename;
    rename(old, backup)?;
    if let Err(error) = rename(staged, old) {
        rename(backup, old)?;
        return Err(error.into());
    }
    if let Err(error) = launch() {
        rename(old, staged)?;
        rename(backup, old)?;
        return Err(error);
    }
    Ok(())
}

#[cfg(unix)]
fn launch_updated(exe: &Path, token: &str) -> Result<()> {
    // Keep the old process alive if the loader rejects the new binary.
    let mut child = Command::new(exe).env(RESUME, token).spawn()?;
    for _ in 0..10 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        ensure!(
            child.try_wait()?.is_none(),
            "new process exited during startup"
        );
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn platform(package: Package, exe: &Path, data: &str) -> Result<()> {
    let app = exe.ancestors().nth(3).context("missing bundle")?;
    ensure!(
        app.extension().is_some_and(|e| e == "app") && exe.ends_with("Contents/MacOS/pomelo"),
        "run from the installed app"
    );
    let mount = package.directory.path().join("image");
    std::fs::create_dir(&mount)?;
    let staging = tempfile::tempdir_in(app.parent().context("missing app directory")?)?;
    let new = staging.path().join("Pomelo.app");
    checked(
        Command::new("/usr/bin/hdiutil")
            .args(["attach", "-readonly", "-nobrowse", "-mountpoint"])
            .arg(&mount)
            .arg(&package.path),
    )?;
    let copied = checked(
        Command::new("/usr/bin/ditto")
            .arg(mount.join("Pomelo.app"))
            .arg(&new),
    );
    checked(Command::new("/usr/bin/hdiutil").arg("detach").arg(&mount))?;
    copied?;
    checked(
        Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(&new),
    )?;
    let backup = staging.path().join("previous.app");
    let result = replace(app, &new, &backup, || launch_updated(exe, data));
    if result.is_err() && backup.exists() {
        let _ = staging.keep();
    }
    result
}

#[cfg(target_os = "linux")]
fn platform(package: Package, exe: &Path, data: &str) -> Result<()> {
    let launch = || -> Result<()> { launch_updated(exe, data) };
    if exe == Path::new("/usr/bin/pomelo") {
        checked(
            Command::new("/usr/bin/pkexec")
                .args(["/usr/bin/apt-get", "-y", "--no-remove", "install"])
                .arg(&package.path),
        )?;
        return launch();
    }
    ensure!(
        exe.ends_with("bin/pomelo"),
        "run from the portable installation"
    );
    let staging = tempfile::tempdir_in(exe.parent().context("missing bin directory")?)?;
    let name = package
        .path
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_suffix(".tar.gz"))
        .context("invalid archive")?;
    checked(
        Command::new("/usr/bin/tar")
            .arg("-xzf")
            .arg(&package.path)
            .arg("-C")
            .arg(staging.path())
            .args(["--strip-components=2", &format!("{name}/bin/pomelo")]),
    )?;
    let backup = staging.path().join("previous");
    let result = replace(exe, &staging.path().join("pomelo"), &backup, launch);
    if result.is_err() && backup.exists() {
        let _ = staging.keep();
    }
    result
}

#[cfg(windows)]
fn platform(package: Package, exe: &Path, data: &str) -> Result<()> {
    use std::os::windows::process::CommandExt;
    let shell = std::env::var_os("SystemRoot").context("missing Windows directory")?;
    Command::new(PathBuf::from(shell).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        .creation_flags(0x08000000)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            include_str!("install.ps1"),
        ])
        .env("POMELO_PID", std::process::id().to_string())
        .env("POMELO_SETUP", &package.path)
        .env("POMELO_EXE", exe)
        .env(RESUME, data)
        .spawn()?;
    let _ = package.directory.keep();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn session_round_trip_preserves_order_encoding_and_active_tab() {
        let session = Session {
            views: vec![],
            tabs: vec![
                ("/a/板 1.brd".into(), "gbk".into()),
                ("/b.brd".into(), "auto".into()),
            ],
            active: Some(0),
            font: None,
            encoding: "auto".into(),
        };
        let dir = tempfile::tempdir().unwrap();
        let path = session.persist(dir.path()).unwrap();
        let name = path.file_name().unwrap().to_str().unwrap();
        let restored = Session::consume(dir.path(), name).unwrap();
        assert!(Session::consume(dir.path(), name).is_err());
        assert!(Session::consume(dir.path(), "update-session-../bad").is_err());
        assert_eq!(restored.tabs, session.tabs);
        assert_eq!(restored.active, Some(0));
    }

    #[cfg(unix)]
    #[test]
    fn failed_launch_or_missing_candidate_restores_previous_version() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("app");
        let new = dir.path().join("candidate");
        let backup = dir.path().join("backup");
        std::fs::write(&old, b"original").unwrap();
        assert!(replace(&old, &new, &backup, || Ok(())).is_err());
        assert_eq!(std::fs::read(&old).unwrap(), b"original");
        std::fs::write(&new, b"new").unwrap();
        assert!(replace(&old, &new, &backup, || anyhow::bail!("launch failed")).is_err());
        assert_eq!(std::fs::read(&old).unwrap(), b"original");
        replace(&old, &new, &backup, || Ok(())).unwrap();
        assert_eq!(std::fs::read(&old).unwrap(), b"new");
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
#[ignore = "mounts a local fixture DMG using hdiutil"]
fn macos_dmg_replaces_only_the_fixture_and_passes_the_session() -> Result<()> {
    use std::fs;
    let root = tempfile::tempdir()?;
    let image = root.path().join("image");
    let app = image.join("Pomelo.app");
    let binary = app.join("Contents/MacOS/pomelo");
    fs::create_dir_all(binary.parent().unwrap())?;
    fs::write(
        app.join("Contents/Info.plist"),
        r#"<?xml version="1.0"?><plist version="1.0"><dict><key>CFBundleIdentifier</key><string>local.pomelo.fixture</string><key>CFBundleExecutable</key><string>pomelo</string><key>CFBundlePackageType</key><string>APPL</string></dict></plist>"#,
    )?;
    let source = root.path().join("fixture.rs");
    fs::write(
        &source,
        r#"fn main() {
        let path=std::env::current_exe().unwrap().with_file_name("marker");
        std::fs::write(path,std::env::var("POMELO_UPDATE_SESSION").unwrap()).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(1));
    }"#,
    )?;
    checked(Command::new("rustc").arg(source).arg("-o").arg(&binary))?;
    checked(
        Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .arg(&app),
    )?;
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("fixture.dmg");
    checked(
        Command::new("/usr/bin/hdiutil")
            .args(["create", "-quiet", "-fs", "HFS+", "-srcfolder"])
            .arg(image)
            .arg(&path),
    )?;
    let old = root.path().join("Installed App.app/Contents/MacOS/pomelo");
    fs::create_dir_all(old.parent().unwrap())?;
    fs::write(&old, b"old")?;
    platform(Package { directory, path }, &old, "session-token")?;
    assert_eq!(
        fs::read_to_string(old.with_file_name("marker"))?,
        "session-token"
    );
    Ok(())
}
