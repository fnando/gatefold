//! Apple Music album artwork: the public iTunes Lookup API (key-less, documented)
//! finds an album by barcode or Apple id, the Search API by name, and both return
//! its artwork URL, which Apple's image host renders at any requested size.

use crate::metadata::TrackMetadata;
use crate::musicbrainz;
use crate::net::{self, Policy, RateLimitWaiter};
use crate::state::State;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;
use ureq::Agent;

const LOOKUP_ENDPOINT: &str = "https://itunes.apple.com/lookup";
const SEARCH_ENDPOINT: &str = "https://itunes.apple.com/search";
/// The storefront the Search API uses when none is given.
const DEFAULT_STOREFRONT: &str = "us";
/// Search results to sift through: the one we want is rarely far down.
const SEARCH_LIMIT: &str = "25";
/// The Lookup API allows roughly 20 calls per minute.
const MIN_DELAY: Duration = Duration::from_secs(3);
const MAX_BODY_BYTES: u64 = 4 * 1024 * 1024;
/// Throttling comes back as `403` without a `Retry-After`.
const POLICY: Policy<'static> = Policy {
    service: "itunes lookup",
    max_rate_limit_retries: Some(5),
    default_wait_secs: (60, 10),
    throttle_statuses: &[403, 429, 503],
};
/// The cover side asked for by default (`--cover-art-size`): 1500px is plenty
/// on any screen, and the cover is embedded in every track, so Apple's
/// 3000–4000px originals would cost several megabytes per track.
pub const DEFAULT_COVER_PX: u32 = 1500;

/// Apple's `<px>x<px>bb.jpg` rendition: fits inside the box, capped at the
/// source size (smaller covers come as they are).
pub fn cover_rendition(px: u32) -> String {
    format!("{px}x{px}bb.jpg")
}

/// An album as returned by the Lookup API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Album {
    pub id: String,
    pub name: String,
    /// Asset base any rendition can be appended to (see [`rendition`]).
    pub artwork_base: String,
}

pub struct Lookup {
    agent: Agent,
    user_agent: String,
    delay: Duration,
}

impl Lookup {
    pub fn new(user_agent: String, delay: Duration) -> Self {
        Self {
            agent: net::agent(),
            user_agent,
            delay: delay.max(MIN_DELAY),
        }
    }

    /// The album with this barcode. Apple often answers with every edition
    /// sharing it (an anniversary deluxe, a cast recording): the one the tags
    /// describe is picked, see [`album_from`].
    pub fn album_by_barcode<W: RateLimitWaiter>(
        &self,
        barcode: &str,
        hint: Option<&NameHint>,
        waiter: &W,
    ) -> Result<Option<Album>> {
        self.lookup(("upc", barcode), hint, waiter)
    }

    pub fn album_by_id<W: RateLimitWaiter>(&self, id: &str, waiter: &W) -> Result<Option<Album>> {
        self.lookup(("id", id), None, waiter)
    }

    fn lookup<W: RateLimitWaiter>(
        &self,
        (key, value): (&str, &str),
        hint: Option<&NameHint>,
        waiter: &W,
    ) -> Result<Option<Album>> {
        let build = || {
            self.agent
                .get(LOOKUP_ENDPOINT)
                .header("User-Agent", self.user_agent.as_str())
                .header("Accept", "application/json")
                .query("entity", "album")
                .query(key, value)
        };
        match self.fetch(build, waiter, "lookup")? {
            Fetched::Json(value) => Ok(album_from(&value, hint)),
            Fetched::NotFound => Ok(None),
            Fetched::BadRequest => bail!("itunes lookup returned 400"),
        }
    }

    /// Search albums by name (the Search API shares the Lookup API's rate limit).
    /// Searched in the `country` storefront when given (an ISO 3166-1 code), else
    /// Apple's default, the US one. A country Apple has no storefront for is
    /// refused (`400`); the search is then repeated without it. The raw response,
    /// for [`album_by_name`].
    pub fn search_albums<W: RateLimitWaiter>(
        &self,
        term: &str,
        country: Option<&str>,
        waiter: &W,
    ) -> Result<Option<Value>> {
        let mut fetched = self.fetch(|| self.search_request(term, country), waiter, "search")?;
        if matches!(fetched, Fetched::BadRequest) && country.is_some() {
            fetched = self.fetch(|| self.search_request(term, None), waiter, "search")?;
        }
        match fetched {
            Fetched::Json(value) => Ok(Some(value)),
            Fetched::NotFound => Ok(None),
            Fetched::BadRequest => bail!("itunes search returned 400"),
        }
    }

    /// Search albums by name in one more storefront, after [`Self::search_albums`]
    /// came up empty. A country Apple has no storefront for has nothing to find.
    pub fn search_albums_in<W: RateLimitWaiter>(
        &self,
        term: &str,
        country: &str,
        waiter: &W,
    ) -> Result<Option<Value>> {
        match self.fetch(
            || self.search_request(term, Some(country)),
            waiter,
            "search",
        )? {
            Fetched::Json(value) => Ok(Some(value)),
            Fetched::NotFound | Fetched::BadRequest => Ok(None),
        }
    }

    fn search_request(
        &self,
        term: &str,
        country: Option<&str>,
    ) -> ureq::RequestBuilder<ureq::typestate::WithoutBody> {
        let request = self
            .agent
            .get(SEARCH_ENDPOINT)
            .header("User-Agent", self.user_agent.as_str())
            .header("Accept", "application/json")
            .query("media", "music")
            .query("entity", "album")
            .query("limit", SEARCH_LIMIT)
            .query("term", term);
        match country {
            Some(country) => request.query("country", country),
            None => request,
        }
    }

    fn fetch<W: RateLimitWaiter>(
        &self,
        build: impl Fn() -> ureq::RequestBuilder<ureq::typestate::WithoutBody>,
        waiter: &W,
        what: &str,
    ) -> Result<Fetched> {
        let mut response = net::get(build, self.delay, &POLICY, waiter)?;
        match response.status().as_u16() {
            200 => {
                let body = net::read_text(&mut response, MAX_BODY_BYTES)?;
                Ok(Fetched::Json(serde_json::from_str(&body)?))
            }
            404 => Ok(Fetched::NotFound),
            400 => Ok(Fetched::BadRequest),
            other => bail!("itunes {what} returned {other}"),
        }
    }
}

/// What an iTunes API request came back with (throttling is retried in `net`).
enum Fetched {
    Json(Value),
    NotFound,
    /// Apple refused a parameter, such as a country it has no storefront for.
    BadRequest,
}

/// The album collection in a Lookup response (with artwork) the tags describe
/// best: the same track count first (what is in the folder: an anniversary
/// deluxe's dozens of tracks, or the original's), then the same title (see
/// [`fold`]), then the same year; the first among equals, and the first
/// without a hint.
pub fn album_from(response: &Value, hint: Option<&NameHint>) -> Option<Album> {
    let mut best: Option<((bool, bool, bool), Album)> = None;
    for result in collections(response) {
        let Some(album) = album_result(result) else {
            continue;
        };
        let score = hint.map_or((true, true, true), |hint| {
            let tracks = result.get("trackCount").and_then(Value::as_u64);
            (
                hint.track_count
                    .is_some_and(|wanted| Some(u64::from(wanted)) == tracks),
                same_title(&album.name, &hint.title),
                hint.year.is_some()
                    && same_year(
                        result.get("releaseDate").and_then(Value::as_str),
                        hint.year.as_deref(),
                    ),
            )
        });
        if best.as_ref().is_none_or(|(top, _)| score > *top) {
            best = Some((score, album));
        }
    }
    best.map(|(_, album)| album)
}

/// Whether an album name is the tagged title, loosely (see [`fold`]), ignoring
/// Apple's `- EP` / `- Single` suffix.
fn same_title(name: &str, title: &str) -> bool {
    fold(strip_kind(name)) == fold(title)
}

/// The album collections in a Lookup or Search response.
fn collections(response: &Value) -> impl Iterator<Item = &Value> {
    response
        .get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|r| r.get("wrapperType").and_then(Value::as_str) == Some("collection"))
}

/// One result as an [`Album`]; `None` without artwork or an id.
fn album_result(result: &Value) -> Option<Album> {
    let base = asset_base(result.get("artworkUrl100")?.as_str()?)?;
    let id = match result.get("collectionId")? {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        _ => return None,
    };
    Some(Album {
        id,
        name: result
            .get("collectionName")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        artwork_base: base,
    })
}

/// What the tags say an album is called, for finding it on Apple Music by name
/// when `MusicBrainz` holds neither a barcode nor an Apple Music link for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameHint {
    pub title: String,
    pub artist: String,
    /// Tracks on the album, when the tags give the total (single-disc only:
    /// Apple counts every disc together, `TRACKTOTAL` one disc).
    pub track_count: Option<u32>,
    /// Original release year (`ORIGINALDATE`, else `DATE`), to prefer among
    /// several editions: a remaster or anniversary reissue often comes with
    /// new artwork, while Apple dates every edition with the original year.
    pub year: Option<String>,
    /// Release country (ISO 3166-1), to search that storefront. Not
    /// `MusicBrainz`'s `XW` (worldwide) or `XE` (Europe): Apple has no such
    /// storefront and refuses them.
    pub country: Option<String>,
    /// The album artist's `MusicBrainz` id: their country is the storefront to
    /// try next when the release's (or the default) has nothing.
    pub artist_id: Option<String>,
}

impl NameHint {
    /// From a track's tags; `None` without an album title and artist.
    pub fn from_tags(meta: &TrackMetadata) -> Option<Self> {
        let title = meta
            .album_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let artist = meta.album_artist()?;
        let release = &meta.release;
        let single_disc = release.disc_total.is_none_or(|discs| discs <= 1);
        Some(Self {
            title: title.to_string(),
            artist: artist.to_string(),
            track_count: release.track_total.filter(|_| single_disc),
            year: release
                .original_date
                .as_deref()
                .and_then(year_of)
                .or_else(|| release.date.as_deref().and_then(year_of)),
            country: release.release_country.as_deref().and_then(storefront),
            artist_id: meta
                .musicbrainz_album_artist_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        })
    }

    /// What to search for: artist and title together narrow it best.
    pub fn term(&self) -> String {
        format!("{} {}", self.artist, self.title)
    }
}

/// The album in a Search response that is this one: same title and artist
/// (compared loosely, see [`fold`]), and the same number of tracks when known.
/// Among several, the one released in the hinted year wins; else the first.
/// Paired with whether it is from that year (always, without a hinted year).
pub fn album_by_name(response: &Value, hint: &NameHint) -> Option<(Album, bool)> {
    let title = fold(&hint.title);
    let artist = fold(&hint.artist);
    if title.is_empty() || artist.is_empty() {
        return None;
    }
    let matches: Vec<&Value> = collections(response)
        .filter(|r| {
            let name = r
                .get("collectionName")
                .and_then(Value::as_str)
                .unwrap_or("");
            let by = r.get("artistName").and_then(Value::as_str).unwrap_or("");
            let tracks = r.get("trackCount").and_then(Value::as_u64);
            same_title(name, &hint.title)
                && fold(by) == artist
                && match (hint.track_count, tracks) {
                    (Some(wanted), Some(got)) => u64::from(wanted) == got,
                    _ => true,
                }
        })
        .collect();
    let in_year = |r: &&&Value| {
        same_year(
            r.get("releaseDate").and_then(Value::as_str),
            hint.year.as_deref(),
        )
    };
    let preferred = matches.iter().filter(in_year).find_map(|r| album_result(r));
    preferred.map(|album| (album, true)).or_else(|| {
        matches
            .iter()
            .find_map(|r| album_result(r))
            .map(|album| (album, false))
    })
}

/// Whether a release date is from the wanted year; any date is, when no year
/// is wanted.
fn same_year(date: Option<&str>, wanted: Option<&str>) -> bool {
    wanted.is_none_or(|wanted| date.and_then(year_of).as_deref() == Some(wanted))
}

/// A `MusicBrainz` country as an Apple storefront: lowercased ISO 3166-1, and
/// not `XW` (worldwide) or `XE` (Europe), which Apple has no storefront for.
pub fn storefront(country: &str) -> Option<String> {
    let country = country.trim();
    (country.len() == 2 && country.bytes().all(|b| b.is_ascii_alphabetic()))
        .then(|| country.to_ascii_lowercase())
        .filter(|c| !matches!(c.as_str(), "xw" | "xe"))
}

/// Apple suffixes EPs and singles with their kind: `Remédios - EP`.
fn strip_kind(name: &str) -> &str {
    ["- EP", "- Single"]
        .iter()
        .find_map(|kind| name.strip_suffix(kind))
        .map_or(name, str::trim_end)
}

/// Lowercased alphanumerics with accents dropped, so `Remédios` is `Remedios`,
/// `AC/DC` is `ACDC`, and `OK Computer` is `ok computer` however it is spaced.
fn fold(text: &str) -> String {
    text.nfd()
        .filter(|c| !is_combining_mark(*c) && c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// The leading `YYYY` of a date, when it has one.
fn year_of(date: &str) -> Option<String> {
    let year = date.trim().get(..4)?;
    year.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| year.to_string())
}

/// Digits only; UPC-A, EAN-13 and GTIN-14 are all accepted by the Lookup API.
pub fn normalize_barcode(raw: &str) -> Option<String> {
    let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
    (8..=14).contains(&digits.len()).then_some(digits)
}

/// Strip the rendition segment (`{w}x{h}{c}.{f}`, `100x100bb.jpg`, `1200x630cw.png`)
/// off an Apple image URL, leaving the base any rendition can be appended to.
pub fn asset_base(url: &str) -> Option<String> {
    let (base, last) = url.rsplit_once('/')?;
    let is_rendition = last.contains("{w}")
        || last.split_once('x').is_some_and(|(w, rest)| {
            !w.is_empty()
                && w.bytes().all(|b| b.is_ascii_digit())
                && rest.starts_with(|c: char| c.is_ascii_digit())
        });
    is_rendition.then(|| base.to_string())
}

/// An artwork URL cached with the size asked for then, asking for `px` (today's
/// `--cover-art-size`) instead (unchanged when it isn't a rendition URL).
fn current_rendition(url: &str, px: u32) -> String {
    asset_base(url).map_or_else(
        || url.to_string(),
        |base| rendition(&base, &cover_rendition(px)),
    )
}

pub fn rendition(base: &str, spec: &str) -> String {
    format!("{base}/{spec}")
}

// ---- Release artwork resolution ---------------------------------------------

/// 2: barcode lookups and sibling release links pick the edition the tags
/// describe (title, track count, original year), not Apple's or
/// `MusicBrainz`'s first. 3: a release on several discs is matched by its
/// track count from `MusicBrainz`. Older results from a release's own Apple
/// Music link, the one lookup with a single answer, are still good.
pub const RELEASE_ART_VERSION: u32 = 3;

/// Whether cached release art can be reused as it is.
fn current_art(art: &ReleaseArt) -> bool {
    art.version == RELEASE_ART_VERSION || art.via == "musicbrainz link"
}

const SIBLING_LINK: &str = "sibling release link";
const NAME_SEARCH: &str = "name search";

/// Where a release's Apple artwork was found — cached as `release/<mbid>.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseArt {
    #[serde(default)]
    pub version: u32,
    pub album_id: String,
    pub album_name: String,
    pub artwork_url: String,
    /// How the album was matched: `barcode`, `musicbrainz barcode`,
    /// `musicbrainz link`, `sibling release link`, or `name search`.
    pub via: String,
}

/// Find the Apple Music artwork for a release. Tries, in order: the barcode from
/// the file's tags; the barcode or Apple link on the `MusicBrainz` release; an
/// Apple link on any other release in the same release group; a search by the
/// tagged title and artist (`hint`). Where several editions come back (a
/// barcode lookup, the siblings), the one with the tagged title, track count
/// and original year wins. A sibling or search result that isn't the tagged
/// title from the original year (a remaster, an anniversary reissue) is only
/// taken when neither finds one that is, the sibling first. A hit is cached per release; `None` records a miss.
#[allow(clippy::too_many_arguments)]
pub fn resolve_release_art<W: RateLimitWaiter>(
    state: &State,
    mb: &musicbrainz::Client,
    lookup: &Lookup,
    waiter: &W,
    release: &str,
    group: Option<&str>,
    tagged_barcode: Option<&str>,
    hint: Option<&NameHint>,
    px: u32,
    recheck: bool,
) -> Result<Option<ReleaseArt>> {
    if !recheck
        && let Some(mut art) = state.load_release_art::<ReleaseArt>(release)?
        && current_art(&art)
    {
        art.artwork_url = current_rendition(&art.artwork_url, px);
        return Ok(Some(art));
    }

    let json = release_json(state, mb, waiter, release, recheck)?;
    // The tags give a track count for one disc only: on several, the
    // release's own (all discs) is the one to match.
    let filled;
    let hint = match (
        hint,
        json.as_ref().and_then(musicbrainz::release_track_count),
    ) {
        (Some(hint), Some(total)) if hint.track_count.is_none() => {
            filled = NameHint {
                track_count: Some(total),
                ..hint.clone()
            };
            Some(&filled)
        }
        (hint, _) => hint,
    };
    let tagged = tagged_barcode.and_then(normalize_barcode);
    let mut found: Option<(Album, &str)> = None;
    if let Some(barcode) = &tagged {
        found = lookup
            .album_by_barcode(barcode, hint, waiter)?
            .map(|a| (a, "barcode"));
    }
    if found.is_none()
        && let Some(json) = &json
    {
        found = via_release(lookup, waiter, json, tagged.is_some(), hint)?;
    }
    let mut other_year: Option<(Album, &str)> = None;
    if found.is_none()
        && let Some(group) = group
        && let Some((album, same)) = via_group(state, mb, lookup, waiter, group, hint, recheck)?
    {
        if same {
            found = Some((album, SIBLING_LINK));
        } else {
            other_year = Some((album, SIBLING_LINK));
        }
    }
    if found.is_none()
        && let Some(hint) = hint
        && let Some((album, same)) = via_name(state, mb, lookup, waiter, hint)?
    {
        if same {
            found = Some((album, NAME_SEARCH));
        } else {
            other_year.get_or_insert((album, NAME_SEARCH));
        }
    }
    let found = found.or(other_year);

    if let Some((album, via)) = found {
        let art = ReleaseArt {
            version: RELEASE_ART_VERSION,
            album_id: album.id,
            album_name: album.name,
            artwork_url: rendition(&album.artwork_base, &cover_rendition(px)),
            via: via.to_string(),
        };
        state.save_release_art(release, &art)?;
        Ok(Some(art))
    } else {
        state.save_release_miss(release)?;
        Ok(None)
    }
}

/// The `MusicBrainz` release, cached; fetched again when the cached one came
/// without its media (from before they were asked for).
fn release_json<W: RateLimitWaiter>(
    state: &State,
    mb: &musicbrainz::Client,
    waiter: &W,
    release: &str,
    recheck: bool,
) -> Result<Option<Value>> {
    let cached = if recheck {
        None
    } else {
        state
            .load_musicbrainz_release(release)?
            .filter(|json| json.get("media").is_some())
    };
    cached_or_fetched(
        cached,
        || mb.release(release, waiter),
        |v| state.save_musicbrainz_release(release, v),
    )
}

/// Look the album up through the `MusicBrainz` release itself: its barcode (unless
/// the tags already supplied one that failed), then its Apple Music link.
fn via_release<W: RateLimitWaiter>(
    lookup: &Lookup,
    waiter: &W,
    json: &Value,
    barcode_tried: bool,
    hint: Option<&NameHint>,
) -> Result<Option<(Album, &'static str)>> {
    if !barcode_tried
        && let Some(barcode) =
            musicbrainz::release_barcode(json).and_then(|b| normalize_barcode(&b))
        && let Some(album) = lookup.album_by_barcode(&barcode, hint, waiter)?
    {
        return Ok(Some((album, "musicbrainz barcode")));
    }
    if let Some(id) = musicbrainz::apple_album_link(json)
        && let Some(album) = lookup.album_by_id(&id, waiter)?
    {
        return Ok(Some((album, "musicbrainz link")));
    }
    Ok(None)
}

/// Look the album up through an Apple Music link on any sibling release in the
/// release group (one browse request covers them all), preferring the one the
/// tags describe (see [`sibling_link`]). Paired with whether it is that.
#[allow(clippy::too_many_arguments)]
fn via_group<W: RateLimitWaiter>(
    state: &State,
    mb: &musicbrainz::Client,
    lookup: &Lookup,
    waiter: &W,
    group: &str,
    hint: Option<&NameHint>,
    recheck: bool,
) -> Result<Option<(Album, bool)>> {
    let cached = if recheck {
        None
    } else {
        state.load_musicbrainz_group(group)?
    };
    let Some(browse) = cached_or_fetched(
        cached,
        || mb.releases_in_group(group, waiter),
        |v| state.save_musicbrainz_group(group, v),
    )?
    else {
        return Ok(None);
    };
    let Some((id, same)) = sibling_link(&musicbrainz::apple_albums_in_group(&browse), hint) else {
        return Ok(None);
    };
    Ok(lookup.album_by_id(&id, waiter)?.map(|album| (album, same)))
}

/// The sibling's Apple album to look up: the first with the tagged title (an
/// anniversary edition is titled as one) from the original year, else the
/// first with the title, else the first from the year, else the first. Paired
/// with whether it has both (always, without a hint).
fn sibling_link(
    links: &[musicbrainz::GroupLink],
    hint: Option<&NameHint>,
) -> Option<(String, bool)> {
    let score = |link: &musicbrainz::GroupLink| {
        hint.map_or((true, true), |hint| {
            (
                same_title(&link.title, &hint.title),
                same_year(link.date.as_deref(), hint.year.as_deref()),
            )
        })
    };
    let mut best: Option<((bool, bool), &musicbrainz::GroupLink)> = None;
    for link in links {
        let score = score(link);
        if best.as_ref().is_none_or(|(top, _)| score > *top) {
            best = Some((score, link));
        }
    }
    best.map(|((title, year), link)| (link.album_id.clone(), title && year))
}

/// Look the album up by what the tags call it, for releases `MusicBrainz` holds
/// no barcode or Apple Music link for (see [`album_by_name`] for what counts).
/// Searched in the release country's storefront, else Apple's default; when
/// that has nothing from the tagged year, in the album artist's country's (from
/// their `MusicBrainz` record, cached for the artist-images pass too), as a
/// worldwide digital release by a Japanese band is sold in Japan, not the US.
/// Paired with whether it is from the tagged year (always, without one).
fn via_name<W: RateLimitWaiter>(
    state: &State,
    mb: &musicbrainz::Client,
    lookup: &Lookup,
    waiter: &W,
    hint: &NameHint,
) -> Result<Option<(Album, bool)>> {
    let term = hint.term();
    let tried = hint.country.as_deref().unwrap_or(DEFAULT_STOREFRONT);
    let first = match lookup.search_albums(&term, hint.country.as_deref(), waiter)? {
        Some(response) => album_by_name(&response, hint),
        None => None,
    };
    if first.as_ref().is_some_and(|(_, same)| *same) {
        return Ok(first);
    }
    let home = search_home_storefront(state, mb, lookup, waiter, hint, &term, tried)?;
    Ok(match (first, home) {
        (_, Some(home)) if home.1 => Some(home),
        (Some(first), _) => Some(first),
        (None, home) => home,
    })
}

/// [`via_name`]'s search in the album artist's country's storefront, when they
/// have one other than the storefront already `tried`.
fn search_home_storefront<W: RateLimitWaiter>(
    state: &State,
    mb: &musicbrainz::Client,
    lookup: &Lookup,
    waiter: &W,
    hint: &NameHint,
    term: &str,
    tried: &str,
) -> Result<Option<(Album, bool)>> {
    let Some(artist) = hint.artist_id.as_deref() else {
        return Ok(None);
    };
    let Some(record) = cached_or_fetched(
        state.load_musicbrainz_artist(artist)?,
        || mb.artist(artist, waiter),
        |v| state.save_musicbrainz_artist(artist, v),
    )?
    else {
        return Ok(None);
    };
    let Some(home) = musicbrainz::artist_country(&record)
        .as_deref()
        .and_then(storefront)
        .filter(|home| home != tried)
    else {
        return Ok(None);
    };
    let Some(response) = lookup.search_albums_in(term, &home, waiter)? else {
        return Ok(None);
    };
    Ok(album_by_name(&response, hint))
}

/// A cached JSON document, or the freshly fetched one (saved for next time).
fn cached_or_fetched(
    cached: Option<Value>,
    fetch: impl FnOnce() -> Result<Option<Value>>,
    save: impl FnOnce(&Value) -> Result<()>,
) -> Result<Option<Value>> {
    if cached.is_some() {
        return Ok(cached);
    }
    let value = fetch()?;
    if let Some(value) = &value {
        save(value)?;
    }
    Ok(value)
}

/// The HLS master playlist of an album's square animated cover, read from the
/// `serialized-server-data` JSON of its Apple Music page. `None` when the album
/// has none (`"videoArtwork": null`, as most don't).
pub fn motion_cover(html: &str) -> Option<String> {
    let json = crate::artist::serialized_server_data(html)?;
    let value = serde_json::from_str::<Value>(json).ok()?;
    crate::artist::object_with_key(&value, "videoArtwork")?
        .get("videoArtwork")?
        .get("dictionary")?
        .get("motionDetailSquare")?
        .get("video")?
        .as_str()
        .filter(|url| url.starts_with("https://"))
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const BASE: &str =
        "https://is1-ssl.mzstatic.com/image/thumb/Music116/v4/07/60/ba/x/634904078164.png";

    fn album_page(header: &Value) -> String {
        let data = json!({"data": [{"data": {"sections": [{"items": [header]}]}}]});
        format!(r#"<script type="application/json" id="serialized-server-data">{data}</script>"#)
    }

    #[test]
    fn reads_the_square_motion_cover() {
        let square = "https://mvod.itunes.apple.com/itunes-assets/HLSVideo221/v4/P1_default.m3u8";
        let html = album_page(&json!({
            "id": "album-detail-header - 6822654844",
            "videoArtwork": {"dictionary": {"motionDetailSquare": {
                "previewFrame": {"width": 3840, "height": 3840},
                "video": square
            }}},
            "tallVideoArtwork": {"dictionary": {"motionDetailTall": {
                "video": "https://mvod.itunes.apple.com/tall.m3u8"
            }}}
        }));
        assert_eq!(motion_cover(&html).as_deref(), Some(square));
    }

    #[test]
    fn most_albums_have_no_motion_cover() {
        let html = album_page(&json!({"videoArtwork": null, "tallVideoArtwork": null}));
        assert_eq!(motion_cover(&html), None);
        assert_eq!(motion_cover("<html></html>"), None);
        let insecure = album_page(&json!({"videoArtwork": {"dictionary": {
            "motionDetailSquare": {"video": "http://example.com/a.m3u8"}
        }}}));
        assert_eq!(motion_cover(&insecure), None);
    }

    #[test]
    fn asset_base_strips_renditions_only() {
        assert_eq!(
            asset_base(&format!("{BASE}/{{w}}x{{h}}{{c}}.{{f}}")).as_deref(),
            Some(BASE)
        );
        assert_eq!(
            asset_base(&format!("{BASE}/100x100bb.jpg")).as_deref(),
            Some(BASE)
        );
        assert_eq!(
            asset_base(&format!("{BASE}/1200x630cw.png")).as_deref(),
            Some(BASE)
        );
        assert_eq!(asset_base(BASE), None);
        assert_eq!(
            rendition(BASE, &cover_rendition(DEFAULT_COVER_PX)),
            format!("{BASE}/1500x1500bb.jpg")
        );
    }

    #[test]
    fn cached_artwork_urls_ask_for_todays_size() {
        assert_eq!(
            current_rendition(&format!("{BASE}/4000x4000bb.jpg"), 1500),
            format!("{BASE}/1500x1500bb.jpg")
        );
        assert_eq!(
            current_rendition(&format!("{BASE}/1500x1500bb.jpg"), 2000),
            format!("{BASE}/2000x2000bb.jpg"),
            "a new --cover-art-size asks for that size"
        );
        assert_eq!(
            current_rendition(BASE, 1500),
            BASE,
            "not a rendition: as is"
        );
    }

    #[test]
    fn parses_lookup_responses() {
        let response = json!({
            "resultCount": 2,
            "results": [
                { "wrapperType": "artist", "artistName": "Radiohead" },
                { "wrapperType": "collection", "collectionType": "Album",
                  "collectionId": 1_097_861_387, "collectionName": "OK Computer",
                  "artworkUrl100": format!("{BASE}/100x100bb.jpg") }
            ]
        });
        assert_eq!(
            album_from(&response, None),
            Some(Album {
                id: "1097861387".into(),
                name: "OK Computer".into(),
                artwork_base: BASE.into()
            })
        );
        assert_eq!(
            album_from(&json!({ "resultCount": 0, "results": [] }), None),
            None
        );
    }

    fn search_result(id: u64, artist: &str, name: &str, tracks: u64, date: &str) -> Value {
        json!({
            "wrapperType": "collection", "collectionType": "Album",
            "collectionId": id, "artistName": artist, "collectionName": name,
            "trackCount": tracks, "releaseDate": format!("{date}T12:00:00Z"),
            "artworkUrl100": format!("{BASE}/100x100bb.jpg")
        })
    }

    fn hint(title: &str, artist: &str) -> NameHint {
        NameHint {
            title: title.into(),
            artist: artist.into(),
            track_count: Some(12),
            year: Some("2023".into()),
            country: Some("br".into()),
            artist_id: None,
        }
    }

    #[test]
    fn matches_search_results_by_name_loosely() {
        let response = json!({ "results": [
            search_result(1, "Barbaro el Urbano Vargas", "Remedios", 17, "2020-02-05"),
            search_result(2, "Pizeta", "Remedios - EP", 4, "2014-07-21"),
            search_result(3, "Supercombo", "Remédios", 12, "2023-05-12"),
        ]});
        // Accents and case don't matter; the artist and track count do.
        let found = album_by_name(&response, &hint("REMEDIOS", "supercombo"))
            .unwrap()
            .0;
        assert_eq!(found.id, "3");
        assert_eq!(found.name, "Remédios");
        assert_eq!(found.artwork_base, BASE);
        assert_eq!(
            album_by_name(&response, &hint("Remedios", "Someone Else")),
            None
        );
        let mut wrong_count = hint("Remedios", "Supercombo");
        wrong_count.track_count = Some(11);
        assert_eq!(album_by_name(&response, &wrong_count), None);
        wrong_count.track_count = None;
        assert_eq!(album_by_name(&response, &wrong_count).unwrap().0.id, "3");
        // "- EP" / "- Single" are Apple's, not the album's.
        let mut ep = hint("Remedios", "Pizeta");
        ep.track_count = Some(4);
        assert_eq!(album_by_name(&response, &ep).unwrap().0.id, "2");
        assert_eq!(album_by_name(&response, &hint("", "Supercombo")), None);
    }

    #[test]
    fn prefers_the_edition_from_the_tagged_year() {
        let response = json!({ "results": [
            search_result(1, "Radiohead", "OK Computer", 12, "2017-06-23"),
            search_result(2, "Radiohead", "OK Computer", 12, "1997-05-21"),
        ]});
        let mut h = hint("OK Computer", "Radiohead");
        h.year = Some("1997".into());
        assert_eq!(album_by_name(&response, &h).unwrap().0.id, "2");
        assert!(album_by_name(&response, &h).unwrap().1);
        h.year = Some("2001".into());
        let (album, same) = album_by_name(&response, &h).unwrap();
        assert_eq!(album.id, "1", "no such year: first");
        assert!(!same);
        h.year = None;
        let (album, same) = album_by_name(&response, &h).unwrap();
        assert_eq!(album.id, "1");
        assert!(same, "no year to miss");
    }

    #[test]
    fn picks_the_edition_the_tags_describe_from_a_barcode_lookup() {
        // What Apple answers for Green Day's American Idiot and nimrod. barcodes.
        let response = json!({ "results": [
            search_result(366_916_135, "Green Day",
                "American Idiot (The Original Broadway Cast Recording)", 22, "2010-04-13"),
            search_result(207_192_731, "Green Day", "American Idiot (Deluxe Edition)", 13, "2004-09-21"),
            search_result(1_161_539_183, "Green Day", "American Idiot", 13, "2004-09-21"),
        ]});
        let mut h = hint("American Idiot", "Green Day");
        h.track_count = Some(13);
        h.year = Some("2004".into());
        assert_eq!(album_from(&response, Some(&h)).unwrap().id, "1161539183");
        assert_eq!(album_from(&response, None).unwrap().id, "366916135");
        // The 20th anniversary deluxe, tagged "American Idiot" on 4 discs: its
        // 57 tracks (from MusicBrainz) find it, though the title doesn't.
        let mut response = response;
        response["results"]
            .as_array_mut()
            .unwrap()
            .push(search_result(
                1_761_687_864,
                "Green Day",
                "American Idiot (20th Anniversary Deluxe Edition)",
                57,
                "2004-09-21",
            ));
        h.track_count = Some(57);
        assert_eq!(album_from(&response, Some(&h)).unwrap().id, "1761687864");
        h.track_count = None;
        assert_eq!(album_from(&response, Some(&h)).unwrap().id, "1161539183");

        let response = json!({ "results": [
            search_result(1_649_630_743, "Green Day", "Nimrod (25th Anniversary Edition)", 52, "1997-10-14"),
            search_result(1_159_778_204, "Green Day", "Nimrod", 18, "1997-10-14"),
        ]});
        let mut h = hint("nimrod.", "Green Day");
        h.track_count = Some(18);
        h.year = Some("1997".into());
        assert_eq!(album_from(&response, Some(&h)).unwrap().id, "1159778204");

        // Tagged as the anniversary release, several discs: the title decides.
        let response = json!({ "results": [
            search_result(1_842_629_912, "Green Day", "Warning (25th Anniversary Deluxe Edition)", 49, "2025-11-14"),
            search_result(1_160_081_195, "Green Day", "Warning:", 12, "2000-10-03"),
        ]});
        let mut h = hint("Warning:", "Green Day");
        h.track_count = None;
        h.year = Some("2000".into());
        assert_eq!(album_from(&response, Some(&h)).unwrap().id, "1160081195");
        // No title matches: the track count, then the year, then the first.
        h.title = "Something Else".into();
        h.track_count = Some(49);
        assert_eq!(album_from(&response, Some(&h)).unwrap().id, "1842629912");
        h.track_count = None;
        assert_eq!(album_from(&response, Some(&h)).unwrap().id, "1160081195");
        h.year = None;
        assert_eq!(album_from(&response, Some(&h)).unwrap().id, "1842629912");
    }

    #[test]
    fn prefers_the_sibling_release_with_the_tagged_title_and_year() {
        let link = |id: &str, title: &str, date: Option<&str>| musicbrainz::GroupLink {
            album_id: id.into(),
            title: title.into(),
            date: date.map(str::to_string),
        };
        // Green Day's Dookie release group, in MusicBrainz's order.
        let links = [
            link(
                "1702070738",
                "Dookie (30th anniversary deluxe edition)",
                Some("2023-09-29"),
            ),
            link("1160081985", "Dookie", Some("2016-10-07")),
            link("5132583", "Dookie", Some("2012-09-26")),
        ];
        let mut h = hint("Dookie", "Green Day");
        h.year = Some("1994".into());
        assert_eq!(
            sibling_link(&links, Some(&h)),
            Some(("1160081985".into(), false)),
            "the title, though not from 1994"
        );
        h.year = Some("2012".into());
        assert_eq!(
            sibling_link(&links, Some(&h)),
            Some(("5132583".into(), true))
        );
        h.title = "Other".into();
        assert_eq!(
            sibling_link(&links, Some(&h)),
            Some(("5132583".into(), false))
        );
        h.year = None;
        assert_eq!(
            sibling_link(&links, Some(&h)),
            Some(("1702070738".into(), false))
        );
        assert_eq!(
            sibling_link(&links, None),
            Some(("1702070738".into(), true))
        );
        assert_eq!(sibling_link(&[], Some(&h)), None);
    }

    #[test]
    fn looks_up_again_what_was_cached_before_picking_editions() {
        let art = |version, via: &str| ReleaseArt {
            version,
            album_id: "1".into(),
            album_name: String::new(),
            artwork_url: String::new(),
            via: via.into(),
        };
        assert!(current_art(&art(1, "musicbrainz link")));
        assert!(!current_art(&art(1, "barcode")));
        assert!(!current_art(&art(1, "musicbrainz barcode")));
        assert!(!current_art(&art(1, SIBLING_LINK)));
        assert!(!current_art(&art(1, NAME_SEARCH)));
        assert!(current_art(&art(RELEASE_ART_VERSION, SIBLING_LINK)));
    }

    #[test]
    fn builds_the_hint_from_tags() {
        let mut meta = TrackMetadata {
            version: 0,
            fingerprint: None,
            path: String::new(),
            track_name: None,
            artist_name: Some("Supercombo".into()),
            album_name: Some(" Remédios ".into()),
            album_artist_name: None,
            duration: None,
            has_lyrics_tag: false,
            musicbrainz_release_id: None,
            musicbrainz_release_group_id: None,
            musicbrainz_album_artist_id: None,
            has_cover_art: false,
            cover_art_px: None,
            barcode: None,
            release: crate::metadata::ReleaseTags::default(),
        };
        meta.release.track_total = Some(12);
        meta.release.disc_total = Some(1);
        meta.release.date = Some("2023-05-12".into());
        meta.release.release_country = Some("BR".into());
        meta.musicbrainz_album_artist_id = Some("d08fb778-e4d5-41ba-85ab-9c458c9bd152".into());
        let h = NameHint::from_tags(&meta).unwrap();
        let mut wanted = hint("Remédios", "Supercombo");
        wanted.artist_id = Some("d08fb778-e4d5-41ba-85ab-9c458c9bd152".into());
        assert_eq!(h, wanted);
        assert_eq!(h.term(), "Supercombo Remédios");

        meta.album_artist_name = Some("Various Artists".into());
        meta.release.disc_total = Some(2);
        meta.release.date = Some("2009-06-16".into());
        meta.release.original_date = Some("1999".into());
        meta.release.release_country = Some("JP".into());
        let h = NameHint::from_tags(&meta).unwrap();
        assert_eq!(h.artist, "Various Artists");
        assert_eq!(h.track_count, None, "several discs: Apple counts them all");
        assert_eq!(
            h.year.as_deref(),
            Some("1999"),
            "the original year, not a reissue's"
        );
        assert_eq!(h.country.as_deref(), Some("jp"));

        // Worldwide and Europe aren't storefronts; Apple refuses them.
        meta.release.release_country = Some("XW".into());
        assert_eq!(NameHint::from_tags(&meta).unwrap().country, None);
        assert_eq!(storefront("XE"), None);
        assert_eq!(storefront(" JP ").as_deref(), Some("jp"));
        assert_eq!(storefront("Japan"), None);

        meta.album_name = None;
        assert_eq!(NameHint::from_tags(&meta), None);
    }

    #[test]
    fn normalizes_barcodes() {
        assert_eq!(
            normalize_barcode(" 0634904078164 ").as_deref(),
            Some("0634904078164")
        );
        assert_eq!(
            normalize_barcode("7243-8552-29-49").as_deref(),
            Some("724385522949")
        );
        assert_eq!(normalize_barcode("none"), None);
        assert_eq!(normalize_barcode("123"), None);
    }
}
