use std::{
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

use cap_primitives::fs::FollowSymlinks;
use cap_std::fs::{Dir, OpenOptions};
use clap::Parser;

use crate::{
    api::{Asset, WasmEdgeApiClient},
    cli::{CommandContext, CommandExecutor},
    commands::{
        resolve_normalized_install_path,
        runtime::{
            cap_file_matches, installed_version_root, legacy_darwin_platform, mutate_installation,
            record_platform, recorded_platform, verify_version_directory, RecordedPlatform,
        },
    },
    constants::{
        PLATFORM_MARKER, VERSION_INSTALL_MARKER, VERSION_INSTALL_MARKER_CONTENT,
        VERSION_STAGING_MARKER, VERSION_STAGING_MARKER_CONTENT,
    },
    prelude::*,
    shell_utils,
    target::{TargetArch, TargetOS},
};

fn default_tmpdir() -> PathBuf {
    std::env::temp_dir()
}

#[derive(Debug, Parser)]
pub struct InstallArgs {
    /// WasmEdge version to install, e.g. `latest`, `0.14.1`, `0.14.1-rc.1`, etc.
    pub version: String,

    /// Set the install location for the WasmEdge runtime
    ///
    /// Defaults to `$HOME/.wasmedge` on Unix-like systems and `%HOME%\.wasmedge` on Windows.
    #[arg(short, long)]
    pub path: Option<PathBuf>,

    /// Set the temporary directory for staging downloaded assets
    ///
    /// Defaults to the system temporary directory, this differs between operating systems.
    #[arg(short, long)]
    pub tmpdir: Option<PathBuf>,

    /// Set the target OS for the WasmEdge runtime
    ///
    /// Defaults to the host OS. Ubuntu ARM64 prefers manylinux. An explicit
    /// Linux or Ubuntu target requires that build. Reinstalls keep their platform.
    #[arg(short, long)]
    pub os: Option<TargetOS>,

    /// Set the target architecture for the WasmEdge runtime
    ///
    /// Reinstalls on Linux and macOS keep the installed architecture.
    /// Fresh installs default to the host architecture.
    #[arg(short, long)]
    pub arch: Option<TargetArch>,

    /// Skip checksum retrieval and verification for the downloaded asset
    ///
    /// This option disables integrity verification.
    #[arg(long)]
    pub no_verify: bool,
}

fn validate_runtime_target(
    version: &semver::Version,
    os: &TargetOS,
    arch: &TargetArch,
) -> Result<()> {
    // WasmEdge/WasmEdge#5811: only these prereleases shipped Intel Mac packages
    // at or beyond the 0.18.2 release line.
    if matches!((os, arch), (TargetOS::Darwin, TargetArch::X86_64))
        && (version.major, version.minor, version.patch) >= (0, 18, 2)
        && !matches!(
            version.to_string().as_str(),
            "0.18.2-rc.1" | "0.18.2-rc.2" | "0.19.0-alpha.1"
        )
    {
        return Err(Error::UnsupportedIntelMacRelease {
            version: version.to_string(),
        });
    }
    Ok(())
}

impl CommandExecutor for InstallArgs {
    /// Executes the installation process by resolving the version, downloading the asset,
    /// unpacking it, and copying the extracted files to the target directory.
    ///
    /// # Steps:
    /// 1. Resolves the version (either a specific version or the latest).
    /// 2. Downloads the asset for the appropriate OS and architecture.
    /// 3. Unpacks the asset to a temporary directory.
    /// 4. Copies the extracted files to the target directory.
    /// 5. Add the installed bin directory to PATH
    ///
    /// # Arguments
    ///
    /// * `ctx` - The command context containing the client and progress bar settings.
    ///
    /// # Errors
    ///
    /// Returns an error if any step fails, such as download failure, extraction issues,
    /// or copying issues.
    #[tracing::instrument(name = "install", skip_all, fields(version = self.version))]
    async fn execute(mut self, ctx: CommandContext) -> Result<()> {
        let version = ctx
            .client
            .resolve_version(&self.version)
            .await
            .inspect_err(
                |e| tracing::error!(error = %e.to_string(), "Failed to resolve version"),
            )?;
        tracing::debug!(%version, "Resolved version for installation");

        let target_dir = resolve_normalized_install_path(self.path.take())?;
        shell_utils::validate_shell_configuration_path(&target_dir)?;
        let existing = installed_version_root(&target_dir, &version)?;
        let installed = match &existing {
            Some(root) => reinstall_platform(root, &version, self.os, self.arch)?,
            None => None,
        };
        let (os, arch) = match installed {
            Some(platform) => {
                let (os, arch) = platform.target();
                (Some(os), arch)
            }
            None => (self.os, self.arch.unwrap_or_default()),
        };
        let target_os = os.unwrap_or_default();
        validate_runtime_target(&version, &target_os, &arch)?;
        let asset = match installed {
            Some(RecordedPlatform::Linux(build)) => Asset::linux(&version, build),
            _ => ctx.client.runtime_asset(&version, os, arch).await?,
        };
        let platform = match (asset.linux_platform, target_os) {
            (Some(build), _) => Some(RecordedPlatform::Linux(build)),
            (_, TargetOS::Darwin) => Some(RecordedPlatform::Darwin(arch)),
            (_, TargetOS::Windows) if cfg!(target_os = "linux") => Some(RecordedPlatform::Windows),
            _ => installed,
        };
        let checksum = if self.no_verify {
            tracing::warn!("Skipping checksum retrieval and verification due to --no-verify flag");
            None
        } else {
            Some(ctx.client.get_release_checksum(&version, &asset).await?)
        };

        // Stage this installation in an isolated temporary workspace with a
        // randomized name (see `create_temp_workspace`) for isolation between
        // concurrent installs and consistent handling of archive structures.
        // The source path for copying is either:
        //   - <workspace>/ (for archives with root-level files)
        //   - <workspace>/WasmEdge-<version>-<os>/ (for nested archives)
        let tmpbase = self.tmpdir.take().unwrap_or_else(default_tmpdir);
        let workspace = crate::fs::create_temp_workspace(&tmpbase, &asset.install_name)
            .inspect_err(
                |e| tracing::error!(error = %e.to_string(), "Failed to create temporary workspace"),
            )?;
        let tmpdir = workspace.path().to_path_buf();
        tracing::debug!(tmpdir = %tmpdir.display(), "Created temporary workspace directory");

        let mut file = ctx
            .client
            .download_asset(&asset, &tmpdir, ctx.no_progress)
            .await
            .inspect_err(|e| tracing::error!(error = %e.to_string(), "Failed to download asset"))?
            .into_file();

        if let Some(expected_checksum) = checksum {
            WasmEdgeApiClient::verify_file_checksum(&mut file, &expected_checksum)
                .await
                .inspect_err(
                    |e| tracing::error!(error = %e.to_string(), "Checksum verification failed"),
                )?;
            tracing::debug!("Checksum verified successfully");
        }

        tracing::debug!(dest = %tmpdir.display(), "Starting extraction of asset");
        crate::fs::extract_archive(file, &tmpdir)
            .await
            .inspect_err(|e| tracing::error!(error = %e.to_string(), "Failed to extract asset"))?;
        tracing::debug!(dest = %tmpdir.display(), "Extraction completed successfully");

        let install_root = match crate::fs::open_or_create_dir_nofollow(&target_dir) {
            Ok(install_root) => install_root,
            Err(error) if error.kind() == ErrorKind::PermissionDenied => {
                tracing::debug!(%error, path = %target_dir.display(), "Cannot create or open target directory");
                return Err(crate::commands::insufficient_permissions(
                    &target_dir,
                    "create or open target directory",
                    &version.to_string(),
                ));
            }
            Err(error) => {
                return Err(Error::InvalidPath {
                    path: target_dir.display().to_string(),
                    reason: format!(
                        "the install root must be a real directory opened without following \
                         symlinks: {error}"
                    ),
                });
            }
        };
        mutate_installation(install_root, target_dir, move |root, path| {
            self.publish_runtime(root, path, workspace, version, platform)
        })
        .await
    }
}

impl InstallArgs {
    fn publish_runtime(
        self,
        install_root: Dir,
        target_dir: PathBuf,
        workspace: tempfile::TempDir,
        version: semver::Version,
        platform: Option<RecordedPlatform>,
    ) -> Result<()> {
        let tmpdir = workspace.path().to_path_buf();
        if !crate::fs::can_write_to_cap_directory(&install_root) {
            tracing::debug!(path = %target_dir.display(), "Cannot write to target directory");
            return Err(crate::commands::insufficient_permissions(
                &target_dir,
                "write to target directory",
                &version.to_string(),
            ));
        }
        tracing::debug!(target_dir = %target_dir.display(), "Verified target directory");

        let mut read_dir = std::fs::read_dir(&tmpdir)?;
        let mut source_dir = tmpdir.clone();

        if let Some(entry) = read_dir.next().transpose()? {
            let file_name = entry.file_name().into_string().unwrap_or_default();
            if file_name.starts_with("WasmEdge-") && entry.file_type()?.is_dir() {
                source_dir = entry.path();
            } else if !matches!(file_name.as_str(), "bin" | "lib64" | "include" | "lib") {
                tracing::debug!(found_file = %file_name, "Unexpected file found in archive");
                return Err(Error::InvalidArchiveStructure {
                    found_file: file_name,
                });
            }
        } else {
            tracing::debug!(dir = %tmpdir.display(), "Archive directory is empty");
            return Err(Error::InvalidArchiveStructure {
                found_file: "<empty directory>".to_string(),
            });
        }

        let versions_dir = target_dir.join("versions");
        let versions_root =
            crate::fs::open_or_create_cap_dir_nofollow(&install_root, Path::new("versions"))
                .map_err(|error| Error::InvalidPath {
                    path: versions_dir.display().to_string(),
                    reason: format!(
                        "the versions path must be a real directory opened without following \
                         symlinks: {error}"
                    ),
                })?;
        let version_name = version.to_string();
        let version_dir = versions_dir.join(&version_name);
        let (version_root, staged_version) =
            claim_version_directory(&versions_root, Path::new(&version_name), &version_dir)?;
        // A different process may have installed this version during download.
        // Check the pinned directory again while holding the same lock as plugins.
        #[cfg(target_os = "linux")]
        let _staging_lock = staged_version
            .as_ref()
            .map(|stage| super::runtime::lock_directory(stage))
            .transpose()?;
        #[cfg(target_os = "linux")]
        let _lock = super::runtime::lock_directory(&version_root)?;
        if staged_version.is_none() {
            let current = reinstall_platform(&version_root, &version, self.os, self.arch)?;
            if current != platform {
                return Err(Error::InvalidPath {
                    path: version_dir.display().to_string(),
                    reason: "the installed platform changed during download".into(),
                });
            }
            write_version_marker(&version_root, &version_dir)?;
            // An older Mac installation may only have a Mach-O header to
            // identify its architecture. Persist it before replacing the binary.
            if let Some(platform @ RecordedPlatform::Darwin(_)) = current {
                ensure_marker(
                    &version_root,
                    &version_dir,
                    PLATFORM_MARKER,
                    &format!("{}\n", platform.key()),
                )?;
            }
        }

        crate::fs::copy_tree_to_cap_dir(&source_dir, &version_root, &version_dir)?;
        if let (Some(_), Some(platform)) = (&staged_version, platform) {
            record_platform(&version_root, platform)?;
        }
        // Keep the exact directory copied above pinned through publication and
        // activation. On Windows the staging handle itself performs the
        // handle-relative rename; Unix keeps the open directory across rename.
        let pinned_version_root = if let Some(staging) = staged_version {
            publish_version_directory(
                version_root,
                staging,
                &versions_root,
                Path::new(&version_name),
                &version_dir,
            )?
        } else {
            version_root
        };
        tracing::debug!(version_dir = %version_dir.display(), "Copying files to version directory completed");

        // The runtime is already copied into `version_dir`, so failing to remove
        // the staging workspace must not abort the install or skip the symlink/
        // PATH setup below. Log and continue, leaving the dir for the temp reaper.
        if let Err(e) = workspace.close() {
            tracing::warn!(error = %e.to_string(), tmpdir = %tmpdir.display(), "Failed to clean up temporary workspace; continuing");
        }

        tracing::debug!("Creating version symlinks");
        verify_version_directory(
            &versions_root,
            Path::new(&version_name),
            &version_dir,
            &pinned_version_root,
        )?;
        crate::fs::create_version_symlinks_in(
            &install_root,
            &pinned_version_root,
            &target_dir,
            &version_name,
        )?;
        shell_utils::setup_path_in(&install_root, &pinned_version_root, &target_dir)?;
        drop(pinned_version_root);

        println!(
            "Installed WasmEdge {version}\nInstall root: {}",
            target_dir.display()
        );
        Ok(())
    }
}

/// A recorded platform is immutable, even if no plugins are present.
/// Omitted flags preserve both the archive family and the target architecture.
fn reinstall_platform(
    root: &Dir,
    version: &semver::Version,
    os: Option<TargetOS>,
    arch: Option<TargetArch>,
) -> Result<Option<RecordedPlatform>> {
    let installed = match recorded_platform(root)? {
        Some(platform) => platform,
        None if cfg!(target_os = "linux")
            || matches!(os, Some(TargetOS::Linux | TargetOS::Ubuntu)) =>
        {
            return Err(Error::UnknownPlatform {
                version: version.to_string(),
            });
        }
        None if cfg!(target_os = "macos") => legacy_darwin_platform(root, version)?,
        None => return Ok(None),
    };
    let (installed_os, installed_arch) = installed.target();
    if os.is_some_and(|os| os != installed_os) || arch.is_some_and(|arch| arch != installed_arch) {
        return Err(Error::PlatformConflict {
            version: version.to_string(),
            platform: installed.key().into(),
        });
    }
    Ok(Some(installed))
}

fn claim_version_directory(
    versions_root: &Dir,
    version_name: &Path,
    version_dir: &Path,
) -> Result<(Dir, Option<cap_tempfile::TempDir>)> {
    let metadata = match versions_root.symlink_metadata(version_name) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };

    if let Some(metadata) = metadata {
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(Error::InvalidPath {
                path: version_dir.display().to_string(),
                reason: "the version path must be a real directory, not a symlink or file"
                    .to_string(),
            });
        }

        let version_root = crate::fs::open_cap_dir_nofollow(versions_root, version_name)?;
        if !valid_version_marker(&version_root)?
            && !crate::fs::cap_version_has_runtime(&version_root)?
        {
            return Err(Error::InvalidPath {
                path: version_dir.display().to_string(),
                reason: "refusing to claim an existing directory that is not owned by wasmedgeup"
                    .to_string(),
            });
        }
        return Ok((version_root, None));
    }

    // Build a new version in a private sibling and publish the complete,
    // marked directory with one no-replace rename. A crash or copy failure
    // therefore leaves the final semantic-version path absent rather than an
    // unowned partial directory that future install/remove commands reject.
    let staging = cap_tempfile::tempdir_in(versions_root)?;
    write_version_staging_marker(&staging)?;
    staging.create_dir("entry")?;
    #[cfg(windows)]
    let version_root = crate::fs::open_cap_dir_nofollow_for_rename(&staging, Path::new("entry"))?;
    #[cfg(not(windows))]
    let version_root = crate::fs::open_cap_dir_nofollow(&staging, Path::new("entry"))?;
    write_version_marker(&version_root, version_dir)?;
    Ok((version_root, Some(staging)))
}

fn publish_version_directory(
    version_root: Dir,
    staging: cap_tempfile::TempDir,
    versions_root: &Dir,
    version_name: &Path,
    version_dir: &Path,
) -> Result<Dir> {
    #[cfg(windows)]
    let pinned_version_root =
        crate::fs::rename_noreplace_pinned_dir(version_root, versions_root, version_name).map_err(
            |error| Error::InvalidPath {
                path: version_dir.display().to_string(),
                reason: format!(
                    "the version path changed while the installation was being prepared: {error}"
                ),
            },
        )?;
    #[cfg(not(windows))]
    let pinned_version_root = {
        crate::fs::rename_noreplace(&staging, Path::new("entry"), versions_root, version_name)
            .map_err(|error| Error::InvalidPath {
                path: version_dir.display().to_string(),
                reason: format!(
                    "the version path changed while the installation was being prepared: {error}"
                ),
            })?;
        version_root
    };

    #[cfg(unix)]
    crate::fs::sync_cap_directory(versions_root)?;
    if let Err(error) = staging.close() {
        tracing::warn!(%error, "Failed to remove empty version staging directory");
    }
    Ok(pinned_version_root)
}

fn write_version_staging_marker(staging: &Dir) -> Result<()> {
    let mut options = OpenOptions::new();
    options
        .write(true)
        .create_new(true)
        ._cap_fs_ext_follow(FollowSymlinks::No);
    let mut file = staging.open_with(VERSION_STAGING_MARKER, &options)?;
    file.write_all(VERSION_STAGING_MARKER_CONTENT.as_bytes())?;
    file.sync_data()?;
    drop(file);

    #[cfg(unix)]
    crate::fs::sync_cap_directory(staging)?;
    Ok(())
}

fn valid_version_marker(version_dir: &Dir) -> std::io::Result<bool> {
    cap_file_matches(
        version_dir,
        VERSION_INSTALL_MARKER,
        VERSION_INSTALL_MARKER_CONTENT,
    )
}

fn write_version_marker(version_dir: &Dir, version_dir_display: &Path) -> Result<()> {
    ensure_marker(
        version_dir,
        version_dir_display,
        VERSION_INSTALL_MARKER,
        VERSION_INSTALL_MARKER_CONTENT,
    )
}

/// Publish the complete marker atomically without replacing an existing record.
fn ensure_marker(
    version_dir: &Dir,
    version_dir_display: &Path,
    name: &str,
    content: &str,
) -> Result<()> {
    match version_dir.symlink_metadata(name) {
        Ok(_) if cap_file_matches(version_dir, name, content)? => return Ok(()),
        Ok(_) => {
            return Err(Error::InvalidPath {
                path: version_dir_display.join(name).display().to_string(),
                reason: "invalid wasmedgeup marker file".to_string(),
            });
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    let marker_staging = cap_tempfile::tempdir_in(version_dir)?;
    let mut options = OpenOptions::new();
    options
        .write(true)
        .create_new(true)
        ._cap_fs_ext_follow(FollowSymlinks::No);
    let mut file = marker_staging.open_with("marker", &options)?;
    file.write_all(content.as_bytes())?;
    file.sync_data()?;
    drop(file);

    match crate::fs::rename_noreplace(
        &marker_staging,
        Path::new("marker"),
        version_dir,
        Path::new(name),
    ) {
        Ok(()) => {}
        Err(error)
            if error.kind() == ErrorKind::AlreadyExists
                && cap_file_matches(version_dir, name, content)? => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            return Err(Error::InvalidPath {
                path: version_dir_display.join(name).display().to_string(),
                reason: "the wasmedgeup marker changed while it was being created".to_string(),
            });
        }
        Err(error) => return Err(error.into()),
    }

    #[cfg(unix)]
    crate::fs::sync_cap_directory(version_dir)?;
    if let Err(error) = marker_staging.close() {
        tracing::warn!(%error, "Failed to remove empty marker staging directory");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cap_std::ambient_authority;
    use std::io::Read;

    #[test]
    fn intel_macos_release_cutoff() {
        let check = |v: &str, os, arch| {
            validate_runtime_target(&semver::Version::parse(v).unwrap(), &os, &arch)
        };
        for v in ["0.18.1", "0.18.2-rc.1", "0.18.2-rc.2", "0.19.0-alpha.1"] {
            check(v, TargetOS::Darwin, TargetArch::X86_64).unwrap();
        }
        for v in ["0.18.2-rc.3", "0.18.2", "0.18.3", "0.19.0-alpha.2", "1.0.0"] {
            let message = check(v, TargetOS::Darwin, TargetArch::X86_64)
                .unwrap_err()
                .to_string();
            assert!(
                message.contains(v)
                    && message.contains("0.18.2-rc.2")
                    && message.contains("0.19.0-alpha.1")
            );
            check(v, TargetOS::Darwin, TargetArch::Aarch64).unwrap();
            check(v, TargetOS::Linux, TargetArch::X86_64).unwrap();
        }
    }

    fn open_versions(path: &Path) -> Dir {
        Dir::open_ambient_dir(path, ambient_authority()).unwrap()
    }

    #[test]
    fn new_version_is_marked_before_atomic_publication() {
        let parent = tempfile::tempdir().unwrap();
        let version_dir = parent.path().join("0.14.1");
        let versions_root = open_versions(parent.path());

        let (version_root, staging) =
            claim_version_directory(&versions_root, Path::new("0.14.1"), &version_dir).unwrap();

        assert!(
            !version_dir.exists(),
            "the final path must remain absent while the version is incomplete"
        );
        assert!(valid_version_marker(&version_root).unwrap());
        let staging = staging.expect("new version must be staged");
        let mut staging_marker = String::new();
        staging
            .open(VERSION_STAGING_MARKER)
            .unwrap()
            .read_to_string(&mut staging_marker)
            .unwrap();
        assert_eq!(staging_marker, VERSION_STAGING_MARKER_CONTENT);
        let pinned_version_root = publish_version_directory(
            version_root,
            staging,
            &versions_root,
            Path::new("0.14.1"),
            &version_dir,
        )
        .unwrap();
        verify_version_directory(
            &versions_root,
            Path::new("0.14.1"),
            &version_dir,
            &pinned_version_root,
        )
        .unwrap();

        assert_eq!(
            std::fs::read_to_string(version_dir.join(VERSION_INSTALL_MARKER)).unwrap(),
            VERSION_INSTALL_MARKER_CONTENT
        );
    }

    #[test]
    fn legacy_linux_runtime_remains_unmodified() {
        let parent = tempfile::tempdir().unwrap();
        let version_dir = parent.path().join("0.14.1");
        std::fs::create_dir_all(version_dir.join("bin")).unwrap();
        std::fs::write(version_dir.join("bin/wasmedge"), "runtime").unwrap();
        let versions_root = open_versions(parent.path());
        let (root, staging) =
            claim_version_directory(&versions_root, Path::new("0.14.1"), &version_dir).unwrap();
        assert!(staging.is_none());
        let v = semver::Version::new(0, 14, 1);
        assert!(matches!(
            reinstall_platform(&root, &v, Some(TargetOS::Linux), None),
            Err(Error::UnknownPlatform { .. })
        ));
        assert!(!valid_version_marker(&root).unwrap());
    }

    #[test]
    fn claim_preserves_an_existing_unowned_directory() {
        let parent = tempfile::tempdir().unwrap();
        let version_dir = parent.path().join("0.14.1");
        std::fs::create_dir(&version_dir).unwrap();
        std::fs::write(version_dir.join("foreign-data"), "preserve").unwrap();
        let versions_root = open_versions(parent.path());

        assert!(
            claim_version_directory(&versions_root, Path::new("0.14.1"), &version_dir,).is_err()
        );
        assert_eq!(
            std::fs::read_to_string(version_dir.join("foreign-data")).unwrap(),
            "preserve"
        );
        assert!(!version_dir.join(VERSION_INSTALL_MARKER).exists());
    }

    #[test]
    fn activation_accepts_the_claimed_version_directory() {
        let parent = tempfile::tempdir().unwrap();
        let version_dir = parent.path().join("0.14.1");
        std::fs::create_dir_all(version_dir.join("bin")).unwrap();
        std::fs::write(version_dir.join("bin/wasmedge"), "runtime").unwrap();
        let versions_root = open_versions(parent.path());
        let (version_root, staging) =
            claim_version_directory(&versions_root, Path::new("0.14.1"), &version_dir).unwrap();

        assert!(staging.is_none());
        verify_version_directory(
            &versions_root,
            Path::new("0.14.1"),
            &version_dir,
            &version_root,
        )
        .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn activation_rejects_a_replaced_existing_version_directory() {
        let parent = tempfile::tempdir().unwrap();
        let version_dir = parent.path().join("0.14.1");
        std::fs::create_dir_all(version_dir.join("bin")).unwrap();
        std::fs::write(version_dir.join("bin/wasmedge"), "runtime").unwrap();
        let versions_root = open_versions(parent.path());
        let (version_root, staging) =
            claim_version_directory(&versions_root, Path::new("0.14.1"), &version_dir).unwrap();
        assert!(staging.is_none());

        std::fs::rename(&version_dir, parent.path().join("claimed-version")).unwrap();
        std::fs::create_dir(&version_dir).unwrap();
        std::fs::write(version_dir.join("attacker-runtime"), "replacement").unwrap();

        let result = verify_version_directory(
            &versions_root,
            Path::new("0.14.1"),
            &version_dir,
            &version_root,
        );

        assert!(matches!(result, Err(Error::InvalidPath { .. })));
        assert_eq!(
            std::fs::read_to_string(version_dir.join("attacker-runtime")).unwrap(),
            "replacement"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn reinstall_preserves_the_architecture_of_an_unmarked_mac_runtime() {
        use crate::commands::runtime::test_macho_header;
        let root = cap_tempfile::tempdir(ambient_authority()).unwrap();
        root.create_dir("bin").unwrap();
        let version = semver::Version::new(0, 18, 1);
        for (arch, other) in [
            (TargetArch::X86_64, TargetArch::Aarch64),
            (TargetArch::Aarch64, TargetArch::X86_64),
        ] {
            root.write("bin/wasmedge", test_macho_header(arch)).unwrap();
            assert_eq!(
                reinstall_platform(&root, &version, None, None).unwrap(),
                Some(RecordedPlatform::Darwin(arch))
            );
            assert!(matches!(
                reinstall_platform(&root, &version, Some(TargetOS::Darwin), Some(other)),
                Err(Error::PlatformConflict { .. })
            ));
            assert!(!root.exists(PLATFORM_MARKER));
        }
    }

    #[test]
    fn foreign_targets_are_distinct_from_legacy_linux_installs() {
        let version = semver::Version::new(0, 18, 1);
        for platform in [
            RecordedPlatform::Darwin(TargetArch::Aarch64),
            RecordedPlatform::Darwin(TargetArch::X86_64),
            RecordedPlatform::Windows,
        ] {
            let root = tempfile::tempdir().unwrap();
            let dir = open_versions(root.path());
            record_platform(&dir, platform).unwrap();
            let (os, arch) = platform.target();
            assert_eq!(
                reinstall_platform(&dir, &version, Some(os), Some(arch)).unwrap(),
                Some(platform)
            );
            assert_eq!(
                reinstall_platform(&dir, &version, None, None).unwrap(),
                Some(platform)
            );
            let other = match arch {
                TargetArch::Aarch64 => TargetArch::X86_64,
                TargetArch::X86_64 => TargetArch::Aarch64,
            };
            assert!(matches!(
                reinstall_platform(&dir, &version, None, Some(other)),
                Err(Error::PlatformConflict { .. })
            ));
            assert!(matches!(
                reinstall_platform(&dir, &version, Some(TargetOS::Linux), None),
                Err(Error::PlatformConflict { .. })
            ));
            assert!(matches!(
                crate::commands::runtime::require_platform(&dir, &version),
                Err(Error::UnsupportedPlatform { .. })
            ));
        }
    }

    #[test]
    fn reinstall_preserves_exact_platform_and_rejects_switches() {
        let root = tempfile::tempdir().unwrap();
        let dir = open_versions(root.path());
        let v = semver::Version::new(0, 14, 1);
        let platform = RecordedPlatform::Linux(
            crate::target::linux::LinuxPlatform::parse("manylinux_2_28_aarch64").unwrap(),
        );
        record_platform(&dir, platform).unwrap();
        let select = |os, arch| reinstall_platform(&dir, &v, os, arch);
        assert_eq!(select(None, None).unwrap(), Some(platform));
        assert_eq!(select(Some(TargetOS::Linux), None).unwrap(), Some(platform));
        for (os, arch) in [
            (Some(TargetOS::Ubuntu), None),
            (Some(TargetOS::Windows), None),
            (None, Some(TargetArch::X86_64)),
        ] {
            assert!(matches!(
                select(os, arch),
                Err(Error::PlatformConflict { .. })
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn claim_does_not_follow_a_legacy_bin_symlink() {
        let parent = tempfile::tempdir().unwrap();
        let version_dir = parent.path().join("0.14.1");
        std::fs::create_dir(&version_dir).unwrap();

        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("wasmedge"), "foreign runtime").unwrap();
        std::os::unix::fs::symlink(outside.path(), version_dir.join("bin")).unwrap();
        let versions_root = open_versions(parent.path());

        let result = claim_version_directory(&versions_root, Path::new("0.14.1"), &version_dir);

        assert!(matches!(result, Err(Error::InvalidPath { .. })));
        assert!(!version_dir.join(VERSION_INSTALL_MARKER).exists());
        assert_eq!(
            std::fs::read_to_string(outside.path().join("wasmedge")).unwrap(),
            "foreign runtime"
        );
    }
}
