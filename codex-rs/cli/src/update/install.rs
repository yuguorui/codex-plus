use std::fs::File;
use std::fs::OpenOptions;
use std::path::Path;
use std::process;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use flate2::read::GzDecoder;
use serde::Deserialize;
use tar::Archive;

use super::InstallLayout;

const INSTALL_LOCK_TIMEOUT: Duration = Duration::from_secs(30);
const INSTALL_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(50);

struct InstallLock {
    _file: Option<File>,
    #[cfg(unix)]
    directory: Option<std::path::PathBuf>,
    #[cfg(unix)]
    _directory_owner: Option<tempfile::TempDir>,
}

#[cfg(unix)]
impl Drop for InstallLock {
    fn drop(&mut self) {
        if let Some(directory) = &self.directory {
            let _ = std::fs::remove_file(directory);
        }
    }
}

fn acquire_install_lock(root: &Path) -> Result<InstallLock> {
    std::fs::create_dir_all(root)
        .with_context(|| format!("failed to create {}", root.display()))?;
    let lock = root.join("install.lock");
    let deadline = Instant::now() + INSTALL_LOCK_TIMEOUT;

    #[cfg(unix)]
    let use_lockf = {
        // Match install-fork.sh and codex-app-server-daemon so concurrent
        // updates coordinate on the same lock mechanism.
        let choice = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                if cfg!(target_os = "macos") {
                    "if command -v lockf >/dev/null 2>&1; then exit 0; elif command -v flock >/dev/null 2>&1; then exit 1; else exit 2; fi"
                } else {
                    "if command -v flock >/dev/null 2>&1; then exit 1; else exit 2; fi"
                },
            ])
            .status()
            .context("failed to detect standalone installer lock tools")?;
        match choice.code() {
            Some(0) => true,
            Some(1) => false,
            Some(2) => {
                let directory = root.join("install.lock.d");
                let owner = tempfile::Builder::new()
                    .prefix("install-lock-")
                    .tempdir_in(root)?;
                std::fs::write(owner.path().join("pid"), process::id().to_string())?;
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_secs();
                std::fs::write(owner.path().join("started_at"), now.to_string())?;
                loop {
                    match std::os::unix::fs::symlink(owner.path(), &directory) {
                        Ok(()) => {
                            return Ok(InstallLock {
                                _file: None,
                                directory: Some(directory),
                                _directory_owner: Some(owner),
                            });
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(error) => {
                            return Err(error)
                                .context("failed to acquire standalone installer directory lock");
                        }
                    }
                    let pid = std::fs::read_to_string(directory.join("pid"))
                        .ok()
                        .and_then(|pid| pid.trim().parse::<i32>().ok())
                        .filter(|pid| *pid > 0);
                    let dead = pid.is_none_or(|pid| {
                        let rc = unsafe { libc::kill(pid, 0) };
                        rc != 0
                            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
                    });
                    let age = std::fs::metadata(&directory)
                        .and_then(|metadata| metadata.modified())
                        .ok()
                        .and_then(|modified| modified.elapsed().ok())
                        .unwrap_or_default();
                    if dead && age >= Duration::from_secs(600) {
                        std::fs::remove_dir_all(&directory)?;
                        continue;
                    }
                    anyhow::ensure!(
                        Instant::now() < deadline,
                        "timed out waiting for standalone installer lock {}",
                        directory.display()
                    );
                    std::thread::sleep(INSTALL_LOCK_RETRY_INTERVAL);
                }
            }
            _ => return Err(anyhow!("failed to detect standalone installer lock tools")),
        }
    };

    let mut options = OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0);
    }

    loop {
        let acquired = options.open(&lock);
        #[cfg(unix)]
        let acquired = acquired.and_then(|file| {
            {
                use std::os::fd::AsRawFd;
                let result = if use_lockf {
                    unsafe { libc::lockf(file.as_raw_fd(), libc::F_TLOCK, 0) }
                } else {
                    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }
                };
                if result != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(file)
        });
        match acquired {
            Ok(file) => {
                return Ok(InstallLock {
                    _file: Some(file),
                    #[cfg(unix)]
                    directory: None,
                    #[cfg(unix)]
                    _directory_owner: None,
                });
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || cfg!(windows)
                        && (error.raw_os_error() == Some(32)
                            || error.kind() == std::io::ErrorKind::PermissionDenied) => {}
            Err(error) => return Err(error).context("failed to acquire standalone installer lock"),
        }
        if Instant::now() >= deadline {
            return Err(anyhow!(
                "timed out waiting for standalone installer lock {}",
                lock.display()
            ));
        }
        std::thread::sleep(INSTALL_LOCK_RETRY_INTERVAL);
    }
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
struct PackageManifest {
    target: String,
    entrypoint: String,
    #[serde(rename = "execServer")]
    exec_server: Option<String>,
}

pub(super) fn release_is_complete(release_dir: &Path, target: &str) -> Result<bool> {
    if !release_dir.join("codex-package.json").is_file() {
        return Ok(false);
    }
    Ok(validate_release(release_dir, target).is_ok())
}

pub(super) fn validate_release(release_dir: &Path, target: &str) -> Result<()> {
    let manifest_path = release_dir.join("codex-package.json");
    let manifest_text = std::fs::read_to_string(&manifest_path)
        .with_context(|| format!("failed to read {}", manifest_path.display()))?;
    let manifest: PackageManifest = serde_json::from_str(&manifest_text)
        .with_context(|| format!("failed to parse {}", manifest_path.display()))?;
    if manifest.target != target {
        bail!(
            "package metadata target does not match {target}: found {}",
            manifest.target
        );
    }
    let entrypoint = release_dir.join(Path::new(&manifest.entrypoint));
    if !entrypoint.is_file() {
        bail!("package is missing entrypoint {}", manifest.entrypoint);
    }
    if let Some(exec_server) = manifest.exec_server.as_deref() {
        if exec_server.is_empty()
            || !Path::new(exec_server)
                .components()
                .all(|component| matches!(component, std::path::Component::Normal(_)))
        {
            bail!("package has invalid execServer path {exec_server}");
        }
        let exec_server_path = release_dir.join(Path::new(exec_server));
        if !exec_server_path.is_file() {
            bail!("package is missing {exec_server}");
        }
    }

    let is_windows_target = target.contains("windows");
    let is_linux_target = target.contains("linux");
    let executable_suffix = if is_windows_target { ".exe" } else { "" };
    for relative in [
        format!("bin/codex-code-mode-host{executable_suffix}"),
        format!("codex-path/rg{executable_suffix}"),
    ] {
        let path = release_dir.join(&relative);
        if !path.is_file() {
            bail!("package is missing {relative}");
        }
    }
    if is_linux_target && !release_dir.join("codex-resources/bwrap").is_file() {
        bail!("package is missing codex-resources/bwrap");
    }
    Ok(())
}

pub(super) fn extract_archive(archive_path: &Path, destination: &Path) -> Result<()> {
    let file = File::open(archive_path)
        .with_context(|| format!("failed to open {}", archive_path.display()))?;
    let mut archive = Archive::new(GzDecoder::new(file));
    archive
        .unpack(destination)
        .with_context(|| format!("failed to extract {}", archive_path.display()))?;
    Ok(())
}

pub(super) fn replace_release_directory(staging_dir: &Path, release_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(
        release_dir
            .parent()
            .with_context(|| "release directory has no parent")?,
    )
    .with_context(|| format!("failed to create release parent {}", release_dir.display()))?;
    if release_dir.exists() {
        std::fs::remove_dir_all(release_dir).with_context(|| {
            format!(
                "failed to remove existing release {}",
                release_dir.display()
            )
        })?;
    }
    std::fs::rename(staging_dir, release_dir)
        .with_context(|| format!("failed to move staged release to {}", release_dir.display()))?;
    Ok(())
}

pub(super) fn activate_release(layout: &InstallLayout, release_dir: &Path) -> Result<()> {
    let _lock = acquire_install_lock(&layout.standalone_root)?;
    let current_link = layout.standalone_root.join("current");

    #[cfg(unix)]
    {
        std::fs::create_dir_all(&layout.bin_dir)
            .with_context(|| format!("failed to create {}", layout.bin_dir.display()))?;
        replace_symlink(release_dir, &current_link)?;
        let entrypoint = release_dir.join("bin/codex++");
        let entrypoint_link = layout.bin_dir.join(&layout.bin_name);
        replace_symlink(&entrypoint, &entrypoint_link)?;
        let host = release_dir.join("bin/codex-code-mode-host");
        replace_symlink(&host, &layout.bin_dir.join("codex-code-mode-host"))?;
        let proxy = release_dir.join("bin/codex-responses-api-proxy");
        if proxy.is_file() {
            replace_symlink(&proxy, &layout.bin_dir.join("codex-responses-api-proxy"))?;
        }
    }

    #[cfg(windows)]
    {
        replace_junction(release_dir, &current_link)?;
        let current_bin_dir = current_link.join("bin");
        let target_bin_dir = release_dir.join("bin");
        let bin_dir_is_junction_target = std::fs::canonicalize(&layout.bin_dir)
            .ok()
            .zip(std::fs::canonicalize(&target_bin_dir).ok())
            .is_some_and(|(actual, expected)| actual == expected);
        let bin_dir_is_empty_or_junction = junction::exists(&layout.bin_dir).unwrap_or(false)
            || layout.bin_dir.symlink_metadata().is_err()
            || (layout.bin_dir.is_dir()
                && std::fs::read_dir(&layout.bin_dir)
                    .ok()
                    .and_then(|mut entries| entries.next())
                    .is_none());
        if bin_dir_is_junction_target {
            // `bin_dir` already resolves to `current\bin` via junction.
        } else if layout.bin_name == "codex++" && bin_dir_is_empty_or_junction {
            if let Some(parent) = layout.bin_dir.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("failed to create {}", parent.display()))?;
            }
            replace_junction(&current_bin_dir, &layout.bin_dir)?;
        } else {
            std::fs::create_dir_all(&layout.bin_dir)
                .with_context(|| format!("failed to create {}", layout.bin_dir.display()))?;
            replace_windows_executable(
                &release_dir.join("bin/codex++.exe"),
                &layout.bin_dir.join(format!("{}.exe", layout.bin_name)),
            )?;
            replace_windows_executable(
                &release_dir.join("bin/codex-code-mode-host.exe"),
                &layout.bin_dir.join("codex-code-mode-host.exe"),
            )?;
            let proxy = release_dir.join("bin/codex-responses-api-proxy.exe");
            if proxy.is_file() {
                replace_windows_executable(
                    &proxy,
                    &layout.bin_dir.join("codex-responses-api-proxy.exe"),
                )?;
            }
        }
    }

    write_auto_update_version(&layout.standalone_root, release_dir)?;
    Ok(())
}

fn write_auto_update_version(standalone_root: &Path, release_dir: &Path) -> Result<()> {
    let release_name = release_dir
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .with_context(|| {
            format!(
                "release directory {} has no valid UTF-8 name",
                release_dir.display()
            )
        })?;
    let marker_path = standalone_root.join("auto-update-version");
    let temp_marker = standalone_root.join(format!("auto-update-version.tmp.{}", process::id()));
    std::fs::write(&temp_marker, release_name).with_context(|| {
        format!(
            "failed to write temporary auto-update version marker {}",
            temp_marker.display()
        )
    })?;
    std::fs::rename(&temp_marker, &marker_path).with_context(|| {
        format!(
            "failed to update auto-update version marker {}",
            marker_path.display()
        )
    })?;
    Ok(())
}

#[cfg(unix)]
fn replace_symlink(target: &Path, destination: &Path) -> Result<()> {
    use std::os::unix::fs::symlink;

    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let temporary = destination.with_file_name(format!(
        ".{}.new.{}",
        destination
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("link"),
        process::id()
    ));
    std::fs::remove_file(&temporary).ok();
    symlink(target, &temporary)
        .with_context(|| format!("failed to create symlink {}", temporary.display()))?;
    std::fs::rename(&temporary, destination)
        .with_context(|| format!("failed to replace symlink {}", destination.display()))?;
    Ok(())
}

#[cfg(windows)]
fn replace_junction(target: &Path, destination: &Path) -> Result<()> {
    if destination.symlink_metadata().is_ok() {
        if junction::exists(destination).unwrap_or(false) {
            junction::delete(destination)
                .with_context(|| format!("failed to remove junction {}", destination.display()))?;
        }
        // `junction::delete` removes the reparse point but intentionally leaves
        // an empty directory behind. Remove that directory before recreating it
        // as a junction; refuse to recursively delete unexpected contents.
        std::fs::remove_dir(destination).with_context(|| {
            format!("failed to remove former junction {}", destination.display())
        })?;
    }
    junction::create(target, destination)
        .with_context(|| format!("failed to create junction {}", destination.display()))?;
    Ok(())
}

#[cfg(windows)]
fn replace_windows_executable(source: &Path, destination: &Path) -> Result<()> {
    let backup = destination.with_file_name(format!(
        "{}.old.{}",
        destination
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("codex"),
        process::id()
    ));
    let had_destination = destination.symlink_metadata().is_ok();
    if had_destination {
        std::fs::rename(destination, &backup)
            .with_context(|| format!("failed to move {} for replacement", destination.display()))?;
    }
    if let Err(error) = std::fs::copy(source, destination) {
        if had_destination && let Err(restore_error) = std::fs::rename(&backup, destination) {
            bail!(
                "failed to copy {} to {}: {error}; restoring the old file also failed: {restore_error}",
                source.display(),
                destination.display()
            );
        }
        return Err(error).with_context(|| {
            format!(
                "failed to copy {} to {}",
                source.display(),
                destination.display()
            )
        });
    }
    if had_destination {
        std::fs::remove_file(&backup).ok();
    }
    Ok(())
}
