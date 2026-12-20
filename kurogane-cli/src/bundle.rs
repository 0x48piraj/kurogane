//! Application build and packaging orchestration.
//!
//! Resolves application inputs, materializes the canonical distribution,
//! selects the requested package format and coordinates optional signing.

use anyhow::{Context, Result, bail};
use std::env::consts::EXE_SUFFIX;
use std::ffi::OsString;
use std::process::Command;
use cargo_metadata::{MetadataCommand, Package, TargetKind};
use crate::distribution::{AppMetadata, Executable, ResolvedDistribution};
use crate::config::{AppConfig, PackagingConfig, anchor_path};
#[cfg(any(target_os = "windows", target_os = "macos"))]
use crate::signing::SignConfig;

use crate::launch::find_target;
#[cfg(not(target_os = "macos"))]
use crate::distribution::package_directory;
#[cfg(target_os = "windows")]
use crate::signing::{sign_tree, verify_tree};

use crate::tui;

/// Runs the configured frontend build command.
///
/// The command is interpreted by the platform shell.
fn build_frontend(
    workspace_root: &std::path::Path,
    config: &crate::config::AppConfig,
) -> Result<()> {
    let Some(command) = &config.frontend_build else {
        return Ok(());
    };
    if command.trim().is_empty() {
        bail!("empty frontend-build command");
    }

    tui::step("Building frontend...");

    let status = shell(command).current_dir(workspace_root).status()?;

    if !status.success() {
        bail!("Frontend build failed: {command}");
    }

    Ok(())
}

/// Runs `command` through `sh -c`.
#[cfg(not(target_os = "windows"))]
fn shell(command: &str) -> Command {
    let mut shell = Command::new("sh");
    shell.arg("-c").arg(command);
    shell
}

/// Runs `command` through `cmd`.
#[cfg(target_os = "windows")]
fn shell(command: &str) -> Command {
    use std::os::windows::process::CommandExt;

    let mut shell = Command::new("cmd");
    shell.raw_arg(format!("/d /s /c \"{command}\""));
    shell
}

/// Output format for the application bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageFormat {
    /// Plain directory bundle (default except on macOS).
    #[cfg(not(target_os = "macos"))]
    Directory,
    /// Linux AppImage.
    #[cfg(target_os = "linux")]
    AppImage,
    /// Windows NSIS installer.
    #[cfg(target_os = "windows")]
    Nsis,
    /// macOS `.app/.dmg` bundle.
    #[cfg(target_os = "macos")]
    AppBundle,
}

/// Default `--format` (the platform's native distributable).
#[cfg(target_os = "macos")]
pub(crate) const DEFAULT_FORMAT: &str = "app";

/// Default `--format` (the platform's native distributable).
#[cfg(not(target_os = "macos"))]
pub(crate) const DEFAULT_FORMAT: &str = "dir";

impl PackageFormat {
    /// Returns the formats available on the current build platform.
    fn available() -> Vec<&'static str> {
        [
            #[cfg(not(target_os = "macos"))]
            "dir; directory",
            #[cfg(target_os = "linux")]
            "appimage",
            #[cfg(target_os = "windows")]
            "nsis",
            #[cfg(target_os = "macos")]
            "app",
        ]
        .to_vec()
    }

    pub fn from_str(s: &str) -> Result<Self> {
        match s {
            #[cfg(not(target_os = "macos"))]
            "dir" | "directory" => Ok(PackageFormat::Directory),
            #[cfg(target_os = "macos")]
            "dir" | "directory" => bail!(
                "directory format is not supported on macOS; \
                 use '--format app', which produces a .app bundle and a .dmg"
            ),
            #[cfg(target_os = "linux")]
            "appimage" => Ok(PackageFormat::AppImage),
            #[cfg(target_os = "windows")]
            "nsis" => Ok(PackageFormat::Nsis),
            #[cfg(target_os = "macos")]
            "app" | "appbundle" => Ok(PackageFormat::AppBundle),
            _ => bail!(
                "unsupported format: {s}\n\n\
                 Available on this platform: {}\n\
                 (appimage requires Linux; nsis requires Windows; app requires macOS)",
                Self::available().join(", ")
            ),
        }
    }
}

/// Resolves configured bundle resources against the project root.
///
/// Only the source is anchored; the destination is bundle-relative.
fn resolve_resources(
    project_root: &std::path::Path,
    configured: &[crate::config::ResourceConfig],
) -> Result<Vec<crate::distribution::ResolvedResource>> {
    configured
        .iter()
        .map(|resource| {
            let mut resolved = resource.to_resolved()?;
            resolved.source = anchor_path(project_root, &resolved.source);
            Ok(resolved)
        })
        .collect()
}

/// Signs and verifies all signable artifacts in a staged bundle.
///
/// Warns when the bundle contains no signable artifacts.
#[cfg(target_os = "windows")]
pub(crate) fn sign_and_verify_tree(root: &std::path::Path, config: &SignConfig) -> Result<()> {
    let signed = sign_tree(root, config)?;

    if signed == 0 {
        tui::warn("No signable artifacts found in the bundle");
        return Ok(());
    }

    tui::field("signed", format!("{signed} file(s)"));

    let verified = verify_tree(root)?;
    tui::field("verified", format!("{verified} file(s)"));

    Ok(())
}

/// Returns the signing `--sign` asks for. Every `[signing]` table is checked
/// before `[signing.windows]` resolves.
#[cfg(target_os = "windows")]
fn resolve_sign_config(
    sign_requested: bool,
    config: &PackagingConfig,
    project_root: &std::path::Path,
) -> Result<Option<SignConfig>> {
    if !sign_requested {
        return Ok(None);
    }

    let mut resolved = SignConfig::from_file_config(&config.signing)?.ok_or_else(|| {
        anyhow::anyhow!(
            "--sign requested but [signing.windows] in {} sets no `certificate`, \
             `certificate-thumbprint` or `custom-command`",
            crate::config::CONFIG_FILE_NAME
        )
    })?;

    // Configured certificate path is project-relative
    if let SignConfig::Certificate(crate::signing::CertificateConfig {
        source: crate::signing::CertificateSource::File { path, .. },
        ..
    }) = &mut resolved
    {
        *path = anchor_path(project_root, path);
    }

    Ok(Some(resolved))
}

/// Returns the signing `--sign` asks for. Every `[signing]` table is checked
/// before `[signing.macos]` resolves.
#[cfg(target_os = "macos")]
fn resolve_sign_config(
    sign_requested: bool,
    config: &PackagingConfig,
) -> Result<Option<SignConfig>> {
    if !sign_requested {
        return Ok(None);
    }

    let resolved = SignConfig::from_file_config(&config.signing)?.ok_or_else(|| {
        anyhow::anyhow!(
            "--sign requested but [signing.macos] in {} sets no `identity`",
            crate::config::CONFIG_FILE_NAME
        )
    })?;

    Ok(Some(resolved))
}

/// Refuses `--sign` on Linux. The `[signing]` tables are checked as
/// everywhere else. A Linux bundle has no binary Kurogane signs.
#[cfg(target_os = "linux")]
fn refuse_sign(sign_requested: bool, config: &PackagingConfig) -> Result<()> {
    if !sign_requested {
        return Ok(());
    }

    config.signing.check()?;

    bail!(
        "--sign: Kurogane signs the binaries of a Windows bundle ([signing.windows]) and \
         a macOS app ([signing.macos]); a Linux bundle has nothing it signs"
    )
}

/// Returns the cargo command that builds the application's binaries.
#[cfg(not(target_os = "macos"))]
fn build_command(profile: &[&str], _bin: &str, _cef: &std::path::Path) -> Command {
    let mut cargo = Command::new("cargo");
    cargo.arg("build").args(profile);
    cargo
}

/// Returns the cargo command that builds the application's binary `bin`. Its
/// final link weakly links the framework of the CEF installation at `cef`
/// (see [`crate::framework_link`]).
#[cfg(target_os = "macos")]
fn build_command(profile: &[&str], bin: &str, cef: &std::path::Path) -> Command {
    let mut cargo = Command::new("cargo");
    cargo
        .arg("rustc")
        .args(profile)
        .args(["--bin", bin, "--"])
        .args(crate::framework_link::link_args(cef));
    cargo
}

/// Builds the application in the requested profile.
///
/// Returns what the bundle starts and the name it is installed under.
fn build_executable(
    cef: &std::path::Path,
    pkg: &Package,
    app: &AppConfig,
    debug: bool,
    target_dir: &std::path::Path,
) -> Result<(Executable, String)> {
    // Build the application in debug or release mode
    let profile: &[&str] = if debug { &[] } else { &["--release"] };

    if crate::sandbox::uses_bootstrap(app) {
        // The bootstrap is CEF's; only the application's library is built
        let profile: Vec<OsString> = profile.iter().map(OsString::from).collect();
        let library = crate::sandbox::build_library(pkg, &profile)?;
        let exe_name = format!("{}{EXE_SUFFIX}", crate::sandbox::app_name(pkg)?);

        return Ok((crate::sandbox::bundled(cef, library)?, exe_name));
    }

    let target = find_target(pkg, TargetKind::Bin)
        .ok_or_else(|| anyhow::anyhow!("No binary target found"))?;

    let status = build_command(profile, &target.name, cef).status()?;

    if !status.success() {
        bail!("Build failed");
    }

    let exe_name = format!("{}{EXE_SUFFIX}", target.name);
    let executable = target_dir.join(&exe_name);

    if !executable.exists() {
        bail!("Executable not found: {}", executable.display());
    }

    Ok((Executable::Application(executable), exe_name))
}

/// Builds the application in the requested profile and packages it.
pub fn run(debug: bool, format: PackageFormat, sign: bool) -> Result<()> {
    tui::section("Kurogane Bundle");

    // Declarative packaging configuration; defaults when absent
    let metadata = MetadataCommand::new().exec()?;

    let packaging_config = PackagingConfig::load(metadata.workspace_root.as_std_path())?;

    // Check what the bundle is built under and declares before any build
    let pkg = metadata
        .root_package()
        .ok_or_else(|| anyhow::anyhow!("No root package"))?;
    let app_name = packaging_config
        .app
        .name
        .clone()
        .unwrap_or_else(|| pkg.name.to_string());
    crate::distribution::check_app_name(&app_name)
        .with_context(|| format!("[app].name in {}", crate::config::CONFIG_FILE_NAME))?;
    #[cfg(target_os = "macos")]
    let macos = crate::macos_settings::MacosSettings::resolve(&packaging_config.macos)?;

    // Install the CEF the project's application loads when missing before
    // anything is built
    let cef_version = crate::install::cef_version_of(&metadata);
    let cef = crate::install::ensure_cef_runtime(&cef_version)?;
    let archive = crate::install::packaged_archive(&cef, &cef_version)?;
    tui::field("cef", format!("{} ({})", archive.cef_version, cef.source()));

    // Build frontend before cargo build
    build_frontend(metadata.workspace_root.as_std_path(), &packaging_config.app)?;

    let profile = if debug { "debug" } else { "release" };
    let target_dir = metadata.target_directory.as_std_path().join(profile);

    tui::step(&format!("Building {profile}..."));

    let (executable, exe_name) =
        build_executable(cef.root(), pkg, &packaging_config.app, debug, &target_dir)?;

    // Resolve distribution contents
    tui::step("Resolving distribution...");

    // The bundle copies the runtime's files straight from the distribution
    let cef_runtime = cef.root().to_path_buf();

    // Configured paths are relative to the project root
    let project_root = metadata.workspace_root.as_std_path();

    let frontend = match &packaging_config.app.frontend_dist {
        Some(path) => {
            let path = anchor_path(project_root, path);
            if path.exists() {
                Some(path)
            } else {
                tui::warn(&format!(
                    "Configured frontend distribution '{}' does not exist. \
                     Build it first (e.g. the frontend-build command).",
                    path.display()
                ));
                None
            }
        }
        None => {
            tui::info("No frontend-dist configured in kurogane.toml");
            None
        }
    };

    let extra_resources = resolve_resources(project_root, &packaging_config.bundle.resources)?;

    // The package's name and version with what [app] configures on top
    let mut metadata = AppMetadata {
        name: pkg.name.to_string(),
        version: pkg.version.to_string(),
        exe_name,
        ..Default::default()
    };
    packaging_config.app.apply_to(&mut metadata, project_root);

    let dist = ResolvedDistribution {
        metadata,
        executable,
        frontend,
        cef_runtime,
        extra_resources,
    };

    dist.validate().context("distribution validation failed")?;

    tui::field("binary", tui::format_path(dist.executable.binary()));

    if let Some(library) = dist.executable.library() {
        tui::field("library", tui::format_path(library));
    }
    tui::field("format", format!("{format:?}"));

    // Package the distribution
    tui::step("Packaging...");

    let output_dir = project_root.join("dist");
    #[cfg(target_os = "windows")]
    let sign_config = resolve_sign_config(sign, &packaging_config, project_root)?;
    #[cfg(target_os = "macos")]
    let sign_config = resolve_sign_config(sign, &packaging_config)?;
    #[cfg(target_os = "linux")]
    refuse_sign(sign, &packaging_config)?;

    match format {
        #[cfg(not(target_os = "macos"))]
        PackageFormat::Directory => {
            // The canonical bundle is the artifact; sign it in place
            let output = package_directory(&dist, &output_dir)?;

            #[cfg(target_os = "windows")]
            if let Some(config) = &sign_config {
                sign_and_verify_tree(&output, config)?;
            }

            tui::field("output", tui::format_path(&output));
        }

        #[cfg(target_os = "linux")]
        PackageFormat::AppImage => {
            crate::appimage::build(&dist, &output_dir, &packaging_config)?;
        }

        #[cfg(target_os = "windows")]
        PackageFormat::Nsis => {
            crate::nsis::build(&dist, &output_dir, &packaging_config, sign_config.as_ref())?;
        }

        #[cfg(target_os = "macos")]
        PackageFormat::AppBundle => {
            let helper = crate::framework_link::helper_executable(dist.executable.binary())?;
            let app_dir = crate::app_bundle::build(
                &dist,
                helper.path(),
                &output_dir,
                &macos,
                sign_config.as_ref(),
            )?;
            crate::dmg::build(
                &app_dir,
                &output_dir,
                &dist.metadata.name,
                sign_config.as_ref(),
            )?;
            tui::field("output", tui::format_path(&app_dir));
        }
    }

    tui::blank();
    tui::success("Bundle ready");
    tui::field("path", tui::format_path(&output_dir));

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stdout_of(command: &str) -> String {
        let output = shell(command).output().unwrap();
        assert!(output.status.success(), "{command}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    #[test]
    #[cfg(not(target_os = "windows"))]
    fn frontend_build_runs_through_the_shell() {
        assert_eq!(stdout_of("v='a b' && printf '%s' \"$v\""), "a b");
        assert_eq!(stdout_of("printf one; printf two"), "onetwo");
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn frontend_build_runs_through_cmd() {
        assert_eq!(stdout_of("echo a&& echo \"b c\""), "a\r\n\"b c\"\r\n");
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn parses_directory_aliases() {
        assert!(matches!(
            PackageFormat::from_str("dir"),
            Ok(PackageFormat::Directory)
        ));
        assert!(matches!(
            PackageFormat::from_str("directory"),
            Ok(PackageFormat::Directory)
        ));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn rejects_the_directory_format_with_a_pointer_to_app() {
        for alias in ["dir", "directory"] {
            let err = PackageFormat::from_str(alias).unwrap_err().to_string();

            assert!(err.contains("not supported on macOS"), "got: {err}");
            assert!(err.contains("--format app"), "got: {err}");
        }

        assert!(PackageFormat::from_str("app").is_ok());
    }

    #[test]
    fn rejects_unsupported_format() {
        let err = PackageFormat::from_str("msi").unwrap_err();

        assert!(err.to_string().contains("unsupported format"));
        assert!(
            err.to_string().contains("Available on this platform"),
            "the error should list what this platform actually supports"
        );
    }

    #[test]
    fn rejects_empty_format() {
        assert!(PackageFormat::from_str("").is_err());
    }

    fn resource(source: &str, destination: Option<&str>) -> crate::config::ResourceConfig {
        crate::config::ResourceConfig {
            source: source.into(),
            destination: destination.map(str::to_owned),
        }
    }

    #[test]
    fn resource_sources_anchor_to_the_project_root() {
        let root = std::path::Path::new("/workspace/app");

        let resolved = resolve_resources(root, &[resource("assets/data", Some("share/data"))])
            .expect("resources should resolve");

        assert_eq!(
            resolved[0].source,
            std::path::PathBuf::from("/workspace/app/assets/data"),
            "a relative source must resolve against the project, not the shell's cwd"
        );
    }

    #[test]
    fn resource_destinations_stay_bundle_relative() {
        let root = std::path::Path::new("/workspace/app");

        let resolved = resolve_resources(
            root,
            &[
                resource("assets/data", Some("share/data")),
                resource("README.md", None),
            ],
        )
        .expect("resources should resolve");

        assert_eq!(
            resolved[0].destination,
            std::path::PathBuf::from("share/data")
        );
        assert_eq!(
            resolved[1].destination,
            std::path::PathBuf::from("README.md"),
            "an omitted destination defaults to the source file name"
        );
        for entry in &resolved {
            assert!(
                entry.destination.is_relative(),
                "anchoring must never leak into the bundle destination"
            );
        }
    }

    #[test]
    fn absolute_resource_sources_are_left_alone() {
        let absolute = if cfg!(windows) {
            r"C:\shared\assets"
        } else {
            "/shared/assets"
        };

        let resolved = resolve_resources(
            std::path::Path::new("/workspace/app"),
            &[resource(absolute, None)],
        )
        .expect("resources should resolve");

        assert_eq!(resolved[0].source, std::path::PathBuf::from(absolute));
    }
}
