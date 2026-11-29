use super::{Operation, Plan, digest_file, platform};
use anyhow::{Context, Result, ensure};
use localshelld::{
    config::{self, Config},
    paths::MachinePaths,
};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use zeroize::Zeroizing;

pub(crate) fn apply(path: &Path, digest: &str) -> Result<()> {
    ensure!(
        super::super::is_elevated()?,
        "maintenance helper requires Administrator/root"
    );
    let plan = read_plan(path, digest)?;
    let paths = MachinePaths::resolve()?;
    let result = apply_plan(&plan, &paths);
    if let Err(error) = &result {
        // Never write a privileged result into a caller-controlled directory.
        if prepare_directory(&paths.data, false).is_ok() {
            let _ = private_write(
                &paths.data.join("maintenance-error.txt"),
                format!("{error:#}\n").as_bytes(),
            );
        }
    }
    result
}

fn read_plan(path: &Path, digest: &str) -> Result<Plan> {
    ensure!(
        digest.len() == 64 && digest.bytes().all(|c| c.is_ascii_hexdigit()),
        "invalid plan digest"
    );
    regular(path)?;
    let mut bytes = Zeroizing::new(Vec::new());
    fs::File::open(path)?.take(32769).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= 32768 && format!("{:x}", Sha256::digest(&*bytes)) == digest,
        "installation plan changed or exceeds the size limit"
    );
    let plan: Plan = serde_json::from_slice(&bytes)?;
    ensure!(plan.protocol == 3, "unsupported installation plan");
    ensure!(
        plan.system_bind.ip().is_loopback() && plan.system_bind.port() != 0,
        "invalid system endpoint"
    );
    ensure!(
        plan.binaries.digest()? == plan.binary_hash,
        "bundle does not match the approved plan"
    );
    plan.binaries.verify(
        std::env::current_exe()?
            .parent()
            .context("missing bundle directory")?,
    )?;
    #[cfg(windows)]
    {
        ensure!(
            plan.owner == platform::owner()?,
            "approve UAC using the SAME logged-in account, not another administrator"
        );
        ensure!(
            plan.user_config == config::user_config_path()?,
            "unexpected user configuration path"
        );
        super::super::user_service::require_interactive_owner()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = fs::symlink_metadata(path)?;
        let uid: u32 = plan.owner.parse().context("invalid login owner")?;
        ensure!(
            uid != 0 && metadata.uid() == uid && metadata.mode() & 0o077 == 0,
            "plan must be private to the invoking non-root user"
        );
    }
    if let Some(hash) = &plan.password_hash {
        let parsed = argon2::PasswordHash::new(hash)
            .map_err(|_| anyhow::anyhow!("invalid password verifier"))?;
        ensure!(
            parsed.algorithm.as_str() == "argon2id",
            "invalid password verifier algorithm"
        );
    }
    Ok(plan)
}

fn apply_plan(plan: &Plan, paths: &MachinePaths) -> Result<()> {
    prepare_directory(&paths.data, false)?;
    let _lock = maintenance_lock(&paths.data.join("maintenance.lock"))?;
    let previous = super::super::update::service::registration()?;
    if plan.operation == Operation::Uninstall {
        #[cfg(windows)]
        super::super::user_service::uninstall()?;
        return super::super::uninstall_system();
    }
    let shell = platform::shell()?;
    ensure!(
        shell.is_file(),
        "system-level shell is missing: {}",
        shell.display()
    );
    let source =
        configuration_source(paths, previous.as_ref().map(|value| value.config.as_path()))?
            .filter(|value| !same_file(value, &paths.config));
    let existing_config = source.as_deref().unwrap_or(&paths.config);
    if existing_config.try_exists()? {
        let config = Config::load(existing_config)?;
        ensure!(
            config.bind == plan.system_bind,
            "system and user endpoints differ; existing configuration was not overwritten"
        );
    }
    prepare_directory(&paths.program, true)?;
    prepare_directory(&paths.data, false)?;
    let system_directory = paths
        .config
        .parent()
        .context("missing system configuration directory")?;
    prepare_directory(system_directory, false)?;
    let executable = paths.executable();
    let directory = &paths.program;
    // Stop registrations before replacing any executable. MCP adapters and
    // foreground instances are scoped to exact managed paths, never just names.
    #[cfg(windows)]
    super::super::user_service::uninstall()?;
    if previous.is_some() {
        super::super::uninstall_system()?;
    }
    super::programs::stop(paths)?;
    // Keep only a short-lived private snapshot to verify unchanged credentials.
    // There is no retained release directory, registration backup or rollback.
    let snapshot = tempfile::Builder::new()
        .prefix("state-check-")
        .tempdir_in(&paths.data)?;
    let backup = snapshot.path();
    protect(backup, true, false)?;
    if existing_config.try_exists()? {
        backup_configuration(existing_config, backup)?;
    }
    plan.binaries.replace(
        std::env::current_exe()?
            .parent()
            .context("missing bundle directory")?,
        directory,
    )?;
    for name in plan.binaries.0.keys() {
        protect(&directory.join(name), false, true)?;
    }
    plan.binaries.verify(directory)?;
    // Programs earlier releases installed and this one no longer ships. They
    // were stopped above with the other managed executables.
    for name in super::super::bundle::RETIRED {
        let path = directory.join(super::super::bundle::filename(name));
        if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
            fs::remove_file(&path)?;
        }
    }
    let system_executable =
        super::super::bundle::beside(&executable, super::super::bundle::PRIVILEGED)?;

    (|| -> Result<()> {
        if let Some(source) = &source {
            migrate_configuration(source, &paths.config)?;
            // Keeping the legacy copy for recovery must not leave the same
            // system credentials readable by the non-elevated account.
            for path in state_files(source) {
                if path.try_exists()? {
                    regular(&path)?;
                    protect(&path, false, false)?;
                }
            }
        }
        let mut config = if paths.config.try_exists()? {
            Config::load(&paths.config)?
        } else {
            // A paired privileged daemon has no management login of its own.
            Config {
                password_hash: plan.password_hash.clone().unwrap_or_default(),
                bind: plan.system_bind,
                ..Config::default()
            }
        };
        // The SYSTEM/root service never searches the installing user's PATH.
        config.shell = shell.to_string_lossy().into_owned();
        config.save(&paths.config)?;
        config::load_or_create_seal_key(&config::seal_key_path(&paths.config))?;
        for path in state_files(&paths.config) {
            if path.try_exists()? {
                regular(&path)?;
                protect(&path, false, false)?;
            }
        }
        verify_preserved_state(backup, &paths.config)?;
        if let Some(pairing) = &plan.pairing {
            localshelld::pairing::provision(&paths.config, pairing)?;
            protect(
                &localshelld::pairing::provision_path(&paths.config),
                false,
                false,
            )?;
        }
        super::super::install_system_at(&system_executable, &paths.config)?;
        super::super::installation::wait_healthy_version(
            config.bind,
            "privileged",
            Some(localshelld::VERSION),
            Duration::from_secs(30),
        )?;
        Ok(())
    })().context("installation is incomplete; configuration is preserved; rerun installation to repair (no version rollback)")?;
    #[cfg(windows)]
    {
        // Same-account elevated management can replace an administrator-owned
        // old task, but the new task still uses InteractiveToken/LeastPrivilege.
        let user = Config::load(&plan.user_config)?;
        super::super::installation::wait_listener_closed(user.bind, Duration::from_secs(30))?;
        super::super::user_service::install_at(
            &super::super::bundle::beside(&executable, super::super::user_service::role(&user))?,
            &plan.user_config,
        )
        .context("system service is ready, but user autostart failed; rerun repair")?;
    }
    super::programs::remove_legacy(paths)?;
    // A convenience: another program's `trustd` or a read-only system
    // directory must not fail an installation whose services already run.
    let command_on_path = super::command::install(paths).unwrap_or_else(|error| {
        eprintln!("trustd was not added to PATH: {error:#}");
        false
    });
    // Public receipt contains only paths and successful checks, never secret
    // values or password verifiers. The UI can inspect it without elevation.
    let receipt = paths.program.join("installation.json");
    private_write(
        &receipt,
        &serde_json::to_vec_pretty(&serde_json::json!({
            "version": localshelld::VERSION,
            "binary_sha256": plan.binary_hash,
            "system_config": paths.config,
            "program_directory": paths.program,
            "previous_state_verified": backup.join("config.toml").is_file(),
            "legacy_files_restricted": source.is_some(),
            "command_on_path": command_on_path,
        }))?,
    )?;
    protect(&receipt, false, true)?;
    Ok(())
}

fn verify_preserved_state(backup: &Path, target: &Path) -> Result<()> {
    let previous = backup.join("config.toml");
    if previous.is_file() {
        let mut before = Config::load(&previous)?;
        let after = Config::load(target)?;
        before.shell = after.shell.clone();
        ensure!(
            serde_json::to_value(before)? == serde_json::to_value(after)?,
            "configuration changed beyond the system shell path"
        );
    }
    for (name, target) in [
        (
            "config.authorization.json",
            target.with_extension("authorization.json"),
        ),
        ("seal.key", config::seal_key_path(target)),
    ] {
        let previous = backup.join(name);
        if previous.is_file() {
            ensure!(
                digest_file(&previous)? == digest_file(&target)?,
                "authorization state/key changed during migration"
            );
        }
    }
    Ok(())
}

fn state_files(config: &Path) -> [PathBuf; 3] {
    [
        config.to_owned(),
        config.with_extension("authorization.json"),
        config::seal_key_path(config),
    ]
}

fn same_file(left: &Path, right: &Path) -> bool {
    left == right || matches!((left.canonicalize(), right.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

pub(super) fn configuration_source(
    paths: &MachinePaths,
    registered: Option<&Path>,
) -> Result<Option<PathBuf>> {
    let source = registered
        .filter(|value| !same_file(value, &paths.config))
        .map(|value| {
            value
                .try_exists()
                .map(|exists| exists.then(|| value.to_owned()))
        })
        .transpose()?
        .flatten();
    let installed = paths.config.try_exists()?;
    ensure!(
        source.is_none() || !installed,
        "both an old service configuration and a standard configuration exist; reconcile them before migration"
    );
    if let Some(source) = source {
        regular(&source)?;
        return Ok(Some(source));
    }
    if installed {
        regular(&paths.config)?;
        return Ok(Some(paths.config.clone()));
    }

    // Previous installers retained administrator-owned snapshots here. Only a
    // complete configuration/key pair can recover the missing system state.
    let backups = paths.data.join("backups");
    if !backups.try_exists()? {
        return Ok(None);
    }
    let metadata = fs::symlink_metadata(&backups)?;
    ensure!(
        metadata.is_dir() && !linked(&metadata),
        "invalid configuration backup directory"
    );
    let mut candidates = Vec::new();
    for entry in fs::read_dir(backups)? {
        let entry = entry?;
        let metadata = fs::symlink_metadata(entry.path())?;
        if uuid::Uuid::parse_str(&entry.file_name().to_string_lossy()).is_ok()
            && metadata.is_dir()
            && !linked(&metadata)
        {
            candidates.push((metadata.modified()?, entry.path().join("config.toml")));
        }
    }
    candidates.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    for (_, candidate) in candidates {
        let valid = (|| -> Result<()> {
            use base64::Engine;
            regular(&candidate)?;
            Config::load(&candidate)?;
            let key = read_state(&config::seal_key_path(&candidate))?;
            let key =
                Zeroizing::new(base64::engine::general_purpose::STANDARD.decode(key.trim_ascii())?);
            ensure!(key.len() == 32, "invalid backup seal key");
            let authorization = candidate.with_extension("authorization.json");
            if authorization.try_exists()? {
                serde_json::from_slice::<serde_json::Value>(&read_state(&authorization)?)?;
            }
            Ok(())
        })();
        if valid.is_ok() {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

fn backup_configuration(config: &Path, backup: &Path) -> Result<()> {
    for (source, name) in
        state_files(config)
            .iter()
            .zip(["config.toml", "config.authorization.json", "seal.key"])
    {
        if source.try_exists()? {
            private_write(&backup.join(name), &read_state(source)?)?;
        }
    }
    Ok(())
}
fn migrate_configuration(source: &Path, target: &Path) -> Result<()> {
    let values = state_files(source)
        .iter()
        .map(|path| {
            if path.try_exists()? {
                read_state(path).map(Some)
            } else {
                Ok(None)
            }
        })
        .collect::<Result<Vec<_>>>()?;
    for (path, value) in state_files(target).iter().zip(&values) {
        if path.try_exists()? {
            ensure!(
                value.as_ref().map(|value| value.as_slice()) == Some(read_state(path)?.as_slice()),
                "migration target contains different state: {}",
                path.display()
            );
        }
    }
    // Commit the configuration last. A retry can finish an interrupted restore
    // using the same key instead of treating a partial copy as an installation.
    for (target, value) in state_files(target).iter().zip(&values).rev() {
        if let Some(value) = value
            && !target.try_exists()?
        {
            private_write(target, value)?;
        }
    }
    Ok(())
}
fn read_state(path: &Path) -> Result<Zeroizing<Vec<u8>>> {
    regular(path)?;
    let mut bytes = Zeroizing::new(Vec::new());
    fs::File::open(path)?
        .take(16 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= 16 * 1024 * 1024,
        "configuration file is too large"
    );
    Ok(bytes)
}
fn regular(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("could not inspect file {}", path.display()))?;
    ensure!(
        metadata.is_file() && !linked(&metadata),
        "expected a regular non-linked file: {}",
        path.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            metadata.nlink() == 1,
            "hard-linked state files are not supported"
        );
    }
    Ok(())
}
fn linked(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}
fn prepare_directory(path: &Path, program: bool) -> Result<()> {
    // Only callers' fixed application directories are passed here. Do not
    // recursively change permissions on Program Files, ProgramData or /Library.
    if !path.try_exists()? {
        fs::create_dir(path).with_context(|| format!("could not create {}", path.display()))?;
    }
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir() && !linked(&metadata),
        "installation directory must not be a symlink/junction: {}",
        path.display()
    );
    protect(path, true, program)
}
fn protect(path: &Path, directory: bool, program: bool) -> Result<()> {
    #[cfg(windows)]
    {
        use localshelld_native_process::{FileAccess, restrict_path};
        restrict_path(
            path,
            directory,
            if program {
                FileAccess::Program
            } else {
                FileAccess::System
            },
        )?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        ensure!(
            fs::symlink_metadata(path)?.uid() == 0,
            "machine installation path is not root-owned: {}",
            path.display()
        );
        fs::set_permissions(
            path,
            fs::Permissions::from_mode(if program {
                0o755
            } else if directory {
                0o700
            } else {
                0o600
            }),
        )?;
    }
    Ok(())
}
fn private_write(path: &Path, bytes: &[u8]) -> Result<()> {
    if path.try_exists()? {
        regular(path)?;
    }
    let directory = path.parent().context("missing parent")?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    protect(file.path(), false, false)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

fn maintenance_lock(path: &Path) -> Result<fs::File> {
    match fs::symlink_metadata(path) {
        Ok(_) => regular(path)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    protect(path, false, false)?;
    fs2::FileExt::try_lock_exclusive(&file).context("another installation is running")?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_paths(root: &Path) -> MachinePaths {
        MachinePaths {
            program: root.join("program"),
            data: root.join("data"),
            config: root.join("data/system/config.toml"),
        }
    }

    #[test]
    fn missing_registered_configuration_can_be_initialized_or_restored_from_a_complete_backup() {
        use base64::Engine;
        let directory = tempfile::tempdir().unwrap();
        let paths = fixture_paths(directory.path());
        let registered = paths.config.with_file_name("missing.toml");
        assert!(
            configuration_source(&paths, Some(&registered))
                .unwrap()
                .is_none()
        );
        #[cfg(windows)]
        {
            let registered = PathBuf::from(format!(
                r"\\?\{}",
                paths.config.to_string_lossy().replace('/', "\\")
            ));
            assert!(
                configuration_source(&paths, Some(&registered))
                    .unwrap()
                    .is_none()
            );
        }

        let backup = paths
            .data
            .join("backups")
            .join(uuid::Uuid::new_v4().simple().to_string());
        fs::create_dir_all(&backup).unwrap();
        let saved = backup.join("config.toml");
        let config = Config {
            password_hash: "saved-verifier".into(),
            ..Config::default()
        };
        fs::write(&saved, toml::to_string(&config).unwrap()).unwrap();
        assert!(
            configuration_source(&paths, Some(&registered))
                .unwrap()
                .is_none()
        );
        fs::write(backup.join("seal.key"), "invalid key").unwrap();
        assert!(
            configuration_source(&paths, Some(&registered))
                .unwrap()
                .is_none()
        );
        fs::write(
            backup.join("seal.key"),
            base64::engine::general_purpose::STANDARD.encode([7; 32]),
        )
        .unwrap();
        assert_eq!(
            configuration_source(&paths, Some(&registered)).unwrap(),
            Some(saved)
        );
        assert!(!paths.config.exists());
    }

    #[test]
    fn existing_configuration_takes_priority_and_conflicting_migrations_are_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let paths = fixture_paths(directory.path());
        fs::create_dir_all(paths.config.parent().unwrap()).unwrap();
        fs::write(&paths.config, b"current configuration").unwrap();
        let missing = directory.path().join("missing/config.toml");
        assert_eq!(
            configuration_source(&paths, Some(&missing)).unwrap(),
            Some(paths.config.clone())
        );
        assert_eq!(
            configuration_source(&paths, Some(&paths.config)).unwrap(),
            Some(paths.config.clone())
        );
        let legacy = directory.path().join("legacy.toml");
        fs::write(&legacy, b"legacy configuration").unwrap();
        assert!(configuration_source(&paths, Some(&legacy)).is_err());
        fs::remove_file(&paths.config).unwrap();
        assert_eq!(
            configuration_source(&paths, Some(&legacy)).unwrap(),
            Some(legacy)
        );
    }

    #[test]
    fn backup_restore_preserves_matching_state_and_rejects_conflicts_before_writing() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("saved.toml");
        let target = directory.path().join("current.toml");
        for (saved, current) in state_files(&source).iter().zip(state_files(&target)) {
            fs::write(saved, b"preserved state").unwrap();
            fs::write(current, b"preserved state").unwrap();
        }
        migrate_configuration(&source, &target).unwrap();
        fs::remove_file(&target).unwrap();
        fs::write(
            target.with_extension("authorization.json"),
            b"different authorization",
        )
        .unwrap();
        assert!(migrate_configuration(&source, &target).is_err());
        assert!(!target.exists());
        assert_eq!(
            fs::read(target.with_extension("authorization.json")).unwrap(),
            b"different authorization"
        );
    }

    #[test]
    fn migration_verification_allows_only_shell_normalization() {
        let directory = tempfile::tempdir().unwrap();
        let backup = directory.path().join("backup");
        let target = directory.path().join("target");
        fs::create_dir(&backup).unwrap();
        fs::create_dir(&target).unwrap();
        let config = Config {
            password_hash: "test-verifier".into(),
            ..Config::default()
        };
        fs::write(
            backup.join("config.toml"),
            toml::to_string(&config).unwrap(),
        )
        .unwrap();
        let mut normalized = config.clone();
        normalized.shell = platform::shell().unwrap().to_string_lossy().into_owned();
        let path = target.join("config.toml");
        fs::write(&path, toml::to_string(&normalized).unwrap()).unwrap();
        for folder in [&backup, &target] {
            fs::write(folder.join("seal.key"), b"test-key").unwrap();
            fs::write(folder.join("config.authorization.json"), b"test-state").unwrap();
        }
        assert!(verify_preserved_state(&backup, &path).is_ok());
        fs::write(target.join("seal.key"), b"changed-key").unwrap();
        assert!(verify_preserved_state(&backup, &path).is_err());
        fs::write(target.join("seal.key"), b"test-key").unwrap();
        normalized.password_hash = "changed-verifier".into();
        fs::write(&path, toml::to_string(&normalized).unwrap()).unwrap();
        assert!(verify_preserved_state(&backup, &path).is_err());
    }
    #[test]
    fn only_the_three_owned_state_files_are_migrated() {
        let files = state_files(Path::new("/old/example.toml"));
        assert_eq!(
            files,
            [
                PathBuf::from("/old/example.toml"),
                PathBuf::from("/old/example.authorization.json"),
                PathBuf::from("/old/seal.key")
            ]
        );
    }
    #[test]
    fn changed_or_oversized_plans_are_rejected_before_any_system_write() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("plan.json");
        fs::write(&path, b"{}").unwrap();
        assert!(read_plan(&path, &"0".repeat(64)).is_err());
        assert!(read_plan(&path, "../bad").is_err());
        fs::write(&path, vec![b' '; 32769]).unwrap();
        assert!(read_plan(&path, &"0".repeat(64)).is_err());
    }
}
