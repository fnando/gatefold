//! Hand-curated images. Empty marker files tell gatefold never to replace (or
//! archive) an existing image, even with `--replace-artist-images` /
//! `--replace-cover`; a missing one is still written, as on any run. A replace
//! run archives the artist image it would have written instead (dated, in
//! the folder's archive), so `gatefold restore` can bring it in. For artists
//! and albums whose art you picked yourself (small artists, a better scan than
//! Apple Music or the Cover Art Archive have, …).
//!
//! - `.gatefold-keep` keeps every image governed by its folder: in an artist
//!   folder, the artist images *and* the album covers below it; in an album
//!   folder, that album's cover.
//! - Without it, granular markers keep one kind each: `.gatefold-primary-keep`
//!   (`folder.jpg`), `.gatefold-backdrop-keep` (`backdrop.jpg`),
//!   `.gatefold-video-keep` (`backdrops/backdrop.mp4`), `.gatefold-logo-keep`
//!   (`logo.png`) and `.gatefold-cover-keep` (embedded covers + `cover.jpg`, in an
//!   album folder or any folder above it).
//!
//! Lyrics are never affected. `gatefold keep` writes these markers for you.

use crate::skip::{self, Managed};
use crate::writer::ArtistImage;
use anyhow::{Context, Result, bail};
use std::fs;
use std::path::{Path, PathBuf};

/// Keeps everything its folder governs.
pub const ALL: &str = ".gatefold-keep";
/// Keeps the album cover (embedded + `cover.jpg`) of this folder and those below.
pub const COVER: &str = ".gatefold-cover-keep";

/// Every artist file, for "is all of it kept?" checks.
pub const ARTIST_IMAGES: [ArtistImage; 4] = [
    ArtistImage::Avatar,
    ArtistImage::Backdrop,
    ArtistImage::Video,
    ArtistImage::Logo,
];

/// The granular marker for one artist file. Named after the archive folders
/// (`primary/`, `backdrops/`) and Jellyfin's image types, not the file names.
pub fn artist_marker(kind: ArtistImage) -> &'static str {
    match kind {
        ArtistImage::Avatar => ".gatefold-primary-keep",
        ArtistImage::Backdrop => ".gatefold-backdrop-keep",
        ArtistImage::Video => ".gatefold-video-keep",
        ArtistImage::Logo => ".gatefold-logo-keep",
    }
}

/// Where folder `dir`'s marker `name` is (see [`crate::store`]).
pub fn marker_path(dir: &Path, name: &str) -> PathBuf {
    crate::store::files_of(dir).join(name)
}

fn has(dir: &Path, marker: &str) -> bool {
    marker_path(dir, marker).is_file()
}

/// True when folder `dir` keeps everything it governs (`.gatefold-keep`).
pub fn keeps_all(dir: &Path) -> bool {
    has(dir, ALL)
}

/// True when folder `dir` keeps its covers (`.gatefold-keep` or
/// `.gatefold-cover-keep`).
pub fn keeps_cover(dir: &Path) -> bool {
    has(dir, ALL) || has(dir, COVER)
}

/// True when artist folder `dir` keeps its `kind` file as is.
pub fn artist_image(dir: &Path, kind: ArtistImage) -> bool {
    has(dir, ALL) || has(dir, artist_marker(kind))
}

/// True when artist folder `dir` keeps every artist file as is.
pub fn all_artist_images(dir: &Path) -> bool {
    ARTIST_IMAGES.iter().all(|kind| artist_image(dir, *kind))
}

/// True when the cover of the album in `album_dir` is kept as is: the album
/// folder, or any folder above it within the scan `root` (the artist folder),
/// holds `.gatefold-keep` or `.gatefold-cover-keep`.
pub fn cover(album_dir: &Path, root: &Path) -> bool {
    album_dir
        .ancestors()
        .take_while(|dir| dir.starts_with(root))
        .any(|dir| has(dir, ALL) || has(dir, COVER))
}

/// What writing a keep marker did.
#[derive(Debug, PartialEq, Eq)]
pub enum Marked {
    Created(PathBuf),
    AlreadyKept(PathBuf),
}

impl Marked {
    pub fn path(&self) -> &Path {
        match self {
            Marked::Created(p) | Marked::AlreadyKept(p) => p,
        }
    }
}

fn write_marker(dir: &Path, name: &str) -> Result<Marked> {
    let marker = marker_path(dir, name);
    if marker.is_file() {
        return Ok(Marked::AlreadyKept(marker));
    }
    if let Some(parent) = marker.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    fs::write(&marker, b"").with_context(|| format!("writing {}", marker.display()))?;
    Ok(Marked::Created(marker))
}

/// Keep artist folder `dir`'s `kind` file: write its granular marker.
pub fn mark_artist_image(dir: &Path, kind: ArtistImage) -> Result<Marked> {
    write_marker(dir, artist_marker(kind))
}

/// What `gatefold keep` did for one path.
#[derive(Debug, PartialEq, Eq)]
pub struct Kept {
    pub marker: Marked,
    /// A skip marker for the kept image's contents, removed: keeping it means
    /// you want it after all.
    pub unskipped: Option<PathBuf>,
    /// Granular keep markers `.gatefold-keep` made redundant, removed.
    pub replaced: Vec<PathBuf>,
}

/// `gatefold keep --dir <dir>`: write `.gatefold-keep`, keeping everything the
/// folder governs, and remove the folder's granular markers it replaces.
pub fn mark_dir(dir: &Path) -> Result<Kept> {
    crate::paths::require_dir(dir, Some("use --file to keep one image"))?;
    let marker = write_marker(dir, ALL)?;
    let mut replaced = Vec::new();
    for name in ARTIST_IMAGES.map(artist_marker).into_iter().chain([COVER]) {
        let path = marker_path(dir, name);
        if path.is_file() {
            fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            replaced.push(path);
        }
    }
    Ok(Kept {
        marker,
        unskipped: None,
        replaced,
    })
}

/// `gatefold keep --file <image>`: write the granular marker for the image's
/// kind, in the folder that governs it (`.gatefold-cover-keep` in the album
/// folder for `cover.*`, `.gatefold-video-keep` in the artist folder for
/// `backdrops/backdrop.mp4`, …).
pub fn mark_file(path: &Path) -> Result<Kept> {
    crate::paths::require_file(path, Some("use --dir to keep everything in a folder"))?;
    let Some((managed, dir)) = skip::classify(path) else {
        bail!(
            "{} is not an image gatefold writes (cover.jpg, folder.jpg, backdrop.jpg, \
             backdrops/backdrop.mp4 or logo.png); use --dir to keep everything in a folder",
            path.display()
        );
    };
    let marker = match managed {
        Managed::Cover => write_marker(&dir, COVER)?,
        Managed::Artist(kind) => mark_artist_image(&dir, kind)?,
    };
    Ok(Kept {
        marker,
        unskipped: skip::unmark(path)?,
        replaced: Vec::new(),
    })
}

/// Take back `gatefold keep --dir <dir>`: remove the folder's
/// `.gatefold-keep`. Returns the marker removed, `None` when there was none.
pub fn unmark_dir(dir: &Path) -> Result<Option<PathBuf>> {
    remove_marker(&marker_path(dir, ALL))
}

/// Take back `gatefold keep --file <image>`: remove the granular marker for
/// the image's kind. A `.gatefold-keep` in the folder still keeps it (see
/// [`unmark_dir`]). Returns the marker removed, `None` when there was none.
pub fn unmark_file(path: &Path) -> Result<Option<PathBuf>> {
    let Some((managed, dir)) = skip::classify(path) else {
        bail!("{} is not an image gatefold writes", path.display());
    };
    let marker = match managed {
        Managed::Cover => marker_path(&dir, COVER),
        Managed::Artist(kind) => marker_path(&dir, artist_marker(kind)),
    };
    remove_marker(&marker)
}

/// True when `path` (an image gatefold manages) is kept, by its own marker or
/// its folder's `.gatefold-keep`.
pub fn file_is_kept(path: &Path) -> bool {
    match skip::classify(path) {
        Some((Managed::Cover, dir)) => has(&dir, ALL) || has(&dir, COVER),
        Some((Managed::Artist(kind), dir)) => artist_image(&dir, kind),
        None => false,
    }
}

fn remove_marker(marker: &Path) -> Result<Option<PathBuf>> {
    match fs::remove_file(marker) {
        Ok(()) => Ok(Some(marker.to_path_buf())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("removing {}", marker.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeping_can_be_taken_back() {
        let dir = std::env::temp_dir().join(format!("gatefold-unkeep-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("backdrops")).unwrap();
        let logo = dir.join("logo.png");
        let video = dir.join("backdrops/backdrop.mp4");
        fs::write(&logo, b"logo").unwrap();
        fs::write(&video, b"video").unwrap();

        mark_file(&logo).unwrap();
        mark_file(&video).unwrap();
        assert!(file_is_kept(&logo) && file_is_kept(&video));
        assert_eq!(
            unmark_file(&logo).unwrap(),
            Some(marker_path(&dir, ".gatefold-logo-keep"))
        );
        assert_eq!(unmark_file(&logo).unwrap(), None);
        assert!(!file_is_kept(&logo));
        // The video's marker lives in the artist folder, not in backdrops/.
        assert_eq!(
            unmark_file(&video).unwrap(),
            Some(marker_path(&dir, ".gatefold-video-keep"))
        );

        mark_dir(&dir).unwrap();
        assert!(file_is_kept(&logo));
        assert_eq!(unmark_dir(&dir).unwrap(), Some(marker_path(&dir, ALL)));
        assert_eq!(unmark_dir(&dir).unwrap(), None);
        assert!(!file_is_kept(&logo));
        fs::remove_dir_all(&dir).unwrap();
    }
    use std::fs;
    use std::path::PathBuf;

    fn tree(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root =
            std::env::temp_dir().join(format!("gatefold-keep-{name}-{}", std::process::id()));
        let artist = root.join("Kemuri");
        let album = artist.join("1997 - Little Playmate");
        fs::create_dir_all(&album).unwrap();
        (root, artist, album)
    }

    #[test]
    fn nothing_is_kept_without_markers() {
        let (root, artist, album) = tree("none");
        assert!(ARTIST_IMAGES.iter().all(|k| !artist_image(&artist, *k)));
        assert!(!all_artist_images(&artist));
        assert!(!cover(&album, &root));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn keep_in_the_artist_folder_keeps_everything_below() {
        let (root, artist, album) = tree("all");
        crate::store::touch(&marker_path(&artist, ALL));
        assert!(all_artist_images(&artist));
        assert!(cover(&album, &root));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn granular_markers_keep_one_kind() {
        let (root, artist, album) = tree("granular");
        crate::store::touch(&marker_path(&artist, ".gatefold-primary-keep"));
        assert!(artist_image(&artist, ArtistImage::Avatar));
        assert!(!artist_image(&artist, ArtistImage::Backdrop));
        assert!(!artist_image(&artist, ArtistImage::Video));
        assert!(!artist_image(&artist, ArtistImage::Logo));
        assert!(!all_artist_images(&artist));
        assert!(!cover(&album, &root));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn cover_markers_apply_to_the_album_and_below_the_artist() {
        let (root, artist, album) = tree("cover");
        let other = artist.join("1998 - 77 Days");
        fs::create_dir_all(&other).unwrap();

        // In one album folder: only that album.
        crate::store::touch(&marker_path(&album, COVER));
        assert!(cover(&album, &root));
        assert!(!cover(&other, &root));
        assert!(!all_artist_images(&artist));

        // In the artist folder: every album, but not the artist images.
        crate::store::touch(&marker_path(&artist, COVER));
        assert!(cover(&other, &root));
        assert!(!artist_image(&artist, ArtistImage::Avatar));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn keeping_writes_the_marker_for_the_images_kind() {
        let (root, artist, album) = tree("mark");
        fs::create_dir_all(artist.join("backdrops")).unwrap();
        for file in ["folder.jpg", "backdrops/backdrop.mp4"] {
            fs::write(artist.join(file), file.as_bytes()).unwrap();
        }
        fs::write(album.join("cover.jpg"), b"scan").unwrap();

        let kept = mark_file(&artist.join("folder.jpg")).unwrap();
        assert_eq!(
            kept.marker,
            Marked::Created(marker_path(&artist, ".gatefold-primary-keep"))
        );
        assert_eq!(kept.unskipped, None);
        assert!(artist_image(&artist, ArtistImage::Avatar));
        assert!(!artist_image(&artist, ArtistImage::Backdrop));
        assert_eq!(
            mark_file(&artist.join("folder.jpg")).unwrap().marker,
            Marked::AlreadyKept(marker_path(&artist, ".gatefold-primary-keep"))
        );

        mark_file(&artist.join("backdrops/backdrop.mp4")).unwrap();
        assert!(marker_path(&artist, ".gatefold-video-keep").is_file());

        // Keeping a skipped cover takes the skip back.
        skip::mark(&album.join("cover.jpg")).unwrap();
        let kept = mark_file(&album.join("cover.jpg")).unwrap();
        assert_eq!(kept.marker, Marked::Created(marker_path(&album, COVER)));
        assert!(kept.unskipped.is_some());
        assert!(!skip::cover(&album));
        assert!(cover(&album, &root));

        // A folder keeps everything it governs, replacing its granular markers.
        let kept = mark_dir(&artist).unwrap();
        assert_eq!(kept.marker, Marked::Created(marker_path(&artist, ALL)));
        assert_eq!(
            kept.replaced,
            [
                marker_path(&artist, ".gatefold-primary-keep"),
                marker_path(&artist, ".gatefold-video-keep")
            ]
        );
        assert!(!marker_path(&artist, ".gatefold-primary-keep").exists());
        assert!(all_artist_images(&artist));
        assert!(cover(&album, &root), "the album's own marker stays");

        assert!(mark_file(&album.join("01. Song.flac")).is_err());
        assert!(mark_file(&artist).is_err(), "a folder needs --dir");
        assert!(
            mark_dir(&artist.join("folder.jpg")).is_err(),
            "a file needs --file"
        );
        fs::write(album.join("01. Song.flac"), b"x").unwrap();
        assert!(mark_file(&album.join("01. Song.flac")).is_err());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn markers_above_the_root_are_ignored() {
        let (root, artist, album) = tree("root");
        crate::store::touch(&marker_path(&root, ALL));
        // Scanning from the artist folder: the marker in its parent doesn't count.
        assert!(!cover(&album, &artist));
        fs::remove_dir_all(&root).unwrap();
    }
}
