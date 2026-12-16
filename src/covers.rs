use reqwest::{blocking::Client, Url};
use std::{
    collections::HashMap,
    io::Read,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

// Check the addresses returned to the connector itself. A separate preflight
// lookup would allow DNS to change between validation and connection.
struct ProviderDns;

fn public_address(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip.to_canonical() {
        IpAddr::V4(v) => {
            let [a, b, c, _] = v.octets();
            !v.is_private()
                && !v.is_loopback()
                && !v.is_link_local()
                && !v.is_documentation()
                && a != 0
                && a < 224
                && !matches!(
                    (a, b, c),
                    (100, 64..=127, _) | (192, 0, 0) | (192, 88, 99) | (198, 18..=19, _)
                )
        }
        IpAddr::V6(v) => {
            let [a, b, ..] = v.segments();
            (0x2000..=0x3fff).contains(&a)
                && a != 0x2002
                && !matches!((a, b), (0x2001, 0..=0x1ff | 0xdb8) | (0x3fff, 0..=0xfff))
        }
    }
}

impl reqwest::dns::Resolve for ProviderDns {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let addresses = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|addr| public_address(addr.ip()))
                .take(32)
                .collect::<Vec<_>>();
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

fn provider(host: &str) -> bool {
    matches!(
        host,
        "ws.audioscrobbler.com"
            | "itunes.apple.com"
            | "api.deezer.com"
            | "musicbrainz.org"
            | "coverartarchive.org"
    )
}

pub struct Provider {
    http: Client,
    #[cfg(test)]
    fixture: Option<std::collections::VecDeque<serde_json::Value>>,
    next: HashMap<String, Instant>,
    pub generation: u64,
    latest: Arc<AtomicU64>,
}

impl Provider {
    pub fn new(latest: Arc<AtomicU64>) -> Option<Self> {
        let http = Client::builder()
            .https_only(true)
            .dns_resolver(Arc::new(ProviderDns))
            .timeout(Duration::from_secs(8))
            .connect_timeout(Duration::from_secs(3))
            .user_agent(concat!(
                "music-discord-rpc/",
                env!("CARGO_PKG_VERSION"),
                " (https://github.com/patryk-ku/music-discord-rpc)"
            ))
            .redirect(reqwest::redirect::Policy::custom(|a| {
                if redirect_allowed(a.previous(), a.url()) {
                    a.follow()
                } else {
                    a.stop()
                }
            }))
            .referer(false)
            .build()
            .ok()?;
        Some(Self {
            http,
            #[cfg(test)]
            fixture: None,
            next: HashMap::new(),
            generation: 0,
            latest,
        })
    }

    fn json(&mut self, url: String) -> Option<serde_json::Value> {
        #[cfg(test)]
        if let Some(data) = &mut self.fixture {
            return data.pop_front();
        }
        let url = Url::parse(&url).ok()?;
        let host = url.host_str()?.to_owned();
        if !provider(&host) || !clean_https(&url) || url.as_str().len() > 32768 {
            return None;
        }
        if let Some(&at) = self.next.get(&host) {
            if at.saturating_duration_since(Instant::now()) > Duration::from_secs(4) {
                return None;
            }
            while Instant::now() < at {
                if self.cancelled() {
                    return None;
                }
                std::thread::park_timeout(at.saturating_duration_since(Instant::now()));
            }
        }
        if self.cancelled() {
            return None;
        }
        let gap = match host.as_str() {
            "itunes.apple.com" => 3100,
            "musicbrainz.org" => 1100,
            _ => 500,
        };
        self.next
            .insert(host.clone(), Instant::now() + Duration::from_millis(gap));
        let deadline = Instant::now() + Duration::from_secs(8);
        let res = self.http.get(url).send().ok()?;
        if !res.status().is_success() {
            if matches!(res.status().as_u16(), 429 | 503)
                || res.headers().contains_key("retry-after")
            {
                let secs = res
                    .headers()
                    .get("retry-after")
                    .and_then(|h| h.to_str().ok()?.parse::<u64>().ok())
                    .unwrap_or(60);
                self.next.insert(
                    host,
                    Instant::now() + Duration::from_secs(secs.clamp(5, 86400)),
                );
            }
            return None;
        }
        bounded_json(res, deadline)
    }
    fn cancelled(&self) -> bool {
        self.latest.load(Ordering::Relaxed) != self.generation
    }
}

fn bounded_json(mut input: impl Read, deadline: Instant) -> Option<serde_json::Value> {
    const LIMIT: usize = 1024 * 1024;
    let mut data = Vec::new();
    let mut buf = [0; 8192];
    loop {
        let n = input.read(&mut buf).ok()?;
        if Instant::now() > deadline || data.len() + n > LIMIT {
            return None;
        }
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n]);
    }
    serde_json::from_slice(&data).ok()
}

fn domain(host: &str, base: &str) -> bool {
    host == base || host.strip_suffix(base).is_some_and(|s| s.ends_with('.'))
}

fn redirect_allowed(previous: &[Url], target: &Url) -> bool {
    let Some(origin) = previous.first().and_then(Url::host_str) else {
        return false;
    };
    let host = target.host_str().unwrap_or_default();
    let archive = origin == "coverartarchive.org" && domain(host, "archive.org");
    provider(origin)
        && previous.len() < 3
        && target.as_str().len() <= 32768
        && clean_https(target)
        && (origin == host || archive)
}

fn clean_https(url: &Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url.fragment().is_none()
}

// Only publish recognized public CDN URLs. Treat cache entries as untrusted too.
pub fn public_image(raw: &str) -> Option<String> {
    if raw.len() > 2048 {
        return None;
    }
    let mut url = Url::parse(raw).ok()?;
    let host = url.host_str()?;
    if ![
        "lastfm.freetls.fastly.net",
        "lastfm-img2.akamaized.net",
        "mzstatic.com",
        "dzcdn.net",
        "deezer.com",
        "coverartarchive.org",
        "archive.org",
        "scdn.co",
        "ytimg.com",
        "ggpht.com",
        "googleusercontent.com",
    ]
    .iter()
    .any(|base| domain(host, base))
    {
        return None;
    }
    if url.scheme() == "http" {
        url.set_scheme("https").ok()?;
    }
    (clean_https(&url) && url.query().is_none()).then(|| url.to_string())
}

pub fn public_media(raw: &str) -> Option<String> {
    if raw.len() > 256 {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    if !clean_https(&url) {
        return None;
    }
    let parts: Vec<_> = url.path_segments()?.collect();
    let id = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    match (url.host_str()?, parts.as_slice()) {
        ("www.youtube.com" | "music.youtube.com" | "youtube.com", ["watch"]) => {
            let video = url.query()?.strip_prefix("v=")?;
            if !id(video) {
                return None;
            }
        }
        ("youtu.be", [video]) if id(video) && url.query().is_none() => {}
        ("open.spotify.com", ["track" | "episode", track])
            if id(track) && url.query().is_none() => {}
        _ => return None,
    }
    Some(url.into())
}

/// Helper function to normalize strings for comparison (lowercased, trimmed, trailing dots removed).
fn normalize(s: &str) -> String {
    s.trim()
        .trim_end_matches('.')
        .trim_end_matches('-')
        .trim()
        .to_lowercase()
}

/// Check if two strings match (exact, starts_with, or contains for strings of length >= 3).
fn fuzzy_match(candidate: &str, query: &str) -> bool {
    let c = normalize(candidate);
    let q = normalize(query);

    if c.is_empty() || q.is_empty() {
        return false;
    }

    if c == q {
        return true;
    }

    if q.len() >= 3 && (c.contains(&q) || q.contains(&c)) {
        return true;
    }

    false
}

/// Fetch album cover from Last.fm API.
fn get_cover_url_lastfm(
    client: &mut Provider,
    artist: &str,
    album: &mut String,
    track_title: &str,
    lastfm_api_key: &str,
) -> Option<String> {
    if lastfm_api_key.trim().is_empty() {
        return None;
    }

    let is_unknown_album = album.as_str() == "Unknown Album";
    let request_url = if is_unknown_album {
        if track_title.trim().is_empty() {
            return None;
        }
        format!(
            "https://ws.audioscrobbler.com/2.0/?method=track.getInfo&api_key={}&artist={}&track={}&autocorrect=1&format=json",
            url_escape::encode_component(lastfm_api_key),
            url_escape::encode_component(artist),
            url_escape::encode_component(track_title)
        )
    } else {
        format!(
            "https://ws.audioscrobbler.com/2.0/?method=album.getinfo&api_key={}&artist={}&album={}&autocorrect=0&format=json",
            url_escape::encode_component(lastfm_api_key),
            url_escape::encode_component(artist),
            url_escape::encode_component(album)
        )
    };

    let data = client.json(request_url)?;

    let (url, resolved_album) = if is_unknown_album {
        let img = data["track"]["album"]["image"][3]["#text"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let alb = data["track"]["album"]["title"]
            .as_str()
            .map(|s| s.to_string());
        (img, alb)
    } else {
        let img = data["album"]["image"][3]["#text"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        (img, None)
    };

    if let Some(new_album) = resolved_album {
        if !new_album.trim().is_empty() && new_album != "Unknown Album" {
            *album = new_album;
        }
    }

    if !url.is_empty() && url.len() > 5 {
        return public_image(&url);
    }

    None
}

/// Fetch album cover and name from iTunes Search API.
fn get_cover_url_itunes(
    client: &mut Provider,
    artist: &str,
    track_title: &str,
    album_out: &mut String,
) -> Option<String> {
    let term = format!("{} {}", artist.trim(), track_title.trim());
    let request_url = format!(
        "https://itunes.apple.com/search?term={}&entity=song&limit=5",
        url_escape::encode_component(&term)
    );

    let data = client.json(request_url)?;
    let results = data["results"].as_array()?;

    for r in results {
        let r_art = r["artistName"].as_str().unwrap_or_default();
        let r_trk = r["trackName"].as_str().unwrap_or_default();

        let art_match = fuzzy_match(r_art, artist);
        let trk_match = fuzzy_match(r_trk, track_title);

        if art_match && trk_match {
            if let Some(col_name) = r["collectionName"].as_str() {
                if !col_name.is_empty() && album_out.as_str() == "Unknown Album" {
                    *album_out = col_name.to_string();
                }
            }
            if let Some(art_url) = r["artworkUrl100"].as_str() {
                let high_res = art_url.replace("100x100bb", "512x512bb");

                return public_image(&high_res);
            }
        }
    }

    None
}

/// Fetch album cover and name from Deezer API.
fn get_cover_url_deezer(
    client: &mut Provider,
    artist: &str,
    track_title: &str,
    album_out: &mut String,
) -> Option<String> {
    let term = format!("{} {}", artist.trim(), track_title.trim());
    let request_url = format!(
        "https://api.deezer.com/search?q={}",
        url_escape::encode_component(&term)
    );

    let data = client.json(request_url)?;
    let results = data["data"].as_array()?;

    for r in results {
        let r_art = r["artist"]["name"].as_str().unwrap_or_default();
        let r_trk = r["title"].as_str().unwrap_or_default();

        let art_match = fuzzy_match(r_art, artist);
        let trk_match = fuzzy_match(r_trk, track_title);

        if art_match && trk_match {
            if let Some(col_name) = r["album"]["title"].as_str() {
                if !col_name.is_empty() && album_out.as_str() == "Unknown Album" {
                    *album_out = col_name.to_string();
                }
            }
            if let Some(art_url) = r["album"]["cover_big"].as_str() {
                return public_image(art_url);
            }
        }
    }

    None
}

/// Fetch album cover and name from MusicBrainz / Cover Art Archive API.
fn get_cover_url_musicbrainz(
    client: &mut Provider,
    artist: &str,
    track_title: &str,
    album: &mut String,
) -> Option<String> {
    let is_unknown_album = album.as_str() == "Unknown Album";
    let request_url = if is_unknown_album {
        if track_title.trim().is_empty() {
            return None;
        }
        format!(
            "https://musicbrainz.org/ws/2/recording/?query=recording:\"{}\" AND artist:\"{}\"&fmt=json&limit=5",
            url_escape::encode_component(track_title),
            url_escape::encode_component(artist)
        )
    } else {
        format!(
            "https://musicbrainz.org/ws/2/release/?query=artist:\"{}\" AND release:\"{}\"&fmt=json&limit=1",
            url_escape::encode_component(artist),
            url_escape::encode_component(album)
        )
    };

    let data = client.json(request_url)?;

    let (mbid, resolved_album) = if is_unknown_album {
        let mut found_id = String::new();
        let mut found_title = None;

        if let Some(recordings) = data["recordings"].as_array() {
            for rec in recordings {
                let rec_title = rec["title"].as_str().unwrap_or_default();
                let artist_match = rec["artist-credit"]
                    .as_array()
                    .map(|credits| {
                        credits.iter().any(|c| {
                            let name = c["name"].as_str().unwrap_or_default();
                            fuzzy_match(name, artist)
                        })
                    })
                    .unwrap_or(false);

                let title_match = fuzzy_match(rec_title, track_title);

                if artist_match && title_match {
                    if let Some(releases) = rec["releases"].as_array() {
                        if let Some(rel) = releases.first() {
                            if let Some(id) = rel["id"].as_str() {
                                found_id = id.to_string();
                                found_title = rel["title"].as_str().map(|s| s.to_string());
                                break;
                            }
                        }
                    }
                }
            }
        }
        (found_id, found_title)
    } else {
        let id = data["releases"][0]["id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        (id, None)
    };

    if let Some(new_album) = resolved_album {
        if !new_album.trim().is_empty() && new_album != "Unknown Album" {
            *album = new_album;
        }
    }

    if mbid.len() > 5 && mbid.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        let ca_url = format!("https://coverartarchive.org/release/{}/", mbid);
        if let Some(ca_data) = client.json(ca_url) {
            if let Some(url) = ca_data["images"][0]["thumbnails"]["small"].as_str() {
                return public_image(url);
            }
        }
    }

    None
}

/// Fetch user avatar from Last.fm API.
pub fn get_lastfm_avatar(client: &mut Provider, username: &str, lastfm_api_key: &str) -> String {
    if username.trim().is_empty() || lastfm_api_key.trim().is_empty() {
        return String::new();
    }

    let request_url = format!(
        "https://ws.audioscrobbler.com/2.0/?method=user.getinfo&api_key={}&user={}&format=json",
        url_escape::encode_component(lastfm_api_key),
        url_escape::encode_component(username)
    );

    if let Some(data) = client.json(request_url) {
        if let Some(url) = data["user"]["image"][3]["#text"].as_str() {
            if !url.is_empty() && url.len() > 15 {
                return public_image(url).unwrap_or_default();
            }
        }
    }

    String::new()
}

pub fn fetch_cover(
    client: &mut Provider,
    media_info_album: &mut String,
    artist: &str,
    track_title: &str,
    lastfm_api_key: &str,
    disable_musicbrainz: bool,
) -> Option<String> {
    let mut resolved_cover = None;
    // 2. Try Last.fm
    if !lastfm_api_key.trim().is_empty() {
        resolved_cover = get_cover_url_lastfm(
            client,
            artist,
            media_info_album,
            track_title,
            lastfm_api_key,
        );

        // Apple Music fallback: try stripping " - EP" and " - Single"
        if resolved_cover.is_none() {
            let album_name = media_info_album.trim();
            let suffix_len = if album_name.ends_with(" - EP") {
                Some(5)
            } else if album_name.ends_with(" - Single") {
                Some(9)
            } else {
                None
            };

            if let Some(len) = suffix_len {
                let mut stripped_copy = album_name[..album_name.len() - len].trim().to_string();

                resolved_cover = get_cover_url_lastfm(
                    client,
                    artist,
                    &mut stripped_copy,
                    track_title,
                    lastfm_api_key,
                );
                if resolved_cover.is_some() {
                    *media_info_album = stripped_copy;
                }
            }
        }
    }

    // 3. Try iTunes
    if resolved_cover.is_none() {
        resolved_cover = get_cover_url_itunes(client, artist, track_title, media_info_album);
    }

    // 4. Try Deezer
    if resolved_cover.is_none() {
        resolved_cover = get_cover_url_deezer(client, artist, track_title, media_info_album);
    }

    // 5. Try MusicBrainz
    if resolved_cover.is_none() && !disable_musicbrainz {
        resolved_cover = get_cover_url_musicbrainz(client, artist, track_title, media_info_album);
    }

    if media_info_album.contains("://") {
        *media_info_album = "Unknown Album".into();
    }
    resolved_cover
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "live provider network request"]
    fn test_itunes_cover_lookup() {
        let mut client = Provider::new(Default::default()).unwrap();
        let mut album = String::from("Unknown Album");
        let result = get_cover_url_itunes(&mut client, "Queen", "Bohemian Rhapsody", &mut album);

        assert!(
            result.is_some(),
            "iTunes should find Queen - Bohemian Rhapsody"
        );
        let url = result.unwrap();
        assert!(url.starts_with("http"), "Cover URL must be valid HTTP(S)");
        assert!(
            url.contains("512x512bb"),
            "Artwork URL should be upgraded to 512x512"
        );
        assert_ne!(
            album, "Unknown Album",
            "Album name should be resolved from iTunes"
        );
    }

    #[test]
    #[ignore = "live provider network request"]
    fn test_deezer_cover_lookup() {
        let mut client = Provider::new(Default::default()).unwrap();
        let mut album = String::from("Unknown Album");
        let result = get_cover_url_deezer(&mut client, "Daft Punk", "Get Lucky", &mut album);

        assert!(result.is_some(), "Deezer should find Daft Punk - Get Lucky");
        let url = result.unwrap();
        assert!(url.starts_with("http"), "Cover URL must be valid HTTP(S)");
    }

    #[test]
    #[ignore = "live provider network request"]
    fn test_musicbrainz_cover_lookup() {
        let mut client = Provider::new(Default::default()).unwrap();
        let mut album = String::from("Nevermind");
        let result = get_cover_url_musicbrainz(
            &mut client,
            "Nirvana",
            "Smells Like Teen Spirit",
            &mut album,
        );

        assert!(
            result.is_some(),
            "MusicBrainz should find Nirvana - Nevermind"
        );
        let url = result.unwrap();
        assert!(url.starts_with("http"), "Cover URL must be valid HTTP(S)");
    }

    #[test]
    #[ignore = "live provider network request"]
    fn test_lastfm_cover_lookup_if_key_present() {
        let api_key = std::env::var("LASTFM_API_KEY").unwrap_or_default();

        if api_key.trim().is_empty() {
            println!("Skipping Last.fm test: LASTFM_API_KEY is not set.");
            return;
        }

        let mut client = Provider::new(Default::default()).unwrap();
        let mut album = String::from("A Night at the Opera");
        let result = get_cover_url_lastfm(
            &mut client,
            "Queen",
            &mut album,
            "Bohemian Rhapsody",
            &api_key,
        );

        assert!(
            result.is_some(),
            "Last.fm should find Queen - A Night at the Opera"
        );
        let url = result.unwrap();
        assert!(url.starts_with("http"), "Last.fm URL must be valid HTTP(S)");
    }
}

#[cfg(test)]
mod offline {
    use super::*;
    use serde_json::json;
    #[test]
    fn resolver_excludes_non_public_addresses() {
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "169.254.169.254",
            "100.64.0.1",
            "::1",
            "::ffff:127.0.0.1",
            "fc00::1",
            "fe80::1",
            "2001:db8::1",
            "2002:7f00:1::",
        ] {
            assert!(!public_address(ip.parse().unwrap()));
        }
        for ip in ["1.1.1.1", "2606:4700:4700::1111"] {
            assert!(public_address(ip.parse().unwrap()));
        }
    }
    #[test]
    fn private_authenticated_and_signed_urls_are_rejected() {
        for url in [
            "file:///tmp/audio",
            "https://localhost/a",
            "https://127.0.0.1/a",
            "https://[::1]/a",
            "https://i.scdn.co.evil.example/image",
            "https://user:pass@i.scdn.co/image",
            "https://i.scdn.co/image?token=x",
            "https://youtu.be/id#token",
            "https://www.youtube.com/watch?v=abc&auth=secret",
            "https://internal.example.com/a",
        ] {
            assert!(public_media(url).is_none() && public_image(url).is_none());
        }
        assert!(public_media("https://www.youtube.com/watch?v=abc").is_some());
        assert_eq!(
            public_image("http://coverartarchive.org/release/1/front").unwrap(),
            "https://coverartarchive.org/release/1/front"
        );
    }
    #[test]
    fn redirects_reject_downgrades_and_cross_origin_credentials() {
        let parse = |s| Url::parse(s).unwrap();
        let start = parse("https://ws.audioscrobbler.com");
        for target in [
            "http://ws.audioscrobbler.com",
            "https://127.0.0.1/",
            "https://ws.audioscrobbler.com.example",
            "https://user:pass@ws.audioscrobbler.com",
        ] {
            assert!(!redirect_allowed(
                std::slice::from_ref(&start),
                &parse(target)
            ));
        }
        assert!(redirect_allowed(
            &[parse("https://coverartarchive.org")],
            &parse("https://archive.org/test")
        ));
        assert!(!redirect_allowed(&vec![start.clone(); 3], &start));
    }

    #[test]
    fn oversized_json_is_rejected() {
        let deadline = Instant::now() + Duration::from_secs(10);
        assert!(bounded_json(&b"{}"[..], deadline).is_some());
        assert!(bounded_json(&b"{}"[..], Instant::now() - Duration::from_secs(1)).is_none());
        let mut body = b"{}".to_vec();
        body.resize(1024 * 1024 + 1, b' ');
        assert!(bounded_json(&body[..], deadline).is_none());
    }
    #[test]
    fn provider_priority_and_album_resolution() {
        let mut client = Provider::new(Default::default()).unwrap();
        let last = "https://lastfm.freetls.fastly.net/a.jpg";
        let apple = "https://is1-ssl.mzstatic.com/100x100bb.jpg";
        let deezer = "https://cdn-images.dzcdn.net/a.jpg";
        let archive = "https://coverartarchive.org/a.jpg";
        let responses = [
            json!({"track":{"album":{"title":"音楽","image":[{},{},{},{"#text":last}]}}}),
            json!({"results":[{"artistName":"தமிழ்","trackName":"A","collectionName":"音楽","artworkUrl100":apple}]}),
            json!({"data":[{"artist":{"name":"தமிழ்"},"title":"A","album":{"title":"音楽","cover_big":deezer}}]}),
            json!({"recordings":[{"title":"A","artist-credit":[{"name":"தமிழ்"}],"releases":[{"id":"abcdef","title":"音楽"}]}]}),
            json!({"images":[{"thumbnails":{"small":archive}}]}),
        ];
        for (i, expected) in [
            last,
            "https://is1-ssl.mzstatic.com/512x512bb.jpg",
            deezer,
            archive,
        ]
        .iter()
        .enumerate()
        {
            let mut data = responses.clone();
            data[..i].fill(json!({}));
            client.fixture = Some(data.into());
            let mut album = "Unknown Album".to_string();
            assert_eq!(
                fetch_cover(&mut client, &mut album, "தமிழ்", "A", "test", false).as_deref(),
                Some(*expected)
            );
            assert_eq!(album, "音楽");
        }
    }
}
