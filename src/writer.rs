use crate::backup::Backup;
use crate::revision::{self, Archived, Revisions};
use crate::state::{CachedArt, digest_bytes};
use crate::{scanner, verify};
use anyhow::{Context, Result, bail};
use lofty::config::WriteOptions;
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::prelude::*;
use lofty::read_from_path;
use lofty::tag::{ItemKey, Tag};
use std::fs;
use std::path::{Path, PathBuf};

/// Cover-art sidecar filenames we treat as "already present" in an album folder.
/// `folder.jpg` is also the artist image name, which is why artist images are only
/// ever written to folders that hold no audio (see `artist::find_artist_folder`).
const COVER_FILENAMES: &[&str] = &[
    "cover.jpg",
    "cover.jpeg",
    "cover.png",
    "folder.jpg",
    "folder.png",
];

/// An album folder's animated cover (Apple Music's square motion artwork).
/// Jellyfin's music libraries index no video files, so it's never taken for a
/// track there; gatefold's own scan skips it by name (see `scanner::is_audio`).
pub const COVER_VIDEO: &str = "cover.mp4";

/// Where the oldest versions archived (`primary/`, `backdrops/`, `logos/` in
/// the artist folder itself), with the stem of the files archived there and
/// their subfolder in the artist folder's archive now.
const LEGACY_ARCHIVES: [(&str, &str); 3] = [
    ("primary", "folder"),
    ("backdrops", "backdrop"),
    ("logos", "logo"),
];

/// The artist files written into an artist folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtistImage {
    /// Square primary image, `folder.jpg`.
    Avatar,
    /// Wide background, `backdrop.jpg`.
    Backdrop,
    /// Motion background, `backdrops/backdrop.mp4` (Jellyfin's theme-video folder,
    /// which keeps the video out of the music scan).
    Video,
    /// Transparent wordmark, `logo.png`.
    Logo,
}

impl ArtistImage {
    pub fn stem(self) -> &'static str {
        match self {
            ArtistImage::Avatar => "folder",
            ArtistImage::Backdrop | ArtistImage::Video => "backdrop",
            ArtistImage::Logo => "logo",
        }
    }

    /// Filenames that count as this file already being present.
    pub fn names(self) -> &'static [&'static str] {
        match self {
            ArtistImage::Avatar => &["folder.jpg", "folder.jpeg", "folder.png"],
            ArtistImage::Backdrop => &["backdrop.jpg", "backdrop.jpeg", "backdrop.png"],
            ArtistImage::Video => &[
                "backdrop.mp4",
                "backdrop.m4v",
                "backdrop.mov",
                "backdrop.webm",
            ],
            ArtistImage::Logo => &["logo.png", "logo.jpg", "logo.jpeg"],
        }
    }

    /// Subfolder of the artist folder this file lives in, if not the folder itself.
    fn subdir(self) -> Option<&'static str> {
        match self {
            ArtistImage::Avatar | ArtistImage::Backdrop | ArtistImage::Logo => None,
            ArtistImage::Video => Some("backdrops"),
        }
    }

    /// Folder of the artist folder `dir` that keeps replaced versions of this
    /// file: the archive's `primary/`, `backdrops/` or `logos/`.
    pub fn archive_dir(self, dir: &Path) -> PathBuf {
        let sub = match self {
            ArtistImage::Avatar => "primary",
            ArtistImage::Backdrop | ArtistImage::Video => "backdrops",
            ArtistImage::Logo => "logos",
        };
        crate::store::archive_of(dir).join(sub)
    }

    /// Where this file goes, relative to the artist folder (for logs).
    pub fn label(self, ext: &str) -> String {
        match self.subdir() {
            Some(sub) => format!("{sub}/{}.{ext}", self.stem()),
            None => format!("{}.{ext}", self.stem()),
        }
    }

    /// The folder this file is written into, under the artist folder `dir`.
    pub fn target_dir(self, dir: &Path) -> PathBuf {
        self.subdir()
            .map_or_else(|| dir.to_path_buf(), |sub| dir.join(sub))
    }

    /// The existing file for this image under artist folder `dir`, if any.
    pub fn existing(self, dir: &Path) -> Option<PathBuf> {
        let target = self.target_dir(dir);
        self.names()
            .iter()
            .find_map(|name| crate::paths::find_ignoring_case(&target, name))
    }
}

/// The result of attempting to write a tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Write {
    /// Left untouched (already present and not replacing, or identical value).
    Skipped,
    /// Written where nothing was present before.
    Created,
    /// An existing, differing value was overwritten (its previous value backed up).
    Replaced,
}

impl Write {
    pub fn happened(self) -> bool {
        !matches!(self, Write::Skipped)
    }

    /// `Replaced` when there was a previous value, else `Created`.
    fn of(replaced: bool) -> Self {
        if replaced {
            Write::Replaced
        } else {
            Write::Created
        }
    }
}

/// True when a lyrics value (synced or unsynced) is already present and non-empty.
pub fn tag_has_lyrics(tag: &Tag) -> bool {
    [ItemKey::UnsyncLyrics, ItemKey::Lyrics]
        .into_iter()
        .filter_map(|key| tag.get_string(key))
        .any(|s| !s.trim().is_empty())
}

/// True when the tag already embeds a front-cover picture.
pub fn tag_has_front_cover(tag: &Tag) -> bool {
    tag.pictures()
        .iter()
        .any(|p| p.pic_type() == PictureType::CoverFront)
}

/// The larger side, in pixels, of the embedded front cover, when its header
/// can be read (JPEG or PNG).
pub fn front_cover_px(tag: &Tag) -> Option<u32> {
    tag.pictures()
        .iter()
        .find(|p| p.pic_type() == PictureType::CoverFront)
        .and_then(|p| crate::imagesize::largest_side(p.data()))
}

/// True when the folder already contains a recognized cover-art image.
pub fn folder_has_cover(dir: &Path) -> bool {
    COVER_FILENAMES
        .iter()
        .any(|name| crate::paths::find_ignoring_case(dir, name).is_some())
}

/// The album folder's animated cover, whatever the case of its name.
pub fn existing_cover_video(dir: &Path) -> Option<PathBuf> {
    crate::paths::find_ignoring_case(dir, COVER_VIDEO)
}

/// Where a folder's replaced `.lrc` files go: its archive's `lyrics/` (see
/// [`crate::store`]).
pub fn lyrics_archive_dir(dir: &Path) -> PathBuf {
    crate::store::archive_of(dir).join("lyrics")
}

/// Where a folder's replaced covers go: its archive's `covers/`, dated, where
/// the web UI restores them from (an upload archives there too).
pub fn covers_archive_dir(dir: &Path) -> PathBuf {
    crate::store::archive_of(dir).join("covers")
}

/// Whether the `.lrc` at `lrc` holds no timed line: plain lyrics where synced
/// ones belong (or nothing). One that can't be read as text counts as synced,
/// so it's left alone.
pub fn lrc_is_unsynced(lrc: &Path) -> bool {
    fs::read_to_string(lrc).is_ok_and(|text| !text.lines().any(is_timed_line))
}

/// True when `text` has a timed line: synced lyrics, for an `.lrc`.
pub fn has_timestamps(text: &str) -> bool {
    text.lines().any(is_timed_line)
}

/// Synced lyrics as plain text: the `[mm:ss.xx]` stamps and `[ar:…]` style
/// header lines dropped.
pub fn plain_lyrics(text: &str) -> String {
    let mut lines = Vec::new();
    for line in text.lines() {
        let mut rest = line.trim_start();
        let mut tagged = false;
        while let Some(after) = rest.strip_prefix('[') {
            let Some(end) = after.find(']') else { break };
            tagged = true;
            rest = after[end + 1..].trim_start();
        }
        if tagged && rest.is_empty() && !is_timed_line(line) {
            continue; // `[ar:Artist]` and other headers
        }
        lines.push(rest.trim_end());
    }
    lines.join("\n").trim().to_string()
}

/// `[mm:ss]`, `[mm:ss.xx]` or `[mm:ss:xx]` at the start of the line.
fn is_timed_line(line: &str) -> bool {
    let Some(rest) = line.trim_start().strip_prefix('[') else {
        return false;
    };
    let minutes = rest.bytes().take_while(u8::is_ascii_digit).count();
    let rest = &rest[minutes..];
    minutes > 0
        && rest.len() > 3
        && rest.as_bytes()[0] == b':'
        && rest.as_bytes()[1..3].iter().all(u8::is_ascii_digit)
        && matches!(rest.as_bytes()[3], b']' | b'.' | b':')
}

/// Write `synced` lyrics to `<stem>.lrc` next to the track. An existing file is
/// kept, unless it has no timestamps ([`lrc_is_unsynced`]): then it's moved
/// into the folder's archive (`lyrics/`), dated, and replaced. Returns
/// what happened (on a `dry_run`, what would, with nothing written).
pub fn write_lrc(path: &Path, synced: &str, revisions: &Revisions, dry_run: bool) -> Result<Write> {
    let lrc = scanner::lrc_path_for(path);
    let outcome = if !lrc.exists() {
        Write::Created
    } else if lrc_is_unsynced(&lrc) {
        Write::Replaced
    } else {
        return Ok(Write::Skipped);
    };
    if dry_run {
        return Ok(outcome);
    }
    if outcome == Write::Replaced {
        let dir = lrc.parent().unwrap_or_else(|| Path::new("."));
        let digest = revision::file_digest(&lrc)?;
        revisions.archive(&lyrics_archive_dir(dir), &lrc, &digest)?;
    }
    fs::write(&lrc, synced).with_context(|| format!("writing {}", lrc.display()))?;
    Ok(outcome)
}

/// Embed `lyrics` into the file's unsynced-lyrics tag. When an existing value is
/// present it's kept unless `replace` is set and the value differs, in which case
/// the previous value is backed up. Returns what happened (on a `dry_run`, what
/// would, with nothing written).
pub fn write_lyrics_tag(
    path: &Path,
    lyrics: &str,
    replace: bool,
    verify: bool,
    backup: Option<&Backup>,
    dry_run: bool,
) -> Result<Write> {
    let mut tagged =
        read_from_path(path).with_context(|| format!("reading tags from {}", path.display()))?;

    if tagged.primary_tag().is_none() {
        let tag_type = tagged.file_type().primary_tag_type();
        tagged.insert_tag(Tag::new(tag_type));
    }

    let tag = tagged
        .primary_tag_mut()
        .expect("primary tag just ensured to exist");

    let existing = tag
        .get_string(ItemKey::UnsyncLyrics)
        .or_else(|| tag.get_string(ItemKey::Lyrics))
        .map(str::to_string)
        .filter(|s| !s.trim().is_empty());

    if let Some(prev) = &existing
        && (!replace || prev == lyrics)
    {
        return Ok(Write::Skipped);
    }
    let replaced = existing.is_some();
    if dry_run {
        return Ok(Write::of(replaced));
    }

    // `ItemKey::Lyrics` is unsupported in ID3v2; `UnsyncLyrics` maps to USLT /
    // Vorbis UNSYNCEDLYRICS / MP4 ©lyr and is what we want for plain lyrics.
    if !tag.insert_text(ItemKey::UnsyncLyrics, lyrics.to_string()) {
        bail!("this format does not support an unsynced-lyrics tag");
    }
    save_tag(tag, path, verify)?;

    if let (Some(prev), Some(backup)) = (&existing, backup) {
        backup.snapshot("lyrics.txt", prev.as_bytes())?;
    }
    Ok(if replaced {
        Write::Replaced
    } else {
        Write::Created
    })
}

/// Embed `art` as the front-cover picture. An existing front cover is kept unless
/// `replace` is set and the image differs (as cached or as downloaded), in which
/// case the previous image is backed up. Returns what happened (on a `dry_run`,
/// what would, with nothing written).
pub fn embed_cover(
    path: &Path,
    art: &CachedArt,
    replace: bool,
    verify: bool,
    revisions: &Revisions,
    dry_run: bool,
) -> Result<Write> {
    let mut tagged =
        read_from_path(path).with_context(|| format!("reading tags from {}", path.display()))?;

    if tagged.primary_tag().is_none() {
        let tag_type = tagged.file_type().primary_tag_type();
        tagged.insert_tag(Tag::new(tag_type));
    }

    let tag = tagged
        .primary_tag_mut()
        .expect("primary tag just ensured to exist");

    // Capture the previous cover (owned) while briefly borrowing it.
    let previous = match tag
        .pictures()
        .iter()
        .find(|p| p.pic_type() == PictureType::CoverFront)
    {
        None => None,
        Some(_) if !replace => return Ok(Write::Skipped),
        Some(old) if art.is(&digest_bytes(old.data())) => return Ok(Write::Skipped),
        Some(old) => Some((extension_for(old.mime_type()), old.data().to_vec())),
    };
    let replaced = previous.is_some();
    if dry_run {
        return Ok(Write::of(replaced));
    }

    if replaced {
        tag.remove_picture_type(PictureType::CoverFront);
    }
    let picture = Picture::unchecked(art.data.clone())
        .pic_type(PictureType::CoverFront)
        .mime_type(MimeType::from_str(&art.mime))
        .build();
    tag.push_picture(picture);
    save_tag(tag, path, verify)?;

    // The previous cover goes to the album's archive, once: the tracks of an
    // album share it, and `cover.jpg` is usually the same image.
    if let (Some((ext, bytes)), Some(dir)) = (&previous, path.parent()) {
        revisions.archive_bytes(&covers_archive_dir(dir), "cover", ext, bytes)?;
    }
    Ok(if replaced {
        Write::Replaced
    } else {
        Write::Created
    })
}

/// Pass the front cover embedded in the track at `path` through `optimize`;
/// when that returns smaller bytes, put them in its place (same type, MIME and
/// description) and save the tag (verified with ffprobe under `verify`).
/// Returns the cover's size before and after, or `None` when it has no front
/// cover or `optimize` had nothing smaller. Under `dry_run` nothing is saved.
pub fn optimize_embedded_cover(
    path: &Path,
    verify: bool,
    dry_run: bool,
    optimize: impl FnOnce(&[u8]) -> Option<Vec<u8>>,
) -> Result<Option<(usize, usize)>> {
    let mut tagged =
        read_from_path(path).with_context(|| format!("reading tags from {}", path.display()))?;
    let Some(tag) = tagged.primary_tag_mut() else {
        return Ok(None);
    };
    let Some(index) = tag
        .pictures()
        .iter()
        .position(|p| p.pic_type() == PictureType::CoverFront)
    else {
        return Ok(None);
    };
    let old = &tag.pictures()[index];
    let Some(data) = optimize(old.data()) else {
        return Ok(None);
    };
    let sizes = (old.data().len(), data.len());
    if dry_run {
        return Ok(Some(sizes));
    }
    let mut picture = Picture::unchecked(data).pic_type(PictureType::CoverFront);
    if let Some(mime) = old.mime_type() {
        picture = picture.mime_type(mime.clone());
    }
    if let Some(description) = old.description() {
        picture = picture.description(description.to_string());
    }
    tag.set_picture(index, picture.build());
    save_tag(tag, path, verify)?;
    Ok(Some(sizes))
}

/// Persist `tag` into the file at `path`. With `verify`, the change is applied to a
/// sibling temp copy, validated with ffprobe, then atomically renamed over the
/// original — so a failed check never leaves a corrupted file.
fn save_tag(tag: &Tag, path: &Path, verify: bool) -> Result<()> {
    if !verify {
        return tag
            .save_to_path(path, WriteOptions::default())
            .with_context(|| format!("saving tags to {}", path.display()));
    }

    let work = temp_sibling(path);
    let applied = (|| -> Result<()> {
        fs::copy(path, &work)
            .with_context(|| format!("copying {} for verification", path.display()))?;
        tag.save_to_path(&work, WriteOptions::default())
            .with_context(|| format!("saving tags to {}", work.display()))?;
        verify::audio(&work)
    })();

    match applied {
        Ok(()) => fs::rename(&work, path).with_context(|| format!("replacing {}", path.display())),
        Err(err) => {
            let _ = fs::remove_file(&work);
            Err(err)
        }
    }
}

/// A temp path alongside `path` (same directory, so the rename stays on one filesystem).
fn temp_sibling(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".gatefold-tmp");
    PathBuf::from(name)
}

/// The `cover.*` file gatefold manages in a folder, if present. `folder.jpg` and
/// friends count as "a cover exists" (see [`folder_has_cover`]) but are never
/// written or replaced by us.
pub fn existing_cover_sidecar(dir: &Path) -> Option<PathBuf> {
    ["cover.jpg", "cover.jpeg", "cover.png"]
        .iter()
        .find_map(|name| crate::paths::find_ignoring_case(dir, name))
}

/// Write `cover.<ext>` into the track's folder. An existing `cover.*` is kept
/// unless `replace` is set and the bytes differ, in which case the previous file
/// is archived, dated, in the folder's archive (`covers/`) (unless an
/// identical file is there already) and swapped out. A
/// folder whose cover is some other file (`folder.jpg`) is left alone. On a
/// `dry_run`, returns what would happen, with nothing written.
pub fn write_cover_sidecar(
    dir: &Path,
    art: &CachedArt,
    replace: bool,
    revisions: &Revisions,
    dry_run: bool,
) -> Result<Write> {
    let previous = match existing_cover_sidecar(dir) {
        None if folder_has_cover(dir) => return Ok(Write::Skipped),
        None => None,
        Some(_) if !replace => return Ok(Write::Skipped),
        Some(path) => {
            let current = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            if art.is(&digest_bytes(&current)) {
                return Ok(Write::Skipped);
            }
            Some((path, current))
        }
    };
    if dry_run {
        return Ok(Write::of(previous.is_some()));
    }

    if let Some((path, bytes)) = &previous {
        revisions.archive(&covers_archive_dir(dir), path, &digest_bytes(bytes))?;
    }

    let path = dir.join(format!("cover.{}", art.ext));
    let work = temp_sibling(&path);
    fs::write(&work, &art.data).with_context(|| format!("writing {}", work.display()))?;
    fs::rename(&work, &path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(if previous.is_some() {
        Write::Replaced
    } else {
        Write::Created
    })
}

/// Write the animated cover `art` to album folder `dir` as [`COVER_VIDEO`].
/// An existing one is left alone unless `replace`, and never rewritten with
/// the same contents; a replaced one is archived, dated, in the folder's
/// archive (`covers/`). Returns what
/// happened (on a `dry_run`, what would, with nothing written).
pub fn write_cover_video(
    dir: &Path,
    art: &CachedArt,
    replace: bool,
    revisions: &Revisions,
    dry_run: bool,
) -> Result<Write> {
    let path = existing_cover_video(dir).unwrap_or_else(|| dir.join(COVER_VIDEO));
    let previous = if path.is_file() {
        if !replace {
            return Ok(Write::Skipped);
        }
        let current = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        if art.is(&digest_bytes(&current)) {
            return Ok(Write::Skipped);
        }
        Some(current)
    } else {
        None
    };
    if dry_run {
        return Ok(Write::of(previous.is_some()));
    }
    if let Some(bytes) = &previous {
        revisions.archive(&covers_archive_dir(dir), &path, &digest_bytes(bytes))?;
    }
    let work = temp_sibling(&path);
    fs::write(&work, &art.data).with_context(|| format!("writing {}", work.display()))?;
    fs::rename(&work, &path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(Write::of(previous.is_some()))
}

/// Move archives left by earlier versions in `primary/`, `backdrops/` and
/// `logos/` of artist folder `dir` (where Jellyfin indexes them, and plays old
/// motion backdrops as theme videos) into its archive in the store. Only dated archive
/// files (`folder-2026-01-31.jpg`, `backdrop-2026-01-31-2.mp4`, …) and their
/// digest sidecars move; the current `backdrops/backdrop.mp4` and anything else
/// stay, and a legacy folder is removed once empty. Returns how many files moved.
pub fn migrate_archives(dir: &Path) -> Result<usize> {
    let mut moved = 0;
    for (sub, stem) in LEGACY_ARCHIVES {
        let legacy = dir.join(sub);
        let Ok(entries) = fs::read_dir(&legacy) else {
            continue;
        };
        let target = crate::store::archive_of(dir).join(sub);
        for entry in entries {
            let path = entry
                .with_context(|| format!("reading {}", legacy.display()))?
                .path();
            if path.is_file() && revision::is_archived_name(&path, stem) {
                revision::relocate(&path, &target)?;
                moved += 1;
            }
        }
        // Only succeeds when nothing else is left in it.
        let _ = fs::remove_dir(&legacy);
    }
    Ok(moved)
}

/// Write an artist image into `dir` as `<stem>.<ext>`, with a `<file>.sha256`
/// digest sidecar. An existing image is kept unless `replace` is set and its
/// digest (read from its sidecar, so large files aren't reread) is neither the
/// image's as cached nor as downloaded, in which
/// case the previous file is moved into its dated archive folder first. Returns
/// what happened and, when a file was moved aside, where it went (relative to `dir`).
/// On a `dry_run`, what would happen and where the file would go, with nothing
/// written or moved.
pub fn write_artist_image(
    dir: &Path,
    kind: ArtistImage,
    art: &CachedArt,
    replace: bool,
    revisions: &Revisions,
    dry_run: bool,
) -> Result<(Write, Option<String>)> {
    let digest = digest_bytes(&art.data);
    let existing = match kind.existing(dir) {
        None => None,
        Some(_) if !replace => return Ok((Write::Skipped, None)),
        Some(path) => {
            let current = revision::file_digest(&path)?;
            if art.is(&current) {
                return Ok((Write::Skipped, None));
            }
            Some((path, current))
        }
    };

    let mut kept = None;
    if let Some((previous, previous_digest)) = &existing {
        let archive_dir = kind.archive_dir(dir);
        let archived = if dry_run {
            let ext = previous
                .extension()
                .map_or_else(String::new, |e| format!(".{}", e.to_string_lossy()));
            revisions.would_archive(&archive_dir, kind.stem(), &ext, previous_digest)?
        } else {
            revisions.archive(&archive_dir, previous, previous_digest)?
        };
        let relative = archived
            .path()
            .strip_prefix(dir)
            .unwrap_or(archived.path())
            .to_string_lossy()
            .into_owned();
        kept = Some(match archived {
            Archived::Moved(_) => relative,
            Archived::Duplicate(_) => format!("{relative} (already kept)"),
        });
    }
    if dry_run {
        return Ok((Write::of(existing.is_some()), kept));
    }

    let target = kind.target_dir(dir);
    if kind.subdir().is_some() {
        fs::create_dir_all(&target).with_context(|| format!("creating {}", target.display()))?;
    }
    let path = target.join(format!("{}.{}", kind.stem(), art.ext));
    let work = temp_sibling(&path);
    fs::write(&work, &art.data).with_context(|| format!("writing {}", work.display()))?;
    fs::rename(&work, &path).with_context(|| format!("replacing {}", path.display()))?;
    revision::write_digest(&path, &digest)?;

    let write = if existing.is_some() {
        Write::Replaced
    } else {
        Write::Created
    };
    Ok((write, kept))
}

/// Archive `data`, an artist image gatefold won't write into `dir` (kept or
/// skipped), as an alternative `gatefold restore` can bring in: dated in the
/// kind's archive folder, unless it's the current file or already archived.
/// Returns where it went (on a `dry_run`, would go), relative to `dir`.
pub fn archive_alternative(
    dir: &Path,
    kind: ArtistImage,
    art: &CachedArt,
    revisions: &Revisions,
    dry_run: bool,
) -> Result<Option<String>> {
    if let Some(current) = kind.existing(dir)
        && art.is(&revision::file_digest(&current)?)
    {
        return Ok(None);
    }
    let archive = kind.archive_dir(dir);
    let saved = if dry_run {
        let ext = format!(".{}", art.ext);
        match revisions.would_archive(&archive, kind.stem(), &ext, &digest_bytes(&art.data))? {
            Archived::Moved(path) => Some(path),
            Archived::Duplicate(_) => None,
        }
    } else {
        revisions.archive_bytes(&archive, kind.stem(), &art.ext, &art.data)?
    };
    Ok(saved.map(|path| {
        path.strip_prefix(dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned()
    }))
}

/// File extension for a picture's MIME type, defaulting to `jpg`.
fn extension_for(mime: Option<&MimeType>) -> &'static str {
    match mime.map(MimeType::as_str) {
        Some("image/png") => "png",
        Some("image/gif") => "gif",
        _ => "jpg",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn artist(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("gatefold-writer-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_embedded_covers_size_comes_from_its_header() {
        use lofty::tag::TagType;
        let picture = |pic_type, data: Vec<u8>| {
            Picture::unchecked(data)
                .pic_type(pic_type)
                .mime_type(MimeType::Jpeg)
                .build()
        };
        let jpg = fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/sample.jpg"
        ))
        .unwrap();
        let (w, h) = crate::imagesize::dimensions(&jpg).unwrap();
        let mut tag = Tag::new(TagType::VorbisComments);
        assert_eq!(front_cover_px(&tag), None, "no picture");
        tag.push_picture(picture(PictureType::Other, jpg.clone()));
        assert_eq!(front_cover_px(&tag), None, "not the front cover");
        tag.push_picture(picture(PictureType::CoverFront, jpg));
        assert_eq!(front_cover_px(&tag), Some(w.max(h)));
        let mut unreadable = Tag::new(TagType::VorbisComments);
        unreadable.push_picture(picture(PictureType::CoverFront, b"not an image".to_vec()));
        assert_eq!(front_cover_px(&unreadable), None);
    }

    #[test]
    fn replaced_covers_are_archived_in_the_album_folder_once() {
        let dir = artist("cover-archive");
        let revisions = Revisions::new();
        let date = revisions.date();
        let old = CachedArt::new(
            "jpg",
            &fs::read(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/sample.jpg"
            ))
            .unwrap(),
        );
        let new = CachedArt::new("jpg", b"a newer cover");
        let track = dir.join("01. Song.flac");
        fs::copy(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/joint-credit.flac"
            ),
            &track,
        )
        .unwrap();
        let archive = covers_archive_dir(&dir);
        let archived = || -> Vec<String> {
            let Ok(entries) = fs::read_dir(&archive) else {
                return Vec::new();
            };
            let mut names: Vec<String> = entries
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| !n.ends_with(".sha256"))
                .collect();
            names.sort();
            names
        };

        // First writes archive nothing.
        assert_eq!(
            embed_cover(&track, &old, false, false, &revisions, false).unwrap(),
            Write::Created
        );
        assert_eq!(
            write_cover_sidecar(&dir, &old, false, &revisions, false).unwrap(),
            Write::Created
        );
        assert_eq!(archived(), Vec::<String>::new());

        // A dry run would replace, and archives nothing either.
        let before = snapshot(&dir);
        assert_eq!(
            embed_cover(&track, &new, true, false, &revisions, true).unwrap(),
            Write::Replaced
        );
        assert_eq!(snapshot(&dir), before);

        // Replacing both puts the old cover in the album's archive once: the
        // sidecar holds the same image the track embedded.
        assert_eq!(
            embed_cover(&track, &new, true, false, &revisions, false).unwrap(),
            Write::Replaced
        );
        assert_eq!(archived(), [format!("cover-{date}.jpg")]);
        assert_eq!(
            write_cover_sidecar(&dir, &new, true, &revisions, false).unwrap(),
            Write::Replaced
        );
        assert_eq!(
            archived(),
            [format!("cover-{date}.jpg")],
            "the same image, once"
        );
        assert_eq!(
            fs::read(archive.join(format!("cover-{date}.jpg"))).unwrap(),
            old.data
        );
        assert_eq!(fs::read(dir.join("cover.jpg")).unwrap(), new.data);
        assert!(
            crate::album_archive::list(&dir)
                .iter()
                .any(|e| e.kind == crate::album_archive::Kind::Cover),
            "the web UI lists it for restoring"
        );

        // Replacing again with a different image adds a second version.
        let third = CachedArt::new("jpg", b"a third cover");
        assert_eq!(
            write_cover_sidecar(&dir, &third, true, &revisions, false).unwrap(),
            Write::Replaced
        );
        assert_eq!(
            archived(),
            [format!("cover-{date}-2.jpg"), format!("cover-{date}.jpg")]
        );
    }

    #[test]
    fn cover_video_is_written_once_and_replaced_only_when_asked() {
        let dir = artist("cover-video");
        let revisions = Revisions::new();
        let old = CachedArt::new("mp4", b"old motion");
        let new = CachedArt::new("mp4", b"new motion");
        let path = dir.join(COVER_VIDEO);

        // A dry run reports the write without making it.
        assert_eq!(
            write_cover_video(&dir, &old, false, &revisions, true).unwrap(),
            Write::Created
        );
        assert!(!path.exists());

        assert_eq!(
            write_cover_video(&dir, &old, false, &revisions, false).unwrap(),
            Write::Created
        );
        assert_eq!(fs::read(&path).unwrap(), b"old motion");
        // Present: left alone unless replacing, and never rewritten as is.
        assert_eq!(
            write_cover_video(&dir, &new, false, &revisions, false).unwrap(),
            Write::Skipped
        );
        assert_eq!(
            write_cover_video(&dir, &old, true, &revisions, false).unwrap(),
            Write::Skipped
        );
        assert_eq!(
            write_cover_video(&dir, &new, true, &revisions, false).unwrap(),
            Write::Replaced
        );
        assert_eq!(fs::read(&path).unwrap(), b"new motion");
        assert!(!dir.join("cover.mp4.gatefold-tmp").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn replaced_artist_files_go_to_the_hidden_archive() {
        let dir = artist("archive");
        let revisions = Revisions::new();
        let date = revisions.date();
        for (kind, ext, sub) in [
            (ArtistImage::Avatar, "jpg", "primary"),
            (ArtistImage::Backdrop, "jpg", "backdrops"),
            (ArtistImage::Video, "mp4", "backdrops"),
            (ArtistImage::Logo, "png", "logos"),
        ] {
            let old = format!("old {sub} {ext}");
            let old_art = CachedArt::new(ext, old.as_bytes());
            write_artist_image(&dir, kind, &old_art, false, &revisions, false).unwrap();
            let new_art = CachedArt::new(ext, b"new");
            let (wrote, kept) =
                write_artist_image(&dir, kind, &new_art, true, &revisions, false).unwrap();
            assert_eq!(wrote, Write::Replaced);
            let stem = kind.stem();
            let archived = crate::store::archive_of(&dir)
                .join(format!("{sub}/{stem}-{date}.{ext}"))
                .display()
                .to_string();
            assert_eq!(kept.as_deref(), Some(archived.as_str()));
            assert_eq!(fs::read(dir.join(&archived)).unwrap(), old.as_bytes());
        }
        for legacy in ["primary", "logos"] {
            assert!(!dir.join(legacy).exists(), "{legacy}/ is no longer used");
        }
        // Only the current motion backdrop is in Jellyfin's theme-video folder.
        let theme: Vec<_> = fs::read_dir(dir.join("backdrops"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| !n.ends_with(".sha256"))
            .collect();
        assert_eq!(theme, ["backdrop.mp4"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_with_the_downloaded_bytes_is_the_optimized_image() {
        let dir = artist("original");
        let revisions = Revisions::new();
        write_artist_image(
            &dir,
            ArtistImage::Avatar,
            &CachedArt::new("jpg", b"as downloaded"),
            false,
            &revisions,
            false,
        )
        .unwrap();
        let mut optimized = CachedArt::new("jpg", b"optimized");
        optimized.original = Some(digest_bytes(b"as downloaded"));
        let (wrote, kept) = write_artist_image(
            &dir,
            ArtistImage::Avatar,
            &optimized,
            true,
            &revisions,
            false,
        )
        .unwrap();
        assert_eq!((wrote, kept), (Write::Skipped, None));
        assert_eq!(fs::read(dir.join("folder.jpg")).unwrap(), b"as downloaded");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn legacy_archives_move_into_the_hidden_archive() {
        let dir = artist("migrate");
        for sub in ["primary", "backdrops", "logos"] {
            fs::create_dir_all(dir.join(sub)).unwrap();
        }
        fs::write(dir.join("primary/folder-2026-01-31.jpg"), b"a1").unwrap();
        // The oldest layout kept digests next to the files.
        fs::write(dir.join("primary/folder-2026-01-31.jpg.sha256"), b"stale\n").unwrap();
        fs::write(dir.join("primary/folder-2026-01-31-2.jpg"), b"a2").unwrap();
        fs::write(dir.join("backdrops/backdrop.mp4"), b"current video").unwrap();
        fs::write(dir.join("backdrops/backdrop-2026-02-01.mp4"), b"v1").unwrap();
        fs::write(dir.join("backdrops/backdrop-2026-02-01.jpg"), b"b1").unwrap();
        fs::write(dir.join("backdrops/clip.mp4"), b"user's own").unwrap();
        fs::write(dir.join("logos/logo-2026-03-01.png"), b"l1").unwrap();
        // Already archived under the new layout: the legacy duplicate is dropped.
        let primary = crate::store::archive_of(&dir).join("primary");
        fs::create_dir_all(&primary).unwrap();
        fs::write(primary.join("folder-2025-12-01.jpg"), b"a2").unwrap();

        assert_eq!(migrate_archives(&dir).unwrap(), 5);
        assert_eq!(
            migrate_archives(&dir).unwrap(),
            0,
            "a second run is a no-op"
        );

        let archive = crate::store::archive_of(&dir);
        assert_eq!(
            fs::read(archive.join("primary/folder-2026-01-31.jpg")).unwrap(),
            b"a1"
        );
        assert_eq!(
            fs::read_to_string(crate::store::digest_of(
                &archive.join("primary/folder-2026-01-31.jpg")
            ))
            .unwrap()
            .trim(),
            crate::state::digest_bytes(b"a1"),
            "a malformed sidecar is recomputed"
        );
        assert!(!archive.join("primary/folder-2026-01-31-2.jpg").exists());
        assert!(archive.join("backdrops/backdrop-2026-02-01.mp4").is_file());
        assert!(archive.join("backdrops/backdrop-2026-02-01.jpg").is_file());
        assert!(archive.join("logos/logo-2026-03-01.png").is_file());

        assert!(!dir.join("primary").exists());
        assert!(!dir.join("logos").exists());
        assert!(dir.join("backdrops/backdrop.mp4").is_file());
        assert!(dir.join("backdrops/clip.mp4").is_file());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Every file under `dir` with its bytes, to compare before and after.
    fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files = Vec::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(next) = pending.pop() {
            for entry in fs::read_dir(&next).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    let bytes = fs::read(&path).unwrap();
                    files.push((path, bytes));
                }
            }
        }
        files.sort();
        files
    }

    #[test]
    fn an_unsynced_lrc_is_archived_and_replaced() {
        let dir = artist("lrc");
        let revisions = Revisions::new();
        let track = dir.join("01. Song.flac");
        let lrc = track.with_extension("lrc");
        fs::write(&lrc, "Plain line\n[Chorus]\nAnother line\n").unwrap();
        assert_eq!(
            write_lrc(&track, "[00:01.00] hi", &revisions, false).unwrap(),
            Write::Replaced
        );
        assert_eq!(fs::read_to_string(&lrc).unwrap(), "[00:01.00] hi");
        let archived = lyrics_archive_dir(&dir).join(format!("01. Song-{}.lrc", revisions.date()));
        assert_eq!(
            fs::read_to_string(&archived).unwrap(),
            "Plain line\n[Chorus]\nAnother line\n"
        );
        // Now synced, it stays.
        assert_eq!(
            write_lrc(&track, "[00:09.00] other", &revisions, false).unwrap(),
            Write::Skipped
        );
        assert_eq!(fs::read_to_string(&lrc).unwrap(), "[00:01.00] hi");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn timed_lines_are_told_from_plain_ones() {
        for line in ["[00:01.00] hi", "[01:02] hi", "  [12:34:56]x", "[123:45.6]"] {
            assert!(is_timed_line(line), "{line}");
        }
        for line in ["hi", "[Chorus]", "[ar:Artist]", "[1:2]", "[00:01", ""] {
            assert!(!is_timed_line(line), "{line}");
        }
    }

    #[test]
    fn a_dry_run_decides_like_a_real_one_and_writes_nothing() {
        let dir = artist("dry");
        let revisions = Revisions::new();
        let date = revisions.date();
        let old = CachedArt::new("jpg", b"old");
        let new = CachedArt::new("jpg", b"new");

        // Missing files: would be created.
        let track = dir.join("01. Song.flac");
        fs::write(&track, b"audio").unwrap();
        let before = snapshot(&dir);
        assert_eq!(
            write_lrc(&track, "[00:01.00] hi", &revisions, true).unwrap(),
            Write::Created
        );
        assert_eq!(
            write_cover_sidecar(&dir, &old, false, &revisions, true).unwrap(),
            Write::Created
        );
        assert_eq!(
            write_artist_image(&dir, ArtistImage::Avatar, &old, false, &revisions, true).unwrap(),
            (Write::Created, None)
        );
        assert_eq!(snapshot(&dir), before);

        // Existing files: kept without replace, replaced (and archived) with it,
        // skipped when the same.
        write_cover_sidecar(&dir, &old, false, &revisions, false).unwrap();
        write_artist_image(&dir, ArtistImage::Avatar, &old, false, &revisions, false).unwrap();
        fs::write(track.with_extension("lrc"), b"plain").unwrap();
        assert_eq!(
            write_lrc(&track, "[00:01.00] hi", &revisions, true).unwrap(),
            Write::Replaced,
            "an unsynced .lrc would be replaced"
        );
        fs::write(track.with_extension("lrc"), b"[00:02.50] mine").unwrap();
        let before = snapshot(&dir);
        assert_eq!(
            write_lrc(&track, "[00:01.00] hi", &revisions, true).unwrap(),
            Write::Skipped
        );
        assert_eq!(
            write_cover_sidecar(&dir, &new, false, &revisions, true).unwrap(),
            Write::Skipped
        );
        assert_eq!(
            write_cover_sidecar(&dir, &new, true, &revisions, true).unwrap(),
            Write::Replaced
        );
        assert_eq!(
            write_cover_sidecar(&dir, &old, true, &revisions, true).unwrap(),
            Write::Skipped
        );
        assert_eq!(
            write_artist_image(&dir, ArtistImage::Avatar, &new, true, &revisions, true).unwrap(),
            (
                Write::Replaced,
                Some(
                    crate::store::archive_of(&dir)
                        .join(format!("primary/folder-{date}.jpg"))
                        .display()
                        .to_string()
                )
            )
        );
        assert_eq!(
            write_artist_image(&dir, ArtistImage::Avatar, &old, true, &revisions, true).unwrap(),
            (Write::Skipped, None)
        );
        assert_eq!(
            archive_alternative(&dir, ArtistImage::Avatar, &new, &revisions, true).unwrap(),
            Some(
                crate::store::archive_of(&dir)
                    .join(format!("primary/folder-{date}.jpg"))
                    .display()
                    .to_string()
            )
        );
        assert_eq!(
            archive_alternative(&dir, ArtistImage::Avatar, &old, &revisions, true).unwrap(),
            None,
            "the current file isn't an alternative"
        );
        assert_eq!(snapshot(&dir), before, "a dry run changes nothing");

        // The real calls agree with what the dry run said.
        assert_eq!(
            write_cover_sidecar(&dir, &new, true, &revisions, false).unwrap(),
            Write::Replaced
        );
        assert_eq!(
            write_artist_image(&dir, ArtistImage::Avatar, &new, true, &revisions, false).unwrap(),
            (
                Write::Replaced,
                Some(
                    crate::store::archive_of(&dir)
                        .join(format!("primary/folder-{date}.jpg"))
                        .display()
                        .to_string()
                )
            )
        );
        fs::remove_dir_all(&dir).unwrap();
    }
}
