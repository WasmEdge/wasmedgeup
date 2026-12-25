use std::{
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
};

use cap_primitives::fs::FollowSymlinks;
use cap_std::fs::{Dir, OpenOptions};
use semver::Version;

use crate::{
    constants::{PLATFORM_MARKER, VERSION_INSTALL_MARKER, VERSION_INSTALL_MARKER_CONTENT},
    fs::{cap_version_has_runtime, open_cap_dir_nofollow, open_dir_nofollow},
    prelude::*,
    target::{linux::LinuxPlatform, TargetArch, TargetOS},
};

pub(crate) fn open_install_root(path: &Path) -> Result<Option<Dir>> {
    match open_dir_nofollow(path) {
        Ok(root) => Ok(Some(root)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::InvalidPath {
            path: path.display().to_string(),
            reason: format!(
                "the install path must be a real directory opened without following symlinks: {error}"
            ),
        }),
    }
}

pub(crate) fn open_versions_root(install_root: &Dir, install_path: &Path) -> Result<Option<Dir>> {
    let versions_path = install_path.join("versions");
    let metadata = match install_root.symlink_metadata("versions") {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(Error::InvalidPath {
            path: versions_path.display().to_string(),
            reason: "the versions path must be a real directory, not a symlink or file".to_string(),
        });
    }

    open_cap_dir_nofollow(install_root, Path::new("versions"))
        .map(Some)
        .map_err(|error| Error::InvalidPath {
            path: versions_path.display().to_string(),
            reason: format!("the versions path must be opened without following symlinks: {error}"),
        })
}

pub(crate) fn managed_versions(versions_root: &Dir) -> Result<Vec<Version>> {
    let mut versions = Vec::new();

    for entry in versions_root.entries()? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(version) = Version::parse(&name) else {
            continue;
        };

        if entry.file_type()?.is_dir()
            && open_managed_version_dir(versions_root, Path::new(&name))?.is_some()
        {
            versions.push(version);
        } else {
            tracing::debug!(version = %name, "Preserving unowned semantic-version entry");
        }
    }

    Ok(versions)
}

pub(crate) fn usable_managed_versions(versions_root: &Dir) -> Result<Vec<Version>> {
    let mut versions = Vec::new();
    for version in managed_versions(versions_root)? {
        if managed_version_is_usable(versions_root, &version)? {
            versions.push(version);
        }
    }
    Ok(versions)
}

pub(crate) fn latest_usable_managed_version(versions_root: &Dir) -> Result<Option<Version>> {
    Ok(usable_managed_versions(versions_root)?.into_iter().max())
}

pub(crate) fn select_usable_managed_runtime(
    versions_root: &Dir,
    requested: Option<&str>,
    empty_version_label: &str,
) -> Result<(Version, Dir)> {
    let version = if let Some(requested) = requested {
        Version::parse(requested).map_err(|source| Error::SemVer { source })?
    } else {
        latest_usable_managed_version(versions_root)?.ok_or_else(|| Error::VersionNotFound {
            version: empty_version_label.to_string(),
        })?
    };

    let version_root =
        open_usable_managed_version_dir(versions_root, &version)?.ok_or_else(|| {
            Error::VersionNotFound {
                version: version.to_string(),
            }
        })?;
    Ok((version, version_root))
}

pub(crate) fn managed_version_is_usable(versions_root: &Dir, version: &Version) -> Result<bool> {
    Ok(open_usable_managed_version_dir(versions_root, version)?.is_some())
}

pub(crate) fn open_usable_managed_version_dir(
    versions_root: &Dir,
    version: &Version,
) -> Result<Option<Dir>> {
    let name = version.to_string();
    let Some(version_root) = open_managed_version_dir(versions_root, Path::new(&name))? else {
        return Ok(None);
    };
    if cap_version_has_runtime(&version_root)? {
        Ok(Some(version_root))
    } else {
        Ok(None)
    }
}

pub(crate) fn open_managed_version_dir(versions_root: &Dir, name: &Path) -> Result<Option<Dir>> {
    let metadata = match versions_root.symlink_metadata(name) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Ok(None);
    }

    let version_root = open_cap_dir_nofollow(versions_root, name)?;
    if cap_file_matches(
        &version_root,
        VERSION_INSTALL_MARKER,
        VERSION_INSTALL_MARKER_CONTENT,
    )? || cap_version_has_runtime(&version_root)?
    {
        return Ok(Some(version_root));
    }

    Ok(None)
}

pub(crate) fn cap_file_matches(dir: &Dir, name: &str, expected: &str) -> std::io::Result<bool> {
    let metadata = match dir.symlink_metadata(name) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.len() != expected.len() as u64
    {
        return Ok(false);
    }

    let file = match dir.open_with(name, &read_file_options()) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() != expected.len() as u64 {
        return Ok(false);
    }

    let mut content = Vec::with_capacity(expected.len() + 1);
    file.take(expected.len() as u64 + 1)
        .read_to_end(&mut content)?;
    Ok(content == expected.as_bytes())
}

/// Open the managed version, including a partial installation with a marker.
/// An absent directory is distinct from an installed runtime of unknown origin.
pub(crate) fn installed_version_root(
    install_path: &Path,
    version: &Version,
) -> Result<Option<Dir>> {
    let Some(install_root) = open_install_root(install_path)? else {
        return Ok(None);
    };
    let Some(versions_root) = open_versions_root(&install_root, install_path)? else {
        return Ok(None);
    };
    open_managed_version_dir(&versions_root, Path::new(&version.to_string()))
}

/// The target of an installed runtime can differ from the current host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordedPlatform {
    Linux(LinuxPlatform),
    Darwin(TargetArch),
    Windows,
}

impl RecordedPlatform {
    fn parse(key: &str) -> Option<Self> {
        match key {
            "darwin_arm64" => Some(Self::Darwin(TargetArch::Aarch64)),
            "darwin_x86_64" => Some(Self::Darwin(TargetArch::X86_64)),
            "windows_x86_64" => Some(Self::Windows),
            _ => LinuxPlatform::parse(key).map(Self::Linux),
        }
    }

    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Linux(platform) => platform.key(),
            Self::Darwin(TargetArch::Aarch64) => "darwin_arm64",
            Self::Darwin(TargetArch::X86_64) => "darwin_x86_64",
            Self::Windows => "windows_x86_64",
        }
    }

    pub(crate) fn target(self) -> (TargetOS, TargetArch) {
        match self {
            Self::Linux(platform) => (platform.os(), platform.arch()),
            Self::Darwin(arch) => (TargetOS::Darwin, arch),
            Self::Windows => (TargetOS::Windows, TargetArch::X86_64),
        }
    }
}

fn read_file_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true)._cap_fs_ext_follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_primitives::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    options
}

pub(crate) fn recorded_platform(root: &Dir) -> std::io::Result<Option<RecordedPlatform>> {
    match root.symlink_metadata(PLATFORM_MARKER) {
        Ok(meta) if !meta.is_file() || meta.len() > 64 => return Ok(None),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
        _ => {}
    }
    let file = match root.open_with(PLATFORM_MARKER, &read_file_options()) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !file.metadata()?.is_file() {
        return Ok(None);
    }
    let mut buf = Vec::new();
    file.take(64).read_to_end(&mut buf)?;
    Ok(std::str::from_utf8(&buf)
        .ok()
        .and_then(|s| s.strip_suffix('\n'))
        .and_then(RecordedPlatform::parse))
}

/// Older macOS installs did not record --arch. Inspect the pinned runtime
/// without executing it or writing anything during plugin discovery.
pub(crate) fn legacy_darwin_platform(root: &Dir, version: &Version) -> Result<RecordedPlatform> {
    // A malformed or redirected record is not an unmarked installation.
    match root.symlink_metadata(PLATFORM_MARKER) {
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
        Ok(_) => {
            return Err(Error::UnknownPlatform {
                version: version.to_string(),
            })
        }
    }
    darwin_executable_arch(root)
        .map(RecordedPlatform::Darwin)
        .map_err(|source| Error::Io {
            action: "determine the macOS runtime architecture".into(),
            path: format!("versions/{version}/bin/wasmedge"),
            source,
        })
}

fn darwin_executable_arch(root: &Dir) -> std::io::Result<TargetArch> {
    // The Darwin release archives contain thin, little-endian mach_header_64
    // executables. A universal binary would not identify a single target.
    const MH_MAGIC_64: u32 = 0xfeed_facf;
    const MH_EXECUTE: u32 = 2;
    const CPU_TYPE_X86_64: u32 = 0x0100_0007;
    const CPU_TYPE_ARM64: u32 = 0x0100_000c;

    let bin = open_cap_dir_nofollow(root, Path::new("bin"))?;
    let mut file = bin.open_with("wasmedge", &read_file_options())?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "expected a regular file",
        ));
    }
    let mut header = [0; 32];
    file.read_exact(&mut header)?;
    if header[..4] == MH_MAGIC_64.to_le_bytes() && header[12..16] == MH_EXECUTE.to_le_bytes() {
        if header[4..8] == CPU_TYPE_X86_64.to_le_bytes() {
            return Ok(TargetArch::X86_64);
        }
        if header[4..8] == CPU_TYPE_ARM64.to_le_bytes() {
            return Ok(TargetArch::Aarch64);
        }
    }
    Err(std::io::Error::new(
        ErrorKind::InvalidData,
        "expected a single-architecture arm64 or x86_64 Mach-O executable",
    ))
}

pub(crate) fn require_platform(root: &Dir, version: &Version) -> Result<LinuxPlatform> {
    match recorded_platform(root)? {
        Some(RecordedPlatform::Linux(platform)) => Ok(platform),
        Some(other) => Err(Error::UnsupportedPlatform {
            os: other.key().into(),
            arch: format!("{:?}", other.target().1),
        }),
        None => Err(Error::UnknownPlatform {
            version: version.to_string(),
        }),
    }
}

/// Write a fresh install's platform before publishing its staging directory.
pub(crate) fn record_platform(root: &Dir, platform: RecordedPlatform) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options
        .write(true)
        .create_new(true)
        ._cap_fs_ext_follow(FollowSymlinks::No);
    let mut file = root.open_with(PLATFORM_MARKER, &options)?;
    writeln!(file, "{}", platform.key())?;
    file.sync_data()
}

pub(crate) fn verify_version_directory(
    versions_root: &Dir,
    version_name: &Path,
    version_dir: &Path,
    pinned_version_root: &Dir,
) -> Result<()> {
    #[cfg(windows)]
    let activation_handle = same_file::Handle::from_file(
        crate::fs::open_cap_dir_identity_nofollow(versions_root, version_name).map_err(
            |error| Error::InvalidPath {
                path: version_dir.display().to_string(),
                reason: format!("the version path changed before activation: {error}"),
            },
        )?,
    )?;
    #[cfg(not(windows))]
    let activation_handle = {
        let activation_root = crate::fs::open_cap_dir_nofollow(versions_root, version_name)
            .map_err(|error| Error::InvalidPath {
                path: version_dir.display().to_string(),
                reason: format!("the version path changed before activation: {error}"),
            })?;
        same_file::Handle::from_file(activation_root.into_std_file())?
    };

    let pinned_handle =
        same_file::Handle::from_file(pinned_version_root.try_clone()?.into_std_file())?;
    if pinned_handle != activation_handle {
        return Err(Error::InvalidPath {
            path: version_dir.display().to_string(),
            reason: "the version directory was replaced before activation".to_string(),
        });
    }

    Ok(())
}

/// Publication and removal change root links as well as the version tree.
/// Let the worker own the directory, lock, and entire mutation. Dropping the
/// awaiting future cannot release a lock halfway through a blocking operation.
pub(crate) async fn mutate_installation(
    root: Dir,
    path: PathBuf,
    mutation: impl FnOnce(Dir, PathBuf) -> Result<()> + Send + 'static,
) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        #[cfg(target_os = "linux")]
        let _root_lock = lock_install_root(&root, &path)?;
        mutation(root, path)
    })
    .await
    .map_err(crate::error::join_err_to_io_error)?
}

/// The install root survives version deletion and is removed last, after link
/// and shell cleanup. An opener may have pinned the old root before a removal.
#[cfg(target_os = "linux")]
pub(crate) fn lock_install_root(root: &Dir, path: &Path) -> Result<std::fs::File> {
    let lock = lock_directory(root)?;
    let current = open_dir_nofollow(path)?;
    if same_file::Handle::from_file(current.into_std_file())?
        != same_file::Handle::from_file(lock.try_clone()?)?
    {
        return Err(Error::InvalidPath {
            path: path.display().to_string(),
            reason: "the installation directory changed before it could be locked".into(),
        });
    }
    Ok(lock)
}

/// Lock the pinned Linux directory itself, including across staging renames.
/// A separate open description makes concurrent calls in this process contend
/// too, without creating a lock file in an existing installation.
#[cfg(target_os = "linux")]
pub(crate) fn lock_directory(root: &Dir) -> Result<std::fs::File> {
    let file = root.open(".")?.into_std();
    file.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => std::io::Error::other(
            "Another operation is modifying this WasmEdge installation. Retry when it finishes.",
        ),
        std::fs::TryLockError::Error(error) => error,
    })?;
    Ok(file)
}

#[cfg(test)]
pub(super) fn test_macho_header(arch: TargetArch) -> [u8; 32] {
    let cpu = match arch {
        TargetArch::X86_64 => 7,
        TargetArch::Aarch64 => 12,
    };
    let mut header = [0; 32];
    header[..8].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe, cpu, 0, 0, 1]);
    header[12] = 2; // MH_EXECUTE
    header
}

#[cfg(test)]
mod tests {
    use super::*;
    use cap_std::ambient_authority;

    fn create_runtime(versions: &Path, version: &str) {
        let bin = versions.join(version).join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("wasmedge"), "runtime").unwrap();
    }

    #[test]
    fn discovery_filters_unowned_and_unusable_version_directories() {
        let root = tempfile::tempdir().unwrap();
        let versions = root.path().join("versions");
        std::fs::create_dir(&versions).unwrap();
        create_runtime(&versions, "0.14.1");

        let partial = versions.join("0.15.0");
        std::fs::create_dir(&partial).unwrap();
        std::fs::write(
            partial.join(VERSION_INSTALL_MARKER),
            VERSION_INSTALL_MARKER_CONTENT,
        )
        .unwrap();

        std::fs::create_dir(versions.join("0.16.0")).unwrap();
        std::fs::create_dir(versions.join("backups")).unwrap();

        let versions_root = Dir::open_ambient_dir(&versions, ambient_authority()).unwrap();
        let mut managed = managed_versions(&versions_root).unwrap();
        managed.sort();
        assert_eq!(
            managed,
            [
                Version::parse("0.14.1").unwrap(),
                Version::parse("0.15.0").unwrap()
            ]
        );
        assert_eq!(
            usable_managed_versions(&versions_root).unwrap(),
            [Version::parse("0.14.1").unwrap()]
        );
        assert_eq!(
            latest_usable_managed_version(&versions_root).unwrap(),
            Some(Version::parse("0.14.1").unwrap())
        );
    }

    #[test]
    fn platform_record_is_exact_and_immutable() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap();
        let version = Version::new(0, 17, 2);
        assert!(matches!(
            require_platform(&dir, &version),
            Err(Error::UnknownPlatform { .. })
        ));
        let platform = LinuxPlatform::parse("ubuntu20.04_aarch64").unwrap();
        record_platform(&dir, RecordedPlatform::Linux(platform)).unwrap();
        assert_eq!(require_platform(&dir, &version).unwrap(), platform);
        assert!(record_platform(
            &dir,
            RecordedPlatform::Linux(LinuxPlatform::parse("manylinux_2_28_x86_64").unwrap())
        )
        .is_err());
        assert_eq!(require_platform(&dir, &version).unwrap(), platform);
        for invalid in [
            "ubuntu\n",
            "manylinux\n",
            "ubuntu20.04_aarch64\nextra",
            "../outside\n",
        ] {
            dir.write(PLATFORM_MARKER, invalid).unwrap();
            assert!(matches!(
                require_platform(&dir, &version),
                Err(Error::UnknownPlatform { .. })
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn platform_record_cannot_be_supplied_by_a_symlink() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap();
        dir.write("external", "ubuntu20.04_x86_64\n").unwrap();
        std::os::unix::fs::symlink("external", root.path().join(PLATFORM_MARKER)).unwrap();
        assert_eq!(recorded_platform(&dir).unwrap(), None);
    }

    #[test]
    fn legacy_darwin_rejects_ambiguous_or_invalid_binaries() {
        let root = cap_tempfile::tempdir(ambient_authority()).unwrap();
        root.create_dir("bin").unwrap();
        let version = Version::new(0, 18, 1);
        let executable = test_macho_header(TargetArch::X86_64);
        let mut unsupported = executable;
        unsupported[4] = 18; // PowerPC
        let mut dylib = executable;
        dylib[12] = 6;
        let mut universal = executable;
        universal[..4].copy_from_slice(&[0xca, 0xfe, 0xba, 0xbe]);
        for invalid in [
            &executable[..16],
            &unsupported,
            &dylib,
            &universal,
            b"unknown",
        ] {
            root.write("bin/wasmedge", invalid).unwrap();
            let error = legacy_darwin_platform(&root, &version)
                .unwrap_err()
                .to_string();
            assert!(error.contains("macOS runtime architecture"), "{error}");
            assert!(error.contains("versions/0.18.1/bin/wasmedge"), "{error}");
        }

        root.write("bin/wasmedge", executable).unwrap();
        root.write(PLATFORM_MARKER, "invalid\n").unwrap();
        assert!(matches!(
            legacy_darwin_platform(&root, &version),
            Err(Error::UnknownPlatform { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn legacy_darwin_does_not_follow_bin_or_executable_symlinks() {
        let root = cap_tempfile::tempdir(ambient_authority()).unwrap();
        root.create_dir("real").unwrap();
        root.write("real/wasmedge", test_macho_header(TargetArch::X86_64))
            .unwrap();
        root.symlink("real", "bin").unwrap();
        assert!(darwin_executable_arch(&root).is_err());
        root.remove_file("bin").unwrap();
        root.create_dir("bin").unwrap();
        root.symlink("../real/wasmedge", "bin/wasmedge").unwrap();
        assert!(darwin_executable_arch(&root).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mutations_lock_one_version_until_drop() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap();
        dir.create_dir("other").unwrap();
        let lock = lock_directory(&dir).unwrap();
        assert!(lock_directory(&dir).is_err());
        assert!(lock_directory(&dir.open_dir("other").unwrap()).is_ok());
        let worker_lock = lock.try_clone().unwrap();
        drop(lock);
        assert!(lock_directory(&dir).is_err());
        drop(worker_lock);
        assert!(lock_directory(&dir).is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn root_lock_rejects_a_directory_replaced_before_locking() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("install");
        std::fs::create_dir(&path).unwrap();
        let original = open_dir_nofollow(&path).unwrap();
        std::fs::rename(&path, temp.path().join("previous")).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(matches!(
            lock_install_root(&original, &path),
            Err(Error::InvalidPath { .. })
        ));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_removal_holds_root_lock_through_cleanup() {
        use std::{sync::mpsc, time::Duration};
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().to_owned();
        let root = open_dir_nofollow(&path).unwrap();
        root.create_dir_all("versions/0.17.2").unwrap();
        root.write("env", "pending cleanup").unwrap();
        let (deleted, wait_for_delete) = mpsc::channel();
        let (resume, wait_for_resume) = mpsc::channel();
        let (done, wait_for_cleanup) = mpsc::channel();
        let timeout = Duration::from_secs(10);
        let task = tokio::spawn(mutate_installation(
            root.try_clone().unwrap(),
            path.clone(),
            move |root, _| {
                root.remove_dir("versions/0.17.2")?;
                deleted.send(()).unwrap();
                wait_for_resume.recv_timeout(timeout).unwrap();
                root.remove_file("env")?;
                done.send(()).unwrap();
                Ok(())
            },
        ));
        wait_for_delete.recv_timeout(timeout).unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(!root.exists("versions/0.17.2"));
        assert!(lock_install_root(&root, &path).is_err());
        assert!(root.exists("env"));
        resume.send(()).unwrap();
        wait_for_cleanup.recv_timeout(timeout).unwrap();
        assert!(!root.exists("env"));
    }

    #[test]
    fn explicit_selection_rejects_unowned_and_marker_only_versions() {
        let root = tempfile::tempdir().unwrap();
        let versions = root.path().join("versions");
        std::fs::create_dir(&versions).unwrap();
        create_runtime(&versions, "0.14.1");
        std::fs::create_dir(versions.join("0.15.0")).unwrap();
        let partial = versions.join("0.16.0");
        std::fs::create_dir(&partial).unwrap();
        std::fs::write(
            partial.join(VERSION_INSTALL_MARKER),
            VERSION_INSTALL_MARKER_CONTENT,
        )
        .unwrap();

        let versions_root = Dir::open_ambient_dir(&versions, ambient_authority()).unwrap();
        assert!(select_usable_managed_runtime(&versions_root, Some("0.14.1"), "latest").is_ok());
        for version in ["0.15.0", "0.16.0"] {
            assert!(matches!(
                select_usable_managed_runtime(&versions_root, Some(version), "latest"),
                Err(Error::VersionNotFound { .. })
            ));
        }
    }
}
