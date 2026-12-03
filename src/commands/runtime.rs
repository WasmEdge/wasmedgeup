use std::{
    io::{ErrorKind, Read, Write},
    path::Path,
};

use cap_primitives::fs::FollowSymlinks;
use cap_std::fs::{Dir, OpenOptions};
use semver::Version;

use crate::{
    constants::{LINUX_BUILD_MARKER, VERSION_INSTALL_MARKER, VERSION_INSTALL_MARKER_CONTENT},
    fs::{cap_version_has_runtime, open_cap_dir_nofollow, open_dir_nofollow},
    prelude::*,
    target::LinuxBuild,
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

    let mut options = OpenOptions::new();
    options.read(true)._cap_fs_ext_follow(FollowSymlinks::No);
    let file = match dir.open_with(name, &options) {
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

fn linux_build_record(build: LinuxBuild) -> &'static str {
    match build {
        LinuxBuild::Manylinux => "manylinux\n",
        LinuxBuild::Ubuntu => "ubuntu\n",
    }
}

/// The Linux build recorded by `install`, if any.
fn recorded_linux_build(version_root: &Dir) -> std::io::Result<Option<LinuxBuild>> {
    for build in [LinuxBuild::Manylinux, LinuxBuild::Ubuntu] {
        if cap_file_matches(version_root, LINUX_BUILD_MARKER, linux_build_record(build))? {
            return Ok(Some(build));
        }
    }
    Ok(None)
}

/// The Linux build the runtime in `version_root` was installed from. Runtimes
/// installed before the build was recorded came from the manylinux build.
pub(crate) fn runtime_linux_build(version_root: &Dir) -> std::io::Result<LinuxBuild> {
    Ok(recorded_linux_build(version_root)?.unwrap_or(LinuxBuild::Manylinux))
}

/// The directory of `version` as installed by wasmedgeup under `install_path`,
/// or `None` when it is not installed there.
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
    open_usable_managed_version_dir(&versions_root, version)
}

/// The Linux build of `version` as installed by wasmedgeup under `install_path`,
/// or `None` when it is not installed there.
pub(crate) fn installed_linux_build(
    install_path: &Path,
    version: &Version,
) -> Result<Option<LinuxBuild>> {
    let Some(version_root) = installed_version_root(install_path, version)? else {
        return Ok(None);
    };
    Ok(Some(runtime_linux_build(&version_root)?))
}

/// Record the Linux build a runtime was installed from, replacing any earlier record.
pub(crate) fn record_linux_build(version_root: &Dir, build: LinuxBuild) -> std::io::Result<()> {
    let mut file = cap_tempfile::TempFile::new(version_root)?;
    file.write_all(linux_build_record(build).as_bytes())?;
    file.as_file_mut().sync_data()?;
    file.replace(LINUX_BUILD_MARKER)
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
    fn linux_build_record_is_read_back_and_replaced() {
        let root = tempfile::tempdir().unwrap();
        let version_root = Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap();
        assert_eq!(recorded_linux_build(&version_root).unwrap(), None);

        record_linux_build(&version_root, LinuxBuild::Ubuntu).unwrap();
        assert_eq!(
            recorded_linux_build(&version_root).unwrap(),
            Some(LinuxBuild::Ubuntu)
        );

        record_linux_build(&version_root, LinuxBuild::Manylinux).unwrap();
        assert_eq!(
            recorded_linux_build(&version_root).unwrap(),
            Some(LinuxBuild::Manylinux)
        );
    }

    #[test]
    fn unrecognized_linux_build_record_is_ignored() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(LINUX_BUILD_MARKER), "debian\n").unwrap();
        let version_root = Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap();
        assert_eq!(recorded_linux_build(&version_root).unwrap(), None);
    }

    #[test]
    fn installed_linux_build_reads_the_runtime_under_the_install_root() {
        let root = tempfile::tempdir().unwrap();
        let version = Version::new(0, 17, 2);
        assert_eq!(installed_linux_build(root.path(), &version).unwrap(), None);

        let versions = root.path().join("versions");
        create_runtime(&versions, "0.17.2");
        assert_eq!(
            installed_linux_build(root.path(), &version).unwrap(),
            Some(LinuxBuild::Manylinux)
        );
        assert_eq!(
            installed_linux_build(root.path(), &Version::new(0, 18, 1)).unwrap(),
            None
        );

        let version_root =
            Dir::open_ambient_dir(versions.join("0.17.2"), ambient_authority()).unwrap();
        record_linux_build(&version_root, LinuxBuild::Ubuntu).unwrap();
        assert_eq!(
            installed_linux_build(root.path(), &version).unwrap(),
            Some(LinuxBuild::Ubuntu)
        );
    }

    #[cfg(unix)]
    #[test]
    fn installed_linux_build_reports_an_unusable_install_root() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), root.path().join("versions")).unwrap();

        assert!(matches!(
            installed_linux_build(root.path(), &Version::new(0, 17, 2)),
            Err(Error::InvalidPath { .. })
        ));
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
