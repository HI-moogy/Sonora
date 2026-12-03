//! Putting a new version in place of the running one. Windows lets a
//! running program be renamed but not replaced, so the old one steps aside
//! (`Sonora.exe.old`, removed by the next start); Linux lets it be replaced
//! outright. Either way the running Sonora carries on, and the new version
//! starts the next time Sonora does.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;

use super::fetch::{fetch, Kind};
use super::release::{Package, Release};
use super::sha256;

/// Given to the new version when an update restarts Sonora: it waits for
/// the old one to finish quitting before it starts.
pub const UPDATED_ARG: &str = "--updated";

/// The file beside `exe` named after it with `suffix` (`Sonora.exe.old`).
fn beside(exe: &Path, suffix: &str) -> PathBuf {
    let mut name = exe.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    exe.with_file_name(name)
}

/// Where downloads go before they're checked: private to this user.
pub fn work_dir() -> PathBuf {
    if cfg!(windows) {
        return std::env::temp_dir().join("sonora-update");
    }
    // Not /tmp, which every user shares.
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .unwrap_or_else(std::env::temp_dir)
        .join("sonora")
        .join("update")
}

/// Downloads `release`'s package into `work`, checks it's exactly what
/// GitHub published, and puts its program in place of `exe`. `progress`
/// hears how much of the download is done (0 to 1).
pub fn install(release: &Release, exe: &Path, work: &Path, cancelled: &AtomicBool, progress: &mut dyn FnMut(f32)) -> Result<(), String> {
    // Find out whether Sonora's folder can be written before downloading.
    let staged = beside(exe, ".new");
    std::fs::File::create(&staged).map_err(|error| cant_write(exe, &error))?;
    let result = (|| {
        let _ = std::fs::remove_dir_all(work);
        std::fs::create_dir_all(work).map_err(|error| format!("couldn't make a folder for the download ({error})"))?;
        let package = &release.package;
        let download = work.join(&package.name);
        let size = package.size.max(1) as f32;
        fetch(&package.url, &download, Kind::File, cancelled, &mut |bytes| progress(bytes as f32 / size))?;
        verify(&download, package)?;
        let program = unpack(&download, work)?;
        std::fs::copy(&program, &staged).map_err(|error| cant_write(exe, &error))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).map_err(|error| cant_write(exe, &error))?;
        }
        swap(exe, &staged)
    })();
    let _ = std::fs::remove_dir_all(work);
    if result.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
    result
}

/// Whether the download is the package GitHub published: its size, and its
/// SHA-256 where GitHub gives one.
fn verify(download: &Path, package: &Package) -> Result<(), String> {
    let size = std::fs::metadata(download).map_or(0, |file| file.len());
    if size != package.size {
        return Err(format!("the download stopped short ({size} of {} bytes)", package.size));
    }
    if let Some(expected) = package.sha256 {
        let actual = sha256::of_file(download).map_err(|error| format!("couldn't read the download ({error})"))?;
        if actual != expected {
            return Err("the download isn't the file GitHub published, so nothing was changed".into());
        }
    }
    Ok(())
}

/// The program in a package: on Windows the package is it.
#[cfg(windows)]
fn unpack(download: &Path, _work: &Path) -> Result<PathBuf, String> {
    Ok(download.to_path_buf())
}

/// The program in a package: `sonora-<version>-linux-x86_64/sonora` in its
/// archive, the only file taken out.
#[cfg(not(windows))]
fn unpack(archive: &Path, work: &Path) -> Result<PathBuf, String> {
    let folder = archive
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".tar.gz"))
        .ok_or("the download isn't a .tar.gz")?;
    let member = format!("{folder}/sonora");
    let unpacked = Command::new("tar")
        .arg("-xzf")
        .arg(archive)
        .arg("-C")
        .arg(work)
        .arg(&member)
        .status()
        .map_err(|error| format!("couldn't unpack the download with tar ({error})"))?;
    let program = work.join(&member);
    if unpacked.success() && program.is_file() {
        Ok(program)
    } else {
        Err("couldn't unpack the download".into())
    }
}

#[cfg(windows)]
fn swap(exe: &Path, staged: &Path) -> Result<(), String> {
    let old = beside(exe, ".old");
    if let Err(error) = std::fs::remove_file(&old) {
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err("the version before is still closing: try again in a moment".into());
        }
    }
    std::fs::rename(exe, &old).map_err(|error| cant_write(exe, &error))?;
    if let Err(error) = std::fs::rename(staged, exe) {
        let _ = std::fs::rename(&old, exe);
        return Err(cant_write(exe, &error));
    }
    Ok(())
}

#[cfg(not(windows))]
fn swap(exe: &Path, staged: &Path) -> Result<(), String> {
    std::fs::rename(staged, exe).map_err(|error| cant_write(exe, &error))
}

fn cant_write(exe: &Path, error: &std::io::Error) -> String {
    let folder = exe.parent().unwrap_or(exe);
    format!("Sonora can't write to {} ({error}), so get the new version from its release page", folder.display())
}

/// Removes what an update leaves beside the program: the version it
/// replaced (Windows won't remove a running program, so the next start
/// does) and a new one that never got put in place.
pub fn clean_up(exe: &Path) {
    for suffix in [".old", ".new"] {
        let _ = std::fs::remove_file(beside(exe, suffix));
    }
}

/// Starts the installed version, which waits for this one to quit.
pub fn start_new_version(exe: &Path) -> Result<(), String> {
    Command::new(exe).arg(UPDATED_ARG).spawn().map(drop).map_err(|error| format!("couldn't start it ({error})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leftovers_are_named_after_the_program() {
        let exe = Path::new("C:/Games/Sonora alpha.exe");
        assert_eq!(beside(exe, ".old"), Path::new("C:/Games/Sonora alpha.exe.old"));
    }
}
