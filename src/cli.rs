use clap::parser::ValueSource;
use clap::{ArgMatches, CommandFactory, Parser, Subcommand};
use std::path::PathBuf;
use std::time::Duration;

/// Scan a folder of music files and backfill lyrics, cover art, and artist images.
#[derive(Debug, Clone, Parser)]
#[command(name = "gatefold", version, about, subcommand_negates_reqs = true)]
#[allow(clippy::struct_excessive_bools)] // CLI flags are naturally independent bools
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Config file (default `$XDG_CONFIG_HOME/gatefold/config.toml`); see
    /// `gatefold config`.
    #[arg(long, global = true, value_name = "FILE", env = "GATEFOLD_CONFIG")]
    pub config: Option<PathBuf>,

    /// Folder to scan recursively for music files (default: the config's first
    /// `library` folder, else the current directory).
    #[arg(long, value_parser = crate::paths::parse, value_name = "DIR", default_value = ".")]
    pub dir: PathBuf,

    /// Secret `Lrclib-Api-Key` header (server-side model). Pair with --app-id.
    /// Prefer --env-file on shared hosts: a flag value is visible in `ps`.
    #[arg(
        long,
        value_name = "KEY",
        env = "GATEFOLD_LRCLIB_API_KEY",
        hide_env_values = true
    )]
    pub api_key: Option<String>,

    /// `Lrclib-App-Id` header. Required alongside --api-key to unlock the higher tier.
    #[arg(long, value_name = "ID", env = "GATEFOLD_LRCLIB_APP_ID")]
    pub app_id: Option<String>,

    /// Load `GATEFOLD_LRCLIB_API_KEY` / `GATEFOLD_LRCLIB_APP_ID` / `GATEFOLD_USER_AGENT` /
    /// `GATEFOLD_MUSICBRAINZ_URL` / `GATEFOLD_JELLYFIN_URL` / `GATEFOLD_JELLYFIN_API_KEY`
    /// from a `KEY=VALUE` env file, keeping secrets out of
    /// the process args (and `ps`). Flags and real environment variables override the
    /// file. Exits with an error if the file can't be read.
    #[arg(long, value_name = "FILE")]
    pub env_file: Option<PathBuf>,

    /// Override the `User-Agent` sent to lrclib.net, the Cover Art Archive, Apple, and
    /// `MusicBrainz` (which wants a contact URL or email in it).
    #[arg(long, value_name = "UA", env = "GATEFOLD_USER_AGENT")]
    pub user_agent: Option<String>,

    /// Base URL of the `MusicBrainz` web service used to find an artist's streaming
    /// pages. Point it at a local mirror to avoid the public server's 1 request/second
    /// limit, which is enforced only for musicbrainz.org.
    #[arg(
        long,
        value_name = "URL",
        env = "GATEFOLD_MUSICBRAINZ_URL",
        default_value = "https://musicbrainz.org"
    )]
    pub musicbrainz_url: String,

    /// Delay between API requests in milliseconds (docs recommend 200-500).
    #[arg(long, value_name = "MS", default_value_t = 300)]
    pub delay_ms: u64,

    /// Do everything a run would (lookups, downloads, decisions), but change no
    /// music file, folder or Jellyfin; report what would change instead.
    /// Lookups and downloads are still cached, so a real run after it is quick.
    #[arg(long)]
    pub dry_run: bool,

    /// Replace an existing embedded lyrics tag instead of keeping it. The previous
    /// value is snapshotted under the state dir's `backup/` tree so it can be restored.
    #[arg(long)]
    pub replace_lyrics: bool,

    /// Replace an existing embedded cover and `cover.jpg` sidecar instead of keeping
    /// them (e.g. to upgrade to Apple Music's larger artwork). The previous values
    /// are snapshotted under the state dir's `backup/` tree so they can be restored.
    #[arg(long)]
    pub replace_cover: bool,

    /// Side, in pixels, of the cover art to fetch: Apple Music's `PXxPX` rendition
    /// (capped at the original's size) and the Cover Art Archive thumbnail that
    /// fits it (250, 500 or 1200px; anything larger gets the 1200px one).
    #[arg(
        long,
        value_name = "PX",
        default_value_t = crate::apple::DEFAULT_COVER_PX,
        value_parser = clap::value_parser!(u32).range(100..=4000)
    )]
    pub cover_art_size: u32,

    /// Replace an embedded cover or `cover.jpg` smaller than --cover-art-size when a
    /// larger one is available. Only ever goes up: a cover is never swapped for a
    /// smaller or same-sized one, and kept covers stay. The previous values are
    /// snapshotted as with --replace-cover.
    #[arg(long)]
    pub upgrade_cover: bool,

    /// Replace an artist folder's `folder.jpg` / `backdrop.jpg` / motion backdrop /
    /// `logo.png` when the artist's image has changed since it was written. The
    /// previous files are kept, dated, in the artist folder's
    /// archive. Images you keep (`gatefold keep`) stay, but Apple's
    /// differing ones are archived there too, for `gatefold restore`.
    #[arg(long, conflicts_with_all = ["skip_artist_images", "lyrics_only", "cover_only"])]
    pub replace_artist_images: bool,

    /// Use this Apple Music artist page (e.g.
    /// `https://music.apple.com/us/artist/dead-fish/123456`) for the one album
    /// artist under --dir, when `MusicBrainz` and Wikidata have no (or the wrong)
    /// link. Remembered for later runs; this run replaces the artist's images as
    /// --replace-artist-images would.
    #[arg(
        long,
        value_name = "URL",
        value_parser = parse_apple_url,
        conflicts_with_all = ["skip_artist_images", "lyrics_only", "cover_only"]
    )]
    pub apple_url: Option<String>,

    /// On a --replace-artist-images run, don't re-check an artist's page if it was
    /// last checked within this long ago (e.g. `30d`, `12h`; units: s, m, h, d, w).
    /// Keeps a scheduled replace run from hitting Apple Music/Spotify for every
    /// artist every time. Missing images are still written.
    #[arg(long, value_name = "DURATION", requires = "replace_artist_images", value_parser = parse_duration)]
    pub artist_refresh_after: Option<Duration>,

    /// Validate each tag write with ffprobe before it replaces the original: changes
    /// are applied to a temp copy, verified, then atomically swapped in. Requires
    /// ffprobe (ffmpeg) on PATH.
    #[arg(long)]
    pub verify: bool,

    /// Only look up items with no result on record yet (no cached hit or recorded
    /// "not found"). Use for fast incremental runs after a full pass.
    #[arg(long)]
    pub new_only: bool,

    /// Only re-check items previously recorded as "not found", skipping brand-new and
    /// already-resolved items. Useful to retry misses after lrclib/CAA add content.
    #[arg(long, conflicts_with = "new_only")]
    pub miss_only: bool,

    /// Don't retry an item recorded as "not found" within this long ago (e.g. `7d`,
    /// `12h`; units: s, m, h, d, w). Applies wherever a miss would be rechecked: normal
    /// runs, --miss-only, and --replace-artist-images.
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    pub retry_missed_after: Option<Duration>,

    /// Only process lyrics; skip cover art and artist images entirely.
    #[arg(long, conflicts_with = "cover_only")]
    pub lyrics_only: bool,

    /// Only process cover art; skip lyrics and artist images entirely.
    #[arg(long)]
    pub cover_only: bool,

    /// Only process artist images; skip lyrics and cover art entirely.
    #[arg(long, conflicts_with_all = ["lyrics_only", "cover_only"])]
    pub artist_images_only: bool,

    /// Skip the artist-images pass (lyrics and cover art only).
    #[arg(long, conflicts_with = "artist_images_only")]
    pub skip_artist_images: bool,

    /// Don't download Apple Music motion backdrops (`backdrops/backdrop.mp4`, remuxed
    /// with ffmpeg); still images only.
    #[arg(long)]
    pub skip_artist_videos: bool,

    /// Don't download Apple Music animated album covers (`cover.mp4` in each
    /// album folder, remuxed with ffmpeg).
    #[arg(long)]
    pub skip_cover_videos: bool,

    /// Write an `artist.nfo` in each artist folder (the artist's name and
    /// `MusicBrainz` id, so Jellyfin matches the folder to the right artist) and an
    /// `album.nfo` in each album folder (everything the tags say about the
    /// release, and every track). An existing file only gets what it lacks;
    /// folders holding compilations or several artists get no `artist.nfo`, and
    /// folders mixing several albums no `album.nfo`. Read from the tags, no
    /// network.
    #[arg(long, conflicts_with_all = ["skip_artist_images", "lyrics_only", "cover_only"])]
    pub write_nfo: bool,

    #[command(flatten)]
    pub jellyfin: JellyfinArgs,

    /// Don't talk to Jellyfin after the artist pass, even with the server set.
    #[arg(long)]
    pub skip_jellyfin: bool,
}

/// The Jellyfin server whose artist images are kept in line with the artist
/// folders. Both are needed; without them nothing talks to Jellyfin.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct JellyfinArgs {
    /// Jellyfin server URL (e.g. `http://192.168.1.10:8096`). After the artist
    /// pass, Jellyfin is made to show each artist folder's `folder.jpg`,
    /// `logo.png` and `backdrop.jpg`, with that backdrop first.
    #[arg(long, value_name = "URL", env = "GATEFOLD_JELLYFIN_URL")]
    pub jellyfin_url: Option<String>,

    /// Jellyfin API key (Dashboard → API Keys). Prefer --env-file: a flag value
    /// is visible in `ps`.
    #[arg(
        long,
        value_name = "KEY",
        env = "GATEFOLD_JELLYFIN_API_KEY",
        hide_env_values = true
    )]
    pub jellyfin_api_key: Option<String>,
}

impl JellyfinArgs {
    /// The URL and key, when both are set.
    pub fn server(&self) -> Option<(&str, &str)> {
        Some((
            self.jellyfin_url.as_deref().filter(|u| !u.is_empty())?,
            self.jellyfin_api_key.as_deref().filter(|k| !k.is_empty())?,
        ))
    }
}

#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// Reject an image you don't want, but stay open to a different one: writes a
    /// `.gatefold-<sha256>-skip` marker for it. Later runs replace the image as
    /// soon as another one is available and never write these exact contents
    /// again. Delete the marker to undo.
    Skip {
        /// Album covers (`cover.jpg`) or artist files (`folder.jpg`,
        /// `backdrop.jpg`, `backdrops/backdrop.mp4`, `logo.png`). Repeat for
        /// several (`--file a --file b`).
        #[arg(long = "file", value_parser = crate::paths::parse, value_name = "IMAGE", required_unless_present = "dirs")]
        images: Vec<PathBuf>,

        /// Artist or album folders, to skip every image gatefold wrote in them
        /// (album folders below an artist folder are left alone). Repeat for
        /// several.
        #[arg(long = "dir", value_parser = crate::paths::parse, value_name = "DIR")]
        dirs: Vec<PathBuf>,

        /// Take the skip back: remove the marker, so these contents are welcome
        /// again.
        #[arg(long)]
        undo: bool,
    },
    /// Never replace an image, even with `--replace-cover` /
    /// `--replace-artist-images`: writes the keep marker for its kind
    /// (`.gatefold-primary-keep`, `.gatefold-cover-keep`, …), or `.gatefold-keep`
    /// in a folder, keeping everything it governs (its per-image markers are
    /// removed). A skip of the image is taken back. Delete the marker to undo.
    Keep {
        /// Album covers (`cover.jpg`) or artist files (`folder.jpg`,
        /// `backdrop.jpg`, `backdrops/backdrop.mp4`, `logo.png`). Repeat for
        /// several.
        #[arg(long = "file", value_parser = crate::paths::parse, value_name = "IMAGE", required_unless_present = "dirs")]
        files: Vec<PathBuf>,

        /// Artist or album folders, to keep everything they govern. Repeat
        /// for several.
        #[arg(long = "dir", value_parser = crate::paths::parse, value_name = "DIR")]
        dirs: Vec<PathBuf>,

        /// Stop keeping: remove the marker (`--file`: the image's own marker;
        /// `--dir`: the folder's `.gatefold-keep`).
        #[arg(long)]
        undo: bool,
    },
    /// Move an artist file or album cover into its folder's archive,
    /// dated, as a replace run would. The file is skipped first (see `skip`), so
    /// later runs write a different image once one is available, never this
    /// one. `restore` brings it back.
    Archive {
        /// Artist files (`folder.jpg`, `backdrop.jpg`, `backdrops/backdrop.mp4`,
        /// `logo.png`) or album covers (`cover.jpg`, `cover.mp4`). Repeat for
        /// several.
        #[arg(long = "file", value_parser = crate::paths::parse, value_name = "FILE", required = true)]
        files: Vec<PathBuf>,
    },
    /// Shrink the images and motion backdrops already in a library, as gatefold
    /// does with everything it downloads: artist files and their
    /// archive, album covers (`cover.*`) and the front covers
    /// embedded in tracks. Images are optimized losslessly (pixels never change;
    /// JPEGs keep their Exif and colour profile); motion backdrops still as Apple
    /// served them get the 1080p x264 re-encode (needs ffmpeg with libx264; HDR
    /// and already re-encoded ones are left alone). Kept files (see `keep`) are
    /// left as they are; skipped ones stay skipped.
    Optimize {
        /// Folders to walk (a whole library, an artist, an album). Repeat for
        /// several.
        #[arg(long = "dir", value_parser = crate::paths::parse, value_name = "DIR", required = true)]
        dirs: Vec<PathBuf>,

        /// Report what would be saved without writing anything.
        #[arg(long)]
        dry_run: bool,

        /// Validate each track's new tag with ffprobe before it replaces the
        /// original (see the run's `--verify`). Requires ffprobe (ffmpeg).
        #[arg(long)]
        verify: bool,
    },
    /// Keep Jellyfin's artist images and the artist folders in line: `push`
    /// makes Jellyfin show the folders' images, `pull` brings the images only
    /// Jellyfin has into the folders.
    Jellyfin {
        #[command(subcommand)]
        action: JellyfinCommand,
    },
    /// Run as a daemon: run the config's `[jobs]` over the library, each on
    /// its own interval, run what the web UI asks for, and serve the web UI
    /// (see `[server]`). Stops on Ctrl-C / SIGTERM.
    Run,
    /// Fix sidecars named in another case than gatefold (and Jellyfin, on a
    /// disk that minds case) expect: `01. song.lrc` for `01. Song.flac`,
    /// `Cover.JPG`. Of several spellings side by side, the best is kept under
    /// the expected name (synced lyrics over plain) and the others are moved
    /// into the folder's archive.
    FixCase {
        /// Folders to walk (a whole library, an artist, an album). Repeat for
        /// several.
        #[arg(long = "dir", value_parser = crate::paths::parse, value_name = "DIR", required = true)]
        dirs: Vec<PathBuf>,

        /// List what would be fixed without changing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show the config gatefold uses (secrets masked), where it lives, or write
    /// an example one.
    Config {
        #[command(subcommand)]
        action: Option<ConfigCommand>,
    },
    /// List what gatefold changed, newest first: lyrics, covers, artist images,
    /// nfo files and markers, with the artist each belongs to. Every run that
    /// isn't a dry run records its changes in the state dir's `gatefold.db`.
    Changes {
        /// Only this artist's changes (any part of the name, any case).
        #[arg(long, value_name = "NAME")]
        artist: Option<String>,

        /// Only changes in this artist (or album) folder.
        #[arg(long, value_parser = crate::paths::parse, value_name = "DIR")]
        dir: Option<PathBuf>,

        /// Only this kind of change: lyrics, covers, artist, nfo or files.
        #[arg(long, value_name = "KIND", value_parser = ["lyrics", "covers", "artist", "nfo", "files"])]
        kind: Option<String>,

        /// How many to show.
        #[arg(long, default_value_t = 50, value_name = "N")]
        limit: usize,
    },
    /// Print an album folder's tracks, one per line, as `<track>. <title>
    /// <duration>`, read from the tags of the audio files directly in it.
    /// Albums with several discs get a `Disc N` heading per disc.
    Tracklist {
        /// Album folder (not walked recursively).
        #[arg(long, value_parser = crate::paths::parse, value_name = "DIR", required = true)]
        dir: PathBuf,
    },
    /// Bring back an artist file or album cover from its folder's
    /// archive. The file it replaces is skipped (see `skip`) and
    /// archived. With the Jellyfin server set, Jellyfin is told to show it.
    Restore {
        /// Artist or album folder: list what's in its archive and ask
        /// which one to restore.
        #[arg(
            long,
            value_parser = crate::paths::parse,
            value_name = "DIR",
            required_unless_present = "file",
            conflicts_with = "file"
        )]
        dir: Option<PathBuf>,

        /// A file in an artist or album folder's archive, restored
        /// without asking. A cover is embedded in the album's tracks again too.
        #[arg(long, value_parser = crate::paths::parse, value_name = "FILE")]
        file: Option<PathBuf>,

        /// Also keep the restored file (see `keep`), so `--replace-artist-images`
        /// / `--replace-cover` never replace it.
        #[arg(long)]
        keep: bool,

        /// Load `GATEFOLD_JELLYFIN_URL` / `GATEFOLD_JELLYFIN_API_KEY` from a
        /// `KEY=VALUE` env file (see the main command).
        #[arg(long, value_name = "FILE")]
        env_file: Option<PathBuf>,

        /// With the Jellyfin server set, the artist is rescanned there after the
        /// restore and its images pushed (see `jellyfin push`), so Jellyfin
        /// shows the restored file.
        #[command(flatten)]
        jellyfin: JellyfinArgs,

        /// Don't tell Jellyfin about the restore, even with the server set.
        #[arg(long)]
        skip_jellyfin: bool,
    },
}

/// `gatefold jellyfin` actions.
#[derive(Debug, Clone, Subcommand)]
pub enum JellyfinCommand {
    /// Make Jellyfin show each artist folder's own images: `folder.*` as its
    /// photo, `logo.*` as its logo, and `backdrop.*` as its first backdrop.
    /// Older backdrops Jellyfin stored itself are kept, after ours (they're
    /// deleted and uploaded again, as Jellyfin has no safe way to reorder).
    /// Photos and logos Jellyfin stored itself are replaced by the folder's.
    /// Anything deleted is saved first under the state dir's
    /// `backup/jellyfin/`. Nothing in the artist folders is changed. A run
    /// with the Jellyfin server set does this after its artist pass.
    Push(JellyfinTarget),
    /// Copy the artist images only Jellyfin has (from its metadata providers
    /// or uploads) into the artist folders: written when the folder has none
    /// of that kind, otherwise archived, dated, in the archive for
    /// `gatefold restore`. Existing files are never replaced, and Jellyfin
    /// isn't changed: run `push` next so it shows the folders' files. JPEG and
    /// PNG only; other formats stay in Jellyfin.
    Pull(JellyfinTarget),
    /// Have Jellyfin rescan each artist folder, then `push`. The rescan is
    /// always asked for, with no check first, so Jellyfin notices files
    /// replaced under the same name (as after `restore`). A folder Jellyfin
    /// doesn't have yet is reported to it as new and pushed once it's scanned
    /// in (Jellyfin waits about a minute first). A dry run changes nothing.
    Refresh(JellyfinTarget),
}

/// What `gatefold jellyfin push` / `pull` / `refresh` work on.
#[derive(Debug, Clone, clap::Args)]
pub struct JellyfinTarget {
    /// Artist folders, or a library whose subfolders are artist folders.
    /// Repeat for several.
    #[arg(long = "dir", value_parser = crate::paths::parse, value_name = "DIR", required = true)]
    pub dirs: Vec<PathBuf>,

    /// Report what would change without changing anything.
    #[arg(long)]
    pub dry_run: bool,

    /// Load `GATEFOLD_JELLYFIN_URL` / `GATEFOLD_JELLYFIN_API_KEY` from a
    /// `KEY=VALUE` env file (see the main command).
    #[arg(long, value_name = "FILE")]
    pub env_file: Option<PathBuf>,

    #[command(flatten)]
    pub jellyfin: JellyfinArgs,
}

/// `30d`, `12h`, `90m`, `45s`, `2w`: a whole number plus a unit.
/// An Apple Music artist URL → its numeric artist id.
fn parse_apple_url(text: &str) -> Result<String, String> {
    crate::musicbrainz::apple_artist_id(text).ok_or_else(|| {
        "expected an Apple Music artist URL, like https://music.apple.com/us/artist/name/123456"
            .to_string()
    })
}

pub fn parse_duration(text: &str) -> Result<Duration, String> {
    let text = text.trim();
    let digits = text.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let unit = &text[digits.len()..];
    let n: u64 = digits
        .parse()
        .map_err(|_| format!("expected a number followed by s/m/h/d/w, got `{text}`"))?;
    let secs = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        "w" => 7 * 86_400,
        _ => {
            return Err(format!(
                "unknown unit `{unit}` in `{text}`; use s, m, h, d or w"
            ));
        }
    };
    n.checked_mul(secs)
        .map(Duration::from_secs)
        .ok_or_else(|| format!("`{text}` is too long"))
}

/// `30d` / `12h` / `90m` / `45s`, using the largest unit that divides evenly.
pub fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    for (unit, size) in [("w", 7 * 86_400), ("d", 86_400), ("h", 3600), ("m", 60)] {
        if secs > 0 && secs.is_multiple_of(size) {
            return format!("{}{unit}", secs / size);
        }
    }
    format!("{secs}s")
}

/// The `User-Agent` gatefold sends unless told otherwise.
pub fn default_user_agent() -> String {
    format!(
        "gatefold/{} (https://github.com/fnando/gatefold)",
        env!("CARGO_PKG_VERSION")
    )
}

impl Cli {
    /// Resolve the `User-Agent`, falling back to a descriptive default.
    pub fn user_agent(&self) -> String {
        self.user_agent.clone().unwrap_or_else(default_user_agent)
    }

    pub fn lyrics_enabled(&self) -> bool {
        !self.cover_only && !self.artist_images_only
    }

    pub fn cover_enabled(&self) -> bool {
        !self.lyrics_only && !self.artist_images_only
    }

    /// `--lyrics-only` / `--cover-only` mean "only that", so they skip this pass too.
    pub fn artist_images_enabled(&self) -> bool {
        !self.skip_artist_images && !self.lyrics_only && !self.cover_only
    }
}

/// Reject the main command's own flags given with a subcommand
/// (`gatefold --dry-run skip …`): they only apply to a run, so they'd be
/// silently ignored. Global flags (`--config`) go anywhere. clap's
/// `args_conflicts_with_subcommands` would do this, but it rejects global
/// flags before a subcommand too.
pub fn reject_run_flags(matches: &ArgMatches) -> Result<(), clap::Error> {
    let Some((name, _)) = matches.subcommand() else {
        return Ok(());
    };
    let mut command = Cli::command();
    let given = command
        .get_arguments()
        .filter(|arg| !arg.is_global_set())
        .find(|arg| {
            matches!(
                matches.value_source(arg.get_id().as_str()),
                Some(ValueSource::CommandLine)
            )
        })
        .map(|arg| {
            arg.get_long()
                .map_or_else(|| arg.get_id().to_string(), |long| format!("--{long}"))
        });
    match given {
        Some(flag) => Err(command.error(
            clap::error::ErrorKind::ArgumentConflict,
            format!("{flag} applies to a run, not to `gatefold {name}`"),
        )),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::FromArgMatches;

    #[test]
    fn parses_units() {
        assert_eq!(parse_duration("45s").unwrap(), Duration::from_secs(45));
        assert_eq!(parse_duration("90m").unwrap(), Duration::from_mins(90));
        assert_eq!(parse_duration("12h").unwrap(), Duration::from_hours(12));
        assert_eq!(parse_duration("30d").unwrap(), Duration::from_hours(720));
        assert_eq!(parse_duration("2w").unwrap(), Duration::from_hours(336));
        assert_eq!(parse_duration(" 1d ").unwrap(), Duration::from_hours(24));
    }

    #[test]
    fn rejects_bad_input() {
        for bad in ["", "30", "d", "30x", "-1d", "1.5h", "99999999999999999999d"] {
            assert!(parse_duration(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn formats_with_largest_even_unit() {
        assert_eq!(format_duration(Duration::from_hours(720)), "30d");
        assert_eq!(format_duration(Duration::from_hours(336)), "2w");
        assert_eq!(format_duration(Duration::from_mins(90)), "90m");
        assert_eq!(format_duration(Duration::from_secs(90)), "90s");
        assert_eq!(format_duration(Duration::ZERO), "0s");
    }

    #[test]
    fn refresh_window_requires_replace() {
        let base = ["gatefold"];
        assert!(
            Cli::try_parse_from(base.iter().chain(["--artist-refresh-after", "30d"].iter()))
                .is_err()
        );
        let cli = Cli::try_parse_from(
            base.iter()
                .chain(["--replace-artist-images", "--artist-refresh-after", "30d"].iter()),
        )
        .unwrap();
        assert_eq!(cli.artist_refresh_after, Some(Duration::from_hours(720)));
    }

    #[test]
    fn jellyfin_server_is_set_on_the_run_and_the_subcommands() {
        let server = [
            "--jellyfin-url",
            "http://jf:8096",
            "--jellyfin-api-key",
            "k",
        ];
        let run = Cli::try_parse_from(["gatefold"].iter().chain(server.iter())).unwrap();
        assert_eq!(run.jellyfin.server(), Some(("http://jf:8096", "k")));

        for action in ["push", "pull", "refresh"] {
            let args = [
                "gatefold",
                "jellyfin",
                action,
                "--dir",
                "/music",
                "--dry-run",
            ];
            let sub = Cli::try_parse_from(args.iter().chain(server.iter())).unwrap();
            let Some(Command::Jellyfin { action: parsed }) = sub.command else {
                panic!("expected the jellyfin subcommand");
            };
            let (JellyfinCommand::Push(target)
            | JellyfinCommand::Pull(target)
            | JellyfinCommand::Refresh(target)) = &parsed;
            assert_eq!(matches!(parsed, JellyfinCommand::Pull(_)), action == "pull");
            assert_eq!(
                matches!(parsed, JellyfinCommand::Refresh(_)),
                action == "refresh"
            );
            assert!(target.dry_run);
            assert_eq!(target.jellyfin.server(), Some(("http://jf:8096", "k")));
        }
        assert_eq!(JellyfinArgs::default().server(), None);
    }

    #[test]
    fn apple_url_takes_an_apple_music_artist_url() {
        let cli = Cli::try_parse_from([
            "gatefold",
            "--apple-url",
            "https://music.apple.com/br/artist/dead-fish/1234567",
        ])
        .unwrap();
        assert_eq!(cli.apple_url.as_deref(), Some("1234567"));
        for bad in [
            "https://open.spotify.com/artist/7Lvg39k5XgXevGR767ikYI",
            "https://music.apple.com/br/album/afasia/1234567",
        ] {
            assert!(Cli::try_parse_from(["gatefold", "--apple-url", bad]).is_err());
        }
        assert!(
            Cli::try_parse_from([
                "gatefold",
                "--lyrics-only",
                "--apple-url",
                "https://music.apple.com/us/artist/x/1"
            ])
            .is_err()
        );
    }

    #[test]
    fn skip_takes_several_files() {
        let cli = Cli::try_parse_from([
            "gatefold",
            "skip",
            "--file",
            "a/folder.jpg",
            "--file",
            "b/cover.jpg",
        ])
        .unwrap();
        let Some(Command::Skip { images, dirs, .. }) = cli.command else {
            panic!("expected the skip subcommand");
        };
        assert_eq!(
            images,
            [PathBuf::from("a/folder.jpg"), PathBuf::from("b/cover.jpg")]
        );
        assert_eq!(dirs, Vec::<PathBuf>::new());
        assert!(Cli::try_parse_from(["gatefold", "skip"]).is_err());
        let Some(Command::Skip { images, dirs, .. }) =
            Cli::try_parse_from(["gatefold", "skip", "--dir", "Kemuri", "--dir", "AFI"])
                .unwrap()
                .command
        else {
            panic!("expected the skip subcommand");
        };
        assert_eq!(images, Vec::<PathBuf>::new());
        assert_eq!(dirs, [PathBuf::from("Kemuri"), PathBuf::from("AFI")]);
        assert!(
            Cli::try_parse_from(["gatefold", "skip", "a/folder.jpg"]).is_err(),
            "no positional images"
        );
        assert!(
            Cli::try_parse_from(["gatefold", "skip", "--file", "a", "b"]).is_err(),
            "one image per --file"
        );
    }

    #[test]
    fn cover_art_size_is_a_sensible_number_of_pixels() {
        let cli = Cli::try_parse_from(["gatefold"]).unwrap();
        assert_eq!(cli.cover_art_size, 1500);
        assert!(!cli.upgrade_cover);
        let cli = Cli::try_parse_from(["gatefold", "--cover-art-size", "2000", "--upgrade-cover"])
            .unwrap();
        assert_eq!(cli.cover_art_size, 2000);
        assert!(cli.upgrade_cover);
        assert!(Cli::try_parse_from(["gatefold", "--cover-art-size", "50"]).is_err());
        assert!(Cli::try_parse_from(["gatefold", "--cover-art-size", "9000"]).is_err());
        assert!(Cli::try_parse_from(["gatefold", "--cover-art-size", "big"]).is_err());
    }

    #[test]
    fn dry_run_goes_with_everything() {
        assert!(
            Cli::try_parse_from(["gatefold", "--dry-run"])
                .unwrap()
                .dry_run
        );
        assert!(
            Cli::try_parse_from(["gatefold", "--dry-run", "--write-nfo", "--replace-cover"])
                .is_ok()
        );
        assert!(
            Cli::try_parse_from(["gatefold", "--cache-only"]).is_err(),
            "dropped for --dry-run"
        );
    }

    #[test]
    fn write_nfo_goes_with_the_artist_pass() {
        assert!(
            Cli::try_parse_from(["gatefold", "--write-nfo"])
                .unwrap()
                .write_nfo
        );
        assert!(Cli::try_parse_from(["gatefold", "--write-nfo", "--artist-images-only"]).is_ok());
        assert!(Cli::try_parse_from(["gatefold", "--write-nfo", "--lyrics-only"]).is_err());
        assert!(Cli::try_parse_from(["gatefold", "--write-nfo", "--skip-artist-images"]).is_err());
    }

    #[test]
    fn restore_takes_the_jellyfin_server() {
        let args = [
            "gatefold",
            "restore",
            "--dir",
            "Kemuri",
            "--jellyfin-url",
            "http://jf:8096",
            "--jellyfin-api-key",
            "k",
        ];
        let Some(Command::Restore { jellyfin, .. }) = Cli::try_parse_from(args).unwrap().command
        else {
            panic!("expected the restore subcommand");
        };
        assert_eq!(jellyfin.server(), Some(("http://jf:8096", "k")));

        let skip = args.iter().copied().chain(["--skip-jellyfin"]);
        let Some(Command::Restore { skip_jellyfin, .. }) =
            Cli::try_parse_from(skip).unwrap().command
        else {
            panic!("expected the restore subcommand");
        };
        assert!(skip_jellyfin);
        let run = Cli::try_parse_from(["gatefold", "--skip-jellyfin"]).unwrap();
        assert!(run.skip_jellyfin);
    }

    #[test]
    fn restore_takes_either_a_dir_or_a_file() {
        let parse = |args: &[&str]| Cli::try_parse_from(["gatefold", "restore"].iter().chain(args));
        assert!(parse(&[]).is_err());
        assert!(parse(&["Kemuri"]).is_err(), "no positional path");
        assert!(parse(&["--dir", "a", "--file", "b"]).is_err());
        let Some(Command::Restore {
            dir, file, keep, ..
        }) = parse(&["--dir", "Kemuri"]).unwrap().command
        else {
            panic!("expected the restore subcommand");
        };
        assert_eq!(
            (dir, file, keep),
            (Some(PathBuf::from("Kemuri")), None, false)
        );
        let Some(Command::Restore { keep, .. }) =
            parse(&["--dir", "Kemuri", "--keep"]).unwrap().command
        else {
            panic!("expected the restore subcommand");
        };
        assert!(keep);
        assert!(
            parse(&[
                "--file",
                "Kemuri/@gatefold/archive/primary/folder-2026-01-31.jpg"
            ])
            .is_ok()
        );
    }

    #[test]
    fn keep_takes_files_and_dirs() {
        let parse = |args: &[&str]| Cli::try_parse_from(["gatefold", "keep"].iter().chain(args));
        let Some(Command::Keep { files, dirs, .. }) = parse(&[
            "--dir",
            "Kemuri",
            "--file",
            "Kemuri/folder.jpg",
            "--file",
            "Kemuri/logo.png",
        ])
        .unwrap()
        .command
        else {
            panic!("expected the keep subcommand");
        };
        assert_eq!(files.len(), 2);
        assert_eq!(dirs, [PathBuf::from("Kemuri")]);
        assert!(parse(&["--dir", "Kemuri"]).is_ok());
        assert!(parse(&[]).is_err());
        assert!(parse(&["Kemuri"]).is_err(), "no positional paths");
        assert!(parse(&["--dir", "a", "b"]).is_err(), "one folder per --dir");
    }

    #[test]
    fn archive_takes_one_file_per_flag() {
        let parse = |args: &[&str]| Cli::try_parse_from(["gatefold", "archive"].iter().chain(args));
        let Some(Command::Archive { files }) =
            parse(&["--file", "Kemuri/backdrop.jpg", "--file", "Kemuri/logo.png"])
                .unwrap()
                .command
        else {
            panic!("expected the archive subcommand");
        };
        assert_eq!(files.len(), 2);
        assert!(parse(&[]).is_err());
        assert!(parse(&["--file", "a", "b"]).is_err(), "one file per --file");
    }

    #[test]
    fn a_run_scans_dir() {
        let cli = Cli::try_parse_from(["gatefold", "--dir", "/music"]).unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.dir, PathBuf::from("/music"));
        let cli = Cli::try_parse_from(["gatefold"]).unwrap();
        assert_eq!(cli.dir, PathBuf::from("."));
        assert!(
            Cli::try_parse_from(["gatefold", "/music"]).is_err(),
            "no positional folder"
        );
    }

    /// Parse as `main` does, run flags with a subcommand rejected.
    fn parse_checked(args: &[&str]) -> Result<Cli, clap::Error> {
        let matches = Cli::command()
            .try_get_matches_from(std::iter::once("gatefold").chain(args.iter().copied()))?;
        reject_run_flags(&matches)?;
        Cli::from_arg_matches(&matches)
    }

    #[test]
    fn config_goes_before_or_after_any_command() {
        let commands: [&[&str]; 9] = [
            &[],
            &["skip", "--file", "a/folder.jpg"],
            &["keep", "--dir", "a"],
            &["archive", "--file", "a/cover.jpg"],
            &["restore", "--dir", "a"],
            &["changes"],
            &["config", "path"],
            &["jellyfin", "push", "--dir", "a"],
            &["run"],
        ];
        for command in commands {
            let before: Vec<&str> = ["--config", "c.toml"]
                .iter()
                .chain(command)
                .copied()
                .collect();
            let after: Vec<&str> = command
                .iter()
                .chain(&["--config", "c.toml"])
                .copied()
                .collect();
            for args in [before, after] {
                let cli = parse_checked(&args).unwrap_or_else(|err| panic!("{args:?}: {err}"));
                assert_eq!(cli.config, Some(PathBuf::from("c.toml")), "{args:?}");
            }
        }
    }

    #[test]
    fn run_flags_are_rejected_with_a_command() {
        for args in [
            &["--dry-run", "skip", "--file", "a/folder.jpg"][..],
            &["--dir", "/music", "changes"],
            &["--delay-ms", "10", "run"],
        ] {
            let err = parse_checked(args).unwrap_err().to_string();
            assert!(err.contains("applies to a run"), "{args:?}: {err}");
        }
        assert!(parse_checked(&["--dry-run", "--dir", "/music"]).is_ok());
    }
}

#[derive(Debug, Clone, Subcommand)]
pub enum ConfigCommand {
    /// Print the config file's path.
    Path,
    /// Write an example config to the config path (never over an existing one).
    Init,
}
