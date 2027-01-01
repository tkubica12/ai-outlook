//! Resolve a removed version of the Windows CLI package without changing connections.json.
use crate::context::verify_components;
use semver::Version;
use std::{
    fs,
    path::{Component, Path, PathBuf, Prefix},
};

const PREBUILD: &str = r"prebuilds\win32-x64";

fn package_version(name: &str) -> Option<Version> {
    let version = Version::parse(name).ok()?;
    (version.build.is_empty() && version.pre.bytes().all(|b| b.is_ascii_digit())).then_some(version)
}

fn package_file(package: &Path, relative: &str) -> Option<PathBuf> {
    let file = package.join(relative);
    verify_components(&file).ok()?;
    file.is_file().then_some(file)
}

fn package_text(package: &Path, relative: &str) -> Option<String> {
    let file = package_file(package, relative)?;
    if fs::metadata(&file).ok()?.len() > 64 * 1024 {
        return None;
    }
    fs::read_to_string(file).ok()
}

fn candidate(package: &Path) -> Option<(Version, PathBuf)> {
    let name = package.file_name()?.to_str()?;
    let version = package_version(name)?;
    if (version.major, version.minor, version.patch) < (1, 0, 115) {
        return None;
    }
    package_file(package, ".extraction-complete")?;
    let manifest: serde_json::Value =
        serde_json::from_str(&package_text(package, "package.json")?).ok()?;
    if manifest["name"] != "@github/copilot" || manifest["version"] != name {
        return None;
    }
    // Check the bundled SDK's protocol without loading any candidate into the process.
    // Client::start still performs the actual handshake with the selected library.
    let protocol = format!(
        "export declare const SDK_PROTOCOL_VERSION = {};",
        copilot_sdk::SDK_PROTOCOL_VERSION
    );
    let declaration = package_text(package, r"copilot-sdk\sdkProtocolVersion.d.ts")?;
    if !declaration.lines().any(|line| line.trim() == protocol) {
        return None;
    }
    let library = package_file(package, r"prebuilds\win32-x64\runtime.node")?;
    (fs::metadata(&library).ok()?.len() > 0).then_some((version, library))
}

pub(super) fn resolve(runtime: &mut PathBuf) -> Result<(), String> {
    // Explicit paths, including custom installs and standalone executables, stay authoritative.
    if !runtime.is_absolute() || !matches!(runtime.try_exists(), Ok(false)) {
        return Ok(());
    }
    let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) else {
        return Ok(());
    };
    if !local.is_absolute()
        || !matches!(local.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
    {
        return Ok(());
    }
    let packages = local.join(r"copilot\pkg\win32-x64");
    let Some(version) = runtime
        .ancestors()
        .nth(3)
        .and_then(Path::file_name)
        .and_then(|s| s.to_str())
    else {
        return Ok(());
    };
    let folder = packages.join(version).join(PREBUILD);
    if package_version(version).is_none()
        || !["runtime.node", "copilot-runtime.exe"].iter().any(|file| {
            runtime
                .as_os_str()
                .eq_ignore_ascii_case(folder.join(file).as_os_str())
        })
    {
        return Ok(());
    }
    let missing = "The configured Copilot version is gone and no compatible installed package was found. Update Copilot CLI or set runtime in connections.json.";
    verify_components(&packages).map_err(|_| missing)?;
    let entries = fs::read_dir(packages).map_err(|_| missing)?;
    let (_, library) = entries
        .filter_map(|entry| candidate(&entry.ok()?.path()))
        .max_by(|a, b| a.0.cmp(&b.0))
        .ok_or(missing)?;
    *runtime = library;
    Ok(())
}
