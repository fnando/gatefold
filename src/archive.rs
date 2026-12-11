//! `gatefold archive --file <file>`: move an artist file (`folder.jpg`,
//! `backdrop.jpg`, `backdrops/backdrop.mp4`, `logo.png`) or an album cover
//! (`cover.*`, `cover.mp4`) into its folder's archive (see [`crate::store`]), dated,
//! as a replace run would. The file is skipped first (`gatefold skip`), so later
//! runs don't write the same contents back but take a different image as soon
//! as one is available. `gatefold restore` brings it back.

use crate::revision::{self, Archived, Revisions};
use crate::skip::{self, Managed};
use crate::writer::{self, ArtistImage};
use anyhow::{Result, bail};
use std::path::{Path, PathBuf};

/// What archiving one file did.
#[derive(Debug, PartialEq, Eq)]
pub struct Moved {
    /// The artist or album folder the file belongs to.
    pub dir: PathBuf,
    /// Where it went, relative to the artist folder, with ` (already kept)`
    /// when the archive already held the same contents.
    pub archived: String,
}

/// Skip `current`, the `kind` file of artist folder `dir`, then move it into
/// the archive. Returns where it went, relative to `dir`.
pub fn skip_and_archive(
    dir: &Path,
    kind: ArtistImage,
    current: &Path,
    revisions: &Revisions,
) -> Result<String> {
    skip_and_archive_into(&kind.archive_dir(dir), dir, current, revisions)
}

/// Skip `current`, a cover of album folder `dir`, then move it into the
/// folder's archive (`covers/`). The tracks keep their embedded cover
/// until the next run replaces it. Returns where it went, relative to `dir`.
pub fn skip_and_archive_cover(dir: &Path, current: &Path, revisions: &Revisions) -> Result<String> {
    skip_and_archive_into(&writer::covers_archive_dir(dir), dir, current, revisions)
}

fn skip_and_archive_into(
    archive_dir: &Path,
    dir: &Path,
    current: &Path,
    revisions: &Revisions,
) -> Result<String> {
    let digest = revision::file_digest(current)?;
    skip::mark(current)?;
    let archived = revisions.archive(archive_dir, current, &digest)?;
    let relative = archived
        .path()
        .strip_prefix(dir)
        .unwrap_or(archived.path())
        .to_string_lossy()
        .into_owned();
    Ok(match archived {
        Archived::Moved(_) => relative,
        Archived::Duplicate(_) => format!("{relative} (already kept)"),
    })
}

/// Archive the artist file or album cover at `path`.
pub fn file(path: &Path, revisions: &Revisions) -> Result<Moved> {
    crate::paths::require_file(path, None)?;
    let (dir, archived) = match skip::classify(path) {
        Some((Managed::Artist(kind), dir)) => {
            let archived = skip_and_archive(&dir, kind, path, revisions)?;
            (dir, archived)
        }
        Some((Managed::Cover, dir)) => {
            let archived = skip_and_archive_cover(&dir, path, revisions)?;
            (dir, archived)
        }
        None => bail!(
            "{} is not a file gatefold writes (cover.jpg, cover.mp4, folder.jpg, \
             backdrop.jpg, backdrops/backdrop.mp4 or logo.png)",
            path.display()
        ),
    };
    Ok(Moved { dir, archived })
}

/// `gatefold archive --file …`: archive each file. Every file is attempted; the
/// command fails if any of them couldn't be archived.
pub fn run(files: &[PathBuf]) -> Result<()> {
    let revisions = Revisions::new();
    let mut failed = 0;
    for path in files {
        match file(path, &revisions) {
            Ok(moved) => {
                println!(
                    "✓ {}: skipped and archived as {}",
                    path.display(),
                    moved.dir.join(&moved.archived).display()
                );
                crate::record_file_change(crate::changes::Kind::Archived, path);
            }
            Err(err) => {
                failed += 1;
                eprintln!("✗ {err:#}");
            }
        }
    }
    if failed > 0 {
        bail!("{failed} file(s) could not be archived");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn artist(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("gatefold-archive-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("backdrops")).unwrap();
        dir
    }

    #[test]
    fn archives_and_skips_an_album_cover() {
        let dir = artist("album-cover");
        fs::write(dir.join("01. Song.flac"), b"audio").unwrap();
        let revisions = Revisions::new();
        let date = revisions.date();
        fs::write(dir.join("cover.jpg"), b"\xff\xd8\xffscan").unwrap();

        let moved = file(&dir.join("cover.jpg"), &revisions).unwrap();
        let archived = crate::store::archive_of(&dir)
            .join(format!("covers/cover-{date}.jpg"))
            .display()
            .to_string();
        assert_eq!(
            moved,
            Moved {
                dir: dir.clone(),
                archived: archived.clone()
            }
        );
        assert!(!dir.join("cover.jpg").exists());
        assert_eq!(fs::read(dir.join(&archived)).unwrap(), b"\xff\xd8\xffscan");
        assert!(
            crate::skip::rejects(&dir, b"\xff\xd8\xffscan"),
            "the cover is skipped, so runs don't write it back"
        );
        let listed = crate::album_archive::list(&dir);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].kind, crate::album_archive::Kind::Cover);

        let err = file(&dir.join("01. Song.flac"), &revisions)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a file gatefold writes"), "{err}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn archives_and_skips_a_backdrop() {
        let dir = artist("backdrop");
        let revisions = Revisions::new();
        let date = revisions.date();
        fs::write(dir.join("backdrop.jpg"), b"wide").unwrap();

        let moved = file(&dir.join("backdrop.jpg"), &revisions).unwrap();
        let archived = crate::store::archive_of(&dir)
            .join(format!("backdrops/backdrop-{date}.jpg"))
            .display()
            .to_string();
        assert_eq!(
            moved,
            Moved {
                dir: dir.clone(),
                archived: archived.clone()
            }
        );
        assert!(!dir.join("backdrop.jpg").exists());
        assert!(!crate::store::digest_of(&dir.join("backdrop.jpg")).exists());
        assert_eq!(fs::read(dir.join(&archived)).unwrap(), b"wide");
        assert!(
            skip::rejects(&dir, b"wide"),
            "later runs don't write it back"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn archives_a_motion_backdrop_and_drops_duplicates() {
        let dir = artist("video");
        let revisions = Revisions::new();
        let video = dir.join("backdrops/backdrop.mp4");
        fs::write(&video, b"loop").unwrap();
        let first = file(&video, &revisions).unwrap();
        assert!(
            first.archived.starts_with(
                &crate::store::archive_of(&dir)
                    .join("backdrops/backdrop-")
                    .display()
                    .to_string()
            )
        );
        assert!(skip::rejects(&dir.join("backdrops"), b"loop"));

        // The same contents again: removed, pointing at the copy already archived.
        fs::write(&video, b"loop").unwrap();
        let again = file(&video, &revisions).unwrap();
        assert_eq!(again.archived, format!("{} (already kept)", first.archived));
        assert!(!video.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_other_files() {
        let dir = artist("refuse");
        for name in ["notes.txt", "01. Song.flac"] {
            fs::write(dir.join(name), b"x").unwrap();
            assert!(file(&dir.join(name), &Revisions::new()).is_err());
            assert!(dir.join(name).exists());
        }
        assert!(file(&dir.join("folder.jpg"), &Revisions::new()).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
