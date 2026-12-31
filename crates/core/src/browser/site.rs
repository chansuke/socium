//! The workspace files a page may load, answered without a server: which
//! directory is the site, and what each URL below it gives (ADR 27).
use crate::settings::PathPatterns;
use crate::workspace::resolve_workspace_path;
use std::fs::Metadata;
use std::io::Read as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The origin the site has. `localhost` names are a secure context, so
/// pages get the same features as from a real development server.
pub(super) const ORIGIN: &str = "http://workspace.localhost";

/// Largest file a page is given.
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Never part of a site, also where the file tools read some of it.
const PRIVATE_DIRS: &[&str] = &[".git", ".socium"];

/// A directory of the workspace, as a web site.
#[derive(Debug, Clone)]
pub(super) struct Site {
    workspace: PathBuf,
    /// Inside `workspace`, without symlinks.
    root: PathBuf,
    sensitive: PathPatterns,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Answer {
    pub(super) status: u16,
    pub(super) content_type: &'static str,
    pub(super) body: Vec<u8>,
    /// The file the body is from.
    pub(super) file: Option<(PathBuf, FileVersion)>,
}

/// Tells a file from the same file after an edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FileVersion {
    modified: SystemTime,
    size: u64,
}

impl FileVersion {
    /// `None` for what is no regular file.
    pub(super) fn of(metadata: Metadata) -> Option<Self> {
        Some(Self {
            modified: metadata.modified().ok().filter(|_| metadata.is_file())?,
            size: metadata.len(),
        })
    }
}

impl Answer {
    fn refusal(status: u16, reason: &str) -> Self {
        Self {
            status,
            content_type: "text/plain; charset=utf-8",
            body: reason.as_bytes().to_vec(),
            file: None,
        }
    }
}

impl Site {
    pub(super) fn open(
        workspace: &Path,
        directory: &str,
        sensitive: &PathPatterns,
    ) -> Result<Self, String> {
        let workspace = workspace
            .canonicalize()
            .map_err(|err| format!("The workspace cannot be read: {err}"))?;
        let root = resolve_workspace_path(&workspace, directory).map_err(|err| err.to_string())?;
        if !root.is_dir() {
            return Err(format!("'{directory}' is not a directory"));
        }
        let site = Self {
            workspace,
            root,
            sensitive: sensitive.clone(),
        };
        if site.is_withheld(&site.root) {
            return Err(format!("'{directory}' is not shown to pages"));
        }
        Ok(site)
    }

    /// What `path`, the path of a URL, gives.
    pub(super) fn answer(&self, path: &str) -> Answer {
        let missing = || Answer::refusal(404, "Not found");
        let Some(path) = percent_decoded(path) else {
            return Answer::refusal(400, "Bad path");
        };
        let mut requested = self.root.join(path.trim_start_matches('/'));
        if path.ends_with('/') || path.is_empty() {
            requested.push("index.html");
        }
        let Some(file) = self.find(&requested) else {
            return missing();
        };
        match read(&file) {
            Ok(Some((body, version))) => Answer {
                status: 200,
                content_type: content_type(&file),
                body,
                file: Some((file, version)),
            },
            Ok(None) => Answer::refusal(413, "Too large, or not a regular file"),
            Err(_) => missing(),
        }
    }

    /// What the file at `path`, relative to the root, holds.
    pub(super) fn file(&self, path: &Path) -> Result<Vec<u8>, String> {
        let file = self
            .find(&self.root.join(path))
            .ok_or("there is no such file in the workspace, or it is kept from pages")?;
        match read(&file) {
            Ok(Some((body, _))) => Ok(body),
            Ok(None) => Err("it is too large, or not a regular file".into()),
            Err(err) => Err(err.to_string()),
        }
    }

    /// The file `requested` leads to, unless pages may not have it.
    fn find(&self, requested: &Path) -> Option<PathBuf> {
        // The name asked for counts as well as the file it leads to: a
        // link called `.env` is as private as one that points to it.
        let relative = requested.strip_prefix(&self.workspace).ok()?.to_str()?;
        let file = resolve_workspace_path(&self.workspace, relative).ok()?;
        let is_given = file.starts_with(&self.root)
            && !self.is_withheld(&file)
            && !self.is_withheld(requested)
            && !file.is_dir();
        is_given.then_some(file)
    }

    fn is_withheld(&self, path: &Path) -> bool {
        let Ok(relative) = path.strip_prefix(&self.workspace) else {
            return true;
        };
        let is_private = relative.components().any(|part| {
            PRIVATE_DIRS
                .iter()
                .any(|private| part.as_os_str() == *private)
        });
        // A name that is not UTF-8 cannot be compared with the patterns.
        is_private
            || relative
                .to_str()
                .is_none_or(|relative| self.sensitive.matches(relative))
    }
}

/// `None` for a file that is too large or is no regular file.
fn read(file: &Path) -> std::io::Result<Option<(Vec<u8>, FileVersion)>> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        // It was resolved already; a link put in its place is not followed,
        // and a FIFO does not hold up the browser.
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(file)?;
    // From before it is read, so an edit in between counts as one after it.
    let Some(version) = FileVersion::of(file.metadata()?) else {
        return Ok(None);
    };
    if version.size > MAX_FILE_BYTES {
        return Ok(None);
    }
    let mut body = Vec::new();
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut body)?;
    Ok((body.len() as u64 <= MAX_FILE_BYTES).then_some((body, version)))
}

/// `None` when an escape is broken or the result is not a usable name.
fn percent_decoded(path: &str) -> Option<String> {
    let mut decoded = Vec::with_capacity(path.len());
    let mut bytes = path.bytes();
    while let Some(byte) = bytes.next() {
        if byte != b'%' {
            decoded.push(byte);
            continue;
        }
        let digits = [bytes.next()?, bytes.next()?];
        if !digits.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        decoded.push(u8::from_str_radix(std::str::from_utf8(&digits).ok()?, 16).ok()?);
    }
    String::from_utf8(decoded)
        .ok()
        .filter(|path| !path.contains('\0'))
}

fn content_type(file: &Path) -> &'static str {
    let extension = file
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" | "webmanifest" => "application/json",
        "wasm" => "application/wasm",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "xml" => "application/xml",
        "txt" | "md" | "csv" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn workspace() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("dist/index.html", "home");
        write("dist/予定 表.js", "script");
        write("dist/.env", "KEY=1");
        write("dist/.git/config", "token");
        write("dist/.socium/scratch/note", "note");
        write("secret.txt", "outside the site");
        write(".env", "KEY=2");
        dir
    }

    fn site(dir: &Path) -> Site {
        let sensitive = PathPatterns::new(&[".env"]);
        Site::open(dir, "dist", &sensitive).unwrap()
    }

    #[test]
    fn it_gives_the_files_below_its_directory() {
        let dir = workspace();
        let site = site(dir.path());
        let home = site.answer("/");
        assert_eq!((home.status, home.body.as_slice()), (200, &b"home"[..]));
        assert_eq!(home.content_type, "text/html; charset=utf-8");

        let script = site.answer("/%E4%BA%88%E5%AE%9A%20%E8%A1%A8.js");
        assert_eq!(script.body, b"script");
        assert_eq!(script.content_type, "text/javascript; charset=utf-8");
        assert_eq!(site.answer("/none.js").status, 404);
        assert_eq!(site.answer("/%zz").status, 400);
    }

    #[test]
    fn it_keeps_back_what_lies_outside_or_is_private() {
        let dir = workspace();
        let dist = dir.path().join("dist");
        symlink(dir.path().join("secret.txt"), dist.join("up.txt")).unwrap();
        symlink(dir.path().join(".env"), dist.join("env.txt")).unwrap();
        symlink(dist.join(".env"), dist.join("near.txt")).unwrap();
        symlink("/etc/hostname", dist.join("host.txt")).unwrap();
        symlink(dist.join(".git"), dist.join("git")).unwrap();
        std::fs::create_dir(dist.join("folder")).unwrap();
        let site = site(dir.path());

        for path in [
            "/../secret.txt",
            "/%2e%2e/secret.txt",
            "/..%2fsecret.txt",
            "//etc/hostname",
            "/.env",
            "/%2eenv",
            "/.git/config",
            "/.socium/scratch/note",
            "/up.txt",
            "/env.txt",
            "/near.txt",
            "/host.txt",
            "/git/config",
            "/folder",
        ] {
            assert_eq!(site.answer(path).status, 404, "{path}");
        }
    }

    #[test]
    fn only_a_directory_of_the_workspace_is_a_site() {
        let dir = workspace();
        let none = PathPatterns::default();
        for directory in ["..", "/etc", "secret.txt", "dist/.git", ".git", "missing"] {
            assert!(Site::open(dir.path(), directory, &none).is_err());
        }
        assert!(Site::open(dir.path(), ".", &none).is_ok());
    }
}
