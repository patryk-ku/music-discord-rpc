use artwork::{Track, Worker};
use platform::MediaInfo;
use std::{
    env,
    path::PathBuf,
    time::{Duration, Instant, SystemTime},
};
mod artwork;
mod config_editor;
mod covers;
mod platform;
mod presence;
mod rpc;
mod settings;
mod utils;
mod wake;
fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Set home path, If $HOME is not set, do not write or read anything from the user's disk
    let (home_exists, home_dir) = match env::var("HOME").or_else(|_| env::var("USERPROFILE")) {
        Ok(val) => (true, PathBuf::from(val)),
        Err(_) => (false, PathBuf::from("/")),
    };

    let settings = settings::load_settings();

    #[cfg(target_os = "windows")]
    if settings.background {
        platform::detach_console();
    }

    // Exec subcommands
    #[cfg(target_os = "linux")]
    match settings.suboptions.command.as_ref() {
        Some(settings::Commands::Enable { xdg }) => {
            if *xdg {
                platform::add_xdg_autostart()
            } else {
                platform::enable_service()
            }
        }
        Some(settings::Commands::Disable { xdg }) => {
            if *xdg {
                platform::remove_xdg_autostart()
            } else {
                platform::disable_service()
            }
        }
        Some(settings::Commands::Restart {}) => platform::restart_service(),
        Some(settings::Commands::Config {}) => config_editor::setup(),
        None => {}
    }
    #[cfg(target_os = "macos")]
    match settings.suboptions.command.as_ref() {
        Some(_) => {
            println!("Subcommands to manage the daemon are not available on macOS.");
            println!(
                "Check: https://github.com/patryk-ku/music-discord-rpc?tab=readme-ov-file#macos-3"
            );
            std::process::exit(0);
        }
        None => {}
    }
    #[cfg(target_os = "windows")]
    match settings.suboptions.command.as_ref() {
        Some(settings::Commands::Enable { .. }) => platform::enable_autostart(),
        Some(settings::Commands::Disable { .. }) => platform::disable_autostart(),
        Some(settings::Commands::Config {}) => config_editor::setup(),
        Some(settings::Commands::Restart {}) => platform::restart_process(),
        None => {}
    }

    // List available players and exit
    if settings.list_players {
        #[cfg(target_os = "linux")]
        match mpris::PlayerFinder::new()
            .map_err(|_| ())
            .and_then(|player| player.find_all().map_err(|_| ()))
        {
            Ok(player_list) => {
                let players: Vec<String> = player_list
                    .into_iter()
                    .filter(|p| p.bus_name() != "org.mpris.MediaPlayer2.playerctld")
                    .map(|p| p.identity().to_string())
                    .filter(|id| !id.contains("://") && !id.chars().any(char::is_control))
                    .collect();
                print_available_players(&players, Some("MPRIS"));
            }
            Err(_) => {
                println!("Could not find any player with MPRIS support.");
            }
        }

        #[cfg(target_os = "macos")]
        {
            println!("");
            println!("Displaying the list of players is not supported on macOS.");
            println!("However, it's possible to show the name of the currently detected player.");

            match platform::get_currently_playing() {
                Ok(player) => {
                    println!("Player name: {}", player.player_id);
                    println!("");
                    println!(
                            "You can use this name together with the -a flag to add this player to the allowlist:"
                        );
                    println!(r#" music-discord-rpc -a "{}""#, player.player_id);
                    println!("");
                    println!("You can use the -a argument multiple times to add more than one player to the allowlist:");
                    println!(
                        r#" music-discord-rpc -a "{}" -a "Second Player" -a "Any other player""#,
                        player.player_id
                    );
                }
                Err(_) => {
                    println!("No player detected.");
                }
            }
        }

        #[cfg(target_os = "windows")]
        match platform::get_available_players() {
            Ok(player_list) => print_available_players(&player_list, None),
            Err(e) => {
                println!("Could not find any active player: {}", e);
            }
        }

        return Ok(());
    }

    // Set cache path
    let cache_dir = match env::var("XDG_CACHE_HOME") {
        Ok(xgd_cache_home) => PathBuf::from(xgd_cache_home).join("music-discord-rpc"),
        Err(_) => {
            #[cfg(target_os = "windows")]
            if let Some(local_appdata) = env::var_os("LOCALAPPDATA") {
                PathBuf::from(local_appdata).join("music-discord-rpc")
            } else {
                home_dir.join(".cache/music-discord-rpc")
            }
            #[cfg(not(target_os = "windows"))]
            home_dir.join(".cache/music-discord-rpc")
        }
    };

    let interval = Duration::from_secs(settings.interval.unwrap_or(10).clamp(1, 86400));
    let cache = (home_exists && !settings.disable_cache).then(|| cache_dir.join("album_cache.db"));
    let wake = wake::Wake::new()?;
    let worker = (!settings.get_player_id).then(|| Worker::new(cache, &settings, wake.clone()));
    let mut state = State::default();
    let mut discord = rpc::Discord::new(settings.debug_log);
    #[cfg(target_os = "linux")]
    let events = platform::watch(settings.debug_log, wake.clone());
    #[cfg(target_os = "linux")]
    let mut reader = platform::Reader::default();
    #[cfg(target_os = "linux")]
    let mut gap = platform::Gap::default();
    #[cfg(target_os = "linux")]
    let mut holding = false;
    let mut poll = Instant::now();
    loop {
        discord.check();
        let now = Instant::now();
        #[cfg(target_os = "linux")]
        let deadline = events.lock().unwrap().deadline();
        #[cfg(not(target_os = "linux"))]
        let deadline: Option<Instant> = None;
        if let Some(at) = deadline.filter(|at| *at > now) {
            debug_log!(
                settings.debug_log,
                "Debouncing player events for {} ms",
                (at - now).as_millis()
            );
            discord.wait(&wake, at);
            continue;
        }
        if now >= poll || deadline.is_some() {
            #[cfg(target_os = "linux")]
            let (seek, refresh) = {
                let mut e = events.lock().unwrap();
                let refresh = now >= poll || e.owners_changed;
                (e.take(), refresh)
            };
            #[cfg(target_os = "linux")]
            let media = reader.read(&settings.allowlist, seek, refresh, state.media.as_ref());
            #[cfg(target_os = "macos")]
            let media = platform::get_currently_playing().ok().filter(|m| {
                settings.allowlist.is_empty() || settings.allowlist.contains(&m.player_id)
            });
            #[cfg(target_os = "windows")]
            let media = platform::get_currently_playing(
                &settings.allowlist,
                !settings.allowlist.is_empty(),
            )
            .ok();
            if settings.get_player_id {
                if let Some(m) = media.filter(|m| !m.player_id.contains("://")) {
                    println!(
                        "player_id: {}",
                        utils::sanitize_name(&presence::player_name(&m))
                    );
                    return Ok(());
                }
                discord.wait(&wake, Instant::now() + interval);
                continue;
            }
            #[cfg(target_os = "linux")]
            {
                let retry = gap.hold(
                    state.media.as_ref(),
                    media.as_ref(),
                    settings.only_when_playing,
                    Instant::now(),
                );
                holding = retry.is_some();
                if let Some(deadline) = retry {
                    debug_log!(
                        settings.debug_log,
                        "Holding activity during temporary metadata gap"
                    );
                    poll = deadline;
                    continue;
                }
            }
            let media =
                media.filter(|m| m.valid() && (!settings.only_when_playing || m.is_playing));
            debug_log!(
                settings.debug_log,
                "Metadata accepted (active={})",
                media.is_some()
            );
            if state.observe(
                media,
                Instant::now(),
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
            ) {
                state.cover = worker
                    .as_ref()
                    .and_then(|w| w.change(state.generation, state.track.as_ref()));
            }
            if now >= poll {
                poll = Instant::now() + interval;
            }
        }
        #[cfg(target_os = "linux")]
        if holding {
            discord.wait(&wake, poll);
            continue;
        }
        if let Some(worker) = &worker {
            for result in worker.results.try_iter() {
                state.apply(result);
            }
            if state.cover.is_none() {
                state.cover = state.track.as_ref().and_then(|track| worker.cached(track));
            }
        }
        #[cfg(target_os = "linux")]
        if events.lock().unwrap().deadline().is_some() {
            continue;
        }
        let payload = state.media.as_ref().map(|m| {
            presence::render(
                &settings,
                m,
                state.start,
                state.cover.as_deref(),
                state.resolved.as_deref(),
                &state.avatar,
            )
        });
        let until = discord
            .update(payload, state.revision)
            .map_or(poll, |at| at.min(poll));
        discord.wait(&wake, until);
    }
}

#[derive(Default)]
struct State {
    track: Option<Track>,
    generation: u64,
    revision: u64,
    media: Option<MediaInfo>,
    anchor: Option<(Instant, u64)>,
    start: u64,
    cover: Option<String>,
    resolved: Option<String>,
    avatar: String,
}

impl State {
    fn observe(&mut self, mut media: Option<MediaInfo>, now: Instant, unix: u64) -> bool {
        // Some players copy the stream URL into the title or artist fields.
        if let Some(m) = &mut media {
            for (field, fallback) in [
                (&mut m.title, "Unknown Title"),
                (&mut m.artist, "Unknown Artist"),
                (&mut m.album, "Unknown Album"),
                (&mut m.album_artist, "Unknown Artist"),
                (&mut m.player_id, "Player"),
            ] {
                if field.contains("://") {
                    *field = fallback.into();
                }
                if field.len() > 4096 {
                    *field = utils::trim_to_max_bytes(std::mem::take(field), 4096);
                }
            }
        }
        let previous_start = self.start;
        let track = media.as_ref().map(Track::from);
        let changed = self.track != track;
        if changed {
            self.generation = self.generation.wrapping_add(1);
            self.track = track;
            self.cover = None;
            self.resolved = None;
        }
        if let Some(m) = &mut media {
            m.url = covers::public_media(&m.url).unwrap_or_default();
            m.art_url = covers::public_image(&m.art_url).unwrap_or_default();
            let status_changed = self.media.as_ref().is_none_or(|old| {
                old.is_playing != m.is_playing || old.is_track_position != m.is_track_position
            });
            // Ignore players that report a frozen position (often always zero).
            // An explicit Seeked still takes precedence over this heuristic.
            let moved = self
                .media
                .as_ref()
                .is_some_and(|old| old.position != m.position);
            let drift = moved
                && self.anchor.is_some_and(|(at, pos)| {
                    let elapsed = if m.is_playing {
                        now.duration_since(at).as_secs()
                    } else {
                        0
                    };
                    pos.saturating_add(elapsed).abs_diff(m.position) > 1
                });
            #[cfg(target_os = "linux")]
            let explicit_seek = m.seeked;
            #[cfg(not(target_os = "linux"))]
            let explicit_seek = false;
            if changed || status_changed || explicit_seek || (m.is_track_position && drift) {
                self.anchor = Some((now, m.position));
                self.start = unix.saturating_sub(m.position);
            }
        }
        // Artwork results never advance this counter. A fresh playback
        // revision can use slots reserved for non-cosmetic updates.
        if changed
            || self
                .media
                .as_ref()
                .zip(media.as_ref())
                .is_some_and(|(old, new)| {
                    old.is_playing != new.is_playing
                        || old.duration != new.duration
                        || old.is_track_position != new.is_track_position
                        || old.url != new.url
                })
            || previous_start != self.start
        {
            self.revision = self.revision.wrapping_add(1);
        }
        self.media = media;
        changed
    }

    fn apply(&mut self, result: artwork::Result) {
        match result {
            artwork::Result::Avatar(url) => self.avatar = url,
            artwork::Result::Cover(request, album, url)
                if request.generation == self.generation
                    && self.track.as_ref() == Some(&request.track) =>
            {
                self.cover = url;
                self.resolved = Some(album);
            }
            _ => {}
        }
    }
}
fn print_available_players(players: &[String], subtitle: Option<&str>) {
    if players.is_empty() {
        if let Some(sub) = subtitle {
            println!("Could not find any player with {} support.", sub);
        } else {
            println!("Could not find any active player.");
        }
        return;
    }

    println!();
    println!("────────────────────────────────────────────────────");
    if let Some(sub) = subtitle {
        println!("List of available music players with {} support:", sub);
    } else {
        println!("List of available music players:");
    }
    for player_name in players {
        println!(" * {}", player_name);
    }
    println!();
    println!("Use the name to choose from which source the script should take data for the Discord status.");
    println!("Usage instructions:");
    println!();
    println!(r#" music-discord-rpc -a "{}""#, players[0]);
    println!();
    println!(
        "You can use the -a argument multiple times to add more than one player to the allowlist:"
    );
    println!();
    println!(
        r#" music-discord-rpc -a "{}" -a "Second Player" -a "Any other player""#,
        players[0]
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use artwork::{Request, Result::Cover};
    use clap::Parser;
    fn song(title: &str) -> MediaInfo {
        MediaInfo {
            title: title.into(),
            artist: "இசை".into(),
            album_artist: "இசை".into(),
            album: "音楽".into(),
            player_id: "Player".into(),
            duration: 300,
            position: 20,
            is_playing: true,
            is_track_position: true,
            ..Default::default()
        }
    }
    fn request(s: &State) -> Request {
        Request {
            generation: s.generation,
            track: s.track.clone().unwrap(),
        }
    }
    fn render(s: &State) -> serde_json::Value {
        let settings = settings::Cli::parse_from(["rpc", "-b", "mprisUrl"]);
        serde_json::to_value(presence::render(
            &settings,
            s.media.as_ref().unwrap(),
            s.start,
            s.cover.as_deref(),
            s.resolved.as_deref(),
            "",
        ))
        .unwrap()
    }
    #[test]
    fn rapid_switch_and_return_rejects_delayed_artwork() {
        let mut s = State::default();
        let t = Instant::now();
        s.observe(Some(song("A")), t, 100);
        let old = request(&s);
        s.observe(Some(song("B")), t, 100);
        let mut wrong = request(&s);
        s.observe(Some(song("A")), t, 100);
        wrong.generation = s.generation;
        for job in [old, wrong] {
            s.apply(Cover(job, "stale".into(), Some("stale".into())));
            assert!(s.cover.is_none() && s.resolved.is_none());
        }
        let current = request(&s);
        s.observe(None, t, 100);
        s.apply(Cover(current, "stale".into(), Some("stale".into())));
        assert!(s.cover.is_none());
    }

    #[test]
    fn delayed_cover_preserves_unicode_metadata_and_anchor() {
        let mut s = State::default();
        let mut m = song("தமிழ் 🎵");
        m.url = "https://user:secret@localhost/file?token=abc".into();
        m.art_url = "https://192.168.1.10/image".into();
        s.observe(Some(m), Instant::now(), 100);
        let first = render(&s);
        assert_eq!(first["details"], "தமிழ் 🎵");
        assert_eq!(first["state"], "இசை");
        assert!(!first.to_string().contains("secret"));
        assert_eq!(first["assets"]["large_image"], "missing-cover");
        let url = "https://i.scdn.co/image/abc";
        s.apply(Cover(request(&s), "音楽".into(), Some(url.into())));
        let after = render(&s);
        assert_eq!(after["timestamps"], first["timestamps"]);
        assert_eq!(after["assets"]["large_image"], url);
    }

    #[test]
    fn player_switch_invalidates_same_song() {
        let mut s = State::default();
        let t = Instant::now();
        let mut m = song("Track");
        s.observe(Some(m.clone()), t, 100);
        let old = request(&s);
        m.player_id = "Other".into();
        assert!(s.observe(Some(m), t, 101));
        s.apply(Cover(old, "old".into(), Some("old".into())));
        assert!(s.cover.is_none());
    }

    #[test]
    fn pause_resume_and_bidirectional_seeks() {
        let mut s = State::default();
        let t = Instant::now();
        let mut m = song("Track");
        let mut step = |sec, pos, playing| {
            m.is_playing = playing;
            m.position = pos;
            s.observe(Some(m.clone()), t + Duration::from_secs(sec), 100 + sec);
            assert_eq!(s.generation, 1);
            render(&s)
        };
        let initial = step(0, 20, true);
        assert_eq!(initial, step(10, 30, true));
        let paused = step(11, 31, false);
        assert!(paused["timestamps"]["end"].is_null());
        assert_eq!(paused, step(20, 31, false));
        assert_eq!(step(21, 31, true)["timestamps"]["start"], 90);
        assert_eq!(step(22, 80, true)["timestamps"]["start"], 42);
        assert_eq!(step(23, 5, true)["timestamps"]["start"], 118);
    }
}
