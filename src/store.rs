//! Where gatefold keeps its own files for a library folder: the archive
//! (replaced covers, lyrics and artist images), keep and skip markers, and
//! the `.sha256` digests of the images it wrote.
//!
//! They're stored outside the library, under the state dir. Each folder's
//! absolute path is mirrored below the store root, with its files in an
//! `@gatefold/` folder there (so they never mix with a subfolder's):
//!
//! ```text
//! <state_dir>/store/mnt/music/Artist/@gatefold/.gatefold-primary-keep
//! <state_dir>/store/mnt/music/Artist/@gatefold/folder.jpg.sha256
//! <state_dir>/store/mnt/music/Artist/@gatefold/archive/primary/folder-2026-12-11.jpg
//! <state_dir>/store/mnt/music/Artist/Album/@gatefold/archive/covers/cover-2026-12-11.jpg
//! ```
//!
//! A path map turns local prefixes into canonical ones first, so a library
//! mounted at `/Volumes/Music` on one machine and `/mnt/music` on another
//! shares one store.

use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

/// The folder holding one library folder's files.
pub const FOLDER_DIR: &str = "@gatefold";
/// The archive inside [`FOLDER_DIR`].
const ARCHIVE: &str = "archive";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Store {
    root: PathBuf,
    /// `(local, canonical)` path prefixes, longest local first.
    map: Vec<(PathBuf, PathBuf)>,
}

impl Store {
    /// The store at `root`, with `map` as `(local, canonical)` prefixes.
    /// Local prefixes that exist are resolved like the folders they're matched
    /// against.
    pub fn new(root: &Path, map: Vec<(PathBuf, PathBuf)>) -> Self {
        let mut map: Vec<(PathBuf, PathBuf)> = map
            .into_iter()
            .map(|(local, canonical)| (resolve(&local), canonical))
            .collect();
        map.sort_by_key(|(local, _)| std::cmp::Reverse(local.components().count()));
        Store {
            root: resolve(root),
            map,
        }
    }

    /// Where library folder `dir`'s markers and digests are.
    pub fn files_of(&self, dir: &Path) -> PathBuf {
        let canonical = rewrite(&resolve(dir), self.map.iter().map(|(l, c)| (l, c)));
        self.root.join(relative(&canonical)).join(FOLDER_DIR)
    }

    /// The archive folder of library folder `dir`.
    pub fn archive_of(&self, dir: &Path) -> PathBuf {
        self.files_of(dir).join(ARCHIVE)
    }

    /// The library folder whose archive folder is `archive` (as returned by
    /// [`Store::archive_of`]), or `None` when `archive` isn't one.
    pub fn folder_of(&self, archive: &Path) -> Option<PathBuf> {
        let files = archive.parent()?;
        if archive.file_name()? != ARCHIVE || files.file_name()? != FOLDER_DIR {
            return None;
        }
        let files = resolve(files);
        let canonical = Path::new("/").join(files.parent()?.strip_prefix(&self.root).ok()?);
        // Longest canonical prefix first, for the way back.
        let mut back: Vec<(&PathBuf, &PathBuf)> = self.map.iter().map(|(l, c)| (c, l)).collect();
        back.sort_by_key(|(c, _)| std::cmp::Reverse(c.components().count()));
        Some(rewrite(&canonical, back.into_iter()))
    }

    /// Where the `.sha256` digest of `file` goes: next to it for a file in the
    /// store (an archived one), else in its folder's store.
    pub fn digest_of(&self, file: &Path) -> PathBuf {
        let mut name = file.file_name().unwrap_or_default().to_os_string();
        name.push(".sha256");
        let dir = file.parent().unwrap_or_else(|| Path::new("."));
        if resolve(dir).starts_with(&self.root) {
            file.with_file_name(&name)
        } else {
            self.files_of(dir).join(&name)
        }
    }

    /// The store's root folder.
    pub fn root(&self) -> &Path {
        &self.root
    }
}

/// `path` with the first matching `from` prefix replaced by its `to`.
fn rewrite<'a>(path: &Path, pairs: impl Iterator<Item = (&'a PathBuf, &'a PathBuf)>) -> PathBuf {
    for (from, to) in pairs {
        if let Ok(rest) = path.strip_prefix(from) {
            return to.join(rest);
        }
    }
    path.to_path_buf()
}

/// `path` without its root (or Windows prefix), to join below another folder.
fn relative(path: &Path) -> PathBuf {
    path.components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .collect()
}

/// `path` with symlinks resolved when it exists (as the web UI sees the
/// library), else just made absolute.
fn resolve(path: &Path) -> PathBuf {
    std::fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

static STORE: OnceLock<Store> = OnceLock::new();

/// Set the store for this process. Later calls are ignored.
pub fn init(store: Store) {
    let _ = STORE.set(store);
}

/// The store set with [`init`]. Unit tests get one in the temp dir.
pub fn get() -> &'static Store {
    #[cfg(test)]
    {
        STORE.get_or_init(|| Store::new(&test_root(), Vec::new()))
    }
    #[cfg(not(test))]
    {
        STORE.get().expect("the store is set up at startup")
    }
}

/// Write an empty file at `path`, creating its folders (a marker, in tests).
#[cfg(test)]
pub fn touch(path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, b"").unwrap();
}

/// The store unit tests share: one per test process.
#[cfg(test)]
pub fn test_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!("gatefold-store-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&root);
    root
}

/// Where library folder `dir`'s markers and digests are, in this process's
/// store.
pub fn files_of(dir: &Path) -> PathBuf {
    get().files_of(dir)
}

/// The archive folder of library folder `dir`, in this process's store.
pub fn archive_of(dir: &Path) -> PathBuf {
    get().archive_of(dir)
}

/// The library folder whose archive folder is `archive`, in this process's
/// store.
pub fn folder_of(archive: &Path) -> Option<PathBuf> {
    get().folder_of(archive)
}

/// Where the `.sha256` digest of `file` goes, in this process's store.
pub fn digest_of(file: &Path) -> PathBuf {
    get().digest_of(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn central(map: &[(&str, &str)]) -> Store {
        Store {
            root: PathBuf::from("/state/store"),
            map: map
                .iter()
                .map(|(l, c)| (PathBuf::from(l), PathBuf::from(c)))
                .collect(),
        }
    }

    #[test]
    fn central_mirrors_the_absolute_path() {
        let layout = central(&[]);
        let dir = Path::new("/nonexistent-gf/Artist/Album");
        assert_eq!(
            layout.files_of(dir),
            Path::new("/state/store/nonexistent-gf/Artist/Album/@gatefold")
        );
        let archive = layout.archive_of(dir);
        assert_eq!(
            archive,
            Path::new("/state/store/nonexistent-gf/Artist/Album/@gatefold/archive")
        );
        assert_eq!(layout.folder_of(&archive).unwrap(), dir);
    }

    #[test]
    fn central_digests_go_to_the_store_unless_already_there() {
        let layout = central(&[]);
        assert_eq!(
            layout.digest_of(Path::new("/nonexistent-gf/Artist/folder.jpg")),
            Path::new("/state/store/nonexistent-gf/Artist/@gatefold/folder.jpg.sha256")
        );
        let archived = Path::new("/state/store/x/@gatefold/archive/primary/folder-2026-01-01.jpg");
        assert_eq!(
            layout.digest_of(archived),
            Path::new("/state/store/x/@gatefold/archive/primary/folder-2026-01-01.jpg.sha256")
        );
    }

    #[test]
    fn central_maps_local_prefixes_both_ways() {
        let layout = central(&[
            ("/Volumes/Music-gf", "/mnt/music"),
            ("/Volumes/Music-gf/Live", "/mnt/live"),
        ]);
        let archive = layout.archive_of(Path::new("/Volumes/Music-gf/Artist"));
        assert_eq!(
            archive,
            Path::new("/state/store/mnt/music/Artist/@gatefold/archive")
        );
        assert_eq!(
            layout.folder_of(&archive).unwrap(),
            Path::new("/Volumes/Music-gf/Artist")
        );
    }

    #[test]
    fn central_prefers_the_longest_prefix() {
        let layout = Store::new(
            Path::new("/state/store"),
            vec![
                ("/Volumes/Music-gf".into(), "/mnt/music".into()),
                ("/Volumes/Music-gf/Live".into(), "/mnt/live".into()),
            ],
        );
        let archive = layout.archive_of(Path::new("/Volumes/Music-gf/Live/Band"));
        assert_eq!(
            archive,
            Path::new("/state/store/mnt/live/Band/@gatefold/archive")
        );
        assert_eq!(
            layout.folder_of(&archive).unwrap(),
            Path::new("/Volumes/Music-gf/Live/Band")
        );
    }

    #[test]
    fn central_matches_whole_components_only() {
        let layout = central(&[("/Volumes/Music", "/mnt/music")]);
        assert_eq!(
            layout.files_of(Path::new("/Volumes/Musical/A")),
            Path::new("/state/store/Volumes/Musical/A/@gatefold")
        );
    }

    #[test]
    fn central_rejects_paths_outside_the_root() {
        let layout = central(&[]);
        assert_eq!(
            layout.folder_of(Path::new("/elsewhere/A/@gatefold/archive")),
            None
        );
        assert_eq!(
            layout.folder_of(Path::new("/state/store/A/@gatefold")),
            None
        );
        assert_eq!(layout.folder_of(Path::new("/state/store/A/archive")), None);
    }

    #[test]
    fn relative_folders_are_made_absolute() {
        let layout = central(&[]);
        let archive = layout.archive_of(Path::new("no-such-gf-dir/Album"));
        let expected = std::path::absolute("no-such-gf-dir/Album").unwrap();
        assert_eq!(layout.folder_of(&archive).unwrap(), expected);
    }
}
