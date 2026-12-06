//! Direct `/nix/store` path inspection.
//!
//! Exposes ls/read over an explicit absolute store path. Paths are resolved and
//! must stay under `/nix/store/`; binary files are refused with a size-annotated
//! error. No `nix` subprocess is required.

use std::fs::{self, File};
use std::io::{self, ErrorKind, Read};
use std::path::{Component, Path, PathBuf};

use crate::config::MAX_FILE_SIZE;
use crate::text::format_size;
use crate::tool_error::{ToolError, ToolResult, error};

const BINARY_SAMPLE_BYTES: usize = 8192;

pub(super) enum StorePathError {
    OutsideStore,
    Unavailable(io::Error),
}

/// Resolve an existing store child and return the path to use for I/O.
/// Canonicalization does not pin the resolved path's filesystem components.
pub(super) fn resolve_store_path(path: &Path) -> Result<PathBuf, StorePathError> {
    resolve_under(path, Path::new("/nix/store"))
}

fn resolve_under(path: &Path, root: &Path) -> Result<PathBuf, StorePathError> {
    let is_child = |path: &Path| path != root && path.starts_with(root);
    if !path.is_absolute() {
        return Err(StorePathError::OutsideStore);
    }
    match fs::canonicalize(path) {
        Ok(resolved) if is_child(&resolved) => Ok(resolved),
        Err(err)
            if err.kind() != ErrorKind::InvalidInput
                && is_child(path)
                && !path.components().any(|part| part == Component::ParentDir) =>
        {
            Err(StorePathError::Unavailable(err))
        }
        _ => Err(StorePathError::OutsideStore),
    }
}

fn resolve_query<'a>(query: &'a str, missing_label: &str) -> Result<(&'a str, PathBuf), ToolError> {
    let path = crate::text::strip(query);
    if path.is_empty() {
        return Err(error("Store path required (e.g., '/nix/store/<hash>-<name>')", "INVALID_PATH"));
    }
    if !path.starts_with('/') {
        return Err(error(format!("Absolute store path required, got {query:?}"), "INVALID_PATH"));
    }
    match resolve_store_path(Path::new(path)) {
        Ok(resolved) => Ok((path, resolved)),
        Err(StorePathError::OutsideStore) => {
            Err(error(format!("Invalid store path: must stay within /nix/store/, got {query:?}"), "INVALID_PATH"))
        }
        Err(StorePathError::Unavailable(err)) if err.kind() == ErrorKind::NotFound => {
            Err(error(format!("{missing_label} not found: {path}"), "NOT_FOUND"))
        }
        Err(StorePathError::Unavailable(err)) => Err(io_error(&err, path, "Cannot access path")),
    }
}

pub(super) fn io_error(err: &io::Error, subject: &str, prefix: &str) -> ToolError {
    match err.kind() {
        ErrorKind::PermissionDenied => error(format!("Permission denied: {subject}"), "PERMISSION_ERROR"),
        _ => error(format!("{prefix}: {err}"), "OS_ERROR"),
    }
}

/// A directory listing: sorted (dirs, files with sizes). A per-entry stat
/// failure keeps the entry with no size.
pub struct Listing {
    pub dirs: Vec<String>,
    pub files: Vec<(String, Option<u64>)>,
}

impl Listing {
    pub fn is_empty(&self) -> bool {
        self.dirs.is_empty() && self.files.is_empty()
    }

    pub(super) fn render(&self, label: &str, limit: usize) -> String {
        let (total_dirs, total_files) = (self.dirs.len(), self.files.len());
        let total = total_dirs + total_files;
        let shown = limit.min(total);
        let shown_dirs = self.dirs.iter().take(limit);
        let shown_files = self.files.iter().take(limit.saturating_sub(total_dirs));
        let mut header = format!("Contents of {label} ({total_dirs} dirs, {total_files} files):");
        if shown < total {
            header.push_str(&format!(" showing {shown} of {total}"));
        }
        let mut lines = vec![header, String::new()];
        lines.extend(shown_dirs.map(|name| format!("  {name}/")));
        lines.extend(shown_files.map(|(name, size)| match size {
            Some(size) => format!("  {name} ({})", format_size(*size)),
            None => format!("  {name}"),
        }));
        lines.join("\n")
    }
}

pub fn scan_directory(path: &Path) -> io::Result<Listing> {
    let mut listing = Listing { dirs: Vec::new(), files: Vec::new() };
    for entry in fs::read_dir(path)?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        match fs::metadata(entry.path()) {
            Ok(meta) if meta.is_dir() => listing.dirs.push(name),
            Ok(meta) => listing.files.push((name, Some(meta.len()))),
            Err(_) => listing.files.push((name, None)),
        }
    }
    listing.dirs.sort();
    listing.files.sort();
    Ok(listing)
}

/// List the contents of a directory inside `/nix/store`. `limit` caps the
/// entries printed, dirs first.
pub fn store_ls(query: &str, limit: usize) -> ToolResult {
    let (path, target) = resolve_query(query, "Path")?;
    let listing = scan_directory(&target).map_err(|err| match err.kind() {
        ErrorKind::NotADirectory => error(format!("Not a directory: {path}"), "NOT_DIRECTORY"),
        ErrorKind::NotFound => error(format!("Path not found: {path}"), "NOT_FOUND"),
        _ => io_error(&err, path, "Cannot list directory"),
    })?;
    if listing.is_empty() {
        return Ok(format!("Directory '{path}' is empty."));
    }
    Ok(listing.render(path, limit))
}

/// Why a text file could not be read.
pub enum ReadError {
    TooLarge(u64),
    Binary(u64),
    Access(io::Error),
    Read(io::Error),
}

/// A text file's size and decoded body. Size, sniff and read all use one
/// descriptor, so nothing can swap the file between the checks.
pub fn read_text(path: &Path) -> Result<(u64, String), ReadError> {
    let mut file = File::open(path).map_err(ReadError::Access)?;
    let size = file.metadata().map_err(ReadError::Access)?.len();
    if size > MAX_FILE_SIZE {
        return Err(ReadError::TooLarge(size));
    }
    let mut bytes = Vec::with_capacity(size as usize);
    file.by_ref().take(MAX_FILE_SIZE).read_to_end(&mut bytes).map_err(ReadError::Read)?;
    if bytes[..bytes.len().min(BINARY_SAMPLE_BYTES)].contains(&0) {
        return Err(ReadError::Binary(size));
    }
    // Text-mode semantics: universal newlines, undecodable bytes replaced.
    Ok((size, String::from_utf8_lossy(&bytes).replace("\r\n", "\n").replace('\r', "\n")))
}

/// `(shown lines, total lines)` for a decoded file.
pub fn limited_lines(text: &str, limit: usize) -> (Vec<String>, usize) {
    if text.is_empty() {
        return (Vec::new(), 0);
    }
    let all: Vec<&str> = text.strip_suffix('\n').unwrap_or(text).split('\n').collect();
    (all.iter().take(limit).map(|line| (*line).to_owned()).collect(), all.len())
}

/// The shared `File:`/`Size:` rendering of a read.
pub fn render_read(label: &str, size: u64, text: &str, limit: usize) -> String {
    let (lines, total) = limited_lines(text, limit);
    let mut out = vec![format!("File: {label}"), format!("Size: {}", format_size(size)), String::new()];
    if total > limit {
        out.push(format!("(Showing {limit} of {total} lines)"));
        out.push(String::new());
    }
    out.extend(lines);
    out.join("\n")
}

pub(super) fn too_large(size: u64) -> ToolError {
    error(format!("File too large: {} (max {})", format_size(size), format_size(MAX_FILE_SIZE)), "FILE_TOO_LARGE")
}

/// Read a text file inside `/nix/store` with a line limit.
pub fn store_read(query: &str, limit: usize) -> ToolResult {
    let (path, target) = resolve_query(query, "File")?;
    if target.is_dir() {
        return Err(error(format!("'{path}' is a directory. Use type='ls' to list contents."), "IS_DIRECTORY"));
    }
    match read_text(&target) {
        Ok((size, text)) => Ok(render_read(path, size, &text, limit)),
        Err(ReadError::TooLarge(size)) => Err(too_large(size)),
        Err(ReadError::Binary(size)) => {
            Err(error(format!("Binary file detected: {path} ({})", format_size(size)), "BINARY_FILE"))
        }
        Err(ReadError::Access(err)) if err.kind() == ErrorKind::NotFound => {
            Err(error(format!("File not found: {path}"), "NOT_FOUND"))
        }
        Err(ReadError::Access(err)) => Err(io_error(&err, path, "Cannot access file")),
        Err(ReadError::Read(err)) => Err(io_error(&err, path, "Cannot read file")),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Listing, ReadError, StorePathError, limited_lines, read_text, resolve_store_path, resolve_under, store_ls,
        store_read,
    };
    use crate::config::MAX_FILE_SIZE;
    use std::{fs, path::Path};

    #[test]
    fn store_root_and_invalid_paths_are_refused() {
        for path in ["/nix/store", "/etc/passwd", "/nix/store/a\0b"] {
            assert!(matches!(resolve_store_path(Path::new(path)), Err(StorePathError::OutsideStore)));
        }
        assert!(matches!(
            resolve_store_path(Path::new("/nix/store/doesnotexist")),
            Err(StorePathError::Unavailable(_))
        ));
    }

    #[test]
    fn query_errors_echo_repr() {
        let empty = store_ls("", 5);
        assert!(
            matches!(empty, Err(err) if err.to_string() == "Error (INVALID_PATH): Store path required (e.g., '/nix/store/<hash>-<name>')")
        );
        let relative = store_ls("rel", 5);
        assert!(
            matches!(relative, Err(err) if err.to_string() == r#"Error (INVALID_PATH): Absolute store path required, got "rel""#)
        );
        let missing = store_read("/nix/store/missing-x", 5);
        assert!(
            matches!(missing, Err(err) if err.to_string() == "Error (NOT_FOUND): File not found: /nix/store/missing-x")
        );
    }

    #[test]
    fn listing_limit_counts_files_after_directories() {
        let listing = Listing {
            dirs: vec!["abc".to_owned()],
            files: vec![("def".to_owned(), None), ("ghi".to_owned(), Some(4))],
        };
        assert_eq!(listing.render("foo", 2), "Contents of foo (1 dirs, 2 files): showing 2 of 3\n\n  abc/\n  def");
    }

    #[test]
    fn line_limits_follow_text_mode_counting() {
        assert_eq!(limited_lines("", 5), (vec![], 0));
        assert_eq!(limited_lines("a\n\n", 1), (vec!["a".to_owned()], 2));
        assert_eq!(limited_lines("a\nb", 5).1, 2);
    }

    #[test]
    fn crlf_and_invalid_utf8_decode_like_text_mode() {
        let dir = std::env::temp_dir().join(format!("mcp-nixos-store-{}", std::process::id()));
        fs::create_dir_all(&dir).ok();
        let dir = fs::canonicalize(dir).ok().unwrap_or_default();
        let file = dir.join("mixed.txt");
        fs::write(&file, b"a\r\nb\rc\xff\n").ok();
        let alias = dir.join("alias");
        std::os::unix::fs::symlink(&file, &alias).ok();
        let resolved = resolve_under(&alias, &dir).ok();
        assert_eq!(resolved.as_deref(), Some(file.as_path()));
        let (size, text) = resolved.and_then(|path| read_text(&path).ok()).unwrap_or_default();
        assert_eq!((size, text.as_str()), (8, "a\nb\nc\u{fffd}\n"));

        fs::write(&file, b"\x00binary").ok();
        assert!(matches!(read_text(&file), Err(ReadError::Binary(7))));
        fs::write(&file, vec![b'x'; MAX_FILE_SIZE as usize + 1]).ok();
        assert!(matches!(read_text(&file), Err(ReadError::TooLarge(_))));
        fs::remove_dir_all(&dir).ok();
    }
}
