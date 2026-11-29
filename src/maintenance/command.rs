//! Makes `trustd` a command in new terminals. Uninstallation keeps the
//! programs, so it keeps this entry too.
use anyhow::Result;
use localshelld::paths::MachinePaths;
#[cfg(unix)]
use std::fs;
#[cfg(any(target_os = "linux", all(test, unix)))]
use std::path::Path;

/// Returns whether `trustd` now runs the installed program from PATH.
pub(super) fn install(paths: &MachinePaths) -> Result<bool> {
    #[cfg(target_os = "linux")]
    {
        link(Path::new(LINK), &paths.executable(), 0)
    }
    #[cfg(target_os = "macos")]
    {
        // macOS reports a symlink's own path as the running program's path,
        // so the programs would not find each other through a link.
        // path_helper adds the program directory itself to login shells.
        use std::os::unix::fs::PermissionsExt;
        let entry = std::path::Path::new("/etc/paths.d/trustd");
        let content = format!("{}\n", paths.program.display());
        if fs::read_to_string(entry).ok().as_deref() != Some(&content) {
            fs::create_dir_all("/etc/paths.d")?;
            fs::write(entry, content)?;
            fs::set_permissions(entry, fs::Permissions::from_mode(0o644))?;
        }
        Ok(true)
    }
    #[cfg(windows)]
    {
        localshelld_native_process::add_to_machine_path(&paths.program)?;
        Ok(true)
    }
}

/// On sudo's default `secure_path` too, so `sudo trustd …` works.
#[cfg(target_os = "linux")]
const LINK: &str = "/usr/local/bin/trustd";

/// Linux resolves the link when the program looks for the other programs
/// beside itself, so a symlink is enough. Another program's file keeps the name.
#[cfg(any(target_os = "linux", all(test, unix)))]
fn link(link: &Path, executable: &Path, owner: u32) -> Result<bool> {
    use anyhow::Context;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    match fs::symlink_metadata(link) {
        Ok(metadata) => {
            return Ok(metadata.file_type().is_symlink() && fs::read_link(link)? == executable);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let directory = link.parent().context("missing command directory")?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(directory)?;
    // People run this command with sudo. A directory the login user, or an
    // AI agent acting as them, could rewrite would hand them root.
    let metadata = fs::metadata(directory)?;
    if metadata.uid() != owner || metadata.mode() & 0o022 != 0 {
        return Ok(false);
    }
    std::os::unix::fs::symlink(executable, link)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn links_only_into_a_protected_directory_and_never_replaces_another_command() {
        use std::os::unix::fs::PermissionsExt;
        let owner = rustix::process::getuid().as_raw();
        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join("trustd");
        std::fs::write(&executable, "").unwrap();
        let directory = root.path().join("bin");
        let command = directory.join("trustd");

        assert!(super::link(&command, &executable, owner).unwrap());
        assert_eq!(std::fs::read_link(&command).unwrap(), executable);
        assert!(super::link(&command, &executable, owner).unwrap());

        std::fs::remove_file(&command).unwrap();
        std::fs::write(&command, "another program").unwrap();
        assert!(!super::link(&command, &executable, owner).unwrap());
        assert_eq!(std::fs::read(&command).unwrap(), b"another program");

        std::fs::remove_file(&command).unwrap();
        std::os::unix::fs::symlink(root.path().join("elsewhere"), &command).unwrap();
        assert!(!super::link(&command, &executable, owner).unwrap());

        std::fs::remove_file(&command).unwrap();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(!super::link(&command, &executable, owner).unwrap());
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!super::link(&command, &executable, owner + 1).unwrap());
        assert!(std::fs::symlink_metadata(&command).is_err());
    }
}
