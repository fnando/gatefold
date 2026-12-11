# gatefold

A command-line tool that scans a folder of music files and backfills missing
metadata — **lyrics**, **cover art**, and **artist images** — without overwriting anything
you already have.

- **Lyrics** come from [lrclib.net](https://lrclib.net): the plain lyrics are embedded in
  the file's lyrics tag, and synced lyrics are written to a `<track>.lrc` sidecar when the
  track doesn't already have one (or has one with plain, untimed lyrics).
- **Cover art** comes from [Apple Music](https://music.apple.com) when the album can be
  found there (via its public lookup and search APIs, matched by barcode, `MusicBrainz` link
  or album title and artist; requested at 1500px), falling back to the
  [Cover Art Archive](https://coverartarchive.org) using the `MusicBrainz` ids in the tags.
  The front cover is embedded in the file and written once per album as `cover.jpg`.
- **Artist images** come from the artist's public [Apple Music](https://music.apple.com)
  page (square avatar + wide backdrop, plus the artist's motion backdrop as
  `backdrops/backdrop.mp4` when they have one and `ffmpeg` is installed, and their
  transparent logo as `logo.png` when they have one), falling back to
  [Spotify](https://open.spotify.com) (avatar only). The page URLs are looked up on
  `MusicBrainz` from the album-artist id in the tags (with [Wikidata](https://www.wikidata.org)
  as a fallback when `MusicBrainz` has no Apple Music link), and the images are written to
  the artist folder as `folder.jpg`, `backdrop.jpg` and `logo.png` — the names Jellyfin reads.

## Features

- Recursively scans common audio formats (`mp3`, `flac`, `ogg`, `opus`, `m4a`, `mp4`,
  `wav`, `aac`, `wma`) via [`lofty`](https://crates.io/crates/lofty).
- Embeds plain lyrics into the unsynced-lyrics tag (ID3v2 `USLT`, Vorbis
  `UNSYNCEDLYRICS`, MP4 `©lyr`) and creates a synced `.lrc` sidecar when one is missing or
  has no timestamps.
- Embeds the front cover and writes a per-folder `cover.jpg`. Apple Music's artwork is
  requested at up to 1500px (its originals are often 3000–4000px, several megabytes in every
  track for nothing visible; smaller ones come as they are); the Cover Art Archive fallback
  uses its ~1200px variant,
  resolved from the track's `MusicBrainz` release id (then its release group, where art
  often lives). Cover art is fetched once per release and shared across the album's tracks.
- Saves the album's **animated cover**, when Apple Music has one, as `cover.mp4` in the album
  folder (square, 1080×1080 H.264; needs `ffmpeg`). See [Animated covers](#animated-covers).
- Writes artist images once per album artist, into the folder named after the artist that
  sits above the album folders (`Artist/Album/track`). Apple's image host renders the
  renditions server-side from its originals, so the avatar comes at up to 1500×1500 and the
  backdrop at 1920×1080 (matching the motion backdrops) — nothing is resized locally. AFI's photo, for one, is 3648×3648 at 4.0 MB on Apple; at 1500×1500 it's 683 KB.
- **Optimizes every image losslessly** before writing it: JPEGs are repacked (progressive,
  optimized Huffman tables) and PNGs recompressed, typically 10–35% smaller with exactly the
  same pixels. `gatefold optimize --dir <folder>` does the same for the images already in a
  library. See [Optimizing images](#optimizing-images).
- **Never overwrites** by default. With `--replace-lyrics` / `--replace-cover`, the
  corresponding embedded tag is overwritten: the previous cover is archived, dated, in the
  album folder's [archive](#where-gatefold-keeps-its-files) (`covers/`; the web UI restores from there), the
  previous lyrics under the state dir's `backup/`. Sidecars (`.lrc`, `cover.jpg`) are
  create-only without a replace flag, except a
  `.lrc` with no timestamps, which is moved into the album folder's
  archive (`lyrics/`), dated, when lrclib has synced lyrics for the track.
  Artist images are create-only too unless `--replace-artist-images` is set, which keeps the
  previous files, dated, in the artist folder's [archive](#where-gatefold-keeps-its-files) before writing the
  new ones.
- **Keep your own images** with empty marker files: `.gatefold-keep` for an artist or album
  folder means its existing images are never replaced, even when replacing (missing ones are
  still written), and granular markers keep one kind each; `gatefold keep --file <image>` / `--dir <folder>`
  writes them for you. See [Keeping your own images](#keeping-your-own-images).
- **Skip an image you don't want** with `gatefold skip --file <image>` (or `--dir <folder>` for all of them). A different one replaces it
  as soon as one is available, and those exact contents are never written again. See
  [Skipping an image](#skipping-an-image).
- Optional `--verify`: each tag write is applied to a temp copy, validated with `ffprobe`,
  and only then atomically swapped over the original — a failed check never leaves a
  corrupted file.
- On-disk cache of API responses, downloaded art, and extracted tags, so re-runs avoid the
  network and re-parsing. "Not found" results are also recorded, and `--new-only` uses them to
  skip anything already looked up — so an incremental pass only touches brand-new files.
- **Jellyfin, both ways**: `gatefold jellyfin push` makes Jellyfin show the artist folders'
  images (with `backdrop.jpg` first), and `gatefold jellyfin pull` brings the images only
  Jellyfin has into the folders. See [Jellyfin](#jellyfin).
- **`artist.nfo` and `album.nfo`** with `--write-nfo`: the artist's name and `MusicBrainz` id,
  and everything the tags say about each album and its tracks. See [nfo files](#nfo-files).
- `--dry-run` to see what a run would change without changing anything; what it looks up
  and downloads is cached, so the real run after it is quick.
- Respects service rate limits: sequential requests with a configurable delay, and
  automatic `Retry-After` back-off (with jitter) on `429`/`503`, shown with a live
  countdown spinner.
- Sectioned, live logging with a progress bar and a continuously-refined ETA.

## Installation

```sh
cargo build --release
# binary at ./target/release/gatefold
```

## Usage

```sh
gatefold [--dir <DIR>] [OPTIONS]
```

| Option | Description |
| --- | --- |
| `--config <FILE>` | Config file (default `$XDG_CONFIG_HOME/gatefold/config.toml`); see [Config file](#config-file). (env: `GATEFOLD_CONFIG`) |
| `--dir <DIR>` | Folder to scan recursively (default: the config's `library` folders, else the current directory). |
| `--api-key <KEY>` | Secret `Lrclib-Api-Key` header (server-side model). Pair with `--app-id`. Prefer `--env-file` on shared hosts — a flag value shows up in `ps`. (env: `GATEFOLD_LRCLIB_API_KEY`) |
| `--app-id <ID>` | `Lrclib-App-Id` header. Required alongside `--api-key` to unlock the higher rate-limit tier. (env: `GATEFOLD_LRCLIB_APP_ID`) |
| `--env-file <FILE>` | Load `GATEFOLD_LRCLIB_API_KEY` / `GATEFOLD_LRCLIB_APP_ID` / `GATEFOLD_USER_AGENT` / `GATEFOLD_MUSICBRAINZ_URL` / `GATEFOLD_JELLYFIN_URL` / `GATEFOLD_JELLYFIN_API_KEY` from a `KEY=VALUE` env file instead of passing them as flags. Flags and real environment variables override the file; a read failure exits with an error. |
| `--user-agent <UA>` | Override the `User-Agent` sent to lrclib.net, the Cover Art Archive, `MusicBrainz`, and Wikidata. (env: `GATEFOLD_USER_AGENT`) |
| `--musicbrainz-url <URL>` | Base URL of the `MusicBrainz` web service (default `https://musicbrainz.org`). Point it at a local mirror to skip the public server's 1 request/second floor, which gatefold applies only to `musicbrainz.org`. (env: `GATEFOLD_MUSICBRAINZ_URL`) |
| `--delay-ms <MS>` | Delay between API requests in milliseconds (default `300`; docs recommend 200–500). |
| `--dry-run` | Do everything a run would, but change no music file, folder or Jellyfin; report what would change ("would embed cover", "would replace folder.jpg"). Lookups and downloads are still cached. |
| `--replace-lyrics` | Overwrite an existing embedded lyrics tag (backing up the previous value). |
| `--replace-cover` | Overwrite an existing embedded cover and `cover.jpg` sidecar, e.g. to upgrade to Apple Music's larger artwork. The previous cover is archived, dated, in the album's archive (`covers/`), where the web UI restores it from. |
| `--cover-art-size <PX>` | Side of the cover art to fetch, in pixels (default `1500`): Apple Music's `<PX>x<PX>` rendition, capped at the original's size, and the Cover Art Archive thumbnail that fits it (250, 500 or 1200px; larger sizes get the 1200px one). Part of the cover cache key, so changing it fetches again. |
| `--upgrade-cover` | Replace an embedded cover or `cover.jpg` smaller than `--cover-art-size` with a larger one, when one is available. Only ever goes up: a cover is never swapped for smaller or same-sized art (a 2500px cover stays at 2500), kept covers stay, and the previous cover is archived as with `--replace-cover`. |
| `--replace-artist-images` | Overwrite an artist folder's `folder.jpg` / `backdrop.jpg` / motion backdrop / `logo.png` when the artist's image has changed; the previous files are kept, dated, in the archive (`primary/`, `backdrops/` and `logos/`). |
| `--artist-refresh-after <DURATION>` | With `--replace-artist-images`, don't re-check an artist's page if it was last checked within this long ago (`30d`, `12h`, `90m`, `45s`, `2w`). Missing images are still written. |
| `--apple-url <URL>` | Use this Apple Music artist page (e.g. `https://music.apple.com/ca/artist/dead-fish/95758598`) for the one album artist under `--dir`, when `MusicBrainz` and Wikidata have no Apple Music link (or the wrong one). It's remembered in the state directory, so later runs keep using it, and this run replaces the artist's images as `--replace-artist-images` would. |
| `--verify` | Validate each tag write with `ffprobe` on a temp copy before atomically swapping it in. |
| `--new-only` | Only look up items with no result on record yet — fast incremental re-runs. |
| `--miss-only` | Only re-check items previously recorded as "not found" (conflicts with `--new-only`). |
| `--retry-missed-after <DURATION>` | Don't retry an item recorded as "not found" within this long ago (`7d`, `12h`, …). Applies to normal runs, `--miss-only`, and artist replace runs. |
| `--lyrics-only` | Process lyrics only; skip cover art (conflicts with `--cover-only`). |
| `--cover-only` | Process cover art only; skip lyrics (conflicts with `--lyrics-only`). |
| `--artist-images-only` | Process artist images only; skip lyrics and cover art. Only needs each album folder's album artist, so it reads the tags of up to 3 tracks per folder (first, middle, last) and goes with the `MusicBrainz` album artist most of them carry. |
| `--skip-artist-images` | Skip the artist-images pass. `--lyrics-only` / `--cover-only` imply it. |
| `--skip-artist-videos` | Don't download motion backdrops (`backdrops/backdrop.mp4`); still images only. |
| `--skip-cover-videos` | Don't download animated album covers (`cover.mp4`); see [Animated covers](#animated-covers). |
| `--write-nfo` | Write an `artist.nfo` in each artist folder and an `album.nfo` in each album folder; see [nfo files](#nfo-files). |
| `--jellyfin-url <URL>` | Jellyfin server to keep in line with the artist folders after the artist pass (see [Jellyfin](#jellyfin)). (env: `GATEFOLD_JELLYFIN_URL`) |
| `--jellyfin-api-key <KEY>` | Jellyfin API key (Dashboard → API Keys). Prefer `--env-file`. (env: `GATEFOLD_JELLYFIN_API_KEY`) |
| `--skip-jellyfin` | Don't talk to Jellyfin after the artist pass, even with the server set. |

Besides a run, gatefold has these commands:

| Command | What it does |
| --- | --- |
| `gatefold run` | Run on a schedule and serve the web UI; see [The web UI](#the-web-ui-gatefold-run). |
| `gatefold changes` | List what gatefold changed; see [What changed](#what-changed). |
| `gatefold config [path\|init]` | Show the config in use (secrets masked), its path, or write an example. |
| `gatefold keep` / `skip` / `archive` / `restore` | Mark or move images; see below. `keep --undo` and `skip --undo` take a marker back. |
| `gatefold fix-case --dir <DIR>` | Fix sidecars named in another case; see [File names in the wrong case](#file-names-in-the-wrong-case). |
| `gatefold optimize`, `jellyfin`, `tracklist` | See their sections below. |

### Config file

Everything a run needs can live in `~/.config/gatefold/config.toml` (or
`$XDG_CONFIG_HOME/gatefold/config.toml`, `--config`, `GATEFOLD_CONFIG`), so nothing has to be
passed as a flag. Where gatefold keeps its own data is set only here, never by a flag, so every
command agrees on it: `state_dir` (caches, backups and `gatefold.db`; default
`$XDG_DATA_HOME/gatefold`, or `~/.local/share/gatefold`), and `store_dir` / `path_map` (see
[Where gatefold keeps its files](#where-gatefold-keeps-its-files)). `gatefold config init`
writes [the example](examples/config.toml):

```toml
version = 1

[general]
library = ["~/Music"]               # music folders; each gets its own run
write_nfo = true
verify = true                       # --verify
replace = ["covers", "artist_images"] # or true for lyrics too (--replace-lyrics, -cover, -artist-images)
retry_missed_after = "7d"

[jobs.new-tracks]                   # jobs run in parallel, each on its own interval
interval = "5m"
new_only = true
write_nfo = true

[jobs.artist-images]
only = "artist_images"
replace = ["artist_images"]
artist_refresh_after = "1d"

[jobs.missed]
miss_only = true
retry_missed_after = "1d"
artist_images = false

[server]
listen = "127.0.0.1:8788"
token = "$GATEFOLD_SERVER_TOKEN"    # required for a non-loopback address

[lrclib]
api_key = "$GATEFOLD_LRCLIB_API_KEY"

[jellyfin]
url = "$GATEFOLD_JELLYFIN_URL"
api_key = "$GATEFOLD_JELLYFIN_API_KEY"
```

Flags and environment variables (including `--env-file`) win over the config; the config wins
over the defaults. Secrets and the Jellyfin URL can name an environment variable (`"$NAME"` or
`"${NAME}"`) instead of holding the value, and that's their default: left out, `api_key`
reads `$GATEFOLD_LRCLIB_API_KEY`, `token` `$GATEFOLD_SERVER_TOKEN`, and so on. Settings
without a value (`state_dir`, `user_agent`, a job's `interval`, …) are left out rather than
set to `""`. `gatefold config` prints the config in effect, with literal
secrets masked.

### The web UI (`gatefold run`)

`gatefold run` replaces cron: it runs the config's **jobs** over every `library` folder and
serves a web UI at `server.listen` (default <http://127.0.0.1:8788>).

Each `[jobs.<name>]` runs on its own `interval` (none: only when asked), in parallel with the
others, and never overlaps itself: a job whose run takes longer
than its interval starts again when that run ends. A job's options override `[general]`:
`new_only`, `miss_only`, `only` (`"lyrics"`, `"covers"` or `"artist_images"`), `replace`,
`write_nfo`, `verify`, `artist_images`, `artist_videos`, `cover_videos`, `upgrade_cover`,
`retry_missed_after` and `artist_refresh_after`. Without any jobs, nothing runs on its own: everything runs when you
ask, from the web UI.

Parallel jobs don't get in each other's way: requests to each service (lrclib, `MusicBrainz`,
Apple Music, …) are paced across all of them, so running three jobs never asks a service more
often than one would, and a folder is worked on by one job at a time.

The web UI:

- **Dashboard**: the runs going on now, one per job (section, progress, ETA, the track or
  artist at hand, rate-limit waits, its latest log lines), live; each job with its schedule,
  next and last run, **Run now** and **Stop**; **Run everything now** (or a dry run,
  lyrics/covers/artist images only, or a replace run), **Stop all**, and pausing the schedule;
  the latest changes, grouped by artist; recent runs.
- **Changes**: every file gatefold wrote, replaced or marked, filtered by kind or artist,
  each linked to its artist.
- **Runs**: each run's counts, changes and full log.
- **Library**: every artist, filtered down to those with **no photo**, **no backdrop** or **no
  logo** (a skipped image counts as missing); each artist's photo, backdrop, motion backdrop
  and logo, and each album's cover, animated cover and tracks (with their lyrics state).
  **Keep**, **Skip** and **Archive** an image (or take a keep or skip back), **Restore** an
  archived one, **Run on this artist** or album, and **upload** your own: artist images, covers
  (written as `cover.*` and embedded in every track), animated covers and lyrics (synced ones
  become the `.lrc`). An upload can be kept (replace runs leave it alone), skip the file it
  replaces (never written again), or just replace it; the replaced file is archived either way.
- **Config**: the config file, checked before it's saved (with the settings it changes), and
  every saved version. Changes take effect when `gatefold run` restarts.

With `server.token` set, the UI asks for it (or takes `Authorization: Bearer <token>`); it's
required when `listen` isn't a loopback address. Only one `gatefold run` works on a state
dir at a time. The first Ctrl-C (or SIGTERM) stops every run after its current track or
artist; a second one exits right away.

The API: `GET /api/v1/status`, `GET /api/v1/events` (server-sent events, each tagged with its
job's `lane`) and `POST /api/v1/run` (JSON: `job` to run one now, or `dir`, `dry_run`,
`replace_cover`, …, `only` for a one-off run).

### What changed

Every run that isn't a dry run (from the command line too) records what it wrote in
`gatefold.db`, in the state dir: lyrics embedded, plain lyrics replaced with synced ones,
covers and animated covers, artist photos, backdrops and logos, nfo files, and the images
you kept, skipped, archived or restored. `gatefold changes` lists them, newest first:

```
$ gatefold changes --artist interrupters
2026-11-23
  10:32  The Interrupters · Added animated cover: 2027 - Battle Scars/cover.mp4 (apple music)
  10:32  The Interrupters · Added cover: 2027 - Battle Scars/cover.jpg (apple music)
```

`--dir <artist or album folder>` and `--kind lyrics|covers|artist|nfo|files` narrow it down.

### File names in the wrong case

A library edited on macOS, which ignores case in file names, and processed on Linux, which
doesn't, gets sidecars named in another case than their track: `01. song.lrc` next to
`01. Song.flac`, or `Cover.JPG`. gatefold reads those as the track's (or folder's) sidecar,
so it never writes a second one, but Jellyfin on Linux doesn't. `gatefold fix-case --dir
~/Music` renames them to what's expected; where two spellings sit side by side, it keeps the
best (synced lyrics over plain) and moves the other into the archive. `--dry-run`
lists them. `gatefold run` finds them after every run, and the dashboard can fix them.

### Examples

See what a run would change, without changing anything (lookups and downloads are cached):

```sh
gatefold --dir ~/Music --replace-artist-images --write-nfo --dry-run
```

Then apply, reusing what the dry run cached:

```sh
gatefold --dir ~/Music
```

With a registered server-side application for the higher rate-limit tier:

```sh
gatefold --app-id my-app-id --api-key my-secret-key --dir ~/Music
```

On a server, keep the secret out of `ps` by putting the credentials in an env file
and loading it with `--env-file`:

```sh
mkdir -p ~/.local/config/gatefold
cat > ~/.local/config/gatefold/env <<'EOF'
GATEFOLD_LRCLIB_APP_ID=my-app-id
GATEFOLD_LRCLIB_API_KEY=my-secret-key
EOF
chmod 600 ~/.local/config/gatefold/env

gatefold --env-file ~/.local/config/gatefold/env --dir ~/Music
```

## How it works

For each discovered track:

1. **Metadata** is read from the file (artist, title, album, duration, `MusicBrainz`
   release / release-group ids, and whether lyrics or cover art are already present) and
   cached at `<state_dir>/metadata/<sha256(path)>.json` along with the file's mtime and size.
   Cached metadata is reused on later runs while the mtime and size still match; a file that
   was re-tagged or re-uploaded since is re-read, so changes it needs (e.g. a cover that is no
   longer embedded) are picked up. The snapshot is refreshed after gatefold's own writes.
2. **Lyrics**: unless the track already has both a lyrics tag and an adjacent synced `.lrc`
   (one with at least one `[mm:ss]` timestamp), the
   lyrics record is loaded from `<state_dir>/lrc/<sha256(path)>.json` if present, otherwise
   fetched from `GET /api/get`. Only successful (`200`) responses are cached; `404` is not.
   When applying (not `--dry-run`), the plain lyrics are written to the lyrics tag (if the
   track has none) and the synced lyrics to `<track>.lrc` (if no sidecar exists, or it has
   no timestamps: the old one is moved to the archive's `lyrics/<track>-<YYYY-MM-DD>.lrc`
   first).
3. **Cover art**: when the file has a `MusicBrainz` release id, the album is first looked
   for on Apple Music through the public iTunes Lookup API (`itunes.apple.com/lookup`, no
   key): by the `BARCODE` tag if present, else by the barcode or Apple Music link on the
   `MusicBrainz` release, else by an Apple Music link on any other release in the same
   release group (one browse request), else by name: a Search API query
   (`itunes.apple.com/search`) for the tagged album artist and title, in the tagged
   release country's storefront (else Apple's default, the US one), then in the album
   artist's country's storefront (from their `MusicBrainz` record, cached at
   `<state_dir>/artist/<id>.mb.json` for the artist-images pass too) when the first has
   nothing from the tagged year — a worldwide digital release by a Japanese band is sold
   in Japan, not the US — accepting an album with the same title and artist
   (ignoring case, accents and punctuation, and Apple's `- EP` / `- Single` suffix) and
   the same track count for single-disc releases, preferring the edition from the tagged
   original year (`ORIGINALDATE`, else `DATE`). Where a lookup answers with several
   editions (Apple's barcode lookup often lists an anniversary deluxe or a cast recording
   first; a release group lists every reissue), the one with the tagged title wins, then
   the tagged track count, then the original year, so a reissue's or anniversary
   edition's new artwork (and its missing animated cover) isn't picked for the original.
   A sibling or search result that isn't the tagged title from the original year is only
   taken when neither lookup finds one that is. A match yields the artwork at `…/1500x1500bb.jpg`
   (capped at Apple's source size), which is the current digital edition's art. Otherwise
   the front cover comes from `coverartarchive.org/release/{id}/front`, falling back to
   `release-group/{id}/front`. The image is cached at `<state_dir>/art/<sha256(release)>.*`
   — keyed by release, so it's downloaded **once per album** and reused for every track on
   it (a release with no art is remembered for the run and not re-requested); the Apple
   match is cached at `<state_dir>/release/<id>.json`. When applying, the front cover is
   embedded (if the file has none) and written once per folder as `cover.jpg`. The album's
   [animated cover](#animated-covers), when it has one, is saved alongside as `cover.mp4`.

Then, once per distinct **album artist** seen during the scan (the `MusicBrainz` album-artist
id in the tags; "Various Artists" is skipped):

4. **Artist images**: the artist's URL relations are fetched from `MusicBrainz`
   (`/ws/2/artist/{id}?inc=url-rels`, cached at `<state_dir>/artist/<id>.mb.json`) to find
   its Apple Music and Spotify pages. When `MusicBrainz` has no Apple Music link, the
   artist's Wikidata item is asked for one (and for a Spotify id, if that's missing too):
   one query to the public SPARQL endpoint, by the Wikidata item `MusicBrainz` links to or
   else by `MusicBrainz` artist id, cached at `<state_dir>/artist/<id>.wikidata.json`
   whether or not it found anything. The Apple Music page is fetched first: it carries the
   artist's photo as a resizable asset, from which a square avatar of up to 1500px
   (`…/1500x1500bb.jpg`) is requested, and a 1920×1080 backdrop from the artwork Apple shows
   as the artist's wide header (often the photo itself), or the photo when there's none. The
   backdrop is cropped around the faces (`…/1920x1080vf.jpg`): a plain centre crop
   (`…sr.jpg`) cuts through them on many band photos. Artists without a photo on Apple Music (the page shows an album cover
   in its place, which is detected and rejected) fall back to Spotify, which only exposes a
   640px avatar. Some artists also have a looping **motion backdrop** on Apple Music; it is
   served as HLS, so when `ffmpeg` is on `PATH` the best SDR H.264 rendition at or under
   1080p is re-encoded with x264 (CRF 23, fitted into 1920x1080, audio dropped — about
   half Apple's size with no visible difference; the stream is copied as-is when ffmpeg
   lacks `libx264` or only an HDR rendition exists) into `backdrops/backdrop.mp4` — Jellyfin's theme-video
   folder, where it plays as the artist's background rather than being imported as a music
   video (`--skip-artist-videos` opts out). Some artists also have a **logo** (their
   wordmark on a transparent background), requested at its native size as a PNG. The
   resolved URLs are cached at `<state_dir>/artist/<id>.json` and the bytes under `art/`,
   keyed by URL. When applying, the files are written as `folder.jpg`, `backdrop.jpg` (and
   `backdrops/backdrop.mp4` and `logo.png`) into the **artist folder**: walking up from the track's folder, the
   nearest ancestor whose name matches the album artist (ignoring case and punctuation, so
   `AC/DC` matches `AC-DC`) and that holds no audio files itself — album folders are never
   used, even for self-titled albums, because `folder.jpg` there would be read as the album
   cover. Tracks with no such folder above them (flat layouts) are reported and skipped.
   An album credited to several artists (several `ALBUMARTISTS` or album artist ids, as
   in "Yellowcard + Hammock") is no one artist's: it counts for each artist only through
   a folder named after that artist (`Yellowcard/`), and a folder named after the credit
   itself (`Yellowcard + Hammock/`) gets no images, reported as "joint credit, skipped",
   rather than its first artist's.

   These pages are not a supported API: they are plain page fetches and may change without
   notice. The official Apple Music API would be the stable route, but it requires a
   paid developer token.

### Replacing tags & backups

By default existing tags are left alone. With `--replace-lyrics` and/or `--replace-cover`,
the corresponding tag is overwritten when the fetched value differs from what's embedded.
Because lofty only rewrites metadata (never the audio), restoring a change needs only the
previous value.

A replaced cover goes where everything else gatefold sets aside goes: the album folder's
archive (`covers/`), dated (`cover-2026-12-07.jpg`; `-2`, `-3`, … for later
replaces the same day). The embedded cover and the `cover.jpg` next to it are usually the
same image, so it's archived once: a file identical to one already archived is never written
again. The web UI's album page lists the archive and restores from it: the file comes back as
`cover.jpg` and is embedded in every track again, and the cover it replaces is archived in
turn and skipped, so runs don't write it back. A replaced `cover.mp4` is archived the same
way. `--upgrade-cover` archives like `--replace-cover` does.

A replaced lyrics tag is snapshotted under the state directory instead:

```
<state_dir>/backup/<sha256(path)>/<unix-seconds>/
    lyrics.txt            # previous unsynced lyrics
    meta.json             # original file path + which files were saved
```

Snapshots are only written when a tag is actually replaced with a *different* value, and
they're versioned by timestamp, so repeated replace runs keep a history. A synced `.lrc`
sidecar and a `folder.jpg` used as album cover are never touched (an unsynced `.lrc` is
archived into the archive (`lyrics/`) and replaced, as above).

`--upgrade-cover` is the gentler version: it replaces only covers smaller than
`--cover-art-size` (1500px by default), and only with larger art. Sizes are read from the
JPEG/PNG headers of the embedded cover and of the folder's `cover.*`, and each is judged on
its own, so a 600px embedded cover is upgraded while the 1500px `cover.jpg` next to it stays.
A cover already at or over the size asked for is left alone whatever the source has, and
one below it stays when the source has nothing larger: the flag never shrinks a 2500px scan
to 1500. Kept covers stay, and the previous cover is archived as with `--replace-cover`.
When the cached art for a release is no larger than the cover in place, the release is looked
up again, once per run, Apple Music first: covers cached before a source was added, or while
Apple Music had no match, get another chance. The first track of the album says what was found.

Artist images are the exception, since artists do refresh their photo to match a new album.
With `--replace-artist-images`, each artist's page is re-resolved and, when the image URL
differs from the one recorded at the last write, the existing files are moved aside before
the new ones are written — into the artist folder's [archive](#where-gatefold-keeps-its-files), dated:

```
<artist folder>/
    folder.jpg                                  # current avatar
    backdrop.jpg                                # current backdrop
    logo.png                                    # current logo (artists that have one)
    backdrops/backdrop.mp4                      # current motion backdrop (Jellyfin theme video)

<artist folder's archive>/
    primary/folder-<YYYY-MM-DD>.jpg             # previous avatar(s)
    backdrops/backdrop-<YYYY-MM-DD>.jpg         # previous backdrop(s)
    backdrops/backdrop-<YYYY-MM-DD>.mp4         # previous motion backdrop(s)
    logos/logo-<YYYY-MM-DD>.png                 # previous logo(s)
```

Archived files are never in the library Jellyfin indexes, so old motion backdrops never play
as theme videos.
Earlier versions archived into `primary/`, `backdrops/` and `logos/` directly in the artist
folder; the artist pass moves those dated files into the archive (leaving the current
`backdrops/backdrop.mp4` and any file of yours alone) and removes the old folders once empty.

Every replace run fetches each artist's page to learn the current image URLs, and that's
usually the whole cost of the run on an up-to-date library. `--artist-refresh-after 30d`
skips the page fetch for artists checked less than 30 days ago (the check time is recorded
whether or not the images changed), so a scheduled replace run only re-checks a slice of the
library each time. Images an artist folder is missing are still written from the cached
resolution, as on any run; the summary counts the skipped artists as `fresh`.

A second replace run on the same day appends `-2`, `-3`, … rather than overwriting. Every
artist file gatefold writes, current or archived, gets a `<file>.sha256` sidecar (in its folder's
[store](#where-gatefold-keeps-its-files)) with its digest, so a replace run compares digests instead of rereading images and videos, and a
replaced file whose contents are already in the archive (an artist switching back to an
earlier photo) is dropped rather than archived twice. Unchanged images are left alone, so a
replace run on an up-to-date library is a no-op apart from the page fetches.

### Animated covers

Some albums have an animated cover on Apple Music, a short looping video of the artwork. Gatefold
saves the square version as `cover.mp4` in the album folder, next to `cover.jpg`:

```
Music/The Interrupters/2027 - Battle Scars/
  01. Title.flac
  cover.jpg
  cover.mp4
```

Jellyfin's music libraries index no video files, so it's never taken for a track (gatefold
skips it by name too). It's found through
the same Apple Music match as the still cover: gatefold reads the album's Apple Music page,
takes the best SDR H.264 rendition at or under 1080×1080 and re-encodes it with x264, like the
[motion backdrops](#how-it-works). This needs `ffmpeg` on `PATH`; without it animated covers are
skipped, with a note. `--skip-cover-videos` turns them off.

It follows the cover's rules. A missing one is written, `--replace-cover` replaces it (the
previous one is archived), a cover keep marker keeps it, and
[`gatefold skip`](#skipping-an-image) works on it too.

Most albums have no animated cover. Each album is looked up once and a miss is recorded, so
later runs don't fetch its page again. `--replace-cover` and `--miss-only` look the misses up
again (`--retry-missed-after` limits how often).

### Keeping your own images

For artists and albums whose art you picked yourself (a small artist with no photo on Apple
Music, a better scan than the Cover Art Archive has), keep them with an empty marker file
(in the folder's [store](#where-gatefold-keeps-its-files)).
gatefold then never replaces (or archives) those images, even with `--replace-artist-images`
/ `--replace-cover`. A kept image that's missing is still written, as on any run, so a marker
only matters to replace runs. Lyrics are never affected.

`gatefold keep` writes the markers for you: `--file <image>` writes the marker for that kind of
image, in the folder that governs it; `--dir <folder>` writes `.gatefold-keep` and removes the
folder's granular markers, which it makes redundant.
Keeping an image you had [skipped](#skipping-an-image) takes the skip back.

```sh
gatefold keep --file "Music/Kemuri/folder.jpg"                        # .gatefold-primary-keep
gatefold keep --file "Music/Kemuri/1997 - Little Playmate/cover.jpg"  # .gatefold-cover-keep in the album
gatefold keep --dir "Music/Bad Cop Bad Cop"                           # .gatefold-keep
gatefold keep --undo --file "Music/Kemuri/folder.jpg"                 # removes .gatefold-primary-keep
```

`.gatefold-keep` keeps everything its folder governs. Without it, the granular markers keep
one kind each:

| Marker | Where | Keeps |
| --- | --- | --- |
| `.gatefold-keep` | artist folder | `folder.jpg`, `backdrop.jpg`, `backdrops/backdrop.mp4`, `logo.png`, and the covers of every album below it |
| `.gatefold-keep` | album folder | the album's cover (embedded in each track + `cover.jpg`) |
| `.gatefold-primary-keep` | artist folder | `folder.jpg` (the image archived in the archive's `primary/` on replace) |
| `.gatefold-backdrop-keep` | artist folder | `backdrop.jpg` |
| `.gatefold-video-keep` | artist folder | `backdrops/backdrop.mp4` |
| `.gatefold-logo-keep` | artist folder | `logo.png` |
| `.gatefold-cover-keep` | album folder, or artist folder for all its albums | the album cover (embedded + `cover.jpg`) |

```
Music/
    Bad Cop Bad Cop/
        .gatefold-keep              # artist images and every album cover below: yours
        folder.jpg
        2017 - Warriors/
    Kemuri/
        .gatefold-primary-keep      # folder.jpg is yours; backdrop, video + logo from Apple Music
        folder.jpg
        backdrop.jpg
        1997 - Little Playmate/
            .gatefold-cover-keep    # this album's cover is yours
            cover.jpg
```

For covers, gatefold checks the album folder and every folder above it up to the scanned
root, so markers above the root don't count. An artist split across two roots follows each
folder's own markers. On a replace run where every cover an album has is kept, gatefold skips
the lookups and the summary counts it as `kept`.

Kept artist images are still checked on `--replace-artist-images` runs (unless
`--artist-refresh-after` says the artist was checked recently). When Apple Music has a
different image than the one you kept, gatefold leaves yours in place and saves Apple's,
dated, in the archive. Only images that aren't archived yet are saved, so the archive
doesn't grow on every run. If you change your mind later,
[`gatefold restore`](#restoring-an-archived-image) brings it in.

### Skipping an image

A keep marker freezes a folder. Sometimes you want the opposite: you don't want the current
image (a wrong photo, a bad crop, a low-res scan), but a better one would be welcome later.
Skip it:

```sh
gatefold skip --file "Music/Kemuri/folder.jpg" --file "Music/Kemuri/1997 - Little Playmate/cover.jpg"
gatefold skip --dir "Music/Kemuri"   # every image in the folder
```

`--dir` skips every image gatefold manages in that folder: `folder.*`, `backdrop.*`, `logo.*` and
`backdrops/backdrop.*` in an artist folder, `cover.*` and `cover.mp4` in an album folder. The album folders below
an artist folder are left alone; pass them with their own `--dir`.

It writes an empty `.gatefold-<sha256>-skip` marker for each image, in its folder's
[store](#where-gatefold-keeps-its-files), named after the
image's contents, and leaves the image where it is. On later runs:

- An existing file with skipped contents counts as missing. The next run replaces it with a
  different image as soon as one is available, without `--replace-*` and even under a keep
  marker. The old file is archived in its folder's archive; a cover is
  swapped in each track as well as in `cover.jpg`.
- A downloaded image with skipped contents is never written into that folder. Album covers
  count these as `rejected` in the summary. Artist images are saved, dated, in
  the archive instead, unless they're there already, so
  [`gatefold restore`](#restoring-an-archived-image) can bring them back.
- When the cached cover is the skipped one, it's looked up again once per run, so a new Apple
  Music or Cover Art Archive image is picked up. Artist photos are re-checked on
  `--replace-artist-images` runs, as usual.

You can skip `cover.jpg` / `cover.jpeg` / `cover.png`, the animated `cover.mp4`, and the artist files (`folder.jpg`,
`backdrop.jpg`, `backdrops/backdrop.mp4`, `logo.png`). `gatefold skip --undo --file <image>`
(or deleting the marker) takes it back.

### Where gatefold keeps its files

gatefold keeps the files it needs for each library folder outside the library, in a store
under the state dir (`~/.local/share/gatefold/store`). Those files are the
[archive](#archiving-an-image) of replaced covers, lyrics and artist images, the
[keep](#keeping-your-own-images) and [skip](#skipping-an-image) markers, and the `.sha256`
digests of the artist files it wrote. Each folder's files go under its absolute path, in an
`@gatefold/` folder:

```
~/.local/share/gatefold/store/mnt/music/Kemuri/@gatefold/.gatefold-primary-keep
~/.local/share/gatefold/store/mnt/music/Kemuri/@gatefold/folder.jpg.sha256
~/.local/share/gatefold/store/mnt/music/Kemuri/@gatefold/archive/primary/folder-2026-01-31.jpg
~/.local/share/gatefold/store/mnt/music/Kemuri/1997 - Little Playmate/@gatefold/archive/covers/cover-2026-12-07.jpg
```

The marker of a motion backdrop sits with the video's folder
(`…/Kemuri/backdrops/@gatefold/`), as it would next to the video.

`store_dir` in the config puts the store elsewhere.

When the same library is mounted at different paths on different machines (`/mnt/music` on
the server, `/Volumes/Music` on a Mac), map the local prefix to the one the store uses. Point
`store_dir` at the server's store too, so both machines see the same keeps, skips and archive:

```toml
[general]
store_dir = "/Volumes/gatefold/store"
path_map = { "/Volumes/Music" = "/mnt/music" }
```

The longest matching prefix wins.

Earlier versions kept these files in the library (the archive in each folder's hidden
`.gatefold-archive/`, markers and digests next to the images), and gatefold no longer looks
there. To move them into the store before the first run, use `bin/migrate-store` from a checkout (`--dry-run` first; it takes the same `--map`):

```
bin/migrate-store --dry-run --store ~/.local/share/gatefold/store \
    --map /Volumes/Music=/mnt/music /Volumes/Music
```

### Archiving an image

To move an artist file or an album cover out of Jellyfin's sight right away, rather than
waiting for a run to replace it, archive it:

```sh
gatefold archive --file "Music/Kemuri/backdrop.jpg" --file "Music/Kemuri/backdrops/backdrop.mp4"
gatefold archive --file "Music/Kemuri/1997 - Little Playmate/cover.jpg"
```

This takes `folder.jpg`, `backdrop.jpg`, `backdrops/backdrop.mp4` and `logo.png` in an artist
folder, and `cover.*` and `cover.mp4` in an album folder. Each file is
[skipped](#skipping-an-image), then moved, dated, into its folder's archive, as a
replace run would. The next run writes a different image as soon as one is available, but
never these contents again; an archived cover's tracks get the new one embedded then. To
bring the file back, use [`gatefold restore`](#restoring-an-archived-image).

### Restoring an archived image

To bring back a previous artist photo, backdrop, motion backdrop or logo, point
`gatefold restore --dir` at the artist folder. It lists what's in its archive
(newest first, marking versions you skipped) and asks which one to restore:

```
$ gatefold restore --dir "Music/Kemuri"
Archived artist files in Music/Kemuri:

  Avatar (current: folder.jpg)
    1) folder-2026-03-01.jpg  412 KB
    2) folder-2026-01-31.jpg  380 KB

  Logo (current: logo.png)
    3) logo-2026-02-01.png  24 KB

Restore which? [1-3, empty to cancel]: 2
✓ restored folder-2026-01-31.jpg as folder.jpg
  folder.jpg skipped and archived as ~/.local/share/gatefold/store/mnt/music/Kemuri/@gatefold/archive/primary/folder-2026-11-08.jpg
```

Point it at an album folder for its covers (the ones a `--replace-cover` / `--upgrade-cover`
run or an upload replaced, and the ones you archived), animated covers and plain `.lrc`
files. A restored cover comes back as `cover.jpg` and is embedded in every track again, the
cover it replaces skipped and archived in turn:

```
$ gatefold restore --dir "Music/Kemuri/1997 - Little Playmate"
Archived album files in Music/Kemuri/1997 - Little Playmate:

  Cover (current: cover.jpg)
    1) cover-2026-12-07.jpg  1.1 MB

Restore which? [1-1, empty to cancel]: 1
✓ restored cover-2026-12-07.jpg as cover.jpg
  cover.jpg skipped and archived as ~/.local/share/gatefold/store/mnt/music/Kemuri/1997 - Little Playmate/@gatefold/archive/covers/cover-2026-12-08.jpg
  embedded in 12 track(s)
```

Use `--file` with an archived file to restore it without the menu:
`gatefold restore --file ~/.local/share/gatefold/store/mnt/music/Kemuri/@gatefold/archive/primary/folder-2026-01-31.jpg`.

The file being replaced is [skipped](#skipping-an-image) and then archived, so later runs don't
write it back. If the restored image had been skipped, its marker is removed. A
`--replace-artist-images` or `--replace-cover` run still replaces the restored image if the
source has something different; pass `--keep` to also write its
[keep marker](#keeping-your-own-images) (`.gatefold-primary-keep` for an avatar,
`.gatefold-cover-keep` for a cover, and so on), so it stays.

With the [Jellyfin](#jellyfin) server set (`GATEFOLD_JELLYFIN_URL` /
`GATEFOLD_JELLYFIN_API_KEY`, or `--env-file`), the artist is then rescanned in Jellyfin and its
images pushed, so Jellyfin shows the restored file right away even though its name didn't
change. If Jellyfin can't be reached, that's reported and the restore still stands. Pass
`--skip-jellyfin` to leave Jellyfin alone. For a restored album cover, Jellyfin is told the album
folder changed, so it rescans the album and shows the cover.

### Optimizing images

Every image gatefold downloads (covers, artist images, logos) is optimized losslessly before
it's cached and written, so the same bytes go into `cover.jpg`, every track's tag and the
artist folder:

- **JPEG**: the compressed image data is repacked as it is, without decoding it to pixels
  and re-encoding: optimized Huffman tables and a progressive scan order searched for the
  smallest result, via [mozjpeg](https://github.com/mozilla/mozjpeg) (like
  `jpegtran -optimize -progressive`). The Exif block (orientation) and the colour profile are
  kept; comments, XMP and Photoshop blocks are dropped. Each result is read back and checked
  against the original, and kept only if it holds the same image data.
- **PNG**: recompressed with [oxipng](https://github.com/oxipng/oxipng), keeping the
  colour-related chunks.

A result that isn't smaller is discarded, and unreadable files are written as downloaded.
Motion backdrops aren't images: they get the [1080p x264 re-encode](#how-it-works) instead,
which is visually the same but not lossless. Apple Music artwork typically comes out 9–16% smaller as
JPEG and around a third smaller as PNG.

For the images and motion backdrops already in a library, run `gatefold optimize`:

```sh
gatefold optimize --dir Music --dry-run   # what would be saved
gatefold optimize --dir Music             # do it
```

It goes through artist files (`folder.jpg`, `backdrop.jpg`, `logo.png`) and their
archive, album covers (`cover.jpg`) and the front covers embedded in tracks; the
same cover embedded in every track of an album is optimized once.

Motion backdrops (`backdrops/backdrop.mp4` and the archived ones) still as Apple served them,
from before gatefold re-encoded them on download, get that same re-encode now. Ones already
re-encoded are recognised by the x264 signature in the file and left alone, so a backdrop is
never re-encoded twice; HDR ones (PQ or HLG, or deeper than 8 bits) are kept as they are,
like on download. This needs `ffmpeg` with `libx264`; without it, backdrops are skipped and
the summary says so. A dry run lists the backdrops it would re-encode without encoding them,
so their savings only show on the real run.

Files you [keep](#keeping-your-own-images) are left byte for byte as they are. A
[skipped](#skipping-an-image) image stays skipped: its marker is renamed after the new
contents. Pass `--verify` to check each track with `ffprobe` before its new tag replaces the
original. Running it again finds nothing more to do.

`gatefold optimize` never resizes: that would decode and re-encode the image. To bring
artist images and covers written at Apple's larger sizes down to today's, run with
`--replace-artist-images` and `--replace-cover`: Apple serves the smaller renditions, and
the previous files are archived as on any replace.

Cached images from before this existed are optimized the next time they're used. Files that
gatefold wrote before then still count as the same image, so `--replace-*` runs don't
rewrite them just because they weren't optimized.

### Printing a tracklist

To print an album's tracks with their durations, read from the tags:

```sh
gatefold tracklist --dir "Music/Kemuri/Little Playmate"
```

```
1. Prayer 3:12
2. Ato Ichinichi 2:58
…
```

Only the audio files directly in the folder are listed, in disc and track-number order (a
track with no number is numbered by its position). An album with more than one disc gets a
`Disc N` heading before each disc. A file whose tags can't be read is reported and left out.

### nfo files

With `--write-nfo`, gatefold writes the `.nfo` files Jellyfin (and Kodi) read, from the tags (no
network):

- **`artist.nfo`** in each artist folder, naming the artist and its `MusicBrainz` id, so the
  folder is matched to the right artist instead of by name:

  ```xml
  <?xml version="1.0" encoding="utf-8" standalone="yes"?>
  <artist>
    <title>Ratos de Porão</title>
    <musicbrainzartistid>…</musicbrainzartistid>
  </artist>
  ```

- **`album.nfo`** in each album folder, with everything the tags say: title, album artists
  (one `<artist>` and `<albumartist>` per artist), the release, release group and album
  artist ids (in the same order as the artists), year (the original release's), release and
  original dates, genres, labels, catalog number, barcode, release type and country, media,
  disc count, running time, and every track (disc, position, title, artist when it differs
  from the album's: as tagged, or each artist on an album credited to several; duration, recording and release track ids, ISRC). A track without
  `MusicBrainz` ids is still listed, without them. Album-wide values are the most common
  among the tracks; genres are all of them, most common first. A name and a `MusicBrainz`
  id are only ever written side by side when they're the same artist's: a credit like
  "A + B" with ids for both but no `ALBUMARTISTS` keeps its name and gets no id, rather
  than A's.

  ```xml
  <album>
    <title>Sandinista!</title>
    <artist>The Clash</artist>
    <albumartist>The Clash</albumartist>
    <musicbrainzalbumid>…</musicbrainzalbumid>
    <year>1980</year>
    <originalreleasedate>1980-12-12</originalreleasedate>
    <genre>Rock</genre>
    <genre>Dub</genre>
    <label>Columbia</label>
    …
    <totaldiscs>3</totaldiscs>
    <track>
      <disc>1</disc>
      <position>1</position>
      <title>The Magnificent Seven</title>
      <duration>5:33</duration>
      <musicbrainztrackid>…</musicbrainztrackid>
    </track>
    …
  </album>
  ```

  An album lives in the deepest folder holding all its tracks, so a multi-disc release with
  `CD 01`/`CD 02` subfolders gets one `album.nfo`, next to them. A folder whose tracks belong
  to more than one album, and loose tracks in an artist folder, get none. Compilations do get
  one.

An existing file is only completed: a missing element is added right after `<artist>` /
`<album>` (an `album.nfo`'s tracks only when it lists none), and everything else (a biography
you wrote, say) stays byte for byte. A value that's already there is never changed; a different
`MusicBrainz` id is reported. Folders that hold compilations or several artists get no
`artist.nfo`: albums tagged with the "Various Artists" id are never an artist's, a folder
claimed by more than one album artist or named like `Various Artists`, `VA`, `Compilations` or
`Soundtracks` is skipped, and so is a folder whose name doesn't match what `MusicBrainz` calls
the artist (a joint "A & B" tagged with A's id) or that's named after a credit of several
artists ("joint credit, skipped"). A joint album inside one artist's folder never changes that
folder's `artist.nfo`.

gatefold never rewrites artist tags, but it reports an album whose `ALBUMARTIST` is a single
value ("Yellowcard + Hammock") next to several album artist ids: Jellyfin reads that value as
the first artist's name and renames the artist. Split it into one value per artist.

The first run after upgrading reads every track's tags again, once, to pick up the fields
`album.nfo` needs; later runs reuse the cache.

### Jellyfin

Jellyfin picks up `folder.jpg`, `logo.png` and `backdrop.jpg` from the artist folders, but
it keeps the images it already had first: a backdrop it got from a metadata provider (or an
upload) stays ahead of the folder's `backdrop.jpg`. With the server set
(`GATEFOLD_JELLYFIN_URL` and `GATEFOLD_JELLYFIN_API_KEY`, or `--jellyfin-url` /
`--jellyfin-api-key`), gatefold talks to Jellyfin's API in both directions:

```sh
# Bring the images only Jellyfin has into the artist folders.
gatefold jellyfin pull --dir ~/Music --dry-run
gatefold jellyfin pull --dir ~/Music

# Make Jellyfin show the folders' images, with backdrop.jpg first.
gatefold jellyfin push --dir ~/Music

# Have Jellyfin rescan the folders first (a file replaced under the same name), then push.
gatefold jellyfin refresh --dir ~/Music/Kemuri
```

`--dir` takes an artist folder or a library of them (repeat it for several). Artists are
matched by their `MusicBrainz` id, else by folder name.

- **`push`** makes `folder.*` Jellyfin's photo, `logo.*` its logo, and `backdrop.*` its
  first backdrop. Jellyfin's own older backdrops are kept, after ours: its reorder call swaps
  the image *files* (it would overwrite `backdrop.jpg`), so they're deleted and uploaded
  again instead, which appends them. A photo or logo Jellyfin stored itself is deleted so it
  shows the folder's. Everything deleted is saved first under the state dir's
  `backup/jellyfin/<item id>/`, and nothing in the artist folders is ever changed or
  deleted. When the library saves artwork into media folders, uploads would land in the
  artist folders, so backdrops are left as they are. A normal run with the server set pushes
  every artist after its artist pass, unless given `--skip-jellyfin`.
- **`pull`** copies the images only Jellyfin has (not its copies of the folders' own files)
  into the artist folders. Each is written when the folder has no file of its kind, and
  archived, dated, in the archive otherwise, so [`restore`](#restoring-an-archived-image)
  can bring it in. Existing files are never replaced, skip markers are honoured, images are
  optimized like any download, and a second pull adds nothing. JPEG and PNG only: WebP and
  AVIF stay in Jellyfin. Jellyfin itself isn't changed; run `push` next.
- **`refresh`** asks Jellyfin to rescan each artist folder, with no check first, then
  pushes. `push` only rescans when one of the folder's images is missing from Jellyfin, so
  it misses a file replaced under the same name; `refresh` doesn't. `restore` does the same
  for the artist it restored into. A folder Jellyfin doesn't have yet is reported to it as
  new, so it scans just that folder in (Jellyfin waits about a minute before it looks), and
  is pushed once it shows up. With `--dry-run`, nothing is rescanned or added.

### Incremental runs (`--new-only`)

Every lookup records a result: a hit is cached (`lrc/`, `art/`), and a "not found" writes a
small `.miss` marker next to it. A hit later clears any stale `.miss` for that item.

- A **normal run ignores `.miss` markers** and re-queries anything not cached as a hit — so
  tracks lrclib didn't have yet get rechecked (they may have been added since).
- A run with **`--new-only`** skips any item that already has a result on record (hit *or* miss),
  only looking up things that have never been checked. Use it for a quick pass after you add
  new music to a library you've already processed.
- A run with **`--miss-only`** does the opposite: it only re-checks items previously recorded
  as "not found", skipping brand-new and already-resolved ones. Handy for periodically
  retrying misses after lrclib/CAA have had time to add content. (Conflicts with `--new-only`.)

`--lyrics-only` / `--cover-only` / `--artist-images-only` restrict which *kind* of data is
processed and compose with the above — e.g. `--cover-only --miss-only` retries only the
cover-art misses. For artists, a miss (no Apple Music / Spotify link on `MusicBrainz`, or no
usable image) is recorded as `artist/<id>.miss`; `--miss-only` re-fetches the links for those.

Retrying every miss on every run adds up once the list of things lrclib or Apple Music
simply don't have settles. `--retry-missed-after 7d` leaves alone any miss recorded (or last
confirmed) less than a week ago, so each miss is retried about weekly no matter how often
the script runs. It applies wherever a miss would otherwise be rechecked: normal runs,
`--miss-only`, and `--replace-artist-images` (which rechecks artist misses). The marker's
own timestamp is the clock, and a retry that misses again refreshes it.

### Verifying writes

With `--verify`, every tag write is staged safely: the change is applied to a temp copy in
the same folder, validated with `ffprobe`, and only swapped over the original with an atomic
rename once it passes. If the check fails, the temp copy is discarded and the original is
left untouched (and the failure is reported for that track). Requires `ffprobe` (ffmpeg) on
`PATH`; gatefold exits early if it's missing when `--verify` is set.

### Client identification & rate limits

lrclib requires clients to identify themselves via a `User-Agent`; a descriptive default
is sent automatically and can be overridden with `--user-agent`. Registration is
optional — `--app-id` / `--api-key` map to the `Lrclib-App-Id` / `Lrclib-Api-Key`
headers and unlock higher per-application allowances. On `429`/`503` the tool honors the
server's `Retry-After` header (plus random jitter) before retrying. See the
[lrclib API documentation](https://lrclib.net/docs) for details.

The Cover Art Archive signals rate limiting with `503`; the tool backs off the same way,
but a bounded number of times, so a sustained outage can't stall the run.

`MusicBrainz` asks for a descriptive `User-Agent` (the default includes the project URL) and
allows one request per second; gatefold enforces that floor on top of `--delay-ms` whenever
`--musicbrainz-url` points at `musicbrainz.org`. A local mirror is not throttled. The Apple
Music and Spotify pages are fetched with the same `User-Agent` at the `--delay-ms` pace.
Apple's iTunes Lookup API allows roughly 20 calls per minute, so album lookups run at least
3 seconds apart (once per release, cached).

## License

MIT
