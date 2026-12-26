//! Deezer song-mix discovery over the public web gateway.
//!
//! Deezer has no public recommendation endpoint, so similar songs are read
//! from the mix the web player builds for a song: a Deezer song id is found
//! from the seed's ISRC or a track search, an anonymous gateway session is
//! opened with `deezer.getUserData`, and `song.getSearchTrackMix` returns the
//! mix. The session token and `sid` cookie are held in a thread-local and
//! refreshed once when the gateway rejects them.
//!
//! The pure logic (title cleaning, song matching, mix mapping and cookie
//! parsing) is unit-tested on the host target; only [`similar_tracks`] reaches
//! the network.

use std::cell::RefCell;

use hearthsound_plugin::catalog_artwork_discovery_provider::exports::hearthsound::plugin::discovery::{
    SuggestedTrack, TrackSeed,
};
use hearthsound_plugin::http as client;
use hearthsound_plugin::types::{IdPair, ProviderError};

use crate::deezer;
use crate::{api, url};

/// Wall-clock budget for one gateway request, in milliseconds.
const REQUEST_TIMEOUT_MS: u32 = 10_000;

/// Base URL of Deezer's web gateway.
const GATEWAY_URL: &str = "https://www.deezer.com/ajax/gw-light.php";

/// Query of the anonymous session request.
const SESSION_QUERY: &str = "method=deezer.getUserData&input=3&api_version=1.0&api_token=";

/// Query prefix of the track-mix request; the session token is appended.
const MIX_QUERY: &str = "method=song.getSearchTrackMix&input=3&api_version=1.0&api_token=";

/// An anonymous Deezer gateway session.
#[derive(Debug, Clone)]
struct MixSession {
    /// The `checkForm` token the gateway expects as `api_token`.
    token: String,
    /// The `sid` cookie the gateway expects on the request.
    sid: String,
}

thread_local! {
    /// The last gateway session opened by this plugin instance.
    static SESSION: RefCell<Option<MixSession>> = const { RefCell::new(None) };
}

/// The outcome of one track-mix gateway request.
enum MixReply {
    /// The songs Deezer returned.
    Songs(Vec<deezer::MixSong>),
    /// The gateway rejected the session token.
    TokenRequired,
}

/// Suggests songs similar to a seed from Deezer's track mix.
///
/// # Parameters
///
/// - `base_url`: base URL of the Deezer public API.
/// - `seed`: the seed track.
/// - `limit`: maximum number of suggestions.
///
/// # Returns
///
/// The mix songs in Deezer's order, with the seed song dropped. An empty list
/// means no Deezer song matched the seed or the mix held no other songs.
///
/// # Errors
///
/// Returns the provider error of a failed lookup or gateway call.
pub(crate) fn similar_tracks(
    base_url: &str,
    seed: &TrackSeed,
    limit: u32,
) -> Result<Vec<SuggestedTrack>, ProviderError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let Some(song_id) = find_song(base_url, seed)? else {
        return Ok(Vec::new());
    };
    let mut retried = false;
    loop {
        let session = session()?;
        match request_mix(&session, song_id)? {
            MixReply::Songs(songs) => return Ok(suggested_songs(&songs, song_id, limit)),
            MixReply::TokenRequired if !retried => {
                retried = true;
                clear_session();
            }
            MixReply::TokenRequired => {
                return Err(ProviderError::Unavailable(format!(
                    "{GATEWAY_URL}: Deezer rejected the mix session token"
                )));
            }
        }
    }
}

/// Finds the Deezer song id of a seed.
///
/// A seed carrying an ISRC is looked up through `/track/isrc:{isrc}`; any
/// other seed is searched by artist and cleaned title and the first hit whose
/// artist and cleaned title match is used.
///
/// # Parameters
///
/// - `base_url`: base URL of the Deezer public API.
/// - `seed`: the seed track.
///
/// # Returns
///
/// The Deezer song id, or `None` when Deezer holds no matching song.
///
/// # Errors
///
/// Returns the provider error of a failed lookup.
fn find_song(base_url: &str, seed: &TrackSeed) -> Result<Option<u64>, ProviderError> {
    if let Some(isrc) = seed
        .ids
        .iter()
        .find(|id| id.namespace == "isrc")
        .map(|id| crate::catalog::normalize_isrc(&id.value))
        .filter(|isrc| !isrc.is_empty())
    {
        let path = format!("track/isrc:{}", url::encode_component(&isrc));
        return match api::get::<deezer::Track>(base_url, &path) {
            Ok(track) => Ok(Some(track.id)),
            Err(ProviderError::NotFound) => Ok(None),
            Err(error) => Err(error),
        };
    }
    let artist = seed.artists.first().map(String::as_str).unwrap_or("");
    let title = clean_title(&seed.title);
    if artist.trim().is_empty() || title.trim().is_empty() {
        return Ok(None);
    }
    let query = format!("{} {}", artist.trim(), title);
    let path = format!("search/track?q={}&limit=5", url::encode_component(&query));
    let page: deezer::Page<deezer::Track> = api::get(base_url, &path)?;
    Ok(page
        .data
        .iter()
        .find(|hit| same_song(seed, hit))
        .map(|hit| hit.id))
}

/// Returns the cached gateway session, opening one when none is held.
fn session() -> Result<MixSession, ProviderError> {
    if let Some(session) = cached_session() {
        return Ok(session);
    }
    let opened = fetch_session()?;
    set_session(opened.clone());
    Ok(opened)
}

/// Returns the cached gateway session, when one was opened.
fn cached_session() -> Option<MixSession> {
    SESSION.with(|slot| slot.borrow().clone())
}

/// Stores the gateway session for later calls.
fn set_session(session: MixSession) {
    SESSION.with(|slot| *slot.borrow_mut() = Some(session));
}

/// Drops the cached gateway session.
fn clear_session() {
    SESSION.with(|slot| *slot.borrow_mut() = None);
}

/// Opens an anonymous gateway session.
///
/// The response carries the `checkForm` token and sets the `sid` cookie; both
/// are required for the mix request.
///
/// # Errors
///
/// Returns the provider error of a failed request, and
/// [`ProviderError::Internal`] when the response lacks the token or cookie.
fn fetch_session() -> Result<MixSession, ProviderError> {
    let url = format!("{GATEWAY_URL}?{SESSION_QUERY}");
    let mut request = client::post_json(&url, &serde_json::json!({}))?;
    request
        .headers
        .push(("accept".to_string(), "application/json".to_string()));
    request.timeout_ms = Some(REQUEST_TIMEOUT_MS);
    let response = client::send(&request)?;
    if !client::is_success(&response) {
        return Err(client::status_error(&response));
    }
    let sid = cookie_sid(&response.headers).ok_or_else(|| {
        ProviderError::Internal("Deezer session response carried no sid cookie".to_string())
    })?;
    let value: serde_json::Value = serde_json::from_slice(&response.body)
        .map_err(|error| ProviderError::Unavailable(format!("{url}: invalid JSON: {error}")))?;
    if let Some(error) = value.get("error").filter(|error| !error_is_empty(error)) {
        return Err(ProviderError::Unavailable(format!(
            "{url}: Deezer gateway error: {error}"
        )));
    }
    let token = value
        .pointer("/results/checkForm")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| {
            ProviderError::Internal(
                "Deezer session response carried no checkForm token".to_string(),
            )
        })?
        .to_owned();
    Ok(MixSession { token, sid })
}

/// Requests the track mix of one Deezer song with an open session.
///
/// # Parameters
///
/// - `session`: the gateway session.
/// - `song_id`: the Deezer song id.
///
/// # Errors
///
/// Returns the provider error of a failed request or an unexpected response.
fn request_mix(session: &MixSession, song_id: u64) -> Result<MixReply, ProviderError> {
    let url = format!(
        "{GATEWAY_URL}?{MIX_QUERY}{}",
        url::encode_component(&session.token)
    );
    let body = serde_json::json!({
        "sng_id": song_id.to_string(),
        "start_with_input_track": false,
    });
    let mut request = client::post_json(&url, &body)?;
    request
        .headers
        .push(("accept".to_string(), "application/json".to_string()));
    request
        .headers
        .push(("cookie".to_string(), format!("sid={}", session.sid)));
    request.timeout_ms = Some(REQUEST_TIMEOUT_MS);
    let response = client::send(&request)?;
    if !client::is_success(&response) {
        return Err(client::status_error(&response));
    }
    let value: serde_json::Value = serde_json::from_slice(&response.body)
        .map_err(|error| ProviderError::Unavailable(format!("{url}: invalid JSON: {error}")))?;
    if let Some(error) = value.get("error") {
        if is_token_required(error) {
            return Ok(MixReply::TokenRequired);
        }
        if !error_is_empty(error) {
            return Err(ProviderError::Unavailable(format!(
                "{url}: Deezer gateway error: {error}"
            )));
        }
    }
    let data = value
        .pointer("/results/data")
        .cloned()
        .unwrap_or_else(|| serde_json::Value::Array(Vec::new()));
    let songs: Vec<deezer::MixSong> = serde_json::from_value(data).map_err(|error| {
        ProviderError::Internal(format!("unexpected Deezer mix response: {error}"))
    })?;
    Ok(MixReply::Songs(songs))
}

/// Reports whether a gateway error means the session token was rejected.
fn is_token_required(error: &serde_json::Value) -> bool {
    error.get("VALID_TOKEN_REQUIRED").is_some()
        || error
            .as_str()
            .is_some_and(|message| message.contains("VALID_TOKEN_REQUIRED"))
}

/// Reports whether a gateway `error` member is empty.
fn error_is_empty(error: &serde_json::Value) -> bool {
    error.is_null()
        || error.as_array().is_some_and(Vec::is_empty)
        || error.as_object().is_some_and(serde_json::Map::is_empty)
}

/// Extracts the `sid` cookie from response headers.
fn cookie_sid(headers: &[(String, String)]) -> Option<String> {
    for (name, value) in headers {
        if !name.eq_ignore_ascii_case("set-cookie") {
            continue;
        }
        for part in value.split(';') {
            if let Some(sid) = part.trim().strip_prefix("sid=") {
                let sid = sid.trim();
                if !sid.is_empty() {
                    return Some(sid.to_owned());
                }
            }
        }
    }
    None
}

/// Maps the mix songs into suggested tracks.
fn suggested_songs(songs: &[deezer::MixSong], seed_id: u64, limit: u32) -> Vec<SuggestedTrack> {
    let seed = seed_id.to_string();
    songs
        .iter()
        .filter(|song| song.sng_id.as_deref() != Some(seed.as_str()))
        .filter_map(suggested)
        .take(limit as usize)
        .collect()
}

/// Maps one mix song into a suggested track.
fn suggested(song: &deezer::MixSong) -> Option<SuggestedTrack> {
    let title = song.title.as_deref()?.trim();
    if title.is_empty() {
        return None;
    }
    let version = song.version.as_deref().map(str::trim).unwrap_or("");
    let full_title = if version.is_empty() {
        title.to_owned()
    } else {
        format!("{title} {version}")
    };
    let mut artists: Vec<String> = song
        .artists
        .iter()
        .filter_map(|artist| artist.name.as_deref())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect();
    if artists.is_empty()
        && let Some(name) = song
            .artist_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
    {
        artists.push(name.to_owned());
    }
    let album = song
        .album_title
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let duration_ms = song
        .duration
        .as_deref()
        .and_then(|value| value.trim().parse::<u32>().ok())
        .and_then(|seconds| seconds.checked_mul(1_000));
    let ids = song
        .isrc
        .as_deref()
        .map(str::trim)
        .filter(|isrc| !isrc.is_empty())
        .map(|isrc| {
            vec![IdPair {
                namespace: "isrc".to_owned(),
                value: isrc.to_ascii_uppercase(),
            }]
        })
        .unwrap_or_default();
    Some(SuggestedTrack {
        title: full_title,
        artists,
        album,
        duration_ms,
        ids,
        score: None,
    })
}

/// Reports whether a Deezer search hit is the seed song.
fn same_song(seed: &TrackSeed, hit: &deezer::Track) -> bool {
    let seed_title = fold(&clean_title(&seed.title));
    let hit_title = fold(&clean_title(&hit.title));
    if seed_title.is_empty() || seed_title != hit_title {
        return false;
    }
    let Some(seed_artist) = seed.artists.first() else {
        return false;
    };
    let Some(hit_artist) = hit.artist.as_ref().map(|artist| artist.name.as_str()) else {
        return false;
    };
    artist_names_match(seed_artist, hit_artist)
}

/// Reports whether two artist names name the same artist.
fn artist_names_match(left: &str, right: &str) -> bool {
    let left = fold(left);
    let right = fold(right);
    if left.is_empty() || right.is_empty() {
        return false;
    }
    if left == right {
        return true;
    }
    let left = format!(" {left} ");
    let right = format!(" {right} ");
    left.contains(&right) || right.contains(&left)
}

/// Folds text to lowercase alphanumeric words separated by single spaces.
fn fold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for folded in text.chars().flat_map(char::to_lowercase) {
        if folded.is_alphanumeric() {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(folded);
        } else {
            pending_space = true;
        }
    }
    out
}

/// Removes featured-artist and edition details from a title.
///
/// Deezer searches match titles loosely, so the seed and every hit are folded
/// to the plain title before they are compared. Brackets that name a featured
/// artist or an edition, a trailing edition segment after a dash, and a
/// trailing featured-artist credit are dropped.
fn clean_title(text: &str) -> String {
    let mut stripped = String::with_capacity(text.len());
    let mut chars = text.char_indices().peekable();
    while let Some((_, ch)) = chars.next() {
        let close = match ch {
            '(' => Some(')'),
            '[' => Some(']'),
            _ => None,
        };
        if let Some(close) = close {
            let content_start = chars.peek().map_or(text.len(), |(index, _)| *index);
            if let Some(offset) = text[content_start..].find(close) {
                let end = content_start + offset;
                if is_ignorable_bracket(&text[content_start..end]) {
                    while let Some(&(_, next)) = chars.peek() {
                        chars.next();
                        if next == close {
                            break;
                        }
                    }
                    continue;
                }
            }
        }
        stripped.push(ch);
    }
    if let Some(position) = stripped.rfind(" - ")
        && contains_edition_word(&stripped[position + 3..])
    {
        stripped.truncate(position);
    }
    let lower = stripped.to_ascii_lowercase();
    let mut cut: Option<usize> = None;
    for marker in [" featuring ", " feat. ", " feat ", " ft. ", " ft "] {
        if let Some(position) = lower.find(marker) {
            cut = Some(cut.map_or(position, |current| current.min(position)));
        }
    }
    if let Some(position) = cut {
        stripped.truncate(position);
    }
    stripped.trim().to_owned()
}

/// Reports whether bracket content names a featured artist or an edition.
fn is_ignorable_bracket(content: &str) -> bool {
    starts_with_credit_word(content) || contains_edition_word(content)
}

/// Reports whether text starts with a featured-artist word.
fn starts_with_credit_word(content: &str) -> bool {
    let lower = content.trim().to_ascii_lowercase();
    for word in ["featuring", "feat", "ft", "with"] {
        if let Some(rest) = lower.strip_prefix(word)
            && (rest.is_empty() || rest.starts_with([' ', '.', ',', ':', ';', '-', '(', '[']))
        {
            return true;
        }
    }
    false
}

/// Reports whether text names an edition.
fn contains_edition_word(text: &str) -> bool {
    let folded = text.to_ascii_lowercase();
    [
        "remaster",
        "deluxe",
        "edition",
        "anniversary",
        "mono",
        "stereo",
        "expanded",
        "bonus",
    ]
    .iter()
    .any(|word| folded.contains(word))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_titles_before_matching() {
        assert_eq!(clean_title("Numb (Remastered)"), "Numb");
        assert_eq!(clean_title("Money Trees (feat. Jay Rock)"), "Money Trees");
        assert_eq!(clean_title("Money Trees feat. Jay Rock"), "Money Trees");
        assert_eq!(
            clean_title("Come Together - Remastered 2009"),
            "Come Together"
        );
        assert_eq!(clean_title("Song (Live)"), "Song (Live)");
    }

    #[test]
    fn maps_mix_songs_and_drops_the_seed() {
        let songs: Vec<deezer::MixSong> = serde_json::from_str(
            r#"[
                {"SNG_ID":"67238732","SNG_TITLE":"Instant Crush","VERSION":"(feat. Julian Casablancas)","ART_NAME":"Daft Punk","ARTISTS":[{"ART_NAME":"Daft Punk"},{"ART_NAME":"Julian Casablancas"}],"ALB_TITLE":"Random Access Memories","DURATION":"337","ISRC":"USQX91300105"},
                {"SNG_ID":"2","SNG_TITLE":"No Version","VERSION":"","ART_NAME":"Fallback Artist","ARTISTS":[],"ALB_TITLE":"","DURATION":"200","ISRC":""}
            ]"#,
        )
        .unwrap();

        let mapped = suggested_songs(&songs, 2, 10);
        assert_eq!(mapped.len(), 1);
        assert_eq!(mapped[0].title, "Instant Crush (feat. Julian Casablancas)");
        assert_eq!(
            mapped[0].artists,
            vec!["Daft Punk".to_owned(), "Julian Casablancas".to_owned()]
        );
        assert_eq!(mapped[0].album.as_deref(), Some("Random Access Memories"));
        assert_eq!(mapped[0].duration_ms, Some(337_000));
        assert_eq!(mapped[0].ids.len(), 1);
        assert_eq!(mapped[0].ids[0].namespace, "isrc");
        assert_eq!(mapped[0].ids[0].value, "USQX91300105");
    }

    #[test]
    fn maps_the_artist_fallback_and_empty_version() {
        let song: deezer::MixSong = serde_json::from_str(
            r#"{"SNG_ID":"2","SNG_TITLE":"No Version","VERSION":null,"ART_NAME":"Fallback Artist","ARTISTS":[],"ALB_TITLE":"","DURATION":"200","ISRC":null}"#,
        )
        .unwrap();
        let mapped = suggested(&song).unwrap();

        assert_eq!(mapped.title, "No Version");
        assert_eq!(mapped.artists, vec!["Fallback Artist".to_owned()]);
        assert_eq!(mapped.album, None);
        assert_eq!(mapped.duration_ms, Some(200_000));
        assert!(mapped.ids.is_empty());
    }

    #[test]
    fn reads_the_sid_cookie() {
        let headers = vec![
            ("content-type".to_owned(), "application/json".to_owned()),
            (
                "set-cookie".to_owned(),
                "sid=abc123; Domain=.deezer.com; Path=/; Secure".to_owned(),
            ),
        ];
        assert_eq!(cookie_sid(&headers).as_deref(), Some("abc123"));
        assert_eq!(cookie_sid(&[]), None);
    }

    #[test]
    fn detects_a_rejected_token_and_an_empty_error() {
        let rejected: serde_json::Value =
            serde_json::from_str(r#"{"VALID_TOKEN_REQUIRED":"Invalid CSRF token"}"#).unwrap();
        assert!(is_token_required(&rejected));
        assert!(!error_is_empty(&rejected));
        assert!(error_is_empty(&serde_json::json!([])));
    }

    #[test]
    fn search_hits_match_the_cleaned_title_and_artist() {
        let seed = TrackSeed {
            title: "Money Trees (feat. Jay Rock)".to_owned(),
            artists: vec!["Kendrick Lamar".to_owned()],
            ids: Vec::new(),
        };
        let hit: deezer::Track = serde_json::from_str(
            r#"{"id":123,"title":"Money Trees (feat. Jay Rock)","artist":{"id":1,"name":"Kendrick Lamar"}}"#,
        )
        .unwrap();
        assert!(same_song(&seed, &hit));

        let wrong: deezer::Track = serde_json::from_str(
            r#"{"id":124,"title":"Money Trees","artist":{"id":2,"name":"Other Artist"}}"#,
        )
        .unwrap();
        assert!(!same_song(&seed, &wrong));
    }
}
