mod album_archive;
mod apple;
mod archive;

mod artist;
mod backup;
mod casefix;
mod changes;
mod cli;
mod config;
mod config_edit;
mod coverart;
mod daemon;
mod db;
mod events;
mod folders;
mod imagesize;
mod jellyfin;
mod keep;
mod lock;
mod lossless;
mod lrclib;
mod metadata;
mod musicbrainz;
mod net;
mod nfo;
mod optimize;
mod paths;
mod progress;
mod restore;
mod revision;
mod sample;
mod scanner;
mod shutdown;
mod skip;
mod state;
mod store;
mod tracklist;
mod verify;
mod video;
mod web;
mod wikidata;
mod writer;

use anyhow::{Context, Result};
use artist::{ArtistRecord, Resolved, Source};
use backup::Backup;
use clap::{CommandFactory, FromArgMatches};
use cli::Cli;
use lrclib::{Client, Fetched, LyricsRecord, Query, Unauthorized};
use metadata::{Fingerprint, TrackMetadata};
use progress::Progress;
use revision::Revisions;
use scanner::Track;
use state::{State, digest_for, digest_str};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use writer::ArtistImage;

fn main() -> Result<()> {
    load_env_file()?;
    let config = config::init(config::flag_from_args(std::env::args().skip(1)))?;
    config::export_env(config);
    let matches = Cli::command().get_matches();
    cli::reject_run_flags(&matches).unwrap_or_else(|err| err.exit());
    let mut cli = Cli::from_arg_matches(&matches).unwrap_or_else(|err| err.exit());
    config.apply(&mut cli, &matches);
    init_store()?;

    if matches!(cli.command, Some(cli::Command::Run)) {
        return daemon::start(cli);
    }
    if let Some(command) = &cli.command {
        return run_command(command);
    }
    // Without --dir, every library folder in the config gets its own run.
    let dir_given = matches!(
        matches.value_source("dir"),
        Some(clap::parser::ValueSource::CommandLine)
    );
    let dirs = match config.library() {
        libraries if !dir_given && !libraries.is_empty() => libraries,
        _ => vec![cli.dir.clone()],
    };
    let state_dir = resolve_state_dir()?;
    for dir in dirs {
        let cli = Cli { dir, ..cli.clone() };
        let recorder = open_recorder(&state_dir, &cli);
        let result = run(&cli, &state_dir, recorder.clone());
        if let Some(recorder) = &recorder {
            finish_recorded_run(recorder, &result);
        }
        result?;
    }
    Ok(())
}

/// A run ended early because a stop was asked for (`gatefold run`).
#[derive(Debug)]
struct Stopped;

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("stopped")
    }
}

impl std::error::Error for Stopped {}

/// Fail with [`Stopped`] once a stop was asked for.
fn check_stop() -> Result<()> {
    if events::stopping() {
        Err(Stopped.into())
    } else {
        Ok(())
    }
}

/// How a run ended: `ok`, `stopped` or `failed`.
fn run_status(result: &Result<Summary>) -> &'static str {
    match result {
        Ok(_) => "ok",
        Err(err) if err.is::<Stopped>() => "stopped",
        Err(_) => "failed",
    }
}

/// Note in `gatefold.db` how a recorded run ended, with its counts.
fn finish_recorded_run(recorder: &changes::Recorder, result: &Result<Summary>) {
    let Some(id) = recorder.run_id() else {
        return;
    };
    let status = run_status(result);
    let (summary, error) = match result {
        Ok(summary) => (serde_json::to_string(summary).ok(), None),
        Err(_) if status == "stopped" => (None, None),
        Err(err) => (None, Some(format!("{err:#}"))),
    };
    if let Err(err) = recorder
        .db()
        .finish_run(id, status, summary.as_deref(), error.as_deref())
    {
        eprintln!("warning: couldn't record the run in gatefold.db: {err:#}");
    }
}

/// The run's entry in `gatefold.db`, where its changes are recorded. A dry run
/// changes nothing, so it records nothing. A database that can't be opened
/// is reported and the run goes on without it.
fn open_recorder(state_dir: &Path, cli: &Cli) -> Option<Arc<changes::Recorder>> {
    if cli.dry_run {
        return None;
    }
    open_recorder_for(state_dir, cli, ("cli", None))
}

/// A run's entry in `gatefold.db`, started by `trigger` (`cli`, `schedule`,
/// `manual`). A dry run gets one too (its log is kept), but records no changes.
fn open_recorder_for(
    state_dir: &Path,
    cli: &Cli,
    trigger: (&str, Option<&str>),
) -> Option<Arc<changes::Recorder>> {
    let root = std::fs::canonicalize(&cli.dir).unwrap_or_else(|_| cli.dir.clone());
    let opened = db::Db::open_in(state_dir).and_then(|db| {
        let id = db.start_run(trigger, &root, cli.dry_run)?;
        Ok(changes::Recorder::new(db, Some(id)))
    });
    match opened {
        Ok(recorder) => Some(Arc::new(recorder)),
        Err(err) => {
            eprintln!("warning: not recording changes in gatefold.db: {err:#}");
            None
        }
    }
}

/// One run over `cli.dir`: lyrics and covers track by track, then artist
/// images, nfo files and Jellyfin. Prints as it goes and returns the counts.
fn run(cli: &Cli, state_dir: &Path, recorder: Option<Arc<changes::Recorder>>) -> Result<Summary> {
    if cli.verify {
        verify::ensure_available()?;
    }

    let state = State::new(state_dir)
        .with_context(|| format!("preparing state dir {}", state_dir.display()))?;

    let delay = Duration::from_millis(cli.delay_ms);
    // Seed per-track estimate: one request per enabled step plus rough RTT. With
    // only artist images enabled the track loop just reads (cached) metadata.
    let track_requests = f64::from(u8::from(cli.lyrics_enabled()) + u8::from(cli.cover_enabled()));
    let seed_secs = if track_requests > 0.0 {
        delay.as_secs_f64().mul_add(track_requests, 1.0)
    } else {
        0.05
    };

    // Canonical so artist-folder matching can walk up to (and include) the root
    // even when it was given as `.`.
    let root = std::fs::canonicalize(&cli.dir).unwrap_or_else(|_| cli.dir.clone());
    let tracks = scanner::scan(&root);
    // Artist images alone only need each album folder's album artist: read a
    // few tracks per folder rather than every one.
    let artist_only = !cli.lyrics_enabled() && !cli.cover_enabled();
    let folders = artist_only.then(|| sample::by_folder(&tracks));
    let to_read = folders
        .as_ref()
        .map_or(tracks.len(), |folders| folders.iter().map(Vec::len).sum());
    let bar = if artist_only {
        "reading tags"
    } else {
        "processing"
    };
    let progress = Progress::new(bar, to_read, seed_secs).with_recorder(recorder);

    let mb_client = musicbrainz::Client::new(&cli.musicbrainz_url, cli.user_agent(), delay);
    let mb_host = (!mb_client.is_public()).then(|| mb_client.host());
    progress.headline(&run_summary(cli, mb_host.as_deref()));

    log_scan(&progress, &root, &tracks, folders.as_deref(), to_read);

    // Reading a few tags per folder is quick, and "Scanning" already says what
    // is read, so an artist-only run has no estimate or section of its own here.
    if !artist_only {
        progress.section("Estimating");
        progress.log_initial_estimate();
    }

    let services = Services::new(cli, mb_client, delay, &progress);
    let revisions = Revisions::new();

    if !artist_only {
        progress.section(&section_title(cli, "Processing"));
    }

    let mut summary = Summary::default();
    let artist_jobs = if let Some(folders) = &folders {
        run_artist_scan(&root, &state, &progress, folders, &mut summary)?
    } else {
        run_track_pass(
            cli,
            &root,
            &state,
            (&services, &revisions),
            &progress,
            &tracks,
            &mut summary,
        )?
    };
    progress.finish();

    if let Some(apple_id) = &cli.apple_url {
        pin_apple_id(&state, &progress, &artist_jobs, apple_id)?;
    }

    if cli.artist_images_enabled() {
        run_artist_pass(
            cli,
            &state,
            &services,
            &revisions,
            &progress,
            delay,
            &artist_jobs,
            &mut summary,
        );
    }

    check_stop()?;
    if cli.write_nfo && cli.artist_images_enabled() {
        summary.nfo = Some(run_nfo_pass(
            &state,
            &progress,
            (&root, &tracks),
            &artist_jobs,
            cli.dry_run,
        ));
    }

    if !cli.skip_jellyfin
        && cli.artist_images_enabled()
        && let Some(server) = cli.jellyfin.server()
    {
        summary.jellyfin = Some(run_jellyfin_pass(
            cli,
            server,
            &state,
            &revisions,
            &progress,
            &artist_jobs,
        ));
    }

    progress.section("Summary");
    summary.print(&progress, cli);
    Ok(summary)
}

/// Counts for one kind of nfo file.
#[derive(Debug, Default, serde::Serialize)]
struct NfoTally {
    wrote: u64,
    completed: u64,
    already: u64,
    skipped: u64,
    errors: u64,
}

impl NfoTally {
    /// Count one file and log what needs saying; `file` names it
    /// (`artist.nfo`), `id` is the `MusicBrainz` id the tags give.
    /// `change` describes the file, recorded when it was written or completed.
    fn record(
        &mut self,
        progress: &Progress,
        (label, file, id): (&str, &str, &str),
        (result, mut change): (Result<nfo::Outcome>, changes::Change),
        dry_run: bool,
    ) {
        match result {
            Ok(nfo::Outcome::Wrote) => {
                self.wrote += 1;
                let wrote = act(dry_run, "wrote", "write");
                progress.info(format!("✓ {label}: {wrote} {file}"));
                if !dry_run {
                    progress.change(&change);
                }
            }
            Ok(nfo::Outcome::Completed) => {
                self.completed += 1;
                let completed = act(dry_run, "completed", "complete");
                progress.info(format!("✓ {label}: {completed} {file}"));
                if !dry_run {
                    change.action = changes::Action::Replaced;
                    progress.change(&change);
                }
            }
            Ok(nfo::Outcome::Already) => self.already += 1,
            Ok(nfo::Outcome::Differs(found)) => {
                self.already += 1;
                progress.info(format!(
                    "· {label}: {file} names another MusicBrainz id ({found}, tags say {id})"
                ));
            }
            Ok(nfo::Outcome::WrongRoot) => {
                self.skipped += 1;
                progress.info(format!(
                    "· {label}: {file} isn't one gatefold reads, left alone"
                ));
            }
            Err(err) => {
                self.errors += 1;
                progress.info(format!("✗ {label}: {file}: {err:#}"));
            }
        }
    }

    fn summary(&self, file: &str, dry_run: bool) -> String {
        format!(
            "{} {} {file}, {} {}, already {}, skipped {}, errors {}",
            act(dry_run, "wrote", "write"),
            self.wrote,
            act(dry_run, "completed", "complete"),
            self.completed,
            self.already,
            self.skipped,
            self.errors
        )
    }
}

/// What the nfo pass did, per kind of file.
#[derive(Debug, Default, serde::Serialize)]
struct NfoSummary {
    artists: NfoTally,
    albums: NfoTally,
}

/// `--write-nfo`: an `artist.nfo` in each artist folder found and an
/// `album.nfo` in each album folder (see [`nfo`]). Problems are logged; they
/// never fail the run.
fn run_nfo_pass(
    state: &State,
    progress: &Progress,
    (root, tracks): (&Path, &[Track]),
    jobs: &ArtistJobs,
    dry_run: bool,
) -> NfoSummary {
    progress.section(if dry_run { "nfo (dry run)" } else { "nfo" });
    let summary = NfoSummary {
        artists: write_artist_nfos(state, progress, jobs, dry_run),
        albums: write_album_nfos(state, progress, (root, tracks), jobs, dry_run),
    };
    let (artists, albums) = (&summary.artists, &summary.albums);
    if artists.wrote
        + artists.completed
        + artists.errors
        + albums.wrote
        + albums.completed
        + albums.errors
        == 0
    {
        progress.info(format!(
            "· nothing to write ({} already complete, {} skipped)",
            artists.already + albums.already,
            artists.skipped + albums.skipped
        ));
    }
    summary
}

/// An `artist.nfo` per artist folder, naming the artist and its `MusicBrainz` id.
fn write_artist_nfos(
    state: &State,
    progress: &Progress,
    jobs: &ArtistJobs,
    dry_run: bool,
) -> NfoTally {
    let mut tally = NfoTally::default();
    let mut claims: BTreeMap<&Path, usize> = BTreeMap::new();
    for job in jobs.by_id.values() {
        for folder in &job.folders {
            *claims.entry(folder.as_path()).or_default() += 1;
        }
    }
    progress.info(format!("{} artist folder(s)", claims.len()));
    for (folder, credit) in &jobs.joint {
        tally.skipped += 1;
        progress.info(joint_line(folder, credit, "no artist.nfo"));
    }
    for job in jobs.by_id.values() {
        let mb_name = state
            .load_musicbrainz_artist(&job.mbid)
            .ok()
            .flatten()
            .and_then(|record| record["name"].as_str().map(String::from));
        for folder in &job.folders {
            let label = folder_label(folder);
            let skip = nfo::artist_title(
                &label,
                mb_name.as_deref(),
                &job.name,
                claims[folder.as_path()],
            );
            let name = match skip {
                Ok(name) => name,
                Err(skip) => {
                    tally.skipped += 1;
                    match skip {
                        nfo::Skip::Compilation => {}
                        nfo::Skip::Shared => progress.info(format!(
                            "· {label}: no artist.nfo, albums of several artists live here"
                        )),
                        nfo::Skip::OtherName(name) => progress.info(format!(
                            "· {label}: no artist.nfo, {} is named \"{name}\"",
                            job.mbid
                        )),
                    }
                    continue;
                }
            };
            let held = folders::hold([folder.as_path()]);
            let result = nfo::write_artist(folder, name, &job.mbid, dry_run);
            drop(held);
            let what = (label.as_str(), nfo::ARTIST_FILE, job.mbid.as_str());
            let change = changes::Change {
                kind: changes::Kind::ArtistNfo,
                action: changes::Action::Created,
                artist: Some(job.name.clone()),
                artist_dir: Some(folder.clone()),
                album_dir: None,
                file: folder.join(nfo::ARTIST_FILE),
                source: None,
            };
            tally.record(progress, what, (result, change), dry_run);
        }
    }
    tally
}

/// The log line for an artist folder named after a joint credit, skipped.
fn joint_line(folder: &Path, credit: &str, what: &str) -> String {
    format!(
        "· {}: {what}, joint credit \"{credit}\" (several artists), skipped",
        folder_label(folder)
    )
}

/// An `album.nfo` per album folder, from every track's tags (read from the
/// metadata cache, so only changed files are parsed again).
fn write_album_nfos(
    state: &State,
    progress: &Progress,
    (root, tracks): (&Path, &[Track]),
    jobs: &ArtistJobs,
    dry_run: bool,
) -> NfoTally {
    let mut tally = NfoTally::default();
    let mut read = Vec::with_capacity(tracks.len());
    for track in tracks {
        progress.status(track_name(track));
        match track_metadata(state, track) {
            Ok(meta) => read.push((track.path.clone(), meta)),
            Err(err) => {
                tally.errors += 1;
                progress.info(format!("✗ {}: {err:#}", track.path.display()));
            }
        }
    }
    let artist_folders: BTreeSet<PathBuf> = jobs
        .by_id
        .values()
        .flat_map(|job| job.folders.iter().cloned())
        .chain(jobs.joint.keys().cloned())
        .collect();
    let (albums, skipped) = nfo::album_folders(root, &artist_folders, &read);
    progress.info(format!("{} album folder(s)", albums.len()));
    for (folder, why) in skipped {
        tally.skipped += 1;
        let label = album_label(root, &folder);
        match why {
            nfo::AlbumSkip::Mixed => progress.info(format!(
                "· {label}: no album.nfo, tracks of several albums live here"
            )),
            // Loose tracks in an artist folder or the root: nothing to say.
            nfo::AlbumSkip::NotAnAlbumFolder => {}
        }
    }
    for (folder, metas) in albums {
        let album = nfo::album_from(&metas);
        let label = album_label(root, &folder);
        if let Some((credit, ids)) = nfo::joint_album_artist_tag(&metas) {
            progress.info(format!(
                "· {label}: ALBUMARTIST is one value, \"{credit}\", for {ids} artists; \
                 Jellyfin may rename the first one, so split it into one value per artist"
            ));
        }
        let id = album.release_id.clone().unwrap_or_default();
        let held = folders::hold([folder.as_path()]);
        let result = nfo::write_album(&folder, &album, dry_run);
        drop(held);
        let change = changes::Change {
            kind: changes::Kind::AlbumNfo,
            action: changes::Action::Created,
            artist: album
                .artists
                .first()
                .cloned()
                .or_else(|| album.credit.clone()),
            artist_dir: folder.parent().map(Path::to_path_buf),
            album_dir: Some(folder.clone()),
            file: folder.join(nfo::ALBUM_FILE),
            source: None,
        };
        tally.record(
            progress,
            (&label, nfo::ALBUM_FILE, &id),
            (result, change),
            dry_run,
        );
    }
    tally
}

/// `Artist/Album` for an album folder under `root`.
fn album_label(root: &Path, folder: &Path) -> String {
    folder
        .strip_prefix(root)
        .ok()
        .filter(|rel| !rel.as_os_str().is_empty())
        .or_else(|| folder.file_name().map(Path::new))
        .unwrap_or(folder)
        .display()
        .to_string()
}

/// A track's tags, from the metadata cache when the file hasn't changed.
fn track_metadata(state: &State, track: &Track) -> Result<TrackMetadata> {
    let abs = std::fs::canonicalize(&track.path).unwrap_or_else(|_| track.path.clone());
    let digest = digest_for(&abs);
    let cached = state.load_metadata::<TrackMetadata>(&digest)?;
    refresh_metadata(state, track, &digest, cached)
}

/// Set where gatefold keeps its files for each library folder: the config's
/// `store_dir`, else `store/` in the state dir, with its `path_map` applied.
fn init_store() -> Result<()> {
    let config = config::get();
    let root = match config.store_dir() {
        Some(dir) => dir,
        None => resolve_state_dir()?.join("store"),
    };
    store::init(store::Store::new(&root, config.path_map()));
    Ok(())
}

/// The config's `state_dir`, else `$XDG_DATA_HOME/gatefold` or
/// `~/.local/share/gatefold`.
fn resolve_state_dir() -> Result<PathBuf> {
    match config::get().state_dir() {
        Some(dir) => Ok(dir),
        None => state::default_dir(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))
            .context("no state_dir in the config and neither $XDG_DATA_HOME nor $HOME is set"),
    }
}

/// Make Jellyfin show the artist folders' images, after the artist pass wrote
/// them. Jellyfin trouble is logged; it never fails the run.
fn run_jellyfin_pass(
    cli: &Cli,
    (url, api_key): (&str, &str),
    state: &State,
    revisions: &Revisions,
    progress: &Progress,
    jobs: &ArtistJobs,
) -> jellyfin::Tally {
    progress.section("Jellyfin");
    let mut tally = jellyfin::Tally::default();
    let session = match jellyfin::Session::connect(url, api_key, cli.user_agent()) {
        Ok(session) => session,
        Err(err) => {
            tally.errors += 1;
            progress.info(format!("✗ Jellyfin at {url}: {err:#}"));
            return tally;
        }
    };
    let backups = state.backup_root().join("jellyfin");
    let opts = jellyfin_options(&backups, revisions, cli.dry_run);
    for job in jobs.by_id.values() {
        for folder in &job.folders {
            let result = session.sync_folder(folder, Some(&job.mbid), &opts);
            for line in tally.record(&job.name, result, cli.dry_run) {
                progress.info(line);
            }
        }
    }
    tally
}

fn jellyfin_options<'a>(
    backups: &'a Path,
    revisions: &Revisions,
    dry_run: bool,
) -> jellyfin::Options<'a> {
    jellyfin::Options {
        dry_run,
        backups,
        stamp: revisions.stamp(),
        saves_locally: false,
        poll: Duration::from_secs(1),
        polls: 15,
    }
}

/// After a restore: have Jellyfin rescan the artist, so it shows the restored
/// file even under the same name, then push its images (`gatefold jellyfin
/// refresh` on that folder). Trouble is reported; the restore itself already
/// succeeded.
fn rescan_in_jellyfin(dir: &Path, server: (&str, &str)) {
    let print = |line: String| println!("  {line}");
    let dirs = [dir.to_path_buf()];
    if let Err(err) = sync_jellyfin(JellyfinAction::Refresh, &dirs, false, server, print) {
        print(format!("✗ {}: Jellyfin: {err:#}", folder_label(dir)));
    }
}

/// Tell Jellyfin the album folder `dir` changed (a cover was restored), so it
/// rescans the album and shows the cover. Failures are reported, not fatal.
fn notify_album_in_jellyfin(dir: &Path, (url, api_key): (&str, &str)) {
    let names = (|| {
        let album = dir.file_name()?.to_str()?;
        let artist = dir.parent()?.file_name()?.to_str()?;
        Some((artist.to_string(), album.to_string()))
    })();
    let Some((artist, album)) = names else {
        println!(
            "  ✗ Jellyfin: {} isn't an album folder under an artist folder",
            dir.display()
        );
        return;
    };
    let told = jellyfin::Session::connect(url, api_key, cli::default_user_agent())
        .with_context(|| format!("connecting to Jellyfin at {url}"))
        .and_then(|session| session.report_album_changed(&artist, &album));
    match told {
        Ok(paths) => println!("  Jellyfin told to rescan {}", paths.join(", ")),
        Err(err) => println!("  ✗ {}: Jellyfin: {err:#}", folder_label(dir)),
    }
}

/// `gatefold jellyfin push` / `pull` / `refresh`.
fn jellyfin_command(command: &cli::JellyfinCommand) -> Result<()> {
    let (action, target) = match command {
        cli::JellyfinCommand::Push(target) => (JellyfinAction::Push, target),
        cli::JellyfinCommand::Pull(target) => (JellyfinAction::Pull, target),
        cli::JellyfinCommand::Refresh(target) => (JellyfinAction::Refresh, target),
    };
    let server = target.jellyfin.server().context(
        "set the Jellyfin server with --jellyfin-url and --jellyfin-api-key (or GATEFOLD_JELLYFIN_URL / GATEFOLD_JELLYFIN_API_KEY)",
    )?;
    let (summary, errors) = sync_jellyfin(action, &target.dirs, target.dry_run, server, |line| {
        println!("{line}");
    })?;
    println!("{summary}");
    if errors > 0 {
        anyhow::bail!("{errors} artist folder(s) could not be synced");
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JellyfinAction {
    Push,
    Pull,
    /// Rescan in Jellyfin, then push.
    Refresh,
}

fn folder_label(folder: &Path) -> String {
    folder.file_name().map_or_else(
        || folder.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// Run `action` on each artist folder under `dirs` (a folder that isn't an
/// artist in Jellyfin is read as a library of artist folders), handing each
/// result line to `out`. Returns the summary line and the error count.
fn sync_jellyfin(
    action: JellyfinAction,
    dirs: &[PathBuf],
    dry_run: bool,
    (url, api_key): (&str, &str),
    mut out: impl FnMut(String),
) -> Result<(String, u64)> {
    let state_dir = resolve_state_dir()?;
    let state = State::new(&state_dir)
        .with_context(|| format!("preparing state dir {}", state_dir.display()))?;
    let backups = state.backup_root().join("jellyfin");
    let revisions = Revisions::new();
    let opts = jellyfin_options(&backups, &revisions, dry_run);
    let mut session = jellyfin::Session::connect(url, api_key, cli::default_user_agent())
        .with_context(|| format!("connecting to Jellyfin at {url}"))?;

    let mut push = jellyfin::Tally::default();
    let mut pull = jellyfin::PullTally::default();
    for dir in dirs {
        let dir =
            std::fs::canonicalize(dir).with_context(|| format!("reading {}", dir.display()))?;
        // An artist folder Jellyfin doesn't know yet is still an artist folder
        // (reported as not in Jellyfin), not a library to walk.
        let folders = if session.find(&dir, None).is_some() || jellyfin::is_artist_folder(&dir) {
            vec![dir]
        } else if action == JellyfinAction::Pull {
            // A folder with no images yet is just where a pull helps.
            jellyfin::subfolders(&dir)?
                .into_iter()
                .filter(|folder| session.find(folder, None).is_some())
                .collect()
        } else {
            jellyfin::artist_folders(&dir)?
        };
        for folder in folders {
            let label = folder_label(&folder);
            match action {
                JellyfinAction::Pull => {
                    if let Some(result) = session.pull_folder(&folder, None, &revisions, &opts)
                        && let Some(line) = pull.record(&label, result, dry_run)
                    {
                        out(line);
                    }
                }
                JellyfinAction::Push | JellyfinAction::Refresh => {
                    let result = if action == JellyfinAction::Refresh {
                        Some(session.rescan_folder(&folder, &opts))
                    } else {
                        session.sync_folder(&folder, None, &opts)
                    };
                    push.record(&label, result, dry_run)
                        .into_iter()
                        .for_each(&mut out);
                }
            }
        }
    }
    Ok(if action == JellyfinAction::Pull {
        (pull.summary(dry_run), pull.errors)
    } else {
        (push.summary(dry_run), push.errors)
    })
}

/// The subcommands, which work on the music folder directly (no state dir).
fn run_command(command: &cli::Command) -> Result<()> {
    match command {
        cli::Command::Skip {
            images,
            dirs,
            undo: false,
        } => skip_images(images, dirs),
        cli::Command::Skip {
            images,
            dirs,
            undo: true,
        } => unskip_images(images, dirs),
        cli::Command::Keep {
            files,
            dirs,
            undo: false,
        } => keep_paths(files, dirs),
        cli::Command::Keep {
            files,
            dirs,
            undo: true,
        } => unkeep_paths(files, dirs),
        cli::Command::Archive { files } => archive::run(files),
        cli::Command::Optimize {
            dirs,
            dry_run,
            verify,
        } => optimize::run(
            dirs,
            &optimize::Options {
                dry_run: *dry_run,
                verify: *verify,
            },
        ),
        cli::Command::Jellyfin { action } => jellyfin_command(action),
        cli::Command::Tracklist { dir } => tracklist::run(dir),
        cli::Command::Config { action } => config_command(action.as_ref()),
        cli::Command::Run => unreachable!("`gatefold run` starts in main"),
        cli::Command::FixCase { dirs, dry_run } => fix_case(dirs, *dry_run),
        cli::Command::Changes {
            artist,
            dir,
            kind,
            limit,
        } => {
            let state_dir = resolve_state_dir()?;
            let dir = dir
                .as_ref()
                .map(|dir| std::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone()));
            let kinds: Vec<changes::Kind> = changes::KINDS
                .iter()
                .copied()
                .filter(|k| kind.as_deref().is_none_or(|group| k.group() == group))
                .collect();
            let query = db::ChangeQuery {
                artist_dir: dir.as_deref(),
                artist: artist.as_deref(),
                kinds: if kind.is_some() { &kinds } else { &[] },
                limit: *limit,
                ..db::ChangeQuery::default()
            };
            let rows = db::Db::open_in(&state_dir)?.changes(&query)?;
            for line in changes::render(&rows) {
                println!("{line}");
            }
            Ok(())
        }
        cli::Command::Restore {
            dir,
            file,
            keep,
            env_file: _,
            jellyfin,
            skip_jellyfin,
        } => {
            let target = match (dir, file) {
                (Some(dir), _) => restore::Target::Dir(dir),
                (None, Some(file)) => restore::Target::File(file),
                (None, None) => unreachable!("clap requires --dir or --file"),
            };
            let done = restore::run(&target, *keep)?;
            if let Some(server) = jellyfin.server().filter(|_| !skip_jellyfin) {
                match done {
                    restore::Done::Artist(dir) => {
                        rescan_in_jellyfin(&dir, server);
                    }
                    restore::Done::Album(dir) => notify_album_in_jellyfin(&dir, server),
                    restore::Done::Nothing => {}
                }
            }
            Ok(())
        }
    }
}

/// `gatefold config`: the effective config, its path, or a fresh example.
fn config_command(action: Option<&cli::ConfigCommand>) -> Result<()> {
    let path = config::loaded_path();
    match action {
        Some(cli::ConfigCommand::Path) => {
            let path = path.context("neither $XDG_CONFIG_HOME nor $HOME is set")?;
            println!("{}", path.display());
        }
        Some(cli::ConfigCommand::Init) => {
            let path = path.context("neither $XDG_CONFIG_HOME nor $HOME is set")?;
            if path.exists() {
                anyhow::bail!("{} already exists", path.display());
            }
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)
                    .with_context(|| format!("creating {}", dir.display()))?;
            }
            std::fs::write(path, config::EXAMPLE)
                .with_context(|| format!("writing {}", path.display()))?;
            println!("✓ wrote {}", path.display());
        }
        None => {
            match path {
                Some(path) if path.is_file() => println!("# {}", path.display()),
                Some(path) => println!("# {} (not there: these are the defaults)", path.display()),
                None => println!("# no config file (these are the defaults)"),
            }
            print!("{}", config::get().masked());
        }
    }
    Ok(())
}

/// `gatefold skip`: mark each image (`--file`), and every image in each folder
/// (`--dir`), as unwanted. Every image is attempted; the
/// command fails if any of them couldn't be marked.
fn skip_images(images: &[PathBuf], dirs: &[PathBuf]) -> Result<()> {
    let mut failed = 0;
    let mut all = images.to_vec();
    for dir in dirs {
        if let Err(err) = paths::require_dir(dir, Some("use --file to skip one image")) {
            failed += 1;
            eprintln!("✗ {err:#}");
            continue;
        }
        let found = skip::managed_in(dir);
        if found.is_empty() {
            println!("· {}: no images to skip", dir.display());
        }
        all.extend(found);
    }
    for image in &all {
        match skip::mark(image) {
            Ok(skip::Marked::Created(marker)) => {
                println!(
                    "✓ {}: skipped ({}); replaced once a different image is available",
                    image.display(),
                    marker.display()
                );
                record_file_change(changes::Kind::Skipped, image);
            }
            Ok(skip::Marked::AlreadySkipped(_)) => {
                println!("· {}: already skipped", image.display());
            }
            Err(err) => {
                failed += 1;
                eprintln!("✗ {err:#}");
            }
        }
    }
    if failed > 0 {
        anyhow::bail!("{failed} path(s) could not be skipped");
    }
    Ok(())
}

/// `gatefold keep`: write the keep marker for each image (`--file`) and folder
/// (`--dir`). Every path is attempted; the command fails if any of them
/// couldn't be kept.
fn keep_paths(files: &[PathBuf], dirs: &[PathBuf]) -> Result<()> {
    let mut failed = 0;
    let marks = files
        .iter()
        .map(|path| (path, keep::mark_file(path)))
        .chain(dirs.iter().map(|path| (path, keep::mark_dir(path))));
    for (path, result) in marks {
        match result {
            Ok(kept) => {
                let marker = kept.marker.path().display();
                match kept.marker {
                    keep::Marked::Created(_) => {
                        println!("✓ {}: kept ({marker})", path.display());
                        record_file_change(changes::Kind::Kept, path);
                    }
                    keep::Marked::AlreadyKept(_) => {
                        println!("· {}: already kept ({marker})", path.display());
                    }
                }
                if let Some(unskipped) = kept.unskipped {
                    println!("  skip taken back (removed {})", unskipped.display());
                }
                for marker in kept.replaced {
                    println!("  replaces {}", marker.display());
                }
            }
            Err(err) => {
                failed += 1;
                eprintln!("✗ {err:#}");
            }
        }
    }
    if failed > 0 {
        anyhow::bail!("{failed} path(s) could not be kept");
    }
    Ok(())
}

/// `gatefold skip --undo`: remove the skip marker of each image (`--file`) and
/// of every image in each folder (`--dir`).
fn unskip_images(images: &[PathBuf], dirs: &[PathBuf]) -> Result<()> {
    let mut failed = 0;
    let all = images
        .iter()
        .cloned()
        .chain(dirs.iter().flat_map(|dir| skip::managed_in(dir)));
    for image in all {
        match skip::unmark(&image) {
            Ok(Some(marker)) => {
                println!(
                    "✓ {}: skip taken back (removed {})",
                    image.display(),
                    marker.display()
                );
                record_file_change(changes::Kind::Unskipped, &image);
            }
            Ok(None) => println!("· {}: wasn't skipped", image.display()),
            Err(err) => {
                failed += 1;
                eprintln!("✗ {err:#}");
            }
        }
    }
    if failed > 0 {
        anyhow::bail!("{failed} path(s) could not be taken back");
    }
    Ok(())
}

/// `gatefold keep --undo`: remove the keep marker of each image (`--file`) and
/// folder (`--dir`).
fn unkeep_paths(files: &[PathBuf], dirs: &[PathBuf]) -> Result<()> {
    let mut failed = 0;
    let marks = files
        .iter()
        .map(|path| (path, keep::unmark_file(path)))
        .chain(dirs.iter().map(|path| (path, keep::unmark_dir(path))));
    for (path, result) in marks {
        match result {
            Ok(Some(marker)) => {
                println!(
                    "✓ {}: no longer kept (removed {})",
                    path.display(),
                    marker.display()
                );
                if keep::file_is_kept(path) {
                    println!("  still kept by its folder's {}", keep::ALL);
                }
                record_file_change(changes::Kind::Unkept, path);
            }
            Ok(None) => println!("· {}: wasn't kept", path.display()),
            Err(err) => {
                failed += 1;
                eprintln!("✗ {err:#}");
            }
        }
    }
    if failed > 0 {
        anyhow::bail!("{failed} path(s) could not be taken back");
    }
    Ok(())
}

/// `gatefold fix-case`: find sidecars named in another case than expected,
/// and (unless `dry_run`) fix them.
fn fix_case(dirs: &[PathBuf], dry_run: bool) -> Result<()> {
    let revisions = Revisions::new();
    let (mut found, mut failed) = (0, 0);
    for dir in dirs {
        paths::require_dir(dir, None)?;
        for problem in casefix::scan(dir) {
            found += 1;
            let label = problem
                .expected
                .parent()
                .map_or_else(String::new, folder_label);
            if dry_run {
                println!("· {label}: {}", problem.describe());
                continue;
            }
            match casefix::fix(&problem, &revisions) {
                Ok(fixed) => {
                    println!("✓ {label}: {}", problem.describe());
                    for (from, to) in &fixed.archived {
                        println!("  archived {} as {}", from.display(), to.display());
                    }
                    record_file_change(changes::Kind::FixedCase, &fixed.kept);
                }
                Err(err) => {
                    failed += 1;
                    eprintln!("✗ {label}: {err:#}");
                }
            }
        }
    }
    match found {
        0 => println!("· nothing to fix"),
        n if dry_run => println!("· {n} to fix; run without --dry-run to fix them"),
        _ => {}
    }
    if failed > 0 {
        anyhow::bail!("{failed} file(s) could not be fixed");
    }
    Ok(())
}

/// Record a change made outside a run (`gatefold keep`, `skip`, `archive`,
/// `restore`) in `gatefold.db`. Trouble is reported, never fatal.
fn record_file_change(kind: changes::Kind, path: &Path) {
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let change = changes::for_file(kind, changes::Action::Created, &path);
    let recorded = resolve_state_dir()
        .and_then(|dir| db::Db::open_in(&dir))
        .and_then(|db| db.insert_change(None, db::now(), &change));
    if let Err(err) = recorded {
        eprintln!("warning: couldn't record the change in gatefold.db: {err:#}");
    }
}

/// Every remote service a run talks to, built once.
struct Services {
    lyrics: Client,
    cover: coverart::Client,
    musicbrainz: musicbrainz::Client,
    lookup: apple::Lookup,
    resolver: artist::Resolver,
    wikidata: wikidata::Client,
    /// Motion backdrops are wanted and ffmpeg is available to remux them.
    videos: bool,
    /// Animated album covers are wanted and ffmpeg is available.
    cover_videos: bool,
    /// The cover side asked for (`--cover-art-size`), in pixels.
    cover_px: u32,
}

impl Services {
    /// The API clients for this run. Motion backdrops need ffmpeg; without it
    /// they're turned off, with a note.
    fn new(
        cli: &Cli,
        musicbrainz: musicbrainz::Client,
        delay: Duration,
        progress: &Progress,
    ) -> Self {
        let videos = cli.artist_images_enabled() && !cli.skip_artist_videos;
        let cover_videos = cli.cover_enabled() && !cli.skip_cover_videos;
        let ffmpeg = (videos || cover_videos) && video::ffmpeg_available();
        if videos && !ffmpeg {
            progress.info(
                "ffmpeg not found on PATH: motion backdrops (backdrops/backdrop.mp4) will be skipped",
            );
        }
        if cover_videos && !ffmpeg {
            progress.info("ffmpeg not found on PATH: animated covers (cover.mp4) will be skipped");
        }
        Self {
            lyrics: Client::new(
                cli.user_agent(),
                cli.app_id.clone(),
                cli.api_key.clone(),
                delay,
            ),
            cover: coverart::Client::new(cli.user_agent(), delay),
            musicbrainz,
            lookup: apple::Lookup::new(cli.user_agent(), delay),
            resolver: artist::Resolver::new(cli.user_agent(), delay),
            wikidata: wikidata::Client::new(cli.user_agent(), delay),
            videos: videos && ffmpeg,
            cover_videos: cover_videos && ffmpeg,
            cover_px: cli.cover_art_size,
        }
    }
}

/// The cover cache key variant: the sources and the size asked for, so a change
/// there re-fetches (`apple-1500|front-1200` by default).
fn cover_cache_variant(px: u32) -> String {
    format!("apple-{px}|{}", coverart::front_variant(px))
}

/// Lyrics and cover art, track by track. Also notes every album artist seen, for
/// the artist-images pass that follows.
fn run_track_pass(
    cli: &Cli,
    root: &Path,
    state: &State,
    (services, revisions): (&Services, &Revisions),
    progress: &Progress,
    tracks: &[Track],
    summary: &mut Summary,
) -> Result<ArtistJobs> {
    let mut cover_misses = CoverMemo::default();
    let mut artist_jobs = ArtistJobs::default();
    for (i, track) in tracks.iter().enumerate() {
        check_stop()?;
        let name = track_name(track);
        progress.status(name.clone());

        let start = Instant::now();
        // Another run (`gatefold run`'s jobs run in parallel) may be writing
        // in this album folder: wait for it.
        let held = folders::hold(track.path.parent());
        let result = process_track(
            cli,
            root,
            state,
            (services, revisions),
            progress,
            track,
            &name,
            summary,
            &mut cover_misses,
            &mut artist_jobs,
        );
        drop(held);
        progress.record_track(start.elapsed());

        if let Err(err) = result {
            if err.downcast_ref::<Unauthorized>().is_some() {
                progress.finish();
                return Err(err.context("aborting: lrclib rejected the credentials"));
            }
            return Err(err);
        }

        // Log the running ETA once per folder — when the next track begins a new
        // folder — rather than interrupting a folder mid-way. Nothing is logged after
        // the final track, where no work remains and the ETA would just read ~0s.
        let folder_done_with_more = tracks
            .get(i + 1)
            .is_some_and(|next| next.path.parent() != track.path.parent());
        if folder_done_with_more {
            progress.log_progress();
        }
    }
    Ok(artist_jobs.finish())
}

/// The "Scanning" section: what was found, and what this run reads of it.
fn log_scan(
    progress: &Progress,
    root: &Path,
    tracks: &[Track],
    folders: Option<&[Vec<&Track>]>,
    to_read: usize,
) {
    progress.section("Scanning");
    progress.info(format!(
        "found {} music file(s) under {}",
        tracks.len(),
        root.display()
    ));
    if let Some(folders) = folders {
        progress.info(format!(
            "reading tags from {to_read} of them (up to {} per album folder, {} folder(s))",
            sample::PER_FOLDER,
            folders.len()
        ));
    } else {
        let with_lrc = tracks.iter().filter(|t| t.has_lrc).count();
        progress.info(format!(
            "{with_lrc} already have an adjacent .lrc, {} do not",
            tracks.len() - with_lrc
        ));
    }
}

/// `--apple-url`: remember the Apple Music artist id for the one album artist
/// found, so this and later runs use it over `MusicBrainz` and Wikidata.
fn pin_apple_id(
    state: &State,
    progress: &Progress,
    jobs: &ArtistJobs,
    apple_id: &str,
) -> Result<()> {
    let mut artists = jobs.by_id.values();
    let (Some(job), None) = (artists.next(), artists.next()) else {
        let names: Vec<&str> = jobs.by_id.values().map(|job| job.name.as_str()).collect();
        anyhow::bail!(
            "--apple-url needs exactly one album artist under --dir, found {}{}",
            names.len(),
            if names.is_empty() {
                String::new()
            } else {
                format!(": {}", names.join(", "))
            }
        );
    };
    state.save_apple_pin(&job.mbid, apple_id)?;
    progress.info(format!(
        "· {}: using Apple Music artist {apple_id}",
        job.name
    ));
    Ok(())
}

/// The track's `MusicBrainz` album artist id, the vote in [`run_artist_scan`].
fn id_of(meta: &TrackMetadata) -> Option<&str> {
    meta.musicbrainz_album_artist_id.as_deref()
}

/// The track's file name, as shown in progress and log lines.
fn track_name(track: &Track) -> String {
    track.path.file_name().map_or_else(
        || track.path.to_string_lossy().into_owned(),
        |n| pad_track_number(&n.to_string_lossy()),
    )
}

/// The artist-images-only stand-in for the track pass: read the sampled tracks
/// of each album folder (see [`sample`]) and note the album artist most of them
/// carry. No network here.
fn run_artist_scan(
    root: &Path,
    state: &State,
    progress: &Progress,
    folders: &[Vec<&Track>],
    summary: &mut Summary,
) -> Result<ArtistJobs> {
    let mut jobs = ArtistJobs::default();
    for folder in folders {
        let mut read = Vec::new();
        for &track in folder {
            let name = track_name(track);
            progress.status(name.clone());
            let start = Instant::now();
            let abs = std::fs::canonicalize(&track.path).unwrap_or_else(|_| track.path.clone());
            let digest = digest_for(&abs);
            let cached = state.load_metadata::<TrackMetadata>(&digest)?;
            match refresh_metadata(state, track, &digest, cached) {
                Ok(meta) => read.push((track, meta)),
                Err(err) => {
                    summary.unreadable += 1;
                    progress.info(format!("✗ {name}: {err:#}"));
                }
            }
            progress.record_track(start.elapsed());
        }
        let winner = sample::most_common(read.iter().filter_map(|(_, meta)| id_of(meta)));
        let pick = winner.and_then(|id| read.iter().find(|(_, meta)| id_of(meta) == Some(id)));
        if let Some((track, meta)) = pick {
            collect_artist(root, track, meta, &mut jobs);
        }
    }
    Ok(jobs.finish())
}

/// Fetch and write artist images for every distinct album artist seen during the
/// track loop. Runs as its own phase (with its own bar and ETA) once the tracks are
/// done, since artists are far fewer than tracks and need different requests.
#[allow(clippy::too_many_arguments)]
fn run_artist_pass(
    cli: &Cli,
    state: &State,
    services: &Services,
    revisions: &Revisions,
    progress: &Progress,
    delay: Duration,
    jobs: &ArtistJobs,
    summary: &mut Summary,
) {
    let mb = &services.musicbrainz;
    progress.section(&section_title(cli, "Artist images"));
    progress.info(format!(
        "{} distinct album artist(s) with a MusicBrainz id",
        jobs.by_id.len()
    ));
    for (folder, credit) in &jobs.joint {
        summary.artist_joint += 1;
        progress.info(joint_line(folder, credit, "no artist images"));
    }
    // Seed: one MusicBrainz lookup, a page fetch, up to two image downloads, plus RTT.
    let seed_secs = mb.delay().as_secs_f64() + delay.as_secs_f64() * 3.0 + 2.0;
    let bar = progress.phase("artists", "artist", jobs.by_id.len(), seed_secs);
    bar.log_initial_estimate();

    for (i, job) in jobs.by_id.values().enumerate() {
        if events::stopping() {
            break;
        }
        bar.status(job.name.clone());
        let start = Instant::now();
        if !cli.dry_run {
            migrate_archives(&bar, job);
        }
        let held = folders::hold(job.folders.iter().map(PathBuf::as_path));
        let outcome = process_artist(cli, state, services, revisions, &bar, job);
        drop(held);
        match outcome {
            Ok(outcome) => {
                summary.record_artist(&outcome);
                log_artist(&bar, job, &outcome, cli.dry_run);
                if !cli.dry_run {
                    record_artist_changes(&bar, job, &outcome);
                }
            }
            Err(err) => {
                summary.artist_errors += 1;
                bar.info(format!("✗ {}: {err:#}", job.name));
            }
        }
        bar.record_track(start.elapsed());
        if (i + 1) % 10 == 0 && i + 1 < jobs.by_id.len() {
            bar.log_progress();
        }
    }
    bar.finish();
}

/// Move archives an earlier version left next to the current files into
/// the artist folder's archive, so Jellyfin stops indexing them. Failures are logged:
/// the artist's images are still processed.
fn migrate_archives(progress: &Progress, job: &ArtistJob) {
    for dir in &job.folders {
        match writer::migrate_archives(dir) {
            Ok(0) => {}
            Ok(moved) => progress.info(format!(
                "· {}: moved {moved} archived file(s) into the store",
                job.name
            )),
            Err(err) => progress.info(format!(
                "✗ {}: moving archives into the store: {err:#}",
                job.name
            )),
        }
    }
}

/// Load `--env-file` into the process environment before the main parse, so clap's
/// `env` fallbacks for the credentials and user-agent can read from it. The path is
/// scanned straight out of argv because clap resolves `env` during parsing — the file
/// must already be loaded by then. `dotenvy` does not overwrite variables already set
/// in the real environment, so precedence is: flag > real env var > env file. A read
/// failure exits with an error.
fn load_env_file() -> Result<()> {
    if let Some(path) = env_file_arg() {
        dotenvy::from_path(&path)
            .with_context(|| format!("loading env file {}", path.display()))?;
    }
    Ok(())
}

/// Scan argv for the last `--env-file <PATH>` / `--env-file=<PATH>` (last wins, as it
/// would with clap). Returns `None` if the flag is absent.
fn env_file_arg() -> Option<std::path::PathBuf> {
    let mut args = std::env::args().skip(1);
    let mut found = None;
    while let Some(arg) = args.next() {
        if let Some(value) = arg.strip_prefix("--env-file=") {
            found = Some(value.into());
        } else if arg == "--env-file" {
            found = args.next().map(Into::into);
        }
    }
    found
}

/// A one-line banner summarizing what this run will do, across every axis.
/// `mb_host` names a non-public `MusicBrainz` server so a misconfigured one is obvious.
fn run_summary(cli: &Cli, mb_host: Option<&str>) -> String {
    let mode = if cli.dry_run { "dry run" } else { "writing" };
    let scope = join_enabled(&[
        ("lyrics", cli.lyrics_enabled()),
        ("cover", cli.cover_enabled()),
        ("artist images", cli.artist_images_enabled()),
    ]);
    let select = if cli.new_only {
        "new-only"
    } else if cli.miss_only {
        "missed-only"
    } else {
        "all"
    };
    let select = match cli.retry_missed_after {
        Some(window) => format!(
            "{select} (misses within {} left alone)",
            cli::format_duration(window)
        ),
        None => select.to_string(),
    };
    let replace = join_enabled(&[
        ("lyrics", cli.replace_lyrics),
        ("cover", cli.replace_cover),
        ("artist images", cli.replace_artist_images),
    ]);
    let replace = match cli.artist_refresh_after {
        Some(window) => format!(
            "{replace} (artists checked within {} left alone)",
            cli::format_duration(window)
        ),
        None => replace,
    };
    let verify = if cli.verify { "on" } else { "off" };
    let mb = mb_host.map_or_else(String::new, |host| format!(" · musicbrainz: {host}"));
    format!(
        "gatefold · {mode} · scope: {scope} · select: {select} · replace: {replace} · verify: {verify}{mb}"
    )
}

/// A section title, marked when the run changes nothing.
fn section_title(cli: &Cli, title: &str) -> String {
    if cli.dry_run {
        format!("{title} (dry run)")
    } else {
        title.to_string()
    }
}

/// `"a + b"` for the enabled entries, or `"none"`.
fn join_enabled(parts: &[(&str, bool)]) -> String {
    let enabled: Vec<&str> = parts
        .iter()
        .filter(|(_, on)| *on)
        .map(|(name, _)| *name)
        .collect();
    if enabled.is_empty() {
        "none".to_string()
    } else {
        enabled.join(" + ")
    }
}

/// Resolve metadata (cached or freshly parsed) then run the lyrics and cover-art
/// sub-flows. Only a fatal lyrics error (`401`) propagates; per-track failures
/// are logged and counted.
#[allow(clippy::too_many_arguments)]
fn process_track(
    cli: &Cli,
    root: &Path,
    state: &State,
    (services, revisions): (&Services, &Revisions),
    progress: &Progress,
    track: &Track,
    name: &str,
    summary: &mut Summary,
    cover_misses: &mut CoverMemo,
    artist_jobs: &mut ArtistJobs,
) -> Result<()> {
    let abs = std::fs::canonicalize(&track.path).unwrap_or_else(|_| track.path.clone());
    let digest = digest_for(&abs);

    // Metadata cache: reuse an entry from the current schema whose mtime+size
    // still match the file, otherwise (missing, from an older build, or the file
    // was re-tagged/re-uploaded since) parse tags and persist. A file we can't
    // stat or lofty can't read is logged and skipped rather than aborting the run.
    let cached = state.load_metadata::<TrackMetadata>(&digest)?;
    let meta: TrackMetadata = match refresh_metadata(state, track, &digest, cached) {
        Ok(meta) => meta,
        Err(err) => {
            summary.unreadable += 1;
            progress.info(format!("✗ {name}: {err:#}"));
            return Ok(());
        }
    };

    // Previous tag values are snapshotted here before `--replace` overwrites them.
    let backup = Backup::new(state.backup_root(), &digest, &track.path);

    if cli.lyrics_enabled() {
        match process_lyrics(
            cli,
            state,
            &services.lyrics,
            progress,
            track,
            &meta,
            &digest,
            (&backup, revisions),
        ) {
            Ok(outcome) => {
                summary.record_lyrics(&outcome);
                log_lyrics(progress, name, &outcome, cli.dry_run);
                if !cli.dry_run {
                    record_lyrics_change(progress, root, track, &meta, &outcome);
                }
            }
            Err(err) if err.downcast_ref::<Unauthorized>().is_some() => return Err(err),
            Err(err) => {
                summary.lyrics_errors += 1;
                progress.info(format!("✗ {name} (lyrics): {err:#}"));
            }
        }
    }

    if cli.cover_enabled() {
        match process_cover(
            cli,
            root,
            state,
            services,
            progress,
            track,
            &meta,
            cover_misses,
            revisions,
        ) {
            Ok(outcome) => {
                summary.record_cover(&outcome);
                log_cover(progress, name, &outcome, cli.dry_run);
                if !cli.dry_run {
                    record_cover_change(progress, root, track, &meta, &outcome);
                }
            }
            Err(err) => {
                summary.cover_errors += 1;
                progress.info(format!("✗ {name} (cover): {err:#}"));
            }
        }
    }

    if cli.cover_enabled() && services.cover_videos {
        cover_video_step(
            cli,
            root,
            state,
            services,
            progress,
            (track, &meta, revisions),
            summary,
            cover_misses,
        );
    }

    if cli.artist_images_enabled() {
        collect_artist(root, track, &meta, artist_jobs);
    }

    backup.finish()?;

    // Embedding lyrics or a cover rewrote the file, so the snapshot we started
    // from no longer matches it. Re-read now so the next run sees the tags as
    // they are instead of re-extracting them (or treating our own write as an
    // external change).
    if let Err(err) = refresh_metadata(state, track, &digest, Some(meta)) {
        progress.info(format!("✗ {name}: {err:#}"));
    }
    Ok(())
}

/// `cached` if it is from the current schema and the file's mtime+size haven't
/// changed since it was taken; otherwise re-extract the tags, persist the new
/// snapshot, and return it.
fn refresh_metadata(
    state: &State,
    track: &Track,
    digest: &str,
    cached: Option<TrackMetadata>,
) -> Result<TrackMetadata> {
    let fingerprint = Fingerprint::of(&track.path)?;
    if let Some(meta) = cached
        && meta.is_current(&fingerprint)
    {
        return Ok(meta);
    }
    let meta = metadata::extract(&track.path)?;
    state.save_metadata(digest, &meta)?;
    Ok(meta)
}

// ---- Lyrics -----------------------------------------------------------------

/// What happened to a track's lyrics.
enum LyricsOutcome {
    SkippedNothingToDo,
    SkippedMissingTags,
    SkippedByFilter,
    NotFound,
    NoLyrics,
    Applied {
        tag: writer::Write,
        lrc: writer::Write,
        reused: bool,
    },
}

/// True when a cached lrclib answer should be asked again because the
/// track's `.lrc` is missing or plain and the answer had no synced lyrics
/// (an instrumental never will).
fn ask_again_for_synced(need_lrc: bool, cached: Option<&LyricsRecord>) -> bool {
    need_lrc && cached.is_some_and(|record| !record.instrumental && !record.has_synced())
}

#[allow(clippy::too_many_arguments)]
fn process_lyrics(
    cli: &Cli,
    state: &State,
    client: &Client,
    progress: &Progress,
    track: &Track,
    meta: &TrackMetadata,
    digest: &str,
    (backup, revisions): (&Backup, &Revisions),
) -> Result<LyricsOutcome> {
    let path = &track.path;
    // With --replace-lyrics we (re)write the tag even if one is already present.
    // An .lrc with no timestamps (plain lyrics) is retried for synced ones.
    let need_lrc = !track.has_lrc || writer::lrc_is_unsynced(&scanner::lrc_path_for(path));
    let need_tag = !meta.has_lyrics_tag || cli.replace_lyrics;
    if !need_lrc && !need_tag {
        return Ok(LyricsOutcome::SkippedNothingToDo);
    }
    if !meta.is_queryable() {
        return Ok(LyricsOutcome::SkippedMissingTags);
    }
    // --new-only: only brand-new items. --miss-only: only previously-recorded misses.
    if cli.new_only && state.has_lyrics_state(digest) {
        return Ok(LyricsOutcome::SkippedByFilter);
    }
    if cli.miss_only && !state.has_lyrics_miss(digest) {
        return Ok(LyricsOutcome::SkippedByFilter);
    }
    if miss_fresh(cli, state.lyrics_miss_age(digest)) {
        return Ok(LyricsOutcome::SkippedByFilter);
    }

    // Reuse a cached hit; otherwise (re)query. A recorded miss is deliberately
    // ignored here (--new-only and --retry-missed-after consult it above), so a
    // normal run rechecks it. So is a cached answer without the synced lyrics
    // the track's .lrc still wants: lrclib may have them by now. Both are
    // spaced out by --retry-missed-after, from the last lookup.
    let cached: Option<LyricsRecord> = if state.has_response(digest) {
        state.load_response(digest)?
    } else {
        None
    };
    let ask_again = ask_again_for_synced(need_lrc, cached.as_ref())
        && !miss_fresh(cli, state.lyrics_lookup_age(digest));
    let (record, reused) = if state.has_response(digest) && !ask_again {
        (cached, true)
    } else {
        fetch_lyrics(client, state, progress, meta, digest)?
    };

    let Some(record) = record else {
        return Ok(LyricsOutcome::NotFound);
    };

    if record.instrumental || (!record.has_plain() && !record.has_synced()) {
        return Ok(LyricsOutcome::NoLyrics);
    }

    let tag = if need_tag && record.has_plain() {
        writer::write_lyrics_tag(
            path,
            record.plain_lyrics.as_deref().unwrap(),
            cli.replace_lyrics,
            cli.verify,
            Some(backup),
            cli.dry_run,
        )?
    } else {
        writer::Write::Skipped
    };
    let lrc = if need_lrc && record.has_synced() {
        writer::write_lrc(
            path,
            record.synced_lyrics.as_deref().unwrap(),
            revisions,
            cli.dry_run,
        )?
    } else {
        writer::Write::Skipped
    };

    if tag.happened() || lrc.happened() {
        Ok(LyricsOutcome::Applied { tag, lrc, reused })
    } else {
        // A record existed, but nothing needed writing (lyrics already match, or
        // only a sidecar we already have) — not the same as lrclib having nothing.
        Ok(LyricsOutcome::SkippedNothingToDo)
    }
}

/// Fetch lyrics from lrclib, caching a success. Returns `(None, false)` for 404.
fn fetch_lyrics(
    client: &Client,
    state: &State,
    progress: &Progress,
    meta: &TrackMetadata,
    digest: &str,
) -> Result<(Option<LyricsRecord>, bool)> {
    let query = Query {
        track_name: meta.track_name.as_deref().unwrap(),
        artist_name: meta.artist_name.as_deref().unwrap(),
        album_name: meta.album_name.as_deref().filter(|s| !s.trim().is_empty()),
        duration: meta.duration,
    };

    match client.get(&query, progress)? {
        Fetched::Found(record) => {
            state.save_response(digest, &record)?;
            Ok((Some(record), false))
        }
        Fetched::NotFound => {
            state.save_lyrics_miss(digest)?;
            Ok((None, false))
        }
    }
}

// ---- Cover art --------------------------------------------------------------

/// Per-run cover lookups, shared across an album's tracks.
#[derive(Default)]
struct CoverMemo {
    /// Releases found to have no art this run, so they aren't re-queried per track.
    misses: HashSet<String>,
    /// Releases whose cached art was skipped and has been looked up again this
    /// run, for a different image.
    rechecked: HashSet<String>,
    /// The size of each album folder's `cover.*`, for `--upgrade-cover`.
    sidecar_px: HashMap<PathBuf, Option<u32>>,
    /// Album folders whose animated cover was dealt with this run.
    video_dirs: HashSet<PathBuf>,
    /// Album folders told, this run, that nothing larger than their cover exists.
    not_larger_dirs: HashSet<PathBuf>,
}

impl CoverMemo {
    /// The larger side of the album folder's `cover.*`, read once per folder
    /// (and noted when a run replaces it).
    fn sidecar_px(&mut self, dir: &Path) -> Option<u32> {
        *self.sidecar_px.entry(dir.to_path_buf()).or_insert_with(|| {
            writer::existing_cover_sidecar(dir)
                .and_then(|path| std::fs::read(path).ok())
                .and_then(|bytes| imagesize::largest_side(&bytes))
        })
    }
}

/// What happened to a track's cover art.
enum CoverOutcome {
    SkippedNoMbid,
    /// `--replace-cover`, but a `.gatefold-keep` / `.gatefold-cover-keep` marker
    /// covers the album and its cover is already there.
    Kept,
    /// The only cover available is one skipped in the album folder
    /// (`gatefold skip`).
    Rejected,
    /// `--upgrade-cover`, but the art available is no larger than the cover
    /// already there. Logged once per album (`first`).
    NotLarger {
        first: bool,
        art_px: Option<u32>,
        have_px: Option<u32>,
        source: String,
    },
    SkippedNothingToDo,
    SkippedByFilter,
    NotFound,
    Applied {
        embedded: writer::Write,
        sidecar: writer::Write,
        reused: bool,
        source: String,
        /// The art's size when a write upgraded a smaller cover.
        upgraded: Option<u32>,
    },
}

/// What a track's cover art needs, worked out before any art is in hand.
///
/// With --replace-cover we (re)write even when a cover is already present —
/// unless a keep marker covers the album: then a missing cover is still
/// written, but an existing one is never replaced. A skipped `cover.*` is up
/// for replacement on any run, keep marker or not. With --upgrade-cover,
/// a cover smaller than --cover-art-size is up for replacement too, but only
/// by a larger one: that's decided once the art is in hand (see [`Self::writes`]).
#[allow(clippy::struct_excessive_bools)] // what the run asked and what's in place, as flags
struct CoverNeed {
    /// `--cover-art-size`: what an upgrade aims for.
    target_px: u32,
    /// A keep marker covers the album: covers in place stay.
    kept: bool,
    /// `--replace-cover` (not kept) or a skipped `cover.*`: rewrite what's there.
    replace: bool,
    /// The track is in a folder a `cover.*` can go in.
    has_folder: bool,
    embed_missing: bool,
    sidecar_missing: bool,
    /// Sizes of the covers in place, when `--upgrade-cover` is on.
    embedded_px: Option<u32>,
    sidecar_px: Option<u32>,
}

/// What [`CoverNeed::writes`] decided, with art in hand: `Some(replace)` is a
/// write (and the `replace` to pass the writer), `None` leaves the cover alone.
struct CoverWrites {
    embed: Option<bool>,
    sidecar: Option<bool>,
    /// At least one of the writes upgrades a smaller cover.
    upgrade: bool,
}

impl CoverWrites {
    fn any(&self) -> bool {
        self.embed.is_some() || self.sidecar.is_some()
    }
}

impl CoverNeed {
    fn of(
        cli: &Cli,
        root: &Path,
        target_px: u32,
        folder: Option<&Path>,
        meta: &TrackMetadata,
        memo: &mut CoverMemo,
    ) -> Self {
        let kept = folder.is_some_and(|dir| keep::cover(dir, root));
        let skipped = folder.is_some_and(skip::cover);
        let replace = (cli.replace_cover && !kept) || skipped;
        let upgrade = cli.upgrade_cover && !replace;
        Self {
            target_px,
            kept,
            replace,
            has_folder: folder.is_some(),
            embed_missing: !meta.has_cover_art,
            sidecar_missing: folder.is_some_and(|dir| !writer::folder_has_cover(dir)),
            embedded_px: if upgrade { meta.cover_art_px } else { None },
            sidecar_px: match folder {
                Some(dir) if upgrade => memo.sidecar_px(dir),
                _ => None,
            },
        }
    }

    /// A cover in place that `--upgrade-cover` would replace, given larger art.
    fn small(&self, px: Option<u32>) -> bool {
        px.is_some_and(|px| px < self.target_px)
    }

    /// A cover in place is up for an upgrade.
    fn upgrading(&self) -> bool {
        !self.kept && (self.small(self.embedded_px) || self.small(self.sidecar_px))
    }

    /// The smallest cover in place that's up for an upgrade.
    fn smallest(&self) -> Option<u32> {
        [self.embedded_px, self.sidecar_px]
            .into_iter()
            .filter(|&px| !self.kept && self.small(px))
            .flatten()
            .min()
    }

    /// Whether any art is worth looking up at all.
    fn any(&self) -> bool {
        self.embed_missing
            || self.sidecar_missing
            || self.replace
            || (!self.kept && (self.small(self.embedded_px) || self.small(self.sidecar_px)))
    }

    /// Nothing to do, and only because a keep marker holds a replace back.
    fn held_back(&self, replace_asked: bool) -> bool {
        self.kept && (replace_asked || self.small(self.embedded_px) || self.small(self.sidecar_px))
    }

    /// The writes to make with art of `art_px` in hand. An upgrade only goes up:
    /// a cover in place is replaced by strictly larger art, never by smaller or
    /// same-sized art.
    fn writes(&self, art_px: Option<u32>) -> CoverWrites {
        let larger_than =
            |px: Option<u32>| matches!((art_px, px), (Some(new), Some(old)) if new > old);
        let decide = |missing: bool, px: Option<u32>| {
            if missing || self.replace {
                Some((self.replace, false))
            } else if !self.kept && self.small(px) && larger_than(px) {
                Some((true, true))
            } else {
                None
            }
        };
        let embed = decide(self.embed_missing, self.embedded_px);
        let sidecar = self
            .has_folder
            .then(|| decide(self.sidecar_missing, self.sidecar_px))
            .flatten();
        CoverWrites {
            embed: embed.map(|(replace, _)| replace),
            sidecar: sidecar.map(|(replace, _)| replace),
            upgrade: embed.is_some_and(|(_, up)| up) || sidecar.is_some_and(|(_, up)| up),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn process_cover(
    cli: &Cli,
    root: &Path,
    state: &State,
    services: &Services,
    progress: &Progress,
    track: &Track,
    meta: &TrackMetadata,
    cover_misses: &mut CoverMemo,
    revisions: &Revisions,
) -> Result<CoverOutcome> {
    let path = &track.path;
    let Some(release) = meta
        .musicbrainz_release_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    else {
        return Ok(CoverOutcome::SkippedNoMbid);
    };
    let group = meta
        .musicbrainz_release_group_id
        .as_deref()
        .filter(|s| !s.trim().is_empty());

    let folder = path.parent();
    let need = CoverNeed::of(cli, root, services.cover_px, folder, meta, cover_misses);
    if !need.any() {
        return Ok(if need.held_back(cli.replace_cover) {
            CoverOutcome::Kept
        } else {
            CoverOutcome::SkippedNothingToDo
        });
    }

    // The art cache is keyed by release id (plus the source/size variant, so a
    // change there re-fetches), shared across every track on the release — only
    // the first track of an album hits the network.
    let key = digest_str(&format!(
        "{release}:{}",
        cover_cache_variant(services.cover_px)
    ));

    // --new-only: only brand-new releases. --miss-only: only previously-recorded misses.
    if cli.new_only && state.has_cover_state(&key) {
        return Ok(CoverOutcome::SkippedByFilter);
    }
    if cli.miss_only && !state.has_cover_miss(&key) {
        return Ok(CoverOutcome::SkippedByFilter);
    }
    if miss_fresh(cli, state.cover_miss_age(&key)) {
        return Ok(CoverOutcome::SkippedByFilter);
    }

    let (art, reused) = cover_art_for(
        (services, state, progress),
        (&key, meta, release, group),
        folder,
        &need,
        cover_misses,
    )?;
    if matches!((folder, &art), (Some(dir), Some(art)) if skip::rejects_art(dir, art)) {
        return Ok(CoverOutcome::Rejected);
    }

    let Some(art) = art else {
        return Ok(CoverOutcome::NotFound);
    };
    let source = art
        .source
        .clone()
        .unwrap_or_else(|| "cover art archive".to_string());

    let art_px = imagesize::largest_side(&art.data);
    let writes = need.writes(art_px);
    if !writes.any() {
        let first =
            folder.is_some_and(|dir| cover_misses.not_larger_dirs.insert(dir.to_path_buf()));
        return Ok(CoverOutcome::NotLarger {
            first,
            art_px,
            have_px: need.smallest(),
            source: if reused {
                format!("cache, {source}")
            } else {
                source
            },
        });
    }

    let embedded = match writes.embed {
        Some(replace) => {
            writer::embed_cover(path, &art, replace, cli.verify, revisions, cli.dry_run)?
        }
        None => writer::Write::Skipped,
    };
    let sidecar = match (folder, writes.sidecar) {
        (Some(dir), Some(replace)) => {
            let write = writer::write_cover_sidecar(dir, &art, replace, revisions, cli.dry_run)?;
            if write.happened() {
                cover_misses.sidecar_px.insert(dir.to_path_buf(), art_px);
            }
            write
        }
        _ => writer::Write::Skipped,
    };

    if embedded.happened() || sidecar.happened() {
        Ok(CoverOutcome::Applied {
            embedded,
            sidecar,
            reused,
            source,
            upgraded: art_px.filter(|_| writes.upgrade),
        })
    } else {
        // Art was available but the file already had it — nothing to do.
        Ok(CoverOutcome::SkippedNothingToDo)
    }
}

/// The art for a release, and whether it came from the cache: a cached hit; else
/// a within-run miss (so a release without art isn't re-queried for every
/// track); else a lookup. The persisted `.miss` marker is deliberately ignored
/// here (--new-only and --retry-missed-after consult it before), so a normal run
/// rechecks it.
///
/// Cached art is looked up again, once per run, when it was skipped in the album
/// folder (in case a different one is available now) or, under
/// --upgrade-cover, when it's no larger than the cover in place: it may
/// predate a source (Apple Music) or a better image, or come from a cached miss.
/// A recheck that finds nothing keeps the cached art.
fn cover_art_for(
    (services, state, progress): (&Services, &State, &Progress),
    (key, meta, release, group): (&str, &TrackMetadata, &str, Option<&str>),
    folder: Option<&Path>,
    need: &CoverNeed,
    memo: &mut CoverMemo,
) -> Result<(Option<state::CachedArt>, bool)> {
    let (mut art, mut reused) = if state.has_art(key) {
        (state.load_art(key)?, true)
    } else if memo.misses.contains(key) {
        (None, true)
    } else {
        let fetched = fetch_cover(services, state, progress, key, meta, release, group, false)?;
        if fetched.is_none() {
            memo.misses.insert(key.to_string());
        }
        (fetched, false)
    };

    let rejected = |art: &state::CachedArt| folder.is_some_and(|dir| skip::rejects_art(dir, art));
    let not_larger =
        |art: &state::CachedArt| !need.writes(imagesize::largest_side(&art.data)).any();
    let again = match &art {
        Some(art) => (reused && rejected(art)) || (need.upgrading() && not_larger(art)),
        None => false,
    };
    if again
        && memo.rechecked.insert(key.to_string())
        && let Some(fresh) =
            fetch_cover(services, state, progress, key, meta, release, group, true)?
    {
        art = Some(fresh);
        reused = false;
    }
    Ok((art, reused))
}

/// Download the front cover for a release: Apple Music's artwork when the album
/// can be found there (larger than anything the archive has), else the Cover Art
/// Archive's front image for the release, falling back to its release group.
/// Caches and returns a success, `None` when nothing was found. `recheck`
/// bypasses the cached Apple Music lookups (a recorded miss always does).
/// A recheck that finds nothing records no miss: the cached art stays.
#[allow(clippy::too_many_arguments)]
fn fetch_cover(
    services: &Services,
    state: &State,
    progress: &Progress,
    key: &str,
    meta: &TrackMetadata,
    release: &str,
    group: Option<&str>,
    recheck: bool,
) -> Result<Option<state::CachedArt>> {
    let forced = recheck;
    let recheck = recheck || state.has_cover_miss(key);
    let apple = apple::resolve_release_art(
        state,
        &services.musicbrainz,
        &services.lookup,
        progress,
        release,
        group,
        meta.barcode.as_deref(),
        apple::NameHint::from_tags(meta).as_ref(),
        services.cover_px,
        recheck,
    )?;
    let mut found = None;
    if let Some(art) = apple
        && let Some(image) = services.resolver.fetch_image(&art.artwork_url, progress)?
    {
        found = Some((image, "apple music"));
    }

    if found.is_none() {
        let client = &services.cover;
        let variant = coverart::front_variant(services.cover_px);
        let mut image = match client.front("release", release, variant, progress)? {
            coverart::Fetched::Found(image) => Some(image),
            coverart::Fetched::NotFound => None,
        };
        if let (None, Some(group)) = (&image, group) {
            image = match client.front("release-group", group, variant, progress)? {
                coverart::Fetched::Found(image) => Some(image),
                coverart::Fetched::NotFound => None,
            };
        }
        found = image.map(|image| (image, "cover art archive"));
    }

    if let Some((image, source)) = found {
        let art = state.save_art(key, &image.ext, &image.mime, Some(source), image.data)?;
        Ok(Some(art))
    } else {
        if !forced {
            state.save_cover_miss(key)?;
        }
        Ok(None)
    }
}

/// The animated cover of the track's album folder, once per folder a run
/// (see [`process_cover_video`]): counted, logged and recorded.
#[allow(clippy::too_many_arguments)]
fn cover_video_step(
    cli: &Cli,
    root: &Path,
    state: &State,
    services: &Services,
    progress: &Progress,
    (track, meta, revisions): (&Track, &TrackMetadata, &Revisions),
    summary: &mut Summary,
    cover_misses: &mut CoverMemo,
) {
    if let Some(dir) = track.path.parent()
        && !cover_misses.video_dirs.contains(dir)
    {
        let album = folder_label(dir);
        match process_cover_video(cli, root, state, services, progress, dir, meta, revisions) {
            Ok(outcome) => {
                // A track without a release id says nothing about the album:
                // let the next track of the folder have a go.
                if !matches!(outcome, CoverVideoOutcome::SkippedNoMbid) {
                    cover_misses.video_dirs.insert(dir.to_path_buf());
                }
                summary.record_cover_video(&outcome);
                log_cover_video(progress, &album, &outcome, cli.dry_run);
                if !cli.dry_run
                    && let CoverVideoOutcome::Applied { write, .. } = &outcome
                    && let Some(action) = changes::Action::of(*write)
                {
                    let file = dir.join(writer::COVER_VIDEO);
                    let change = changes::Kind::CoverVideo;
                    let source = Some("apple music");
                    progress.change(&track_change(
                        root,
                        dir,
                        meta,
                        (change, action),
                        file,
                        source,
                    ));
                }
            }
            Err(err) => {
                cover_misses.video_dirs.insert(dir.to_path_buf());
                summary.cover_video_errors += 1;
                progress.info(format!("✗ {album} (animated cover): {err:#}"));
            }
        }
    }
}

/// The cache key variant for animated covers, kept apart from the still ones.
const COVER_VIDEO_CACHE_VARIANT: &str = "apple-motion-square";

/// What happened to an album folder's animated cover (`cover.mp4`).
enum CoverVideoOutcome {
    SkippedNoMbid,
    /// Already there, or left out by `--new-only` / `--miss-only` /
    /// `--retry-missed-after`, or a recorded miss.
    Skipped,
    /// `--replace-cover`, but a keep marker covers the album.
    Kept,
    /// Apple Music has no animated cover for the album (or no album).
    NotFound,
    /// The animated cover on offer was skipped (`gatefold skip`).
    Rejected,
    Applied {
        write: writer::Write,
        reused: bool,
    },
}

/// Write the animated cover of album folder `dir` (once per folder a run),
/// using `meta`, the tags of one of its tracks. Follows the still cover's
/// rules: missing ones are written, `--replace-cover` replaces (unless kept),
/// and a skipped one is replaced by a different one when there is one.
///
/// Most albums have none, so a recorded miss is only looked up again with
/// `--replace-cover` or `--miss-only` (within `--retry-missed-after`); any
/// other run would otherwise fetch every album's page every time.
#[allow(clippy::too_many_arguments)]
fn process_cover_video(
    cli: &Cli,
    root: &Path,
    state: &State,
    services: &Services,
    progress: &Progress,
    dir: &Path,
    meta: &TrackMetadata,
    revisions: &Revisions,
) -> Result<CoverVideoOutcome> {
    let Some(release) = meta
        .musicbrainz_release_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    else {
        return Ok(CoverVideoOutcome::SkippedNoMbid);
    };
    let group = meta
        .musicbrainz_release_group_id
        .as_deref()
        .filter(|s| !s.trim().is_empty());

    let present = writer::existing_cover_video(dir).is_some();
    let kept = keep::cover(dir, root);
    let replace = (cli.replace_cover && !kept) || skip::cover_video(dir);
    if present && !replace {
        return Ok(if cli.replace_cover && kept {
            CoverVideoOutcome::Kept
        } else {
            CoverVideoOutcome::Skipped
        });
    }

    let key = digest_str(&format!("{release}:{COVER_VIDEO_CACHE_VARIANT}"));
    let missed = state.has_cover_miss(&key);
    if (cli.new_only && state.has_cover_state(&key))
        || (cli.miss_only && !missed)
        || miss_fresh(cli, state.cover_miss_age(&key))
        || (missed && !cli.replace_cover && !cli.miss_only)
    {
        return Ok(CoverVideoOutcome::Skipped);
    }

    let label = folder_label(dir);
    let fetch = |recheck| {
        fetch_cover_video(
            services,
            state,
            progress,
            &key,
            meta,
            (release, group),
            &label,
            recheck,
        )
    };
    let (mut art, mut reused) = if state.has_art(&key) {
        (state.load_art(&key)?, true)
    } else {
        (fetch(false)?, false)
    };
    // The cached one was skipped here: look again, in case Apple has another.
    if reused
        && art.as_ref().is_some_and(|art| skip::rejects_art(dir, art))
        && let Some(fresh) = fetch(true)?
    {
        art = Some(fresh);
        reused = false;
    }
    let Some(art) = art else {
        return Ok(CoverVideoOutcome::NotFound);
    };
    if skip::rejects_art(dir, &art) {
        return Ok(CoverVideoOutcome::Rejected);
    }
    let write = writer::write_cover_video(dir, &art, replace, revisions, cli.dry_run)?;
    Ok(if write.happened() {
        CoverVideoOutcome::Applied { write, reused }
    } else {
        CoverVideoOutcome::Skipped
    })
}

/// Download a release's square animated cover from its Apple Music album page,
/// caching it under `key`. `None` when the album isn't on Apple Music or has no
/// animated cover (recorded as a miss, unless this is a `recheck`), or when
/// the download fails (logged, not recorded, so the next run tries again).
#[allow(clippy::too_many_arguments)]
fn fetch_cover_video(
    services: &Services,
    state: &State,
    progress: &Progress,
    key: &str,
    meta: &TrackMetadata,
    (release, group): (&str, Option<&str>),
    label: &str,
    recheck: bool,
) -> Result<Option<state::CachedArt>> {
    let album = apple::resolve_release_art(
        state,
        &services.musicbrainz,
        &services.lookup,
        progress,
        release,
        group,
        meta.barcode.as_deref(),
        apple::NameHint::from_tags(meta).as_ref(),
        services.cover_px,
        false,
    )?;
    let master = match album {
        Some(album) => services
            .resolver
            .apple_album_page(&album.album_id, progress)?
            .as_deref()
            .and_then(apple::motion_cover),
        None => None,
    };
    let Some(master) = master else {
        if !recheck {
            state.save_cover_miss(key)?;
        }
        return Ok(None);
    };
    motion_video(
        state,
        &services.resolver,
        progress,
        key,
        &master,
        label,
        "animated cover",
    )
}

/// A change to one of a track's files (or its album folder's), credited to
/// its album artist and linked to that artist's folder, when there's one.
fn track_change(
    root: &Path,
    dir: &Path,
    meta: &TrackMetadata,
    (kind, action): (changes::Kind, changes::Action),
    file: PathBuf,
    source: Option<&str>,
) -> changes::Change {
    let artist = meta.album_artist().map(str::to_string);
    let artist_dir = artist
        .as_deref()
        .and_then(|name| artist::find_artist_folder(dir, root, name));
    changes::Change {
        kind,
        action,
        artist,
        artist_dir,
        album_dir: Some(dir.to_path_buf()),
        file,
        source: source.map(str::to_string),
    }
}

/// Record what a lyrics outcome wrote: the tag and the `.lrc`.
fn record_lyrics_change(
    progress: &Progress,
    root: &Path,
    track: &Track,
    meta: &TrackMetadata,
    outcome: &LyricsOutcome,
) {
    let LyricsOutcome::Applied { tag, lrc, .. } = outcome else {
        return;
    };
    let dir = track.path.parent().unwrap_or_else(|| Path::new("."));
    let writes = [
        (changes::Kind::LyricsTag, *tag, track.path.clone()),
        (changes::Kind::Lrc, *lrc, scanner::lrc_path_for(&track.path)),
    ];
    for (kind, write, file) in writes {
        if let Some(action) = changes::Action::of(write) {
            let change = track_change(root, dir, meta, (kind, action), file, Some("lrclib"));
            progress.change(&change);
        }
    }
}

/// Record what a cover outcome wrote: the embedded cover and `cover.*`.
fn record_cover_change(
    progress: &Progress,
    root: &Path,
    track: &Track,
    meta: &TrackMetadata,
    outcome: &CoverOutcome,
) {
    let CoverOutcome::Applied {
        embedded,
        sidecar,
        source,
        ..
    } = outcome
    else {
        return;
    };
    let dir = track.path.parent().unwrap_or_else(|| Path::new("."));
    let sidecar_file = writer::existing_cover_sidecar(dir).unwrap_or_else(|| dir.join("cover.jpg"));
    let writes = [
        (changes::Kind::CoverEmbedded, *embedded, track.path.clone()),
        (changes::Kind::CoverSidecar, *sidecar, sidecar_file),
    ];
    for (kind, write, file) in writes {
        if let Some(action) = changes::Action::of(write) {
            let change = track_change(root, dir, meta, (kind, action), file, Some(source));
            progress.change(&change);
        }
    }
}

/// Record the artist files an artist outcome wrote, in each artist folder.
fn record_artist_changes(progress: &Progress, job: &ArtistJob, outcome: &ArtistOutcome) {
    let ArtistOutcome::Applied {
        avatar,
        backdrop,
        video,
        logo,
        source,
        ..
    } = outcome
    else {
        return;
    };
    let writes = [
        (changes::Kind::ArtistAvatar, ArtistImage::Avatar, *avatar),
        (
            changes::Kind::ArtistBackdrop,
            ArtistImage::Backdrop,
            *backdrop,
        ),
        (changes::Kind::ArtistVideo, ArtistImage::Video, *video),
        (changes::Kind::ArtistLogo, ArtistImage::Logo, *logo),
    ];
    for folder in &job.folders {
        for (kind, image, write) in writes {
            let Some(action) = changes::Action::of(write) else {
                continue;
            };
            let file = image
                .existing(folder)
                .unwrap_or_else(|| image.target_dir(folder).join(image.names()[0]));
            progress.change(&changes::Change {
                kind,
                action,
                artist: Some(job.name.clone()),
                artist_dir: Some(folder.clone()),
                album_dir: None,
                file,
                source: Some(source.label().to_string()),
            });
        }
    }
}

// ---- Artist images ----------------------------------------------------------

/// One album artist seen during the track loop, with every artist folder its
/// tracks resolved to (an artist split across two roots gets images in both).
#[derive(Debug)]
struct ArtistJob {
    mbid: String,
    name: String,
    folders: BTreeSet<PathBuf>,
    /// A track folder for this artist, named in the "no artist folder" log line.
    sample_dir: PathBuf,
}

/// Every album artist seen during the track loop, by `MusicBrainz` id, and the
/// artist folders named after a joint credit.
#[derive(Debug, Default)]
struct ArtistJobs {
    by_id: BTreeMap<String, ArtistJob>,
    /// Folders named after a credit of several artists ("A + B"), with that
    /// credit. They aren't one artist's, so they get no images, no
    /// `artist.nfo` and no Jellyfin push.
    joint: BTreeMap<PathBuf, String>,
}

impl ArtistJobs {
    /// Note `name` (`mbid`) as an album artist, seen in track folder `dir`, with
    /// its artist `folder` when there's one.
    fn add(&mut self, mbid: &str, name: &str, dir: &Path, folder: Option<PathBuf>) {
        let job = self
            .by_id
            .entry(mbid.to_string())
            .or_insert_with(|| ArtistJob {
                mbid: mbid.to_string(),
                name: name.to_string(),
                folders: BTreeSet::new(),
                sample_dir: dir.to_path_buf(),
            });
        job.folders.extend(folder);
    }

    /// Once every track is seen: no artist gets a joint credit's folder, even
    /// when a track tagged with just the credit and one artist's id led to it.
    fn finish(mut self) -> Self {
        for job in self.by_id.values_mut() {
            job.folders
                .retain(|folder| !self.joint.contains_key(folder));
        }
        self
    }
}

/// Note the track's album artist for the artist-images pass. No network here.
///
/// A credit of several artists (several `ALBUMARTISTS` or album artist ids) is
/// no one artist: each artist counts only through a folder named after that
/// artist (with the name and id paired as tagged), and a folder named after the
/// credit itself is noted as joint, so it never gets the first artist's images.
fn collect_artist(root: &Path, track: &Track, meta: &TrackMetadata, jobs: &mut ArtistJobs) {
    let Some(dir) = track.path.parent() else {
        return;
    };
    let names = &meta.release.album_artists;
    let ids = &meta.release.album_artist_ids;
    if names.len() > 1 || ids.len() > 1 {
        if let Some(credit) = meta.album_artist()
            && !names
                .iter()
                .any(|name| artist::normalize_name(name) == artist::normalize_name(credit))
            && let Some(folder) = artist::find_artist_folder(dir, root, credit)
        {
            jobs.joint.insert(folder, credit.to_string());
        }
        if names.len() == ids.len() {
            for (name, mbid) in names.iter().zip(ids) {
                if mbid == musicbrainz::VARIOUS_ARTISTS {
                    continue;
                }
                if let Some(folder) = artist::find_artist_folder(dir, root, name) {
                    jobs.add(mbid, name, dir, Some(folder));
                }
            }
        }
        return;
    }
    let Some(mbid) = meta.musicbrainz_album_artist_id.as_deref() else {
        return;
    };
    if mbid == musicbrainz::VARIOUS_ARTISTS {
        return;
    }
    let Some(name) = meta.album_artist() else {
        return;
    };
    jobs.add(mbid, name, dir, artist::find_artist_folder(dir, root, name));
}

/// What happened to an artist's images.
enum ArtistOutcome {
    NoFolder,
    /// `--replace-artist-images`, but every artist folder keeps all its images
    /// (`.gatefold-keep` & co) and has them already.
    Kept,
    /// `--replace-artist-images --artist-refresh-after`, but the artist's page was
    /// checked within the window, so it wasn't re-resolved.
    Fresh,
    SkippedNothingToDo,
    SkippedByFilter,
    /// Nothing to write, and only because Apple Music had nothing for the artist —
    /// no link (on `MusicBrainz` or Wikidata), or a link whose page has no artist
    /// photo: Spotify provides just an avatar, which is already present (or never
    /// overwrites one).
    SpotifyOnly {
        apple_link: bool,
    },
    NoLinks,
    NoImage,
    /// `--replace-artist-images`, but the images are the ones already written.
    Unchanged,
    Applied {
        avatar: writer::Write,
        backdrop: writer::Write,
        video: writer::Write,
        logo: writer::Write,
        source: Source,
        reused: bool,
        /// Where replaced files were moved, relative to the artist folder.
        kept: Vec<String>,
        /// Images not written but archived for `gatefold restore`.
        alternatives: Vec<String>,
        /// The artist has an Apple Music link (so a Spotify source means its
        /// page had no artist photo).
        apple_link: bool,
    },
}

#[allow(clippy::similar_names)] // `resolver` resolves, `resolved` is what it found
fn process_artist(
    cli: &Cli,
    state: &State,
    services: &Services,
    revisions: &Revisions,
    progress: &Progress,
    job: &ArtistJob,
) -> Result<ArtistOutcome> {
    let resolver = &services.resolver;
    let mbid = job.mbid.as_str();
    if job.folders.is_empty() {
        return Ok(ArtistOutcome::NoFolder);
    }

    let record: Option<ArtistRecord> = state
        .load_artist_record::<ArtistRecord>(mbid)?
        .filter(ArtistRecord::is_current);
    let now = revisions.stamp();
    let mode = replace_mode(cli, job, record.as_ref(), now);
    let replacing = mode == ReplaceMode::Replace;
    let wants_replace = replacing || mode == ReplaceMode::Kept;
    let look_again = wants_replace || retry_apple(state, mode, record.as_ref(), mbid)?;

    // Every folder already complete and not replacing (or retrying Apple):
    // nothing to do, and no reason to touch the network.
    if !look_again && folders_complete(job, record.as_ref(), services.videos) {
        return Ok(complete_outcome(mode, record.as_ref()));
    }

    if artist_filtered_out(cli, state, mbid) {
        return Ok(ArtistOutcome::SkippedByFilter);
    }
    // A recorded miss is rechecked from scratch (links included), like cover art.
    let rechecking = state.has_artist_miss(mbid);

    // 1. Links, via MusicBrainz, then Wikidata (both cached per artist).
    let Some(links) = artist_links(state, services, progress, job, rechecking)? else {
        state.save_artist_miss(mbid)?;
        return Ok(ArtistOutcome::NoLinks);
    };

    // 2. Image URLs, from the artist's page. A replace run always re-resolves so
    //    a changed photo (which changes the URL) is noticed.
    let reuse = record.as_ref().filter(|_| !look_again && !rechecking);
    let (resolved, reused): (Resolved, bool) = if let Some(record) = reuse {
        (record.resolved(), true)
    } else if let Some(resolved) = resolver.resolve(&links, progress)? {
        (resolved, false)
    } else {
        // Don't turn a previously-good artist into a miss on a replace run.
        if record.is_none() {
            state.save_artist_miss(mbid)?;
        }
        return Ok(ArtistOutcome::NoImage);
    };

    // Churn guard: only overwrite when the images differ from what was written.
    // Spotify only ever provides an avatar, and a lower-quality one than Apple's —
    // so never let a Spotify fall-through overwrite an existing file. A record
    // that was never written (e.g. from a --dry-run) says nothing about what's
    // on disk, so it can't vouch that the images are already there. Nor can any
    // record under --apple-url, which may be swapping in a different artist's
    // page; the writer still compares each file's digest before replacing it.
    let replace = replacing
        && resolved.source != Source::Spotify
        && (cli.apple_url.is_some()
            || record
                .as_ref()
                .is_none_or(|r| r.written_at.is_none() || !r.same_images(&resolved)));
    // A fresh page check is worth remembering even when nothing changed, so
    // --artist-refresh-after can count from it.
    let mut new_record = match record.clone().filter(|r| r.same_images(&resolved)) {
        Some(record) if reused => record,
        Some(record) => record.rechecked(now),
        None => ArtistRecord::new(mbid, &job.name, &resolved, now),
    };
    let record_changed = record.is_none() || !reused;
    let apple_link = links.apple_id.is_some();
    let nothing_to_do = nothing_to_do(resolved.source, mode, apple_link);
    // Apple images a keep marker turns away on a replace run are archived, so
    // `gatefold restore` can bring them in (Spotify's avatar isn't worth it).
    let alternatives = wants_replace && resolved.source == Source::Apple;

    let want_video = services.videos && resolved.video_url.is_some();
    if !missing_files(job, &resolved, replace, alternatives, want_video) {
        if record_changed {
            state.save_artist_record(mbid, &new_record)?;
        }
        return Ok(nothing_to_do);
    }

    // 3. Bytes (cached by image URL, so a changed photo is a fresh download).
    let Some(images) = artist_images(state, resolver, progress, job, &resolved)? else {
        if record.is_none() {
            state.save_artist_miss(mbid)?;
        }
        return Ok(ArtistOutcome::NoImage);
    };

    let video = match (&resolved.video_url, want_video) {
        (Some(url), true) => artist_video(state, resolver, progress, job, url)?,
        _ => None,
    };

    // 4. Write into every artist folder.
    let writes = (replace, alternatives);
    let written =
        write_artist_images(job, &images, video.as_ref(), writes, revisions, cli.dry_run)?;
    if written.wrote() || !written.alternatives.is_empty() {
        // A dry run wrote nothing: the record still caches what was resolved.
        if written.wrote() && !cli.dry_run {
            new_record.written_at = Some(now);
        }
        state.save_artist_record(mbid, &new_record)?;
        Ok(written.into_outcome(resolved.source, reused, apple_link))
    } else {
        if record_changed {
            state.save_artist_record(mbid, &new_record)?;
        }
        Ok(nothing_to_do)
    }
}

/// What an artist that needed no writes amounts to.
fn nothing_to_do(source: Source, mode: ReplaceMode, apple_link: bool) -> ArtistOutcome {
    if mode == ReplaceMode::Kept {
        ArtistOutcome::Kept
    } else if source == Source::Spotify {
        ArtistOutcome::SpotifyOnly { apple_link }
    } else if mode == ReplaceMode::Replace {
        ArtistOutcome::Unchanged
    } else {
        ArtistOutcome::SkippedNothingToDo
    }
}

/// What an artist whose folders already have every image amounts to.
fn complete_outcome(mode: ReplaceMode, record: Option<&ArtistRecord>) -> ArtistOutcome {
    match mode {
        ReplaceMode::Kept => ArtistOutcome::Kept,
        ReplaceMode::Fresh => ArtistOutcome::Fresh,
        ReplaceMode::Plain | ReplaceMode::Replace => {
            // Never a Spotify record with a cached Apple link: that one is
            // retried instead (see [`retry_apple`]).
            if record.is_some_and(|r| r.source == Source::Spotify) {
                ArtistOutcome::SpotifyOnly { apple_link: false }
            } else {
                ArtistOutcome::SkippedNothingToDo
            }
        }
    }
}

/// `--new-only`: only artists never looked up. `--miss-only`: only recorded misses.
/// `--retry-missed-after`: not a miss recorded within the window.
fn artist_filtered_out(cli: &Cli, state: &State, mbid: &str) -> bool {
    (cli.new_only && state.has_artist_state(mbid))
        || (cli.miss_only && !state.has_artist_miss(mbid))
        || miss_fresh(cli, state.artist_miss_age(mbid))
}

/// True when `--retry-missed-after` is set and this miss was recorded within its window.
fn miss_fresh(cli: &Cli, miss_age: Option<Duration>) -> bool {
    matches!((cli.retry_missed_after, miss_age), (Some(window), Some(age)) if age < window)
}

/// Whether this artist's existing images are up for replacement on this run.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReplaceMode {
    /// No `--replace-artist-images`: only missing files are written.
    Plain,
    Replace,
    /// Every folder keeps all its images (`.gatefold-keep` & co). Still resolved,
    /// so Apple's current images can be archived as alternatives.
    Kept,
    /// Checked within the `--artist-refresh-after` window.
    Fresh,
}

/// Keep markers in every folder turn a replace run into a plain one: missing
/// files are still written, existing ones are left alone (Apple's differing
/// ones are archived instead). A record resolved within the
/// `--artist-refresh-after` window isn't resolved again at all.
fn replace_mode(
    cli: &Cli,
    job: &ArtistJob,
    record: Option<&ArtistRecord>,
    now: u64,
) -> ReplaceMode {
    // --apple-url names the artist's page by hand: always use it, this run.
    if cli.apple_url.is_some() {
        return if fully_kept(job) {
            ReplaceMode::Kept
        } else {
            ReplaceMode::Replace
        };
    }
    if !cli.replace_artist_images {
        return ReplaceMode::Plain;
    }
    let fresh = match (cli.artist_refresh_after, record) {
        (Some(window), Some(record)) => now.saturating_sub(record.resolved_at) < window.as_secs(),
        _ => false,
    };
    if fresh {
        ReplaceMode::Fresh
    } else if fully_kept(job) {
        ReplaceMode::Kept
    } else {
        ReplaceMode::Replace
    }
}

/// True when every artist folder keeps all its artist images (`keep` markers), so
/// a replace run has nothing to replace.
fn fully_kept(job: &ArtistJob) -> bool {
    !job.folders.is_empty() && job.folders.iter().all(|dir| keep::all_artist_images(dir))
}

/// True when some artist folder lacks a file the resolution can provide (a
/// skipped file counts as lacking), a replace is due for a file no keep marker
/// protects, or (with `alternatives`) a kept file may have an alternative to
/// archive.
fn missing_files(
    job: &ArtistJob,
    resolved: &Resolved,
    replace: bool,
    alternatives: bool,
    want_video: bool,
) -> bool {
    job.folders.iter().any(|dir| {
        let needs = |kind: ArtistImage, wanted: bool| {
            let kept = keep::artist_image(dir, kind);
            wanted
                && (skip::present(dir, kind).is_none()
                    || (replace && !kept)
                    || (alternatives && kept))
        };
        needs(ArtistImage::Avatar, true)
            || needs(ArtistImage::Backdrop, resolved.backdrop_url.is_some())
            || needs(ArtistImage::Video, want_video)
            || needs(ArtistImage::Logo, resolved.logo_url.is_some())
    })
}

/// True when every artist folder already has the files the source can provide
/// (a Spotify-sourced artist has no backdrop to wait for; a video only counts
/// when the artist is known to have one and ffmpeg is available; a logo only
/// when the artist is known to have one). A skipped file doesn't count.
fn folders_complete(job: &ArtistJob, record: Option<&ArtistRecord>, videos: bool) -> bool {
    let has_backdrop_source = record.is_none_or(|r| r.backdrop_url.is_some());
    let has_video_source = videos && record.is_none_or(|r| r.video_url.is_some());
    let has_logo_source = record.is_none_or(|r| r.logo_url.is_some());
    job.folders.iter().all(|dir| {
        let has = |kind| skip::present(dir, kind).is_some();
        has(ArtistImage::Avatar)
            && (!has_backdrop_source || has(ArtistImage::Backdrop))
            && (!has_video_source || has(ArtistImage::Video))
            && (!has_logo_source || has(ArtistImage::Logo))
    })
}

/// A Spotify record for an artist with an Apple Music link means Apple's page
/// gave no photo last time (a hiccup, or an older gatefold rejecting it), so a
/// plain run looks again rather than settle for Spotify's avatar for good.
fn retry_apple(
    state: &State,
    mode: ReplaceMode,
    record: Option<&ArtistRecord>,
    mbid: &str,
) -> Result<bool> {
    Ok(mode == ReplaceMode::Plain
        && record.is_some_and(|r| r.source == Source::Spotify)
        && cached_apple_link(state, mbid)?)
}

/// Whether the artist is already known (from cache alone, no network) to have an
/// Apple Music link: pinned with --apple-url, or on its cached `MusicBrainz` or
/// Wikidata lookup.
fn cached_apple_link(state: &State, mbid: &str) -> Result<bool> {
    if state.load_apple_pin(mbid)?.is_some() {
        return Ok(true);
    }
    if let Some(lookup) = state.load_musicbrainz_artist(mbid)?
        && musicbrainz::links_from(&lookup).apple_id.is_some()
    {
        return Ok(true);
    }
    Ok(state
        .load_wikidata_artist(mbid)?
        .is_some_and(|result| wikidata::links_from(&result).apple_id.is_some()))
}

/// The artist's streaming links from its `MusicBrainz` lookup, topped up from
/// its Wikidata item when `MusicBrainz` has no Apple Music link (both cached per
/// artist). `None` when the artist is unknown or has no Apple Music / Spotify
/// link anywhere.
fn artist_links(
    state: &State,
    services: &Services,
    progress: &Progress,
    job: &ArtistJob,
    rechecking: bool,
) -> Result<Option<musicbrainz::ArtistLinks>> {
    let mbid = job.mbid.as_str();
    let cached = if rechecking {
        None
    } else {
        state.load_musicbrainz_artist(mbid)?
    };
    let lookup = if let Some(value) = cached {
        value
    } else {
        let Some(value) = services.musicbrainz.artist(mbid, progress)? else {
            return Ok(None);
        };
        state.save_musicbrainz_artist(mbid, &value)?;
        value
    };
    let mut links = musicbrainz::links_from(&lookup);
    if let Some(apple_id) = state.load_apple_pin(mbid)? {
        links.apple_id = Some(apple_id);
    }
    if links.apple_id.is_none() {
        let cached = if rechecking {
            None
        } else {
            state.load_wikidata_artist(mbid)?
        };
        let result = if let Some(value) = cached {
            Some(value)
        } else {
            let qid = musicbrainz::wikidata_id(&lookup);
            let value = services
                .wikidata
                .artist_links(mbid, qid.as_deref(), progress)?;
            if let Some(value) = &value {
                state.save_wikidata_artist(mbid, value)?;
            }
            value
        };
        if let Some(result) = result
            && links.fill_from(wikidata::links_from(&result))
        {
            progress.info(format!("· {}: streaming link found on Wikidata", job.name));
        }
    }
    Ok((!links.is_empty()).then_some(links))
}

/// What writing an artist's files across its folders amounted to.
struct Written {
    avatar: writer::Write,
    backdrop: writer::Write,
    video: writer::Write,
    logo: writer::Write,
    /// Where replaced files were moved, relative to the artist folder.
    kept: Vec<String>,
    /// Downloaded images not written (skipped, or kept out by a keep marker)
    /// but archived for `gatefold restore`, relative to the artist folder.
    alternatives: Vec<String>,
}

impl Written {
    /// True when any file was created or replaced.
    fn wrote(&self) -> bool {
        [self.avatar, self.backdrop, self.video, self.logo]
            .iter()
            .any(|w| w.happened())
    }

    fn into_outcome(self, source: Source, reused: bool, apple_link: bool) -> ArtistOutcome {
        ArtistOutcome::Applied {
            avatar: self.avatar,
            backdrop: self.backdrop,
            video: self.video,
            logo: self.logo,
            source,
            reused,
            kept: self.kept,
            alternatives: self.alternatives,
            apple_link,
        }
    }
}

/// Write the avatar (and backdrop, video and logo, when there are any) into
/// every folder of the job. `writes` is `(replace, alternatives)`. A replace
/// moves the previous file into its archive folder (`primary/`,
/// `backdrops/`, `logos/` in the store) first. A skipped file is replaced whatever the
/// mode. An image skipped in a folder is never written there, but archived; so
/// is one a keep marker turns away, with `alternatives`.
fn write_artist_images(
    job: &ArtistJob,
    images: &ArtistImages,
    video: Option<&state::CachedArt>,
    (replace, alternatives): (bool, bool),
    revisions: &Revisions,
    dry_run: bool,
) -> Result<Written> {
    let mut written = Written {
        avatar: writer::Write::Skipped,
        backdrop: writer::Write::Skipped,
        video: writer::Write::Skipped,
        logo: writer::Write::Skipped,
        kept: Vec::new(),
        alternatives: Vec::new(),
    };
    let files = [
        (ArtistImage::Avatar, Some(&images.avatar)),
        (ArtistImage::Backdrop, images.backdrop.as_ref()),
        (ArtistImage::Video, video),
        (ArtistImage::Logo, images.logo.as_ref()),
    ];
    for dir in &job.folders {
        for (kind, art) in &files {
            let Some(art) = art else { continue };
            let kept = keep::artist_image(dir, *kind);
            let turned_away = skip::rejects_art(&kind.target_dir(dir), art)
                || (alternatives && kept && skip::present(dir, *kind).is_some());
            if turned_away {
                let saved = writer::archive_alternative(dir, *kind, art, revisions, dry_run)?;
                written.alternatives.extend(saved);
                continue;
            }
            // Hand-curated in this folder: written if missing, never replaced.
            let replace = (replace && !kept) || skip::artist_image(dir, *kind);
            let (wrote, kept) =
                writer::write_artist_image(dir, *kind, art, replace, revisions, dry_run)?;
            let slot = match kind {
                ArtistImage::Avatar => &mut written.avatar,
                ArtistImage::Backdrop => &mut written.backdrop,
                ArtistImage::Video => &mut written.video,
                ArtistImage::Logo => &mut written.logo,
            };
            *slot = strongest(*slot, wrote);
            written.kept.extend(kept);
        }
    }
    Ok(written)
}

/// The still images fetched for an artist.
struct ArtistImages {
    avatar: state::CachedArt,
    backdrop: Option<state::CachedArt>,
    logo: Option<state::CachedArt>,
}

/// The avatar and (when the source has them) backdrop and logo bytes for a
/// resolution. `None` when the avatar is unavailable; a missing backdrop or logo
/// is logged and skipped.
fn artist_images(
    state: &State,
    resolver: &artist::Resolver,
    progress: &Progress,
    job: &ArtistJob,
    urls: &Resolved,
) -> Result<Option<ArtistImages>> {
    let Some(avatar) = artist_image(state, resolver, progress, &urls.avatar_url)? else {
        return Ok(None);
    };
    let optional = |url: &Option<String>, what: &str| -> Result<Option<state::CachedArt>> {
        let Some(url) = url else { return Ok(None) };
        let image = artist_image(state, resolver, progress, url)?;
        if image.is_none() {
            progress.info(format!("· {}: {what} unavailable, skipping it", job.name));
        }
        Ok(image)
    };
    let backdrop = optional(&urls.backdrop_url, "backdrop")?;
    let logo = optional(&urls.logo_url, "logo")?;
    Ok(Some(ArtistImages {
        avatar,
        backdrop,
        logo,
    }))
}

/// An artist's motion backdrop: from the art cache, else downloaded (see
/// [`motion_video`]) and cached under the playlist's URL.
fn artist_video(
    state: &State,
    resolver: &artist::Resolver,
    progress: &Progress,
    job: &ArtistJob,
    master_url: &str,
) -> Result<Option<state::CachedArt>> {
    let key = digest_str(master_url);
    if state.has_art(&key) {
        return state.load_art(&key);
    }
    motion_video(
        state,
        resolver,
        progress,
        &key,
        master_url,
        &job.name,
        "motion backdrop",
    )
}

/// Apple motion artwork: the best fitting HLS variant written to MP4 by ffmpeg
/// and cached under `key`. `None` (logged, as `<who>: <what> …`) when the
/// playlist is gone or ffmpeg fails, so the rest of the run carries on.
fn motion_video(
    state: &State,
    resolver: &artist::Resolver,
    progress: &Progress,
    key: &str,
    master_url: &str,
    who: &str,
    what: &str,
) -> Result<Option<state::CachedArt>> {
    let remuxed = (|| -> Result<Option<Vec<u8>>> {
        let Some(master) = resolver.fetch_text(master_url, progress)? else {
            return Ok(None);
        };
        let variants = video::variants(&master, master_url);
        let Some(variant) = video::pick(&variants) else {
            return Ok(None);
        };
        let single = resolver
            .fetch_text(&variant.url, progress)?
            .and_then(|media| video::single_file(&media, &variant.url));
        let variant = &video::Variant {
            url: single.unwrap_or_else(|| variant.url.clone()),
            ..variant.clone()
        };
        let work = std::env::temp_dir().join(format!("gatefold-{key}.mp4"));
        let result = video::remux(variant, resolver.user_agent(), &work)
            .and_then(|()| std::fs::read(&work).context("reading remuxed video"));
        let _ = std::fs::remove_file(&work);
        result.map(Some)
    })();
    match remuxed {
        Ok(Some(data)) => {
            let art = state.save_art(key, "mp4", "video/mp4", Some("apple music"), data)?;
            Ok(Some(art))
        }
        Ok(None) => {
            progress.info(format!("· {who}: {what} unavailable"));
            Ok(None)
        }
        Err(err) => {
            progress.info(format!("· {who}: {what} skipped: {err:#}"));
            Ok(None)
        }
    }
}

/// An artist image by URL: from the art cache, else downloaded and cached.
fn artist_image(
    state: &State,
    resolver: &artist::Resolver,
    progress: &Progress,
    url: &str,
) -> Result<Option<state::CachedArt>> {
    let key = digest_str(url);
    if state.has_art(&key) {
        return state.load_art(&key);
    }
    match resolver.fetch_image(url, progress)? {
        Some(image) => {
            let source = Some("apple music");
            let art = state.save_art(&key, &image.ext, &image.mime, source, image.data)?;
            Ok(Some(art))
        }
        None => Ok(None),
    }
}

/// Across several folders, report the most significant thing that happened.
fn strongest(a: writer::Write, b: writer::Write) -> writer::Write {
    use writer::Write::{Created, Replaced, Skipped};
    match (a, b) {
        (Replaced, _) | (_, Replaced) => Replaced,
        (Created, _) | (_, Created) => Created,
        (Skipped, Skipped) => Skipped,
    }
}

// ---- Logging & summary ------------------------------------------------------

/// Right-align a leading `<digits>.` track number to 3 columns so track titles
/// line up in the log (` 1.` … `10.` … `100.`). Names without a numeric prefix
/// are returned unchanged.
fn pad_track_number(name: &str) -> String {
    match name.split_once('.') {
        Some((num, rest)) if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) => {
            format!("{num:>3}.{rest}")
        }
        _ => name.to_string(),
    }
}

fn log_lyrics(progress: &Progress, name: &str, outcome: &LyricsOutcome, dry_run: bool) {
    match outcome {
        LyricsOutcome::SkippedMissingTags => {
            progress.info(format!("· {name}: lyrics skip (missing artist/title tags)"));
        }
        // Nothing to do, or skipped by --new-only/--miss-only — stay quiet.
        LyricsOutcome::SkippedNothingToDo | LyricsOutcome::SkippedByFilter => {}
        LyricsOutcome::NotFound => progress.info(format!("· {name}: lyrics not found on lrclib")),
        LyricsOutcome::NoLyrics => progress.info(format!("· {name}: no lyrics available")),
        LyricsOutcome::Applied { tag, lrc, reused } => {
            let mut parts = Vec::new();
            match tag {
                writer::Write::Created => {
                    parts.push(format!("{} lyrics tag", act(dry_run, "wrote", "write")));
                }
                writer::Write::Replaced => parts.push(format!(
                    "{} lyrics tag",
                    act(dry_run, "replaced", "replace")
                )),
                writer::Write::Skipped => {}
            }
            match lrc {
                writer::Write::Created => {
                    parts.push(format!("{} .lrc file", act(dry_run, "wrote", "write")));
                }
                writer::Write::Replaced => parts.push(format!(
                    "{} unsynced .lrc file",
                    act(dry_run, "replaced", "replace")
                )),
                writer::Write::Skipped => {}
            }
            let src = if *reused { " (from cache)" } else { "" };
            progress.info(format!("✓ {name}: {}{src}", parts.join(", ")));
        }
    }
}

fn log_cover(progress: &Progress, name: &str, outcome: &CoverOutcome, dry_run: bool) {
    match outcome {
        // Missing MBID, "nothing to do", and filter skips are common; keep them quiet.
        // Kept covers would log once per track of the album; the summary counts them.
        CoverOutcome::SkippedNoMbid
        | CoverOutcome::SkippedNothingToDo
        | CoverOutcome::SkippedByFilter
        | CoverOutcome::Kept
        | CoverOutcome::Rejected
        | CoverOutcome::NotLarger { first: false, .. } => {}
        CoverOutcome::NotLarger {
            first: true,
            art_px,
            have_px,
            source,
        } => {
            let art = art_px.map_or_else(
                || "a cover of unknown size".to_string(),
                |px| format!("a {px}px cover"),
            );
            let have =
                have_px.map_or_else(String::new, |px| format!(" than the {px}px one in place"));
            progress.info(format!(
                "· {name}: {source} has {art}, nothing larger{have}; cover stays"
            ));
        }
        CoverOutcome::NotFound => {
            progress.info(format!("· {name}: cover art not found"));
        }
        CoverOutcome::Applied {
            embedded,
            sidecar,
            reused,
            source,
            upgraded,
        } => {
            let mut parts = Vec::new();
            match embedded {
                writer::Write::Created => {
                    parts.push(format!("{} cover", act(dry_run, "embedded", "embed")));
                }
                writer::Write::Replaced => parts.push(match upgraded {
                    Some(px) => format!(
                        "{} embedded cover to {px}px",
                        act(dry_run, "upgraded", "upgrade")
                    ),
                    None => format!("{} embedded cover", act(dry_run, "replaced", "replace")),
                }),
                writer::Write::Skipped => {}
            }
            match sidecar {
                writer::Write::Created => {
                    parts.push(format!("{} cover.jpg", act(dry_run, "wrote", "write")));
                }
                writer::Write::Replaced => parts.push(match upgraded {
                    Some(px) => format!(
                        "{} cover.jpg to {px}px",
                        act(dry_run, "upgraded", "upgrade")
                    ),
                    None => format!("{} cover.jpg", act(dry_run, "replaced", "replace")),
                }),
                writer::Write::Skipped => {}
            }
            if parts.is_empty() {
                return;
            }
            let src = if *reused {
                format!("cache, {source}")
            } else {
                source.clone()
            };
            progress.info(format!("✓ {name}: {} ({src})", parts.join(", ")));
        }
    }
}

fn log_cover_video(progress: &Progress, album: &str, outcome: &CoverVideoOutcome, dry_run: bool) {
    // Most albums have no animated cover; the summary counts them.
    let CoverVideoOutcome::Applied { write, reused } = outcome else {
        return;
    };
    let verb = match write {
        writer::Write::Created => act(dry_run, "wrote", "write"),
        writer::Write::Replaced => act(dry_run, "replaced", "replace"),
        writer::Write::Skipped => return,
    };
    let src = if *reused {
        "cache, apple music"
    } else {
        "apple music"
    };
    progress.info(format!("✓ {album}: {verb} {} ({src})", writer::COVER_VIDEO));
}

fn log_artist(progress: &Progress, job: &ArtistJob, outcome: &ArtistOutcome, dry_run: bool) {
    let name = &job.name;
    match outcome {
        // Nothing changed — stay quiet; the summary counts them.
        ArtistOutcome::SkippedNothingToDo
        | ArtistOutcome::SkippedByFilter
        | ArtistOutcome::Kept
        | ArtistOutcome::Fresh
        | ArtistOutcome::Unchanged => {}
        ArtistOutcome::NoFolder => progress.info(format!(
            "· {name}: no artist folder above {}",
            job.sample_dir.display()
        )),
        ArtistOutcome::SpotifyOnly { apple_link } => progress.info(format!(
            "· {name}: {}; Spotify only has an avatar, and {} is already there (set one with --apple-url)",
            no_apple_photo(*apple_link),
            ArtistImage::Avatar.label("jpg")
        )),
        ArtistOutcome::NoLinks => {
            progress.info(format!(
                "· {name}: no Apple Music/Spotify link on MusicBrainz or Wikidata"
            ));
        }
        ArtistOutcome::NoImage => {
            progress.info(format!("· {name}: no artist image on Apple Music/Spotify"));
        }
        ArtistOutcome::Applied {
            avatar,
            backdrop,
            video,
            logo,
            source,
            reused,
            kept,
            alternatives,
            apple_link,
        } => {
            let mut parts = Vec::new();
            for (kind, ext, write) in [
                (ArtistImage::Avatar, "jpg", avatar),
                (ArtistImage::Backdrop, "jpg", backdrop),
                (ArtistImage::Video, "mp4", video),
                (ArtistImage::Logo, "png", logo),
            ] {
                let name = kind.label(ext);
                match write {
                    writer::Write::Created => parts.push(format!("{} {name}", act(dry_run, "wrote", "write"))),
                    writer::Write::Replaced => {
                        parts.push(format!("{} {name}", act(dry_run, "replaced", "replace")));
                    }
                    writer::Write::Skipped => {}
                }
            }
            if !alternatives.is_empty() {
                parts.push(format!(
                    "{} alternative {} (gatefold restore)",
                    act(dry_run, "archived", "archive"),
                    alternatives.join(", ")
                ));
            }
            let src = if *reused { "cache" } else { source.label() };
            let kept = if kept.is_empty() {
                String::new()
            } else {
                format!(", previous in {}", kept.join(", "))
            };
            let why = if *source == Source::Spotify {
                format!("; {}, so no backdrop or logo", no_apple_photo(*apple_link))
            } else {
                String::new()
            };
            progress.info(format!("✓ {name}: {} ({src}{kept}){why}", parts.join(", ")));
        }
    }
}

/// `done` ("wrote"), or on a dry run "would" + `todo` ("would write").
fn act(dry_run: bool, done: &str, todo: &str) -> String {
    if dry_run {
        format!("would {todo}")
    } else {
        done.to_string()
    }
}

/// Why a Spotify-sourced artist gets an avatar and nothing else.
fn no_apple_photo(apple_link: bool) -> &'static str {
    if apple_link {
        "no artist photo on its Apple Music page"
    } else {
        "no Apple Music link on MusicBrainz or Wikidata"
    }
}

/// Aggregate counts printed at the end of the run.
#[derive(Default, serde::Serialize)]
struct Summary {
    /// Files whose tags could not be read; nothing was done for them.
    unreadable: u64,
    // lyrics
    wrote_tag: u64,
    replaced_tag: u64,
    wrote_lrc: u64,
    /// Unsynced `.lrc` files replaced with synced ones (the old one archived).
    replaced_lrc: u64,
    lyrics_skipped: u64,
    lyrics_not_found: u64,
    no_lyrics: u64,
    lyrics_errors: u64,
    // cover art
    embedded_cover: u64,
    replaced_cover: u64,
    wrote_cover_sidecar: u64,
    replaced_cover_sidecar: u64,
    upgraded_cover: u64,
    upgraded_cover_sidecar: u64,
    cover_skipped: u64,
    cover_kept: u64,
    cover_not_larger: u64,
    cover_rejected: u64,
    cover_not_found: u64,
    cover_errors: u64,
    // animated covers
    wrote_cover_video: u64,
    replaced_cover_video: u64,
    cover_video_skipped: u64,
    cover_video_kept: u64,
    cover_video_rejected: u64,
    cover_video_not_found: u64,
    cover_video_errors: u64,
    // artist images
    artist_wrote: u64,
    artist_replaced: u64,
    artist_unchanged: u64,
    artist_skipped: u64,
    artist_kept: u64,
    artist_fresh: u64,
    artist_no_folder: u64,
    /// Artist folders named after a joint credit ("A + B"), skipped.
    artist_joint: u64,
    artist_spotify_only: u64,
    artist_no_links: u64,
    artist_no_image: u64,
    artist_errors: u64,
    nfo: Option<NfoSummary>,
    // jellyfin
    jellyfin: Option<jellyfin::Tally>,
}

impl Summary {
    fn record_lyrics(&mut self, outcome: &LyricsOutcome) {
        match outcome {
            LyricsOutcome::SkippedNothingToDo
            | LyricsOutcome::SkippedMissingTags
            | LyricsOutcome::SkippedByFilter => {
                self.lyrics_skipped += 1;
            }
            LyricsOutcome::NotFound => self.lyrics_not_found += 1,
            LyricsOutcome::NoLyrics => self.no_lyrics += 1,
            LyricsOutcome::Applied { tag, lrc, .. } => {
                match tag {
                    writer::Write::Created => self.wrote_tag += 1,
                    writer::Write::Replaced => self.replaced_tag += 1,
                    writer::Write::Skipped => {}
                }
                match lrc {
                    writer::Write::Created => self.wrote_lrc += 1,
                    writer::Write::Replaced => self.replaced_lrc += 1,
                    writer::Write::Skipped => {}
                }
            }
        }
    }

    fn record_cover(&mut self, outcome: &CoverOutcome) {
        match outcome {
            CoverOutcome::SkippedNoMbid
            | CoverOutcome::SkippedNothingToDo
            | CoverOutcome::SkippedByFilter => {
                self.cover_skipped += 1;
            }
            CoverOutcome::NotFound => self.cover_not_found += 1,
            CoverOutcome::Kept => self.cover_kept += 1,
            CoverOutcome::NotLarger { .. } => self.cover_not_larger += 1,
            CoverOutcome::Rejected => self.cover_rejected += 1,
            CoverOutcome::Applied {
                embedded,
                sidecar,
                upgraded,
                ..
            } => {
                match (embedded, upgraded) {
                    (writer::Write::Created, _) => self.embedded_cover += 1,
                    (writer::Write::Replaced, Some(_)) => self.upgraded_cover += 1,
                    (writer::Write::Replaced, None) => self.replaced_cover += 1,
                    (writer::Write::Skipped, _) => {}
                }
                match (sidecar, upgraded) {
                    (writer::Write::Created, _) => self.wrote_cover_sidecar += 1,
                    (writer::Write::Replaced, Some(_)) => self.upgraded_cover_sidecar += 1,
                    (writer::Write::Replaced, None) => self.replaced_cover_sidecar += 1,
                    (writer::Write::Skipped, _) => {}
                }
            }
        }
    }

    fn record_cover_video(&mut self, outcome: &CoverVideoOutcome) {
        match outcome {
            // Counted per album, not per track without a release id.
            CoverVideoOutcome::SkippedNoMbid => {}
            CoverVideoOutcome::Skipped => self.cover_video_skipped += 1,
            CoverVideoOutcome::Kept => self.cover_video_kept += 1,
            CoverVideoOutcome::NotFound => self.cover_video_not_found += 1,
            CoverVideoOutcome::Rejected => self.cover_video_rejected += 1,
            CoverVideoOutcome::Applied { write, .. } => match write {
                writer::Write::Created => self.wrote_cover_video += 1,
                writer::Write::Replaced => self.replaced_cover_video += 1,
                writer::Write::Skipped => {}
            },
        }
    }

    fn record_artist(&mut self, outcome: &ArtistOutcome) {
        match outcome {
            ArtistOutcome::SkippedNothingToDo | ArtistOutcome::SkippedByFilter => {
                self.artist_skipped += 1;
            }
            ArtistOutcome::NoFolder => self.artist_no_folder += 1,
            ArtistOutcome::Kept => self.artist_kept += 1,
            ArtistOutcome::Fresh => self.artist_fresh += 1,
            ArtistOutcome::SpotifyOnly { .. } => self.artist_spotify_only += 1,
            ArtistOutcome::NoLinks => self.artist_no_links += 1,
            ArtistOutcome::NoImage => self.artist_no_image += 1,
            ArtistOutcome::Unchanged => self.artist_unchanged += 1,
            ArtistOutcome::Applied {
                avatar,
                backdrop,
                video,
                logo,
                ..
            } => {
                if [avatar, backdrop, video, logo].contains(&&writer::Write::Replaced) {
                    self.artist_replaced += 1;
                } else {
                    self.artist_wrote += 1;
                }
            }
        }
    }

    fn print(&self, progress: &Progress, cli: &Cli) {
        if self.unreadable > 0 {
            progress.info(format!(
                "unreadable: {} file(s) could not be parsed and were skipped",
                self.unreadable
            ));
        }
        if cli.lyrics_enabled() {
            self.print_lyrics(progress, cli.dry_run);
        }
        if cli.cover_enabled() {
            self.print_cover(progress, cli.dry_run);
            if !cli.skip_cover_videos {
                self.print_cover_video(progress, cli.dry_run);
            }
        }
        if cli.artist_images_enabled() {
            self.print_artist(progress, cli.dry_run);
        }
        if let Some(nfo) = &self.nfo {
            progress.info("nfo:");
            let summary = nfo.artists.summary(nfo::ARTIST_FILE, cli.dry_run);
            progress.info(format!("  {summary}"));
            let summary = nfo.albums.summary(nfo::ALBUM_FILE, cli.dry_run);
            progress.info(format!("  {summary}"));
        }
        if let Some(tally) = &self.jellyfin {
            progress.info("jellyfin:");
            progress.info(format!("  {}", tally.summary(cli.dry_run)));
        }
    }

    fn print_artist(&self, progress: &Progress, d: bool) {
        progress.info("artist images:");
        progress.info(format!(
            "  {} images for {} artist(s), {} {}",
            act(d, "wrote", "write"),
            self.artist_wrote,
            act(d, "replaced", "replace"),
            self.artist_replaced
        ));
        progress.info(format!(
            "  unchanged {}, skipped {}, kept {}, fresh {}, no folder {}, joint credit skipped {}, no apple music link {}, no links {}, no image {}, errors {}",
            self.artist_unchanged,
            self.artist_skipped,
            self.artist_kept,
            self.artist_fresh,
            self.artist_no_folder,
            self.artist_joint,
            self.artist_spotify_only,
            self.artist_no_links,
            self.artist_no_image,
            self.artist_errors
        ));
    }

    fn print_lyrics(&self, progress: &Progress, d: bool) {
        progress.info("lyrics:");
        progress.info(format!(
            "  {} {} tag(s), {} {}",
            act(d, "wrote", "write"),
            self.wrote_tag,
            act(d, "replaced", "replace"),
            self.replaced_tag
        ));
        progress.info(format!(
            "  {} {} .lrc file(s), {} {} unsynced",
            act(d, "created", "create"),
            self.wrote_lrc,
            act(d, "replaced", "replace"),
            self.replaced_lrc
        ));
        progress.info(format!(
            "  skipped {}, not found {}, none {}, errors {}",
            self.lyrics_skipped, self.lyrics_not_found, self.no_lyrics, self.lyrics_errors
        ));
    }

    fn print_cover_video(&self, progress: &Progress, d: bool) {
        progress.info("animated covers:");
        progress.info(format!(
            "  {} {} {}, {} {}",
            act(d, "wrote", "write"),
            self.wrote_cover_video,
            writer::COVER_VIDEO,
            act(d, "replaced", "replace"),
            self.replaced_cover_video
        ));
        progress.info(format!(
            "  skipped {}, kept {}, rejected {}, none {}, errors {}",
            self.cover_video_skipped,
            self.cover_video_kept,
            self.cover_video_rejected,
            self.cover_video_not_found,
            self.cover_video_errors
        ));
    }

    fn print_cover(&self, progress: &Progress, d: bool) {
        progress.info("cover art:");
        progress.info(format!(
            "  {} {} cover(s), {} {}, {} {}",
            act(d, "embedded", "embed"),
            self.embedded_cover,
            act(d, "replaced", "replace"),
            self.replaced_cover,
            act(d, "upgraded", "upgrade"),
            self.upgraded_cover
        ));
        progress.info(format!(
            "  {} {} cover.jpg sidecar(s), {} {}, {} {}",
            act(d, "wrote", "write"),
            self.wrote_cover_sidecar,
            act(d, "replaced", "replace"),
            self.replaced_cover_sidecar,
            act(d, "upgraded", "upgrade"),
            self.upgraded_cover_sidecar
        ));
        progress.info(format!(
            "  skipped {}, kept {}, not larger {}, rejected {}, not found {}, errors {}",
            self.cover_skipped,
            self.cover_kept,
            self.cover_not_larger,
            self.cover_rejected,
            self.cover_not_found,
            self.cover_errors
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn need(target_px: u32) -> CoverNeed {
        CoverNeed {
            target_px,
            kept: false,
            replace: false,
            has_folder: true,
            embed_missing: false,
            sidecar_missing: false,
            embedded_px: None,
            sidecar_px: None,
        }
    }

    #[test]
    fn an_upgrade_only_goes_up() {
        let small = CoverNeed {
            embedded_px: Some(600),
            sidecar_px: Some(600),
            ..need(1500)
        };
        assert!(small.any());
        assert!(small.upgrading());
        assert_eq!(small.smallest(), Some(600));
        let writes = small.writes(Some(1500));
        assert!(writes.any());
        assert_eq!((writes.embed, writes.sidecar), (Some(true), Some(true)));
        assert!(writes.upgrade);

        // Art no larger than what's there, or of unknown size, changes nothing.
        for art_px in [Some(600), Some(500), None] {
            let writes = small.writes(art_px);
            assert_eq!((writes.embed, writes.sidecar), (None, None), "{art_px:?}");
            assert!(!writes.upgrade);
        }

        // A cover already at (or over) the size asked for isn't looked at,
        // however small the art available is.
        for px in [1500, 2500] {
            let big = CoverNeed {
                embedded_px: Some(px),
                sidecar_px: Some(px),
                ..need(1500)
            };
            assert!(!big.any(), "{px}");
            assert!(!big.upgrading());
            assert_eq!(big.smallest(), None);
            assert!(!big.held_back(false));
            let writes = big.writes(Some(1500));
            assert_eq!((writes.embed, writes.sidecar), (None, None));
        }

        // Each cover is judged on its own size.
        let mixed = CoverNeed {
            embedded_px: Some(600),
            sidecar_px: Some(1500),
            ..need(1500)
        };
        let writes = mixed.writes(Some(1200));
        assert_eq!((writes.embed, writes.sidecar), (Some(true), None));
        assert!(writes.upgrade);
    }

    #[test]
    fn kept_and_missing_covers_under_an_upgrade() {
        let kept = CoverNeed {
            kept: true,
            embedded_px: Some(600),
            sidecar_px: Some(600),
            ..need(1500)
        };
        assert!(!kept.any());
        assert!(!kept.upgrading(), "kept covers aren't up for anything");
        assert!(kept.held_back(false), "the marker held the upgrade back");
        assert!(!need(1500).held_back(false), "nothing to hold back");
        assert!(
            CoverNeed {
                kept: true,
                ..need(1500)
            }
            .held_back(true),
            "--replace-cover held back"
        );

        // A kept album still gets a missing cover, as on any run.
        let missing = CoverNeed {
            kept: true,
            embed_missing: true,
            sidecar_px: Some(600),
            ..need(1500)
        };
        assert!(missing.any());
        let writes = missing.writes(Some(600));
        assert_eq!((writes.embed, writes.sidecar), (Some(false), None));
        assert!(!writes.upgrade);

        // --replace-cover rewrites regardless of size; it's not an upgrade.
        let replace = CoverNeed {
            replace: true,
            ..need(1500)
        };
        assert!(replace.any());
        let writes = replace.writes(Some(1500));
        assert_eq!((writes.embed, writes.sidecar), (Some(true), Some(true)));
        assert!(!writes.upgrade);
    }

    #[test]
    fn a_cached_answer_without_synced_lyrics_is_asked_again() {
        let record = |json: &str| serde_json::from_str::<LyricsRecord>(json).unwrap();
        let plain = record(r#"{"plainLyrics": "words"}"#);
        let synced = record(r#"{"plainLyrics": "words", "syncedLyrics": "[00:01.00]words"}"#);
        let instrumental = record(r#"{"instrumental": true}"#);
        assert!(ask_again_for_synced(true, Some(&plain)));
        assert!(
            !ask_again_for_synced(false, Some(&plain)),
            "the .lrc is synced already"
        );
        assert!(!ask_again_for_synced(true, Some(&synced)));
        assert!(!ask_again_for_synced(true, Some(&instrumental)));
        assert!(
            !ask_again_for_synced(true, None),
            "nothing cached: looked up anyway"
        );
    }
    use std::fs;

    fn art(data: &[u8]) -> state::CachedArt {
        state::CachedArt::new("jpg", data)
    }

    fn job(dir: &Path) -> ArtistJob {
        ArtistJob {
            mbid: "mbid".to_string(),
            name: "Artist".to_string(),
            folders: BTreeSet::from([dir.to_path_buf()]),
            sample_dir: dir.to_path_buf(),
        }
    }

    /// A library with Yellowcard's own album and the Yellowcard + Hammock split
    /// both under `Yellowcard/`, and the split again under its own
    /// `Yellowcard + Hammock/` folder. The split's tracks come first, so the
    /// joint credit is the first name seen for Yellowcard's id.
    fn joint_library(name: &str) -> (PathBuf, Vec<(Track, TrackMetadata)>) {
        use nfo::tests::{YELLOWCARD, joint_track};
        let root = std::env::temp_dir().join(format!("gatefold-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mut own = joint_track();
        own.album_artist_name = Some("Yellowcard".into());
        own.release.album_artist_values = vec!["Yellowcard".into()];
        own.release.album_artists = vec!["Yellowcard".into()];
        own.release.album_artist_ids = vec![YELLOWCARD.into()];
        let tracks = [
            ("Yellowcard/A Hopeful Sign (2024)", joint_track()),
            ("Yellowcard + Hammock/A Hopeful Sign (2024)", joint_track()),
            ("Yellowcard/Ocean Avenue (2003)", own),
        ];
        let tracks = tracks
            .into_iter()
            .map(|(album, meta)| {
                let dir = root.join(album);
                fs::create_dir_all(&dir).unwrap();
                let path = dir.join("01.flac");
                fs::write(&path, b"").unwrap();
                (
                    Track {
                        path,
                        has_lrc: false,
                    },
                    meta,
                )
            })
            .collect();
        (root, tracks)
    }

    #[test]
    fn a_joint_credit_never_names_or_takes_one_artist_folder() {
        use nfo::tests::YELLOWCARD;
        let (root, tracks) = joint_library("joint");
        let mut jobs = ArtistJobs::default();
        for (track, meta) in &tracks {
            collect_artist(&root, track, meta, &mut jobs);
        }
        let jobs = jobs.finish();

        let ids: Vec<&String> = jobs.by_id.keys().collect();
        assert_eq!(ids, [YELLOWCARD], "Hammock has no folder of its own");
        let yellowcard = &jobs.by_id[YELLOWCARD];
        assert_eq!(yellowcard.name, "Yellowcard");
        assert_eq!(
            yellowcard.folders,
            BTreeSet::from([root.join("Yellowcard")]),
            "never the joint folder, so it gets no Yellowcard images"
        );
        let joint = root.join("Yellowcard + Hammock");
        assert_eq!(
            jobs.joint,
            BTreeMap::from([(joint.clone(), "Yellowcard + Hammock".to_string())])
        );
        assert_eq!(
            joint_line(&joint, &jobs.joint[&joint], "no artist.nfo"),
            "· Yellowcard + Hammock: no artist.nfo, joint credit \"Yellowcard + Hammock\" (several artists), skipped"
        );

        // Yellowcard's artist.nfo stays Yellowcard's.
        let folder = root.join("Yellowcard");
        let name = nfo::artist_title("Yellowcard", None, &yellowcard.name, 1).unwrap();
        nfo::write_artist(&folder, name, &yellowcard.mbid, false).unwrap();
        let xml = fs::read_to_string(folder.join(nfo::ARTIST_FILE)).unwrap();
        assert!(xml.contains("<title>Yellowcard</title>"), "{xml}");
        assert!(xml.contains(&format!("<musicbrainzartistid>{YELLOWCARD}<")));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_joint_folder_stays_joint_when_one_track_has_just_the_first_id() {
        use nfo::tests::YELLOWCARD;
        let (root, mut tracks) = joint_library("joint-degraded");
        // Another copy of the split, tagged with the credit and only
        // Yellowcard's id: on its own, it looks like Yellowcard's album.
        let mut meta = nfo::tests::joint_track();
        meta.release.album_artists.clear();
        meta.release.album_artist_ids = vec![YELLOWCARD.into()];
        let path = tracks[1].0.path.with_file_name("02.flac");
        tracks.push((
            Track {
                path,
                has_lrc: false,
            },
            meta,
        ));
        let mut jobs = ArtistJobs::default();
        for (track, meta) in &tracks {
            collect_artist(&root, track, meta, &mut jobs);
        }
        let jobs = jobs.finish();
        assert_eq!(
            jobs.by_id[YELLOWCARD].folders,
            BTreeSet::from([root.join("Yellowcard")])
        );
        assert!(jobs.joint.contains_key(&root.join("Yellowcard + Hammock")));
        fs::remove_dir_all(&root).unwrap();
    }

    fn avatar_only(data: &[u8]) -> ArtistImages {
        ArtistImages {
            avatar: art(data),
            backdrop: None,
            logo: None,
        }
    }

    fn archived(dir: &Path) -> Vec<Vec<u8>> {
        let archive = ArtistImage::Avatar.archive_dir(dir);
        let Ok(entries) = fs::read_dir(&archive) else {
            return Vec::new();
        };
        let mut files: Vec<_> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "jpg"))
            .map(|p| fs::read(p).unwrap())
            .collect();
        files.sort();
        files
    }

    #[test]
    fn archives_images_that_markers_turn_away() {
        let root = std::env::temp_dir().join(format!("gatefold-alt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let revisions = Revisions::new();

        // Kept folder.jpg: a replace run leaves it and archives Apple's image.
        let kept = root.join("Kept");
        fs::create_dir_all(&kept).unwrap();
        fs::write(kept.join("folder.jpg"), b"mine").unwrap();
        crate::store::touch(&crate::keep::marker_path(&kept, keep::ALL));
        let written = write_artist_images(
            &job(&kept),
            &avatar_only(b"apple"),
            None,
            (false, true),
            &revisions,
            false,
        )
        .unwrap();
        assert_eq!(fs::read(kept.join("folder.jpg")).unwrap(), b"mine");
        assert_eq!(archived(&kept), vec![b"apple".to_vec()]);
        assert_eq!(written.alternatives.len(), 1);
        assert!(!written.wrote());
        // Again: already archived, nothing new.
        let again = write_artist_images(
            &job(&kept),
            &avatar_only(b"apple"),
            None,
            (false, true),
            &revisions,
            false,
        )
        .unwrap();
        assert_eq!(again.alternatives, Vec::<String>::new());
        // Apple's image being the kept one is no alternative.
        let same = write_artist_images(
            &job(&kept),
            &avatar_only(b"mine"),
            None,
            (false, true),
            &revisions,
            false,
        )
        .unwrap();
        assert_eq!(same.alternatives, Vec::<String>::new());

        // Not a replace run: a kept folder isn't touched at all.
        let plain = root.join("Plain");
        fs::create_dir_all(&plain).unwrap();
        fs::write(plain.join("folder.jpg"), b"mine").unwrap();
        crate::store::touch(&crate::keep::marker_path(&plain, keep::ALL));
        let written = write_artist_images(
            &job(&plain),
            &avatar_only(b"apple"),
            None,
            (false, false),
            &revisions,
            false,
        )
        .unwrap();
        assert_eq!(written.alternatives, Vec::<String>::new());
        assert_eq!(archived(&plain), Vec::<Vec<u8>>::new());

        // A skipped image is never written, but archived, whatever the run.
        let skipped = root.join("Skipped");
        fs::create_dir_all(&skipped).unwrap();
        let marker = skip::marker_name(&state::digest_bytes(b"rejected"));
        crate::store::touch(&crate::store::files_of(&skipped).join(marker));
        let written = write_artist_images(
            &job(&skipped),
            &avatar_only(b"rejected"),
            None,
            (false, false),
            &revisions,
            false,
        )
        .unwrap();
        assert!(!skipped.join("folder.jpg").exists());
        assert_eq!(archived(&skipped), vec![b"rejected".to_vec()]);
        assert_eq!(written.alternatives.len(), 1);

        fs::remove_dir_all(&root).unwrap();
    }
}
