//! Local flake inputs, via `nix flake archive` and direct store reads.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, Metadata};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{process::Command, sync::Mutex};

use super::store::{
    ReadError, StorePathError, io_error, read_text, render_read, resolve_store_path, scan_directory, too_large,
};
use crate::App;
use crate::config::MAX_FILE_SIZE;
use crate::text::{format_size, str_of, strings, strip, truthy};
use crate::tool_error::{ToolError, ToolResult, error};

const NIX_TIMEOUT: Duration = Duration::from_secs(60);
const ARCHIVE_CACHE_CAPACITY: usize = 32;

enum NixRunError {
    Missing,
    Failed(String),
}

/// The child is killed when the future is dropped, including on timeout or client cancellation.
async fn run_nix(args: &[&str], cwd: &Path) -> Result<String, NixRunError> {
    let child = Command::new("nix")
        .args(["--extra-experimental-features", "nix-command flakes"])
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(NIX_TIMEOUT, child).await {
        Err(_) => Err(NixRunError::Failed("Command timed out".to_owned())),
        Ok(Err(err)) if err.kind() == ErrorKind::NotFound => Err(NixRunError::Missing),
        Ok(Err(err)) => Err(NixRunError::Failed(err.to_string())),
        Ok(Ok(output)) if output.status.success() => Ok(String::from_utf8_lossy(&output.stdout).into_owned()),
        Ok(Ok(output)) => Err(NixRunError::Failed(String::from_utf8_lossy(&output.stderr).into_owned())),
    }
}

struct FlakeArchive {
    path: String,
    inputs: BTreeMap<String, String>,
}

impl FlakeArchive {
    async fn is_materialized(self: &Arc<Self>) -> Result<bool, ToolError> {
        let archive = self.clone();
        tokio::task::spawn_blocking(move || {
            Path::new(&archive.path).exists() && archive.inputs.values().all(|path| Path::new(path).exists())
        })
        .await
        .map_err(|err| error(err, "FLAKE_ERROR"))
    }
}

#[derive(PartialEq, Eq)]
struct FileStamp {
    modified: SystemTime,
    device: u64,
    inode: u64,
    size: u64,
}

impl FileStamp {
    fn from_metadata(metadata: Metadata) -> Option<Self> {
        metadata.is_file().then_some(Self {
            modified: metadata.modified().ok()?,
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.len(),
        })
    }
}

#[derive(PartialEq, Eq)]
struct ArchiveStamp {
    flake: FileStamp,
    lock: FileStamp,
}

impl ArchiveStamp {
    fn read(path: &Path) -> Option<Self> {
        let flake = FileStamp::from_metadata(fs::metadata(path.join("flake.nix")).ok()?)?;
        let lock = FileStamp::from_metadata(fs::metadata(path.join("flake.lock")).ok()?)?;
        Some(Self { flake, lock })
    }

    async fn for_dir(path: PathBuf) -> Result<Option<Self>, ToolError> {
        tokio::task::spawn_blocking(move || Self::read(&path)).await.map_err(|err| error(err, "FLAKE_ERROR"))
    }
}

type ArchiveSlot = Arc<Mutex<Option<(ArchiveStamp, Arc<FlakeArchive>)>>>;

#[derive(Default)]
pub(crate) struct FlakeArchiveCache {
    entries: Mutex<IndexMap<PathBuf, ArchiveSlot>>,
}

impl FlakeArchiveCache {
    async fn load(&self, flake_dir: &str) -> Result<Arc<FlakeArchive>, ToolError> {
        self.load_with(flake_dir, archive_flake).await
    }

    async fn load_with(
        &self,
        flake_dir: &str,
        archive: impl AsyncFnOnce(&Path) -> Result<FlakeArchive, ToolError>,
    ) -> Result<Arc<FlakeArchive>, ToolError> {
        let path = PathBuf::from(flake_dir);
        let path = tokio::task::spawn_blocking(move || {
            let canonical = fs::canonicalize(&path).map_err(|err| {
                error(format!("Cannot resolve flake directory {}: {err}", path.display()), "FLAKE_ERROR")
            })?;
            if !canonical.join("flake.nix").is_file() {
                return Err(error(
                    format!("Not a flake directory: {} (no flake.nix found)", path.display()),
                    "FLAKE_ERROR",
                ));
            }
            Ok(canonical)
        })
        .await
        .map_err(|err| error(err, "FLAKE_ERROR"))??;
        let slot = {
            let mut entries = self.entries.lock().await;
            if let Some(slot) = entries.get(&path) {
                slot.clone()
            } else {
                if entries.len() == ARCHIVE_CACHE_CAPACITY {
                    entries.shift_remove_index(0);
                }
                entries.entry(path.clone()).or_default().clone()
            }
        };
        let mut entry = slot.lock().await;
        let before = ArchiveStamp::for_dir(path.clone()).await?;
        if let Some((stamp, data)) = entry.as_ref()
            && before.as_ref() == Some(stamp)
            && data.is_materialized().await?
        {
            return Ok(data.clone());
        }
        *entry = None;
        let data = Arc::new(archive(&path).await?);
        if let Some(stamp) = before
            && ArchiveStamp::for_dir(path).await?.as_ref() == Some(&stamp)
        {
            *entry = Some((stamp, data.clone()));
        }
        Ok(data)
    }
}

async fn archive_flake(path: &Path) -> Result<FlakeArchive, ToolError> {
    let stdout = run_nix(&["flake", "archive", "--json", "--no-write-lock-file"], path).await.map_err(|failure| {
        let NixRunError::Failed(stderr) = failure else { return nix_missing() };
        let message = if stderr.to_lowercase().contains("experimental feature") {
            "Flakes not enabled. Enable with: nix-command flakes experimental features".to_owned()
        } else if stderr.contains("does not provide attribute") {
            format!("Invalid flake: {}", strip(&stderr))
        } else {
            format!("Failed to get flake inputs: {}", strip(&stderr))
        };
        error(message, "FLAKE_ERROR")
    })?;
    let data: Value = serde_json::from_str(&stdout)
        .map_err(|err| error(format!("Failed to parse flake archive output: {err}"), "FLAKE_ERROR"))?;
    let mut inputs = BTreeMap::new();
    flatten_inputs(&data, "", &mut inputs);
    let path = data.get("path").and_then(Value::as_str).map_or_else(|| path.display().to_string(), str::to_owned);
    Ok(FlakeArchive { path, inputs })
}

#[derive(Deserialize)]
struct LockFile {
    root: String,
    nodes: BTreeMap<String, LockNode>,
}

#[derive(Deserialize)]
struct LockNode {
    #[serde(default)]
    inputs: BTreeMap<String, LockInput>,
    locked: Option<Value>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum LockInput {
    Node(String),
    Follows(Vec<String>),
}

impl LockFile {
    fn resolve_from_root<'a>(
        &'a self,
        path: &[&str],
        active_follows: &mut HashSet<(&'a str, &'a str)>,
    ) -> Option<(Option<&'a LockInput>, &'a str)> {
        let mut node_id = self.root.as_str();
        let mut last_input = None;
        for name in path {
            let (key, input) = self.nodes.get(node_id)?.inputs.get_key_value(*name)?;
            last_input = Some(input);
            match input {
                LockInput::Node(target) => node_id = target,
                LockInput::Follows(target) => {
                    let edge = (node_id, key.as_str());
                    if active_follows.len() >= 128 || !active_follows.insert(edge) {
                        return None;
                    }
                    let target: Vec<&str> = target.iter().map(String::as_str).collect();
                    let followed_id = self.resolve_from_root(&target, active_follows);
                    active_follows.remove(&edge);
                    node_id = followed_id?.1;
                }
            }
        }
        Some((last_input, node_id))
    }

    fn lookup(&self, name: &str) -> Option<(&LockInput, &LockNode)> {
        let root = self.nodes.get(&self.root)?;
        let path: Vec<&str> = if root.inputs.contains_key(name) {
            vec![name]
        } else if name.contains('/') {
            name.split('/').collect()
        } else {
            name.split('.').collect()
        };
        let (input, node_id) = self.resolve_from_root(&path, &mut HashSet::new())?;
        Some((input?, self.nodes.get(node_id)?))
    }
}

async fn load_lock(flake_dir: &str) -> Result<LockFile, ToolError> {
    let path = Path::new(flake_dir).join("flake.lock");
    tokio::task::spawn_blocking(move || {
        let mut bytes = Vec::new();
        File::open(&path)
            .and_then(|file| file.take(MAX_FILE_SIZE + 1).read_to_end(&mut bytes))
            .map_err(|failure| error(format!("Cannot read {}: {failure}", path.display()), "FLAKE_ERROR"))?;
        if bytes.len() as u64 > MAX_FILE_SIZE {
            return Err(too_large(bytes.len() as u64));
        }
        let lock: LockFile = serde_json::from_slice(&bytes)
            .map_err(|failure| error(format!("Invalid {}: {failure}", path.display()), "FLAKE_ERROR"))?;
        if !lock.nodes.contains_key(&lock.root) {
            return Err(error("Missing root node in flake.lock", "FLAKE_ERROR"));
        }
        Ok(lock)
    })
    .await
    .map_err(|failure| error(failure, "FLAKE_ERROR"))?
}

fn pin_details(locked: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    let owner = str_of(locked, "owner");
    let repo = str_of(locked, "repo");
    let mut source = str_of(locked, "url");
    if source.is_empty() {
        source = str_of(locked, "path");
    }
    if !owner.is_empty() && !repo.is_empty() {
        lines.push(format!("Source: {owner}/{repo}"));
    } else if !source.is_empty() {
        lines.push(format!("Source: {source}"));
    }
    for (label, key) in [("Type", "type"), ("Lock revision", "rev"), ("NAR hash", "narHash"), ("Subdirectory", "dir")] {
        let value = str_of(locked, key);
        if !value.is_empty() {
            lines.push(format!("{label}: {value}"));
        }
    }
    lines
}

fn format_lock_input(lock: &LockFile, name: &str) -> ToolResult {
    let Some((input, node)) = lock.lookup(name) else {
        return Err(error(format!("Input '{name}' could not be resolved in flake.lock"), "NOT_FOUND"));
    };
    let mut lines = vec![format!("Input: {name}")];
    if let LockInput::Follows(path) = input {
        let shown = if path.is_empty() { "/".to_owned() } else { path.join("/") };
        lines.push(format!("Follows: {shown}"));
    }
    if let Some(locked) = &node.locked {
        lines.extend(pin_details(locked));
    }
    let names: Vec<&str> = node.inputs.keys().map(String::as_str).collect();
    if !names.is_empty() {
        lines.push(format!("Inputs: {}", names.join(", ")));
    }
    Ok(lines.join("\n"))
}

/// Inspect the local lock without evaluating the flake or materializing its inputs.
pub async fn flake_inputs_lock(flake_dir: &str, query: &str, limit: usize) -> ToolResult {
    let lock = load_lock(flake_dir).await?;
    if !query.is_empty() {
        return format_lock_input(&lock, query);
    }
    let root = &lock.nodes[&lock.root];
    let count = root.inputs.len();
    let mut lines = vec![format!("Locked flake inputs ({count} direct inputs)")];
    for name in root.inputs.keys().take(limit) {
        lines.push(format_lock_input(&lock, name)?);
    }
    if count > limit {
        lines.push(format!("... and {} more inputs", count - limit));
    }
    Ok(lines.join("\n\n"))
}

const PINNED_PACKAGE: &str = r#"
{ locked, directory, attrPath, system }:
let
  tree = builtins.fetchTree locked;
  source = tree.outPath + directory;
  pkgs = import source { inherit system; };
  select = value: name: if builtins.isAttrs value && builtins.hasAttr name value
    then builtins.getAttr name value else null;
  pkg = builtins.foldl' select pkgs attrPath;
  meta = pkg.meta or {};
  strings = value: builtins.filter builtins.isString
    (if builtins.isList value then value else [ value ]);
  licenseNames = value:
    if builtins.isList value then builtins.concatMap licenseNames value
    else if builtins.isAttrs value then strings (value.spdxId or (value.shortName or (value.fullName or null)))
    else strings value;
in
if pkg == null then null
else if !builtins.isAttrs pkg || (pkg.type or null) != "derivation" then { isPackage = false; }
else {
  isPackage = true;
  pname = pkg.pname or (builtins.parseDrvName pkg.name).name;
  version = pkg.version or (builtins.parseDrvName pkg.name).version;
  description = meta.description or null;
  homepage = strings (meta.homepage or null);
  mainProgram = meta.mainProgram or null;
  outputs = pkg.outputs or [];
  platforms = strings (meta.platforms or []);
  license = licenseNames (meta.license or null);
  sourceRevision = if ((builtins.readDir source).".git-revision" or null) == "regular"
    then builtins.readFile (source + "/.git-revision") else null;
  available = if pkgs ? lib.meta.availableOn && pkgs ? stdenv.hostPlatform
    then pkgs.lib.meta.availableOn pkgs.stdenv.hostPlatform pkg else null;
}
"#;

fn is_full_revision(revision: &str) -> bool {
    revision.len() == 40 && revision.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Call a Nix function with a locked source, an attribute path and a system.
/// Every value reaches Nix as JSON data, never as syntax.
pub(super) fn pinned_call(function: &str, locked: &Value, attr_path: &[&str], system: &str) -> ToolResult {
    let unsupported = || error("Expected a locked nixpkgs-compatible source with an immutable pin", "FLAKE_ERROR");
    let mut fetch_attrs = locked.as_object().cloned().ok_or_else(unsupported)?;
    let kind = str_of(locked, "type");
    let fixed_revision = is_full_revision(str_of(locked, "rev"));
    if kind == "path" && !Path::new(str_of(locked, "path")).is_absolute() {
        return Err(error("Relative path inputs require their parent source to resolve", "FLAKE_ERROR"));
    }
    if kind.is_empty() || kind == "indirect" || (str_of(locked, "narHash").is_empty() && !fixed_revision) {
        return Err(unsupported());
    }
    let directory = fetch_attrs.remove("dir").unwrap_or(Value::Null);
    let directory = match directory.as_str() {
        Some(dir) if !dir.is_empty() => {
            if !Path::new(dir).components().all(|part| matches!(part, Component::Normal(_))) {
                return Err(error("Invalid dir in locked flake input", "FLAKE_ERROR"));
            }
            format!("/{dir}")
        }
        _ => String::new(),
    };
    if !system.contains('-') || !system.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(error(
            "System required for source=pinned (e.g., x86_64-linux or aarch64-darwin)",
            "INVALID_FORMAT",
        ));
    }
    let args = json!({"locked": fetch_attrs, "directory": directory, "attrPath": attr_path, "system": system});
    let args = Value::String(args.to_string()).to_string().replace("${", "\\${");
    Ok(format!("({function}) (builtins.fromJSON {args})"))
}

fn package_expression(locked: &Value, attr: &str, system: &str) -> ToolResult {
    let attr_path: Vec<&str> = attr.split('.').collect();
    if attr_path.iter().any(|part| part.is_empty()) {
        return Err(error(
            "Expected an exact nixpkgs attribute such as hello or python3Packages.requests",
            "INVALID_FORMAT",
        ));
    }
    pinned_call(PINNED_PACKAGE, locked, &attr_path, system)
}

/// Read the pin of an input and evaluate the expression built from it.
pub(super) async fn eval_pinned(
    flake_dir: &str,
    input: &str,
    expression: impl FnOnce(&Value) -> ToolResult,
) -> Result<(Value, Value), ToolError> {
    let lock = load_lock(flake_dir).await?;
    let Some((_, node)) = lock.lookup(input) else {
        return Err(error(format!("Input '{input}' could not be resolved in flake.lock"), "NOT_FOUND"));
    };
    let Some(locked) = &node.locked else {
        return Err(error(format!("Input '{input}' has no locked source in flake.lock"), "FLAKE_ERROR"));
    };
    let expression = expression(locked)?;
    let output = run_nix(
        &[
            "eval",
            "--json",
            "--no-write-lock-file",
            "--option",
            "allow-import-from-derivation",
            "false",
            "--expr",
            &expression,
        ],
        Path::new(flake_dir),
    )
    .await
    .map_err(|failure| match failure {
        NixRunError::Missing => nix_missing(),
        NixRunError::Failed(stderr) => {
            error(format!("Could not evaluate pinned nixpkgs input '{input}': {}", strip(&stderr)), "FLAKE_ERROR")
        }
    })?;
    let data = serde_json::from_str(&output)
        .map_err(|failure| error(format!("Invalid data from nix eval: {failure}"), "FLAKE_ERROR"))?;
    Ok((data, locked.clone()))
}

/// Evaluate an exact package attribute from a nixpkgs-compatible locked input.
pub async fn pinned_info(flake_dir: &str, input: &str, attr: &str, system: &str) -> ToolResult {
    let (data, locked) = eval_pinned(flake_dir, input, |locked| package_expression(locked, attr, system)).await?;
    if data.is_null() {
        return Err(error(format!("Attribute '{attr}' not found in pinned input '{input}' for {system}"), "NOT_FOUND"));
    }
    if data.get("isPackage").and_then(Value::as_bool) != Some(true) {
        return Err(error(format!("Attribute '{attr}' in pinned input '{input}' is not a package"), "NOT_FOUND"));
    }
    Ok(format_pinned_package(&data, &locked, attr, input, system))
}

fn format_pinned_package(data: &Value, locked: &Value, attr: &str, input: &str, system: &str) -> String {
    let source_revision = strip(str_of(data, "sourceRevision"));
    let lock_revision = str_of(locked, "rev");
    let mut lines = Vec::new();
    if is_full_revision(source_revision)
        && is_full_revision(lock_revision)
        && !source_revision.eq_ignore_ascii_case(lock_revision)
    {
        lines.push(
            "WARNING: The evaluated source revision differs from the revision declared in flake.lock.".to_owned(),
        );
        lines.push(String::new());
    }
    lines.extend([
        format!("Package: {}", str_of(data, "pname")),
        format!("Attribute: {attr}"),
        format!("Version: {}", str_of(data, "version")),
        format!("Input: {input}"),
        format!("System: {system}"),
    ]);
    lines.extend(pin_details(locked));
    if is_full_revision(source_revision) {
        lines.push(format!("Source revision (.git-revision): {source_revision}"));
    }
    if let Some(available) = data.get("available").and_then(Value::as_bool) {
        lines.push(format!("Available on this system: {}", if available { "yes" } else { "no" }));
    }
    for (label, key) in [("Description", "description"), ("Main program", "mainProgram")] {
        let value = str_of(data, key);
        if !value.is_empty() {
            lines.push(format!("{label}: {value}"));
        }
    }
    for (label, key) in
        [("Homepage", "homepage"), ("Outputs", "outputs"), ("Platforms", "platforms"), ("License", "license")]
    {
        let values = strings(data.get(key));
        if !values.is_empty() {
            lines.push(format!("{label}: {}", values.join(", ")));
        }
    }
    lines.join("\n")
}

/// Flatten nested inputs: `flake-parts.nixpkgs-lib` -> store path.
pub fn flatten_inputs(data: &Value, prefix: &str, result: &mut BTreeMap<String, String>) {
    let Some(inputs) = data.get("inputs").and_then(Value::as_object) else {
        return;
    };
    for (name, info) in inputs {
        let full_name = if prefix.is_empty() { name.clone() } else { format!("{prefix}.{name}") };
        let store_path = str_of(info, "path");
        if !store_path.is_empty() {
            result.insert(full_name.clone(), store_path.to_owned());
        }
        if info.get("inputs").is_some_and(truthy) {
            flatten_inputs(info, &full_name, result);
        }
    }
}

fn missing_input(name: &str, inputs: &BTreeMap<String, String>) -> ToolError {
    let available: Vec<&str> = inputs.keys().take(10).map(String::as_str).collect();
    let more = if inputs.len() > 10 { format!(" ... and {} more", inputs.len() - 10) } else { String::new() };
    error(format!("Input '{name}' not found. Available: {}{more}", available.join(", ")), "NOT_FOUND")
}

fn nix_missing() -> ToolError {
    error("Nix is not installed or not in PATH", "NIX_NOT_FOUND")
}

/// List all flake inputs with their store paths.
pub async fn flake_inputs_list(app: &App, flake_dir: &str) -> ToolResult {
    let archive = app.caches.flake_archives.load(flake_dir).await?;
    if archive.inputs.is_empty() {
        return Ok("No inputs found for this flake.".to_owned());
    }
    let mut lines = vec![
        format!("Flake inputs ({} found):", archive.inputs.len()),
        format!("Flake path: {}", archive.path),
        String::new(),
    ];
    for (name, store_path) in &archive.inputs {
        lines.push(format!("* {name}"));
        lines.push(format!("  {store_path}"));
        lines.push(String::new());
    }
    Ok(strip(&lines.join("\n")).to_owned())
}

fn resolve_target(
    store_path: &str,
    input_name: &str,
    subpath: &str,
    missing_label: &str,
) -> Result<PathBuf, ToolError> {
    let target = Path::new(store_path).join(subpath);
    match resolve_store_path(&target) {
        Ok(resolved) => Ok(resolved),
        Err(StorePathError::OutsideStore) => Err(error("Invalid path: must stay within /nix/store/", "SECURITY_ERROR")),
        Err(StorePathError::Unavailable(err)) if err.kind() == ErrorKind::NotFound => {
            Err(error(format!("{missing_label} not found: {subpath} in {input_name}"), "NOT_FOUND"))
        }
        Err(StorePathError::Unavailable(err)) => Err(io_error(&err, subpath, "Cannot access path")),
    }
}

fn ls_target(store_path: &str, input_name: &str, subpath: &str, limit: usize) -> ToolResult {
    let shown = if subpath.is_empty() { "/" } else { subpath };
    let target = resolve_target(store_path, input_name, subpath, "Path")?;
    let listing = scan_directory(&target).map_err(|err| match err.kind() {
        ErrorKind::NotADirectory => error(format!("Not a directory: {shown} in {input_name}"), "NOT_DIRECTORY"),
        ErrorKind::NotFound => error(format!("Path not found: {shown} in {input_name}"), "NOT_FOUND"),
        _ => io_error(&err, shown, "Cannot list directory"),
    })?;
    if listing.is_empty() {
        return Ok(format!("Directory '{shown}' in {input_name} is empty."));
    }
    let label = if subpath.is_empty() { input_name.to_owned() } else { format!("{input_name}:{subpath}") };
    Ok(listing.render(&label, limit))
}

/// List directory contents within a flake input (`input` or `input:subpath`).
pub async fn flake_inputs_ls(app: &App, flake_dir: &str, query: &str, limit: usize) -> ToolResult {
    let (input_name, subpath) = query.split_once(':').unwrap_or((query, ""));
    with_input_path(app, flake_dir, input_name, subpath.trim_start_matches('/'), limit, ls_target).await
}

fn read_target(store_path: &str, input_name: &str, file_path: &str, limit: usize) -> ToolResult {
    let target = resolve_target(store_path, input_name, file_path, "File")?;
    if target.is_dir() {
        return Err(error(format!("'{file_path}' is a directory. Use type='ls' to list contents."), "IS_DIRECTORY"));
    }
    match read_text(&target) {
        Ok((size, text)) => Ok(render_read(&format!("{input_name}:{file_path}"), size, &text, limit)),
        Err(ReadError::TooLarge(size)) => Err(too_large(size)),
        Err(ReadError::Binary(size)) => {
            Err(error(format!("Binary file detected: {file_path} ({})", format_size(size)), "BINARY_FILE"))
        }
        Err(ReadError::Access(err)) if err.kind() == ErrorKind::NotFound => {
            Err(error(format!("File not found: {file_path} in {input_name}"), "NOT_FOUND"))
        }
        Err(ReadError::Access(err)) => Err(io_error(&err, file_path, "Cannot access file")),
        Err(ReadError::Read(err)) => Err(io_error(&err, file_path, "Cannot read file")),
    }
}

/// Read a file from a flake input (`input:path/to/file`).
pub async fn flake_inputs_read(app: &App, flake_dir: &str, query: &str, limit: usize) -> ToolResult {
    let Some((input_name, file_path)) = query.split_once(':') else {
        return Err(error("Read requires 'input:path' format (e.g., 'nixpkgs:flake.nix')", "INVALID_FORMAT"));
    };
    let file_path = file_path.trim_start_matches('/');
    if file_path.is_empty() {
        return Err(error("File path required (e.g., 'nixpkgs:flake.nix')", "INVALID_FORMAT"));
    }
    with_input_path(app, flake_dir, input_name, file_path, limit, read_target).await
}

async fn with_input_path(
    app: &App,
    flake_dir: &str,
    name: &str,
    path: &str,
    limit: usize,
    inspect: fn(&str, &str, &str, usize) -> ToolResult,
) -> ToolResult {
    let archive = app.caches.flake_archives.load(flake_dir).await?;
    let store_path = archive.inputs.get(name).ok_or_else(|| missing_input(name, &archive.inputs))?.clone();
    let (name, path) = (name.to_owned(), path.to_owned());
    tokio::task::spawn_blocking(move || inspect(&store_path, &name, &path, limit))
        .await
        .map_err(|failure| error(failure, "OS_ERROR"))?
}

#[cfg(test)]
mod tests {
    use super::{
        FlakeArchive, FlakeArchiveCache, LockFile, flatten_inputs, format_lock_input, format_pinned_package, ls_target,
        missing_input, package_expression,
    };
    use crate::text::str_of;
    use crate::tool_error::{ToolError, error};
    use serde_json::json;
    use std::{
        collections::BTreeMap,
        fs,
        path::{Path, PathBuf},
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Result<Self, Box<dyn std::error::Error>> {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let scratch = loop {
                let id = NEXT.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!("mcp-nixos-archive-{}-{id}", std::process::id()));
                match fs::create_dir(&path) {
                    Ok(()) => break Self(path),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(error.into()),
                }
            };
            fs::write(scratch.0.join("flake.nix"), "{ outputs = _: {}; }")?;
            Ok(scratch)
        }

        fn path(&self) -> Result<&str, &'static str> {
            self.0.to_str().ok_or("non-UTF8 scratch path")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    async fn archive_stub(path: &Path) -> Result<FlakeArchive, ToolError> {
        Ok(FlakeArchive { path: path.display().to_string(), inputs: BTreeMap::new() })
    }

    #[tokio::test]
    async fn cache_reuses_a_canonical_directory_until_the_lock_changes() -> Result<(), Box<dyn std::error::Error>> {
        let scratch = Scratch::new()?;
        let flake = scratch.path()?;
        let alias = scratch.0.join("alias");
        std::os::unix::fs::symlink(&scratch.0, &alias)?;
        let alias = alias.to_str().ok_or("non-UTF8 alias")?;
        let cache = FlakeArchiveCache::default();
        let unlocked = cache.load_with(flake, archive_stub).await?;
        let still_unlocked = cache.load_with(alias, archive_stub).await?;
        assert!(!Arc::ptr_eq(&unlocked, &still_unlocked));

        let lock = scratch.0.join("flake.lock");
        fs::write(&lock, "first lock")?;
        let locked = cache.load_with(alias, archive_stub).await?;
        assert!(!Arc::ptr_eq(&unlocked, &locked));
        let same = cache.load_with(flake, archive_stub).await?;
        assert!(Arc::ptr_eq(&locked, &same));

        fs::write(&lock, "updated longer lock")?;
        let updated = cache.load_with(flake, archive_stub).await?;
        assert!(!Arc::ptr_eq(&locked, &updated));
        fs::remove_file(lock)?;
        let unlocked_again = cache.load_with(flake, archive_stub).await?;
        assert!(!Arc::ptr_eq(&updated, &unlocked_again));
        Ok(())
    }

    #[tokio::test]
    async fn cache_rearchives_if_an_input_path_disappears() -> Result<(), Box<dyn std::error::Error>> {
        let scratch = Scratch::new()?;
        let flake = scratch.path()?;
        fs::write(scratch.0.join("flake.lock"), "lock")?;
        let input = scratch.0.join("input");
        fs::create_dir(&input)?;
        let cache = FlakeArchiveCache::default();
        let first = cache
            .load_with(flake, async |path| {
                Ok(FlakeArchive {
                    path: path.display().to_string(),
                    inputs: BTreeMap::from([("example".to_owned(), input.display().to_string())]),
                })
            })
            .await?;
        let same = cache.load_with(flake, archive_stub).await?;
        assert!(Arc::ptr_eq(&first, &same));
        fs::remove_dir(input)?;
        let refreshed = cache.load_with(flake, archive_stub).await?;
        assert!(!Arc::ptr_eq(&same, &refreshed));
        Ok(())
    }

    #[tokio::test]
    async fn archive_errors_and_cancellations_do_not_poison_cache() -> Result<(), Box<dyn std::error::Error>> {
        let scratch = Scratch::new()?;
        let flake = scratch.path()?;
        fs::write(scratch.0.join("flake.lock"), "lock")?;
        let cache = FlakeArchiveCache::default();
        let failure = cache.load_with(flake, async |_| Err(error("test error", "FLAKE_ERROR"))).await;
        assert!(failure.is_err());

        let (ready, started) = tokio::sync::oneshot::channel();
        let abandoned = cache.load_with(flake, async |_| {
            ready.send(()).map_err(|()| error("loader was not observed", "FLAKE_ERROR"))?;
            std::future::pending().await
        });
        let mut abandoned = Box::pin(abandoned);
        tokio::select! {
            result = &mut abandoned => return Err(result.err().ok_or("loader unexpectedly succeeded")?.into()),
            reached = started => reached?,
        }
        drop(abandoned);

        let archive = cache.load_with(flake, archive_stub).await?;
        let same = cache.load_with(flake, archive_stub).await?;
        assert!(Arc::ptr_eq(&archive, &same));
        Ok(())
    }

    fn lock_fixture() -> Result<LockFile, serde_json::Error> {
        serde_json::from_value(json!({"root": "root", "nodes": {
            "root": {"inputs": {"pkgs": "nixpkgs", "parts": "parts", "alias": ["parts", "nixpkgs"], "cycle": ["cycle"]}},
            "parts": {"inputs": {"nixpkgs": ["pkgs"]}, "locked": {"type": "github"}},
            "nixpkgs": {"locked": {"type": "github", "owner": "NixOS", "repo": "nixpkgs", "rev": "7".repeat(40)}}
        }}))
    }

    #[test]
    fn lock_follows_resolution_uses_root_paths() -> Result<(), Box<dyn std::error::Error>> {
        let lock = lock_fixture()?;
        for key in ["parts/nixpkgs", "parts.nixpkgs", "alias"] {
            let (_, node) = lock.lookup(key).ok_or_else(|| format!("missing input {key}"))?;
            let locked = node.locked.as_ref().ok_or_else(|| format!("missing pin for {key}"))?;
            assert_eq!(str_of(locked, "rev"), "7".repeat(40));
        }
        assert!(lock.lookup("cycle").is_none());
        assert!(lock.lookup("parts/missing").is_none());
        assert!(format_lock_input(&lock, "alias")?.contains("Follows: parts/nixpkgs"));
        Ok(())
    }

    #[test]
    fn pinned_expression_takes_the_locked_source_and_quotes_attr_as_data() -> Result<(), Box<dyn std::error::Error>> {
        let lock = lock_fixture()?;
        let (_, node) = lock.lookup("alias").ok_or("missing alias")?;
        let locked = node.locked.as_ref().ok_or("missing alias pin")?;
        let expression = package_expression(locked, "python3Packages.${literal}", "aarch64-linux")?;
        assert!(expression.contains(r#"\"attrPath\":[\"python3Packages\",\"\${literal}\"]"#));
        assert!(expression.contains(&"7".repeat(40)));
        assert!(expression.contains(r#"\"system\":\"aarch64-linux\""#));
        assert!(package_expression(locked, "python3Packages.", "aarch64-linux").is_err());
        assert!(package_expression(&json!({"type": "github", "ref": "master"}), "hello", "x86_64-linux").is_err());
        Ok(())
    }

    #[test]
    fn pinned_package_flags_a_different_full_source_revision_with_the_same_prefix() {
        let lock_rev = format!("0123456789ab{}", "c".repeat(28));
        let source_rev = format!("0123456789ab{}", "d".repeat(28));
        let locked = json!({"type":"tarball", "rev":lock_rev});
        let data = json!({"pname":"hello", "version":"1.0", "sourceRevision":format!("{source_rev}\n")});
        let text = format_pinned_package(&data, &locked, "hello", "nixpkgs", "x86_64-linux");
        assert!(text.starts_with("WARNING: The evaluated source revision differs"), "{text}");
        assert!(text.contains(&format!("Lock revision: {lock_rev}\n")), "{text}");
        assert!(text.contains(&format!("Source revision (.git-revision): {source_rev}")), "{text}");

        let data = json!({"pname":"hello", "version":"1.0", "sourceRevision":"0123456789ab"});
        let text = format_pinned_package(&data, &locked, "hello", "nixpkgs", "x86_64-linux");
        assert!(!text.contains("WARNING") && !text.contains("Source revision"), "{text}");
    }

    #[test]
    fn nested_inputs_flatten_with_dotted_names() {
        let data = json!({"inputs": {
            "nixpkgs": {"path": "/nix/store/a"},
            "parts": {"path": "/nix/store/b", "inputs": {"lib": {"path": "/nix/store/c", "inputs": {}}}},
            "empty": {"path": ""}
        }});
        let mut inputs = BTreeMap::new();
        flatten_inputs(&data, "", &mut inputs);
        assert_eq!(inputs.len(), 3);
        assert_eq!(inputs["parts.lib"], "/nix/store/c");
    }

    #[test]
    fn missing_input_lists_ten_then_counts() {
        let inputs: BTreeMap<String, String> = (0..12).map(|i| (format!("i{i:02}"), String::new())).collect();
        assert!(missing_input("x", &inputs).to_string().ends_with("i09 ... and 2 more"));
    }

    #[test]
    fn listing_requires_a_store_path() {
        let result = ls_target("/tmp/ordinary-directory", "x", "", 5);
        assert!(
            matches!(result, Err(err) if err.to_string() == "Error (SECURITY_ERROR): Invalid path: must stay within /nix/store/")
        );
    }
}
