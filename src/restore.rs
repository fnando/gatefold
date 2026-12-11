//! `gatefold restore`: bring back an artist file from the artist folder's
//! archive. The file it replaces is skipped (`gatefold skip`) and
//! archived, so later runs neither keep it nor write it back; the restored
//! image loses any skip marker of its own. `--keep` also writes its keep
//! marker, so replace runs leave it alone.

use crate::revision::{self, Revisions};
use crate::writer::ArtistImage;
use crate::{album_archive, archive, scanner, writer};
use crate::{keep, skip};
use anyhow::{Context, Result, bail};
use std::fs;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

/// An archived version of an artist file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub kind: ArtistImage,
    pub path: PathBuf,
}

/// What `restore` did.
#[derive(Debug, PartialEq, Eq)]
pub struct Restored {
    /// The restored file, now current.
    pub current: PathBuf,
    /// The file it replaced (skipped), and where it was archived, relative to
    /// the artist folder.
    pub replaced: Option<(PathBuf, String)>,
}

/// Archive subfolders, in menu order, with the kinds archived there.
const SECTIONS: [(&str, &[ArtistImage]); 3] = [
    ("primary", &[ArtistImage::Avatar]),
    ("backdrops", &[ArtistImage::Backdrop, ArtistImage::Video]),
    ("logos", &[ArtistImage::Logo]),
];

/// The kind of artist file an archived `path` is a version of, by its folder
/// in the archive and its extension.
pub fn kind_of(path: &Path) -> Option<ArtistImage> {
    let sub = path.parent()?.file_name()?.to_str()?;
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let (_, kinds) = SECTIONS.iter().find(|(name, _)| *name == sub)?;
    kinds.iter().copied().find(|kind| {
        revision::is_archived_name(path, kind.stem())
            && kind
                .names()
                .iter()
                .any(|name| name.rsplit('.').next() == Some(ext.as_str()))
    })
}

/// The artist folder an archived `path` belongs to: `<sub>/<file>` in the
/// artist folder's archive (see [`crate::store`]).
pub fn artist_dir_of(path: &Path) -> Option<PathBuf> {
    crate::store::folder_of(path.parent()?.parent()?)
}

/// Every archived version in artist folder `dir`: avatars, backdrops (still,
/// then motion) and logos, newest first within each.
pub fn list(dir: &Path) -> Result<Vec<Entry>> {
    let archive = crate::store::archive_of(dir);
    if !archive.is_dir() {
        bail!(
            "{} has nothing archived ({} is missing)",
            dir.display(),
            archive.display()
        );
    }
    let mut entries = Vec::new();
    for (sub, kinds) in SECTIONS {
        let Ok(files) = fs::read_dir(archive.join(sub)) else {
            continue;
        };
        let mut found: Vec<Entry> = files
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .filter_map(|path| kind_of(&path).map(|kind| Entry { kind, path }))
            .collect();
        found.sort_by(|a, b| {
            let rank = |k: ArtistImage| kinds.iter().position(|x| *x == k);
            rank(a.kind)
                .cmp(&rank(b.kind))
                .then_with(|| natord::compare(&b.path.to_string_lossy(), &a.path.to_string_lossy()))
        });
        entries.extend(found);
    }
    Ok(entries)
}

/// Make the archived `entry` of artist folder `dir` current again. The file it
/// replaces (if any) is skipped, then archived; the restored contents lose
/// their skip marker, so no run replaces them for being skipped.
pub fn restore(dir: &Path, entry: &Entry, revisions: &Revisions) -> Result<Restored> {
    let kind = entry.kind;
    let digest = revision::file_digest(&entry.path)?;
    let target_dir = kind.target_dir(dir);

    let mut replaced = None;
    if let Some(current) = kind.existing(dir) {
        let current_digest = revision::file_digest(&current)?;
        if current_digest == digest {
            bail!(
                "{} is already the current {}",
                entry.path.display(),
                current.display()
            );
        }
        let relative = archive::skip_and_archive(dir, kind, &current, revisions)?;
        replaced = Some((current, relative));
    }

    fs::create_dir_all(&target_dir)
        .with_context(|| format!("creating {}", target_dir.display()))?;
    let ext = entry
        .path
        .extension()
        .map_or_else(String::new, |e| format!(".{}", e.to_string_lossy()));
    let current = target_dir.join(format!("{}{ext}", kind.stem()));
    revision::move_file(&entry.path, &current, &digest)?;

    let marker = skip::marker_path(&target_dir, &digest);
    if marker.is_file() {
        fs::remove_file(&marker).with_context(|| format!("removing {}", marker.display()))?;
    }
    Ok(Restored { current, replaced })
}

/// What `gatefold restore` was pointed at.
pub enum Target<'a> {
    /// `--dir`: an artist or album folder, whose archive is listed to choose from.
    Dir(&'a Path),
    /// `--file`: an archived file, restored directly.
    File(&'a Path),
}

/// What `gatefold restore` restored, for Jellyfin to hear about.
pub enum Done {
    /// An artist file, in this artist folder.
    Artist(PathBuf),
    /// An album file, in this album folder.
    Album(PathBuf),
    Nothing,
}

/// An archived file to restore, with the folder it belongs to.
enum Found {
    Artist(PathBuf, Entry),
    Album(PathBuf, album_archive::Entry),
}

/// `gatefold restore --dir <folder>` lists the artist or album folder's archive
/// and asks which one to restore; `gatefold restore --file <archived file>`
/// restores it directly. With `keep`, the restored file also gets its keep
/// marker.
pub fn run(target: &Target, keep: bool) -> Result<Done> {
    let revisions = Revisions::new();
    let found = match *target {
        Target::File(path) => {
            crate::paths::require_file(path, Some("use --dir to choose from a folder"))?;
            if let Some(kind) = kind_of(path) {
                let dir = artist_dir_of(path).context(format!(
                    "{} is not in an artist folder's archive",
                    path.display()
                ))?;
                let entry = Entry {
                    kind,
                    path: path.to_path_buf(),
                };
                Found::Artist(dir, entry)
            } else if let Some(dir) = album_archive::album_dir_of(path)
                && let Some(entry) = album_archive::entry(&dir, path)
            {
                Found::Album(dir, entry)
            } else {
                bail!(
                    "{} is not an archived artist file or album cover (expected \
                     <primary|backdrops|logos>/<file> in an artist folder's archive, \
                     or <covers|case|lyrics>/<file> in an album folder's)",
                    path.display()
                );
            }
        }
        Target::Dir(path) => {
            crate::paths::require_dir(path, Some("use --file to restore one archived file"))?;
            let stdin = std::io::stdin();
            let mut input = stdin.lock();
            let mut output = std::io::stdout();
            if scanner::dir_has_audio(path) {
                let entries = album_archive::list(path);
                if entries.is_empty() {
                    println!(
                        "nothing archived in {}",
                        crate::store::archive_of(path).display()
                    );
                    return Ok(Done::Nothing);
                }
                let items = album_items(path, &entries);
                let Some(i) = choose(path, "album files", &items, &mut input, &mut output)? else {
                    println!("nothing restored");
                    return Ok(Done::Nothing);
                };
                Found::Album(path.to_path_buf(), entries[i].clone())
            } else {
                let entries = list(path)?;
                if entries.is_empty() {
                    println!(
                        "nothing archived in {}",
                        crate::store::archive_of(path).display()
                    );
                    return Ok(Done::Nothing);
                }
                let items = artist_items(path, &entries);
                let Some(i) = choose(path, "artist files", &items, &mut input, &mut output)? else {
                    println!("nothing restored");
                    return Ok(Done::Nothing);
                };
                Found::Artist(path.to_path_buf(), entries[i].clone())
            }
        }
    };

    match found {
        Found::Artist(dir, entry) => {
            let restored = restore(&dir, &entry, &revisions)?;
            let name = |p: &Path| p.strip_prefix(&dir).unwrap_or(p).display().to_string();
            println!(
                "✓ restored {} as {}",
                entry.path.file_name().unwrap_or_default().to_string_lossy(),
                name(&restored.current)
            );
            if let Some((previous, archived)) = &restored.replaced {
                println!("  {} skipped and archived as {archived}", name(previous));
            }
            crate::record_file_change(crate::changes::Kind::Restored, &restored.current);
            if keep {
                let marker = keep::mark_artist_image(&dir, entry.kind)?;
                println!("  kept ({})", name(marker.path()));
            } else if !keep::artist_image(&dir, entry.kind) {
                println!("  run with --keep to stop --replace-artist-images from replacing it");
            }
            Ok(Done::Artist(dir))
        }
        Found::Album(dir, entry) => {
            restore_album(&dir, &entry, &revisions, keep)?;
            Ok(Done::Album(dir))
        }
    }
}

/// Bring an archived album file back: a cover is written as `cover.<ext>` and
/// embedded in every track again (the cover it replaces is skipped and
/// archived), an animated cover as `cover.mp4`, lyrics as the track's `.lrc`.
/// With `keep`, a cover also gets its keep marker. Returns the restored file.
fn restore_album(
    dir: &Path,
    entry: &album_archive::Entry,
    revisions: &Revisions,
    keep: bool,
) -> Result<PathBuf> {
    let restored = album_archive::restore(dir, entry, revisions)?;
    let name = |p: &Path| p.strip_prefix(dir).unwrap_or(p).display().to_string();
    println!(
        "✓ restored {} as {}",
        entry.path.file_name().unwrap_or_default().to_string_lossy(),
        name(&restored.current)
    );
    if let Some((previous, archived)) = &restored.replaced {
        let what = match entry.kind {
            album_archive::Kind::Lyrics(_) => "archived",
            _ => "skipped and archived",
        };
        println!("  {} {what} as {}", name(previous), name(archived));
    }
    if entry.kind == album_archive::Kind::Cover {
        let art = album_archive::art_of(&restored.current)?;
        let tracks = album_archive::embed_cover_in_tracks(dir, &art)?;
        println!("  embedded in {tracks} track(s)");
    }
    crate::record_file_change(crate::changes::Kind::Restored, &restored.current);
    if !matches!(entry.kind, album_archive::Kind::Lyrics(_)) {
        if keep {
            let kept = keep::mark_file(&restored.current)?;
            println!("  kept ({})", name(kept.marker.path()));
        } else if !keep::file_is_kept(&restored.current) {
            println!("  run with --keep to stop --replace-cover from replacing it");
        }
    }
    Ok(restored.current)
}

/// A line of the restore menu.
struct MenuItem {
    /// The heading it's listed under: the kind and what's current.
    group: String,
    name: String,
    size: u64,
    /// Its contents are skipped in the folder.
    skipped: bool,
}

fn item(dir: &Path, group: String, path: &Path) -> MenuItem {
    MenuItem {
        group,
        name: path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        size: fs::metadata(path).map_or(0, |m| m.len()),
        skipped: revision::file_digest(path)
            .is_ok_and(|digest| skip::marker_path(dir, &digest).is_file()),
    }
}

/// The current file of a kind, relative to `dir`, or `none`.
fn current_name(dir: &Path, current: Option<PathBuf>) -> String {
    current.map_or_else(
        || "none".to_string(),
        |p| p.strip_prefix(dir).unwrap_or(&p).display().to_string(),
    )
}

fn artist_items(dir: &Path, entries: &[Entry]) -> Vec<MenuItem> {
    entries
        .iter()
        .map(|entry| {
            let kind = entry.kind;
            let group = format!(
                "{} (current: {})",
                label(kind),
                current_name(dir, kind.existing(dir))
            );
            item(&kind.target_dir(dir), group, &entry.path)
        })
        .collect()
}

fn album_items(dir: &Path, entries: &[album_archive::Entry]) -> Vec<MenuItem> {
    entries
        .iter()
        .map(|entry| {
            let group = match &entry.kind {
                album_archive::Kind::Cover => format!(
                    "Cover (current: {})",
                    current_name(dir, writer::existing_cover_sidecar(dir))
                ),
                album_archive::Kind::CoverVideo => format!(
                    "Animated cover (current: {})",
                    current_name(dir, writer::existing_cover_video(dir))
                ),
                album_archive::Kind::Lyrics(stem) => format!("Lyrics: {stem}"),
            };
            item(dir, group, &entry.path)
        })
        .collect()
}

/// Print the numbered archive (`what`: "artist files" / "album files") of
/// folder `dir` and read a choice: the index into `items`. `None` on an empty
/// answer or end of input.
fn choose(
    dir: &Path,
    what: &str,
    items: &[MenuItem],
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<Option<usize>> {
    writeln!(output, "Archived {what} in {}:", dir.display())?;
    let mut last = None;
    for (i, item) in items.iter().enumerate() {
        if last != Some(&item.group) {
            writeln!(output, "\n  {}", item.group)?;
            last = Some(&item.group);
        }
        writeln!(
            output,
            "  {:>3}) {}  {}{}",
            i + 1,
            item.name,
            human_size(item.size),
            if item.skipped { "  (skipped)" } else { "" }
        )?;
    }
    loop {
        write!(
            output,
            "\nRestore which? [1-{}, empty to cancel]: ",
            items.len()
        )?;
        output.flush()?;
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let answer = line.trim();
        if answer.is_empty() {
            return Ok(None);
        }
        match answer.parse::<usize>() {
            Ok(n) if (1..=items.len()).contains(&n) => return Ok(Some(n - 1)),
            _ => writeln!(output, "  `{answer}` isn't one of the numbers above")?,
        }
    }
}

fn label(kind: ArtistImage) -> &'static str {
    match kind {
        ArtistImage::Avatar => "Avatar",
        ArtistImage::Backdrop => "Backdrop",
        ArtistImage::Video => "Motion backdrop",
        ArtistImage::Logo => "Logo",
    }
}

#[allow(clippy::cast_precision_loss)] // display only
fn human_size(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes} B"),
        1_000..1_000_000 => format!("{:.0} KB", bytes as f64 / 1e3),
        _ => format!("{:.1} MB", bytes as f64 / 1e6),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::digest_bytes;

    fn artist(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("gatefold-restore-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let _ = fs::remove_dir_all(crate::store::files_of(&dir));
        fs::create_dir_all(crate::store::archive_of(&dir).join("primary")).unwrap();
        fs::create_dir_all(crate::store::archive_of(&dir).join("backdrops")).unwrap();
        dir
    }

    #[test]
    fn lists_archived_versions_by_kind_newest_first() {
        let dir = artist("list");
        let archive = crate::store::archive_of(&dir);
        for name in [
            "primary/folder-2026-01-31.jpg",
            "primary/folder-2026-03-01.jpg",
            "primary/folder-2026-03-01.jpg.sha256",
            "primary/notes.txt",
            "backdrops/backdrop-2026-02-01.mp4",
            "backdrops/backdrop-2026-02-01.jpg",
        ] {
            fs::write(archive.join(name), b"x").unwrap();
        }
        let names: Vec<_> = list(&dir)
            .unwrap()
            .into_iter()
            .map(|e| {
                (
                    e.kind,
                    e.path.file_name().unwrap().to_string_lossy().into_owned(),
                )
            })
            .collect();
        assert_eq!(
            names,
            [
                (ArtistImage::Avatar, "folder-2026-03-01.jpg".to_string()),
                (ArtistImage::Avatar, "folder-2026-01-31.jpg".to_string()),
                (ArtistImage::Backdrop, "backdrop-2026-02-01.jpg".to_string()),
                (ArtistImage::Video, "backdrop-2026-02-01.mp4".to_string()),
            ]
        );
        assert!(list(&dir.join("nope")).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn restoring_skips_and_archives_the_current_file() {
        let dir = artist("restore");
        let revisions = Revisions::new();
        let date = revisions.date();
        let old = crate::store::archive_of(&dir).join("primary/folder-2026-01-31.jpg");
        fs::write(&old, b"old").unwrap();
        // The old photo had been skipped once: restoring it takes that back.
        crate::store::touch(&crate::skip::marker_path(&dir, &digest_bytes(b"old")));
        fs::write(dir.join("folder.jpg"), b"new").unwrap();

        let entry = Entry {
            kind: ArtistImage::Avatar,
            path: old.clone(),
        };
        let restored = restore(&dir, &entry, &revisions).unwrap();
        let archived = crate::store::archive_of(&dir)
            .join(format!("primary/folder-{date}.jpg"))
            .display()
            .to_string();
        assert_eq!(restored.current, dir.join("folder.jpg"));
        assert_eq!(
            restored.replaced,
            Some((dir.join("folder.jpg"), archived.clone()))
        );

        assert_eq!(fs::read(dir.join("folder.jpg")).unwrap(), b"old");
        assert_eq!(
            fs::read_to_string(crate::store::digest_of(&dir.join("folder.jpg")))
                .unwrap()
                .trim(),
            digest_bytes(b"old")
        );
        assert!(!old.exists());
        assert_eq!(fs::read(dir.join(&archived)).unwrap(), b"new");
        assert!(skip::rejects(&dir, b"new"), "the replaced file is skipped");
        assert!(!skip::rejects(&dir, b"old"), "the restored file isn't");

        // Restoring what's already current is refused.
        let again = dir.join(&archived);
        fs::write(dir.join("folder.jpg"), b"new").unwrap();
        fs::remove_file(crate::store::digest_of(&dir.join("folder.jpg"))).unwrap();
        let entry = Entry {
            kind: ArtistImage::Avatar,
            path: again,
        };
        assert!(restore(&dir, &entry, &revisions).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn restores_a_motion_backdrop_into_backdrops() {
        let dir = artist("video");
        let old = crate::store::archive_of(&dir).join("backdrops/backdrop-2026-02-01.mp4");
        fs::write(&old, b"old video").unwrap();
        assert_eq!(kind_of(&old), Some(ArtistImage::Video));
        // Read back from the store: the folder with its symlinks resolved.
        assert_eq!(artist_dir_of(&old), Some(fs::canonicalize(&dir).unwrap()));

        let entry = Entry {
            kind: ArtistImage::Video,
            path: old,
        };
        let restored = restore(&dir, &entry, &Revisions::new()).unwrap();
        assert_eq!(restored.current, dir.join("backdrops/backdrop.mp4"));
        assert_eq!(restored.replaced, None);
        assert_eq!(fs::read(&restored.current).unwrap(), b"old video");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_album_cover_comes_back_into_the_folder_and_its_tracks() {
        let dir =
            std::env::temp_dir().join(format!("gatefold-restore-album-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let covers = writer::covers_archive_dir(&dir);
        fs::create_dir_all(&covers).unwrap();
        let old = fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/sample.jpg"
        ))
        .unwrap();
        let new = fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/sample.png"
        ))
        .unwrap();
        let track = dir.join("01. Song.flac");
        fs::copy(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/joint-credit.flac"
            ),
            &track,
        )
        .unwrap();
        let revisions = Revisions::new();
        let date = revisions.date();
        // The album has `new` everywhere; `old` is archived from an earlier replace.
        fs::write(dir.join("cover.png"), &new).unwrap();
        writer::embed_cover(
            &track,
            &crate::state::CachedArt::new("png", &new),
            true,
            false,
            &revisions,
            false,
        )
        .unwrap();
        fs::write(covers.join("cover-2026-01-31.jpg"), &old).unwrap();

        // Listed under the album's menu.
        let entries = album_archive::list(&dir);
        let items = album_items(&dir, &entries);
        assert_eq!(items[0].group, "Cover (current: cover.png)");
        assert_eq!(items[0].name, "cover-2026-01-31.jpg");
        let mut out = Vec::new();
        let picked = choose(&dir, "album files", &items, &mut "1\n".as_bytes(), &mut out).unwrap();
        assert_eq!(picked, Some(0));
        assert!(
            String::from_utf8(out)
                .unwrap()
                .starts_with("Archived album files in"),
            "the album heading"
        );

        // Restored by file: back as cover.jpg and in the track; the replaced
        // one skipped and archived.
        let path = covers.join("cover-2026-01-31.jpg");
        let entry = album_archive::entry(&dir, &path).unwrap();
        assert_eq!(
            album_archive::album_dir_of(&path),
            Some(fs::canonicalize(&dir).unwrap())
        );
        let restored = restore_album(&dir, &entry, &revisions, true).unwrap();
        assert_eq!(restored, dir.join("cover.jpg"));
        assert_eq!(fs::read(&restored).unwrap(), old);
        assert!(!dir.join("cover.png").exists());
        assert_eq!(
            fs::read(covers.join(format!("cover-{date}.png"))).unwrap(),
            new,
            "the replaced cover is archived"
        );
        assert!(skip::rejects(&dir, &new), "and skipped");
        let tagged = lofty::read_from_path(&track).unwrap();
        let tag = lofty::prelude::TaggedFileExt::primary_tag(&tagged).unwrap();
        let embedded = tag
            .pictures()
            .iter()
            .find(|p| p.pic_type() == lofty::picture::PictureType::CoverFront)
            .unwrap();
        assert_eq!(
            embedded.data(),
            old.as_slice(),
            "embedded in the track again"
        );
        assert!(
            keep::file_is_kept(&restored),
            "--keep wrote the cover's marker"
        );

        // Not an artist file: the artist code doesn't claim it.
        assert_eq!(kind_of(&path), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn choosing_reads_a_number_and_retries_on_nonsense() {
        let dir = artist("choose");
        let archive = crate::store::archive_of(&dir);
        fs::write(archive.join("primary/folder-2026-01-31.jpg"), b"a").unwrap();
        fs::write(archive.join("backdrops/backdrop-2026-02-01.jpg"), b"b").unwrap();
        let entries = list(&dir).unwrap();

        let items = artist_items(&dir, &entries);
        let mut out = Vec::new();
        let picked = choose(
            &dir,
            "artist files",
            &items,
            &mut "9\nx\n2\n".as_bytes(),
            &mut out,
        )
        .unwrap();
        assert_eq!(entries[picked.unwrap()].kind, ArtistImage::Backdrop);
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("Avatar (current: none)"), "{out}");
        assert!(out.contains("`9` isn't one of the numbers above"), "{out}");

        let mut sink = Vec::new();
        assert!(
            choose(
                &dir,
                "artist files",
                &items,
                &mut "\n".as_bytes(),
                &mut sink
            )
            .unwrap()
            .is_none()
        );
        assert!(
            choose(&dir, "artist files", &items, &mut "".as_bytes(), &mut sink)
                .unwrap()
                .is_none()
        );
        fs::remove_dir_all(&dir).unwrap();
    }
}
