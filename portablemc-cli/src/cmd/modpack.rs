//! Modpack import and instance metadata.

use std::collections::{HashMap, HashSet};
use std::error::Error as StdError;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use portablemc::{download, fabric, forge, moj};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha512};
use zip::ZipArchive;

use crate::parse::{AddModArgs, ImportArgs, StartVersion};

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

#[derive(Debug, Deserialize, Clone)]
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

#[derive(Debug, Deserialize)]
struct ModrinthProject {
    project_type: String,
}

#[derive(Debug, Deserialize)]
struct ModrinthSearch {
    hits: Vec<ModrinthSearchHit>,
}

#[derive(Debug, Deserialize)]
struct ModrinthSearchHit {
    slug: String,
    project_type: String,
    title: String,
}

#[derive(Debug, Deserialize)]
struct ModrinthVersion {
    files: Vec<ModrinthVersionFile>,
}

#[derive(Debug, Deserialize, Clone)]
struct ModrinthVersionFile {
    filename: String,
    url: String,
    primary: bool,
    size: u64,
    hashes: MrpackHashes,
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

pub fn add_mod(cli: &mut Cli, args: &AddModArgs) -> std::process::ExitCode {
    let mut failed = false;
    for project in &args.projects {
        match add_project_to_instance(cli, &args.instance, project) {
            Ok(filename) => {
                cli.out
                    .log("modrinth_project_added")
                    .arg(project)
                    .success(format_args!("Added {filename}"));
            }
            Err(error) => {
                failed = true;
                cli.out
                    .log("error_modrinth_project")
                    .arg(project)
                    .error(format_args!("Failed to add {project}: {error}"));
                log_any_error(cli, error.as_ref(), false, false);
            }
        }
    }
    if failed {
        std::process::ExitCode::FAILURE
    } else {
        std::process::ExitCode::SUCCESS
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
    let Some((directory, metadata)) = load_instance_metadata(main_dir, id)? else {
        return Ok(None);
    };
    let version = start_version_from_metadata(metadata)?;

    Ok(Some((directory, version)))
}

fn load_instance_metadata(
    main_dir: &Path,
    id: &str,
) -> io::Result<Option<(PathBuf, InstanceMetadata)>> {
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

    Ok(Some((directory, metadata)))
}

fn add_project_to_instance(
    cli: &mut Cli,
    instance: &str,
    project_or_filename: &str,
) -> Result<String, Box<dyn StdError>> {
    let Some((instance_dir, metadata)) = load_instance_metadata(&cli.main_dir, instance)? else {
        return Err(invalid_data(format!("Modrinth instance {instance:?} was not found")).into());
    };
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::blocking::Client::builder()
        .user_agent(format!(
            "portablemc/{} (https://github.com/theorzr/portablemc)",
            env!("CARGO_PKG_VERSION")
        ))
        .timeout(Duration::from_secs(30))
        .build()?;
    let (project_type, file) = if let Some(project_type) = project_file_type(project_or_filename) {
        let filename = validate_project_filename(project_or_filename)?;
        resolve_project_filename(&client, &filename, project_type, &metadata)?
    } else {
        let project_id = project_or_filename;
        if !valid_project_id(project_id) {
            return Err(invalid_data(
                "provide a Modrinth project slug/ID or an exact .jar/.zip filename",
            )
            .into());
        }
        let project_url = format!("https://api.modrinth.com/v2/project/{project_id}");
        let project: ModrinthProject =
            client.get(project_url).send()?.error_for_status()?.json()?;
        if !matches!(project.project_type.as_str(), "mod" | "resourcepack") {
            return Err(invalid_data(format!(
                "Modrinth project {project_id:?} is not a mod or resource pack"
            ))
            .into());
        }
        let versions =
            fetch_project_versions(&client, project_id, &project.project_type, &metadata)?;
        let file = versions
            .first()
            .and_then(|version| {
                version
                    .files
                    .iter()
                    .find(|file| file.primary)
                    .or_else(|| version.files.first())
            })
            .cloned()
            .ok_or_else(|| invalid_data("compatible Modrinth version has no files"))?;
        (project.project_type, file)
    };

    let filename = validate_project_filename(&file.filename)?;
    let download_url = valid_download_url(&file.url)
        .ok_or_else(|| invalid_data("Modrinth returned an unsupported download URL"))?;
    let sha1 = parse_hash::<20>(&file.hashes.sha1)
        .ok_or_else(|| invalid_data("Modrinth returned an invalid SHA-1 hash"))?;
    let sha512 = parse_hash::<64>(&file.hashes.sha512)
        .ok_or_else(|| invalid_data("Modrinth returned an invalid SHA-512 hash"))?;

    let destination_dir = match project_type.as_str() {
        "mod" => {
            modrinth_loader(metadata.loader.as_deref())?;
            instance_dir.join("mods")
        }
        "resourcepack" => instance_dir.join("resourcepacks"),
        _ => return Err(invalid_data("unsupported Modrinth project type").into()),
    };
    fs::create_dir_all(&destination_dir)?;
    let destination = destination_dir.join(&filename);
    let filename_exists = fs::read_dir(&destination_dir)?.try_fold(false, |found, entry| {
        let entry = entry?;
        Ok::<_, io::Error>(
            found
                || entry
                    .file_name()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&filename),
        )
    })?;
    if filename_exists {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("a file named {filename:?} already exists in this instance"),
        )
        .into());
    }

    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let staging_path =
        destination_dir.join(format!(".portablemc-add-{}-{nonce}", std::process::id()));
    fs::create_dir(&staging_path)?;
    let mut staging = StagingDirectory {
        path: staging_path.clone(),
        committed: false,
    };
    let downloaded_path = staging_path.join(&filename);
    let mut download = download::single(
        download_url.into_boxed_str(),
        downloaded_path.clone().into_boxed_path(),
    );
    download
        .set_expected_sha1(Some(sha1))
        .set_expected_size(u32::try_from(file.size).ok());
    download.download(LogHandler::new(&mut cli.out))?;
    if fs::metadata(&downloaded_path)?.len() != file.size
        || sha512_file(&downloaded_path)? != sha512
    {
        return Err(invalid_data(format!(
            "downloaded mod {filename:?} does not match the declared size or SHA-512 hash"
        ))
        .into());
    }
    fs::rename(downloaded_path, destination)?;
    fs::remove_dir_all(&staging_path)?;
    staging.committed = true;

    Ok(filename)
}

fn resolve_project_filename(
    client: &reqwest::blocking::Client,
    filename: &str,
    project_type: &str,
    metadata: &InstanceMetadata,
) -> Result<(String, ModrinthVersionFile), Box<dyn StdError>> {
    for query in project_search_queries(filename) {
        let mut search_url = reqwest::Url::parse("https://api.modrinth.com/v2/search")?;
        search_url
            .query_pairs_mut()
            .append_pair("query", &query)
            .append_pair(
                "facets",
                &serde_json::to_string(&[vec![format!("project_type:{project_type}")]])?,
            )
            .append_pair("limit", "20");
        let search: ModrinthSearch = client.get(search_url).send()?.error_for_status()?.json()?;
        let query_key = normalized_project_title(&query);
        let mut hits = search
            .hits
            .into_iter()
            .filter(|hit| hit.project_type == project_type)
            .collect::<Vec<_>>();
        hits.sort_by_key(|hit| normalized_project_title(&hit.title) != query_key);

        for hit in hits {
            let versions = fetch_project_versions(client, &hit.slug, project_type, metadata)?;
            if let Some(file) = versions
                .iter()
                .flat_map(|version| &version.files)
                .find(|file| file.filename.eq_ignore_ascii_case(filename))
            {
                return Ok((project_type.to_string(), file.clone()));
            }
        }
    }

    Err(invalid_data(format!(
        "could not find an exact compatible Modrinth project file named {filename:?}"
    ))
    .into())
}

fn fetch_project_versions(
    client: &reqwest::blocking::Client,
    project_id: &str,
    project_type: &str,
    metadata: &InstanceMetadata,
) -> Result<Vec<ModrinthVersion>, Box<dyn StdError>> {
    if !valid_project_id(project_id) {
        return Err(invalid_data("Modrinth returned an invalid project slug").into());
    }
    let mut versions_url = reqwest::Url::parse(&format!(
        "https://api.modrinth.com/v2/project/{project_id}/version"
    ))?;
    {
        let mut query = versions_url.query_pairs_mut();
        if project_type == "mod" {
            let loader = modrinth_loader(metadata.loader.as_deref())?;
            query.append_pair("loaders", &serde_json::to_string(&[loader])?);
        }
        query.append_pair(
            "game_versions",
            &serde_json::to_string(&[metadata.minecraft_version.as_str()])?,
        );
    }
    Ok(client
        .get(versions_url)
        .send()?
        .error_for_status()?
        .json()?)
}

fn modrinth_loader(loader: Option<&str>) -> io::Result<&'static str> {
    match loader {
        Some("fabric-loader") => Ok("fabric"),
        Some("quilt-loader") => Ok("quilt"),
        Some("forge") => Ok("forge"),
        Some("neoforge") => Ok("neoforge"),
        _ => Err(invalid_data(
            "adding Modrinth mods requires an imported instance with a supported mod loader",
        )),
    }
}

fn valid_project_id(project_id: &str) -> bool {
    !project_id.is_empty()
        && project_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn project_file_type(filename: &str) -> Option<&'static str> {
    match Path::new(filename)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("jar") => Some("mod"),
        Some("zip") => Some("resourcepack"),
        _ => None,
    }
}

fn validate_project_filename(filename: &str) -> io::Result<String> {
    let path = safe_relative_path(filename)?;
    if path.components().count() != 1 || project_file_type(filename).is_none() {
        return Err(invalid_data(
            "Modrinth project file must be a single .jar or .zip filename",
        ));
    }
    Ok(filename.to_string())
}

fn project_search_queries(filename: &str) -> Vec<String> {
    let stem = Path::new(filename)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(filename);
    let lowercase = stem.to_ascii_lowercase();
    let mut end = stem.len();
    for marker in [
        "-neoforge",
        "_neoforge",
        "-fabric",
        "_fabric",
        "-quilt",
        "_quilt",
        "-forge",
        "_forge",
        "_v",
        "-v",
    ] {
        if let Some(index) = lowercase.find(marker) {
            end = end.min(index);
        }
    }
    for (index, byte) in stem.bytes().enumerate() {
        if (byte == b'-' || byte == b'_')
            && stem
                .as_bytes()
                .get(index + 1)
                .is_some_and(u8::is_ascii_digit)
        {
            end = end.min(index);
        }
    }
    let project_name = stem[..end].trim_matches(['-', '_']);
    let mut queries = Vec::new();
    let lowercase = project_name.to_ascii_lowercase();
    if lowercase.starts_with("xaerominimap") {
        queries.push("Xaero's Minimap".to_string());
    } else if lowercase.starts_with("xaeroworldmap") {
        queries.push("Xaero's World Map".to_string());
    }

    let spaced = split_camel_case(project_name)
        .replace('-', " ")
        .replace('_', " ");
    if !spaced.is_empty() {
        queries.push(spaced);
    }
    if !project_name.is_empty() && !queries.iter().any(|query| query == project_name) {
        queries.push(project_name.to_string());
    }
    queries
}

fn split_camel_case(value: &str) -> String {
    let mut output = String::new();
    let characters = value.chars().collect::<Vec<_>>();
    for (index, character) in characters.iter().copied().enumerate() {
        if index > 0
            && character.is_ascii_uppercase()
            && (characters[index - 1].is_ascii_lowercase()
                || characters[index - 1].is_ascii_digit())
        {
            output.push(' ');
        }
        output.push(character);
    }
    output
}

fn normalized_project_title(value: &str) -> String {
    value
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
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
    fn resolves_project_search_terms_from_shared_filenames() {
        assert_eq!(
            project_search_queries("FallingTree-26.3-25.jar"),
            ["Falling Tree", "FallingTree"]
        );
        assert_eq!(
            project_search_queries("FreshAnimations_v1.11.2_26.1+.zip"),
            ["Fresh Animations", "FreshAnimations"]
        );
        assert_eq!(
            project_search_queries("InventoryProfilesNext-fabric-26.3-2.3.8.jar"),
            ["Inventory Profiles Next", "InventoryProfilesNext"]
        );
        assert_eq!(
            project_search_queries("libIPN-fabric-26.3-6.9.0.jar"),
            ["lib IPN", "libIPN"]
        );
        assert_eq!(
            project_search_queries("veinminer-fabric-2.14.1.jar"),
            ["veinminer"]
        );
        assert_eq!(
            project_search_queries("xaerominimap-fabric-26.3-26.6.2.jar"),
            ["Xaero's Minimap", "xaerominimap"]
        );
        assert_eq!(
            project_search_queries("xaeroworldmap-fabric-26.3-1.47.2.jar"),
            ["Xaero's World Map", "xaeroworldmap"]
        );
        assert_eq!(
            project_file_type("FreshAnimations.zip"),
            Some("resourcepack")
        );
        assert_eq!(project_file_type("veinminer.jar"), Some("mod"));
        assert!(validate_project_filename("../outside.jar").is_err());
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
