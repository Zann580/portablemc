//! Modpack import and instance metadata.

use std::collections::{HashMap, HashSet};
use std::error::Error as StdError;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use portablemc::{download, fabric, forge, moj};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha512};
use zip::ZipArchive;

use crate::parse::{ImportArgs, StartVersion};

use super::{Cli, LogHandler, log_any_error};

const INSTANCE_DIR: &str = "portablemc/instances";
const INSTANCE_FILE: &str = ".portablemc-instance.json";
const INDEX_FILE: &str = "modrinth.index.json";
const MANIFEST_LIMIT: u64 = 16 * 1024 * 1024;

#[derive(Debug, Deserialize)]
struct MrpackIndex {
    #[serde(rename = "formatVersion")]
    format_version: u32,
    game: String,
    name: String,
    #[serde(rename = "versionId")]
    version_id: String,
    dependencies: HashMap<String, String>,
    files: Vec<MrpackFile>,
}

#[derive(Debug, Deserialize)]
struct MrpackFile {
    path: String,
    hashes: MrpackHashes,
    env: Option<MrpackEnvironment>,
    downloads: Vec<String>,
    #[serde(rename = "fileSize")]
    file_size: u64,
}

#[derive(Debug, Deserialize)]
struct MrpackHashes {
    sha1: String,
    sha512: String,
}

#[derive(Debug, Deserialize)]
struct MrpackEnvironment {
    client: Option<MrpackSide>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum MrpackSide {
    Required,
    Optional,
    Unsupported,
}

#[derive(Debug)]
struct ImportFile {
    path: PathBuf,
    urls: Vec<String>,
    sha1: [u8; 20],
    sha512: [u8; 64],
    size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstanceMetadata {
    format_version: u32,
    id: String,
    name: String,
    pack_version_id: String,
    minecraft_version: String,
    loader: Option<String>,
    loader_version: Option<String>,
}

struct StagingDirectory {
    path: PathBuf,
    committed: bool,
}

impl Drop for StagingDirectory {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

pub fn import(cli: &mut Cli, args: &ImportArgs) -> std::process::ExitCode {
    let result = match (&args.mrpack, &args.mrpack_link) {
        (Some(path), None) => import_mrpack(cli, path),
        (None, Some(link)) => import_mrpack_link(cli, link),
        _ => Err(invalid_data("provide exactly one of --mrpack or --mrpack-link").into()),
    };
    match result {
        Ok((name, id)) => {
            cli.out
                .log("import_mrpack_success")
                .arg(&name)
                .success(format_args!("Imported Modrinth pack {name}"));
            cli.out
                .log("import_mrpack_start")
                .arg(format_args!("mrpack:{id}"))
                .info(format_args!("Launch it with: portablemc start mrpack:{id}"));
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            cli.out
                .log("error_import_mrpack")
                .error(format_args!("Failed to import Modrinth pack: {error}"));
            log_any_error(cli, error.as_ref(), false, false);
            std::process::ExitCode::FAILURE
        }
    }
}

fn import_mrpack_link(cli: &mut Cli, link: &str) -> Result<(String, String), Box<dyn StdError>> {
    let link = valid_download_url(link).ok_or_else(|| {
        invalid_data("Modrinth pack links must use HTTPS and an approved download host")
    })?;
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let download_dir =
        std::env::temp_dir().join(format!("portablemc-mrpack-{}-{nonce}", std::process::id()));
    fs::create_dir(&download_dir)?;
    let _temporary = StagingDirectory {
        path: download_dir.clone(),
        committed: false,
    };

    let pack_path = download_dir.join("pack.mrpack");
    download::single(link.into_boxed_str(), pack_path.clone().into_boxed_path())
        .download(LogHandler::new(&mut cli.out))?;
    import_mrpack(cli, &pack_path)
}

pub fn resolve_instance(main_dir: &Path, id: &str) -> io::Result<Option<(PathBuf, StartVersion)>> {
    if !is_instance_id(id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Modrinth instance names may contain only lowercase letters, digits, and hyphens",
        ));
    }

    let directory = instance_root(main_dir).join(id);
    let metadata_path = directory.join(INSTANCE_FILE);
    if !metadata_path.is_file() {
        return Ok(None);
    }

    let metadata: InstanceMetadata = serde_json::from_slice(&fs::read(metadata_path)?)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if metadata.format_version != 1 || metadata.id != id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid PortableMC Modrinth instance metadata",
        ));
    }

    let version = start_version_from_metadata(metadata)?;

    Ok(Some((directory, version)))
}

fn start_version_from_metadata(metadata: InstanceMetadata) -> io::Result<StartVersion> {
    match (
        metadata.loader.as_deref(),
        metadata.loader_version.as_deref(),
    ) {
        (None, None) => Ok(StartVersion::Mojang {
            version: metadata.minecraft_version,
        }),
        (Some("fabric-loader"), Some(loader_version)) => Ok(StartVersion::Fabric {
            loader: fabric::Loader::Fabric,
            game_version: fabric::GameVersion::Name(metadata.minecraft_version),
            loader_version: fabric::LoaderVersion::Name(loader_version.to_string()),
        }),
        (Some("quilt-loader"), Some(loader_version)) => Ok(StartVersion::Fabric {
            loader: fabric::Loader::Quilt,
            game_version: fabric::GameVersion::Name(metadata.minecraft_version),
            loader_version: fabric::LoaderVersion::Name(loader_version.to_string()),
        }),
        (Some("forge"), Some(loader_version)) => Ok(StartVersion::Forge {
            loader: forge::Loader::Forge,
            version: forge_version(&metadata.minecraft_version, loader_version),
        }),
        (Some("neoforge"), Some(loader_version)) => Ok(StartVersion::Forge {
            loader: forge::Loader::NeoForge,
            version: loader_version.to_string(),
        }),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported or incomplete Modrinth loader metadata",
        )),
    }
}

fn import_mrpack(cli: &mut Cli, pack_path: &Path) -> Result<(String, String), Box<dyn StdError>> {
    let mut archive = ZipArchive::new(File::open(pack_path)?)?;
    let index = read_index(&mut archive)?;
    let (minecraft_version, loader, files) = validate_index(&index)?;
    let id = instance_id(&index.name);
    let instance_root = instance_root(&cli.main_dir);
    fs::create_dir_all(&instance_root)?;

    let final_dir = instance_root.join(&id);
    if final_dir.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("a Modrinth instance named {:?} already exists", index.name),
        )
        .into());
    }

    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let staging_path = instance_root.join(format!(".import-{id}-{}-{nonce}", std::process::id()));
    fs::create_dir(&staging_path)?;
    let mut staging = StagingDirectory {
        path: staging_path.clone(),
        committed: false,
    };

    cli.out
        .log("import_mrpack_files")
        .arg(&index.name)
        .pending(format_args!("Installing files for {}", index.name));

    download_files(cli, &files, &staging_path)?;
    extract_overrides(&mut archive, &staging_path, "overrides")?;
    extract_overrides(&mut archive, &staging_path, "client-overrides")?;

    install_dependencies(cli, &minecraft_version, loader.as_ref(), &staging_path)?;

    let metadata = InstanceMetadata {
        format_version: 1,
        id: id.clone(),
        name: index.name.clone(),
        pack_version_id: index.version_id,
        minecraft_version,
        loader: loader.as_ref().map(|(name, _)| name.clone()),
        loader_version: loader.map(|(_, version)| version),
    };
    fs::write(
        staging_path.join(INSTANCE_FILE),
        serde_json::to_vec_pretty(&metadata)?,
    )?;
    fs::rename(&staging_path, &final_dir)?;
    staging.committed = true;

    Ok((index.name, id))
}

fn read_index<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
) -> Result<MrpackIndex, Box<dyn StdError>> {
    let mut file = archive.by_name(INDEX_FILE)?;
    if file.size() > MANIFEST_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Modrinth index exceeds the 16 MiB size limit",
        )
        .into());
    }
    let mut contents = Vec::with_capacity(file.size() as usize);
    file.read_to_end(&mut contents)?;
    Ok(serde_json::from_slice(&contents)?)
}

fn validate_index(
    index: &MrpackIndex,
) -> Result<(String, Option<(String, String)>, Vec<ImportFile>), Box<dyn StdError>> {
    if index.format_version != 1 {
        return Err(invalid_data(format!(
            "unsupported Modrinth format version {}",
            index.format_version
        ))
        .into());
    }
    if index.game != "minecraft" {
        return Err(invalid_data(format!("unsupported Modrinth game {:?}", index.game)).into());
    }
    if index.name.trim().is_empty() {
        return Err(invalid_data("Modrinth pack name cannot be empty").into());
    }

    let minecraft_version = index
        .dependencies
        .get("minecraft")
        .filter(|version| !version.is_empty())
        .cloned()
        .ok_or_else(|| invalid_data("Modrinth pack does not specify a Minecraft version"))?;

    let mut loader = None;
    for (name, version) in &index.dependencies {
        if name == "minecraft" {
            continue;
        }
        if !matches!(
            name.as_str(),
            "fabric-loader" | "quilt-loader" | "forge" | "neoforge"
        ) {
            return Err(invalid_data(format!("unsupported Modrinth dependency {name:?}")).into());
        }
        if version.is_empty() {
            return Err(
                invalid_data(format!("Modrinth dependency {name:?} has an empty version")).into(),
            );
        }
        if loader.replace((name.clone(), version.clone())).is_some() {
            return Err(invalid_data(
                "Modrinth pack specifies multiple or conflicting mod loaders",
            )
            .into());
        }
    }

    let mut paths = HashSet::new();
    let mut files = Vec::with_capacity(index.files.len());
    for file in &index.files {
        let path = safe_relative_path(&file.path)?;
        let normalized_path = path.to_string_lossy().to_lowercase();
        if !paths.insert(normalized_path) {
            return Err(invalid_data(format!(
                "Modrinth pack contains duplicate file path {:?}",
                file.path
            ))
            .into());
        }
        if file.env.as_ref().and_then(|env| env.client.as_ref()) == Some(&MrpackSide::Unsupported) {
            continue;
        }

        let sha1 = parse_hash::<20>(&file.hashes.sha1)
            .ok_or_else(|| invalid_data(format!("invalid SHA-1 for {:?}", file.path)))?;
        let sha512 = parse_hash::<64>(&file.hashes.sha512)
            .ok_or_else(|| invalid_data(format!("invalid SHA-512 for {:?}", file.path)))?;
        let urls = file
            .downloads
            .iter()
            .filter_map(|candidate| valid_download_url(candidate))
            .collect::<Vec<_>>();
        if urls.is_empty() {
            return Err(invalid_data(format!(
                "Modrinth file {:?} has no supported HTTPS download URL",
                file.path
            ))
            .into());
        }

        files.push(ImportFile {
            path,
            urls,
            sha1,
            sha512,
            size: file.file_size,
        });
    }

    Ok((minecraft_version, loader, files))
}

fn download_files(
    cli: &mut Cli,
    files: &[ImportFile],
    destination: &Path,
) -> Result<(), Box<dyn StdError>> {
    if files.is_empty() {
        return Ok(());
    }

    let mut batch = download::Batch::new();
    for file in files {
        let target = destination.join(&file.path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        batch
            .push(
                file.urls[0].clone().into_boxed_str(),
                target.into_boxed_path(),
            )
            .set_expected_sha1(Some(file.sha1))
            .set_expected_size(u32::try_from(file.size).ok());
    }

    let result = batch.download(LogHandler::new(&mut cli.out))?;
    for (index, file) in files.iter().enumerate() {
        let Err(first_error) = result.entry(index) else {
            continue;
        };
        let mut last_error = first_error.to_string();
        let mut downloaded = false;
        for url in file.urls.iter().skip(1) {
            let target = destination.join(&file.path);
            let mut download =
                download::single(url.clone().into_boxed_str(), target.into_boxed_path());
            download
                .set_expected_sha1(Some(file.sha1))
                .set_expected_size(u32::try_from(file.size).ok());
            match download.download(LogHandler::new(&mut cli.out)) {
                Ok(_) => {
                    downloaded = true;
                    break;
                }
                Err(error) => last_error = error.to_string(),
            }
        }
        if !downloaded {
            log_any_error(cli, first_error, true, false);
            return Err(io::Error::other(format!(
                "failed to download {:?} from all available URLs: {last_error}",
                file.path
            ))
            .into());
        }
    }

    for file in files {
        let target = destination.join(&file.path);
        if fs::metadata(&target)?.len() != file.size {
            return Err(invalid_data(format!(
                "downloaded file {:?} does not match the declared size",
                file.path
            ))
            .into());
        }
        if sha512_file(&target)? != file.sha512 {
            return Err(invalid_data(format!(
                "downloaded file {:?} does not match its SHA-512 hash",
                file.path
            ))
            .into());
        }
    }

    Ok(())
}

fn extract_overrides<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    destination: &Path,
    prefix: &str,
) -> Result<(), Box<dyn StdError>> {
    let prefix = format!("{prefix}/");
    let mut written_files = HashSet::new();
    for index in 0..archive.len() {
        let mut file = archive.by_index(index)?;
        let name = file.name()?;
        let Some(relative) = name.strip_prefix(&prefix) else {
            continue;
        };
        let relative = relative.trim_end_matches('/');
        if relative.is_empty() {
            continue;
        }
        let relative_path = safe_relative_path(relative)?;
        if file
            .unix_mode()
            .is_some_and(|mode| mode & 0o170000 == 0o120000)
        {
            return Err(invalid_data(format!(
                "symbolic links are not allowed in {prefix} entries"
            ))
            .into());
        }

        let target = destination.join(&relative_path);
        if file.is_dir() {
            fs::create_dir_all(&target)?;
            continue;
        }

        let normalized_path = relative_path.to_string_lossy().to_lowercase();
        if !written_files.insert(normalized_path) {
            return Err(invalid_data(format!("duplicate override path {:?}", relative)).into());
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut output = File::create(target)?;
        io::copy(&mut file, &mut output)?;
    }
    Ok(())
}

fn install_dependencies(
    cli: &mut Cli,
    minecraft_version: &str,
    loader: Option<&(String, String)>,
    mc_dir: &Path,
) -> Result<(), Box<dyn StdError>> {
    match loader {
        None => {
            let mut installer =
                moj::Installer::new(moj::Version::Name(minecraft_version.to_string()));
            installer
                .base_mut()
                .set_main_dir(cli.main_dir.clone())
                .set_mc_dir(mc_dir.to_path_buf());
            installer.install(LogHandler::new(&mut cli.out))?;
        }
        Some((loader_name, loader_version))
            if loader_name == "fabric-loader" || loader_name == "quilt-loader" =>
        {
            let kind = if loader_name == "fabric-loader" {
                fabric::Loader::Fabric
            } else {
                fabric::Loader::Quilt
            };
            let mut installer = fabric::Installer::new(kind, minecraft_version, loader_version);
            installer
                .mojang_mut()
                .base_mut()
                .set_main_dir(cli.main_dir.clone())
                .set_mc_dir(mc_dir.to_path_buf());
            let mut handler = LogHandler::new(&mut cli.out);
            handler.set_fabric_loader(kind);
            installer.install(handler)?;
        }
        Some((loader_name, loader_version)) => {
            let kind = if loader_name == "forge" {
                forge::Loader::Forge
            } else {
                forge::Loader::NeoForge
            };
            let version = if loader_name == "forge" {
                forge_version(minecraft_version, loader_version)
            } else {
                loader_version.clone()
            };
            let mut installer = forge::Installer::new(kind, version);
            installer
                .mojang_mut()
                .base_mut()
                .set_main_dir(cli.main_dir.clone())
                .set_mc_dir(mc_dir.to_path_buf());
            let mut handler = LogHandler::new(&mut cli.out);
            handler.set_forge_loader(kind);
            installer.install(handler)?;
        }
    }

    Ok(())
}

fn forge_version(minecraft_version: &str, loader_version: &str) -> String {
    if loader_version
        .strip_prefix(minecraft_version)
        .is_some_and(|suffix| suffix.starts_with('-'))
    {
        loader_version.to_string()
    } else {
        format!("{minecraft_version}-{loader_version}")
    }
}

fn safe_relative_path(path: &str) -> io::Result<PathBuf> {
    if path.is_empty() || path.starts_with('/') || path.contains('\\') {
        return Err(invalid_data(format!("unsafe relative path {path:?}")));
    }

    let mut relative = PathBuf::new();
    for component in path.split('/') {
        if component.is_empty()
            || component == "."
            || component == ".."
            || component.ends_with('.')
            || component.ends_with(' ')
            || component
                .chars()
                .any(|character| character.is_control() || "<>:\"|?*".contains(character))
            || is_windows_device_name(component)
        {
            return Err(invalid_data(format!("unsafe relative path {path:?}")));
        }
        relative.push(component);
    }
    Ok(relative)
}

fn is_windows_device_name(component: &str) -> bool {
    let stem = component.split('.').next().unwrap_or_default();
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn valid_download_url(value: &str) -> Option<String> {
    if value.chars().any(char::is_whitespace) {
        return None;
    }
    let url = reqwest::Url::parse(value).ok()?;
    let host = url.host_str()?;
    let allowed_host = matches!(
        host,
        "cdn.modrinth.com" | "github.com" | "raw.githubusercontent.com" | "gitlab.com"
    );
    (url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && allowed_host)
        .then(|| url.to_string())
}

fn parse_hash<const N: usize>(value: &str) -> Option<[u8; N]> {
    if value.len() != N * 2 {
        return None;
    }
    let mut output = [0; N];
    for (index, chunk) in value.as_bytes().chunks_exact(2).enumerate() {
        let high = hex_nibble(chunk[0])?;
        let low = hex_nibble(chunk[1])?;
        output[index] = (high << 4) | low;
    }
    Some(output)
}

fn hex_nibble(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'a'..=b'f' => Some(value - b'a' + 10),
        b'A'..=b'F' => Some(value - b'A' + 10),
        _ => None,
    }
}

fn sha512_file(path: &Path) -> io::Result<[u8; 64]> {
    let mut file = File::open(path)?;
    let mut hasher = Sha512::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(hasher.finalize().into())
}

fn instance_root(main_dir: &Path) -> PathBuf {
    main_dir.join(INSTANCE_DIR)
}

fn instance_id(name: &str) -> String {
    let mut id = String::new();
    let mut previous_dash = false;
    for character in name.chars().flat_map(char::to_lowercase) {
        if character.is_ascii_alphanumeric() {
            id.push(character);
            previous_dash = false;
        } else if !id.is_empty() && !previous_dash {
            id.push('-');
            previous_dash = true;
        }
        if id.len() >= 48 {
            break;
        }
    }
    let id = id.trim_matches('-').to_string();
    if id.is_empty() {
        "modpack".to_string()
    } else {
        id
    }
}

fn is_instance_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_safe_paths_for_both_platforms() {
        assert!(safe_relative_path("mods/example.jar").is_ok());
        for path in [
            "../outside",
            "mods/../../outside",
            "/absolute",
            "C:/outside",
            "mods\\outside",
        ] {
            assert!(safe_relative_path(path).is_err(), "{path:?}");
        }
    }

    #[test]
    fn converts_pack_names_to_safe_instance_ids() {
        assert_eq!(instance_id("My Modpack! 1.2"), "my-modpack-1-2");
        assert!(is_instance_id(&instance_id("Pack Name")));
    }

    #[test]
    fn combines_minecraft_and_forge_versions() {
        assert_eq!(forge_version("1.18.2", "40.1.0"), "1.18.2-40.1.0");
    }

    #[test]
    fn resolves_modrinth_fabric_loader_keys() {
        let metadata = |loader: &str| InstanceMetadata {
            format_version: 1,
            id: "test-pack".to_string(),
            name: "Test Pack".to_string(),
            pack_version_id: "1".to_string(),
            minecraft_version: "1.20.1".to_string(),
            loader: Some(loader.to_string()),
            loader_version: Some("0.15.11".to_string()),
        };

        assert!(matches!(
            start_version_from_metadata(metadata("fabric-loader")),
            Ok(StartVersion::Fabric {
                loader: fabric::Loader::Fabric,
                ..
            })
        ));
        assert!(matches!(
            start_version_from_metadata(metadata("quilt-loader")),
            Ok(StartVersion::Fabric {
                loader: fabric::Loader::Quilt,
                ..
            })
        ));
    }

    #[test]
    fn accepts_https_urls_only() {
        assert!(valid_download_url("https://cdn.modrinth.com/file.jar").is_some());
        assert!(valid_download_url("https://github.com/project/file.jar").is_some());
        assert!(valid_download_url("https://example.com/file.jar").is_none());
        assert!(valid_download_url("http://cdn.modrinth.com/file.jar").is_none());
        assert!(valid_download_url("file:///C:/secret").is_none());
    }

    #[test]
    fn validates_dependencies_and_client_file_selection() {
        let index: MrpackIndex = serde_json::from_str(
            r#"{
                "formatVersion": 1,
                "game": "minecraft",
                "versionId": "pack-1",
                "name": "Pack",
                "dependencies": {
                    "minecraft": "1.20.1",
                    "fabric-loader": "0.15.11"
                },
                "files": [
                    {
                        "path": "mods/client.jar",
                        "hashes": {
                            "sha1": "0000000000000000000000000000000000000000",
                            "sha512": "00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
                        },
                        "downloads": [
                            "https://cdn.modrinth.com/client.jar",
                            "https://github.com/project/client.jar"
                        ],
                        "fileSize": 0
                    },
                    {
                        "path": "mods/server.jar",
                        "hashes": {
                            "sha1": "0000000000000000000000000000000000000000",
                            "sha512": "00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
                        },
                        "env": {"client": "unsupported"},
                        "downloads": ["https://cdn.modrinth.com/server.jar"],
                        "fileSize": 0
                    }
                ]
            }"#,
        )
        .unwrap();

        let (game_version, loader, files) = validate_index(&index).unwrap();
        assert_eq!(game_version, "1.20.1");
        assert_eq!(
            loader,
            Some(("fabric-loader".to_string(), "0.15.11".to_string()))
        );
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, PathBuf::from("mods/client.jar"));
        assert_eq!(files[0].urls.len(), 2);

        let mut invalid = index;
        invalid
            .dependencies
            .insert("unknown-loader".to_string(), "1".to_string());
        assert!(validate_index(&invalid).is_err());
    }
}
