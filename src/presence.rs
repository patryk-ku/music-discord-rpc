use crate::{platform::MediaInfo, settings::Cli, utils};
use discord_rich_presence::activity::{self, StatusDisplayType};

pub fn player_name(m: &MediaInfo) -> String {
    #[cfg(target_os = "macos")]
    return crate::platform::app_name_from_bundle_id(&m.player_id);
    #[cfg(not(target_os = "macos"))]
    m.player_id.clone()
}

pub fn render(
    settings: &Cli,
    media_info: &MediaInfo,
    time_start: u64,
    cover: Option<&str>,
    resolved: Option<&str>,
    lastfm_avatar: &str,
) -> activity::Activity<'static> {
    let lastfm_name = settings.lastfm_name.as_deref().unwrap_or_default();
    let listenbrainz_name = settings.listenbrainz_name.as_deref().unwrap_or_default();
    let rpc_name = settings.rpc_name.as_deref().unwrap_or("artist");
    let small_image = settings.small_image.as_deref().unwrap_or("playPause");
    let lastfm_icon_text = format!("{lastfm_name} on Last.fm");
    let is_video_player = settings.video_players.contains(&media_info.player_id);
    let mut player_name = player_name(media_info);
    let player_id = settings
        .force_player_id
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| utils::sanitize_name(&player_name));
    if let Some(name) = settings
        .force_player_name
        .as_ref()
        .filter(|s| !s.is_empty())
    {
        player_name = name.clone();
    }
    let display_album = resolved.unwrap_or(&media_info.album);
    let image = cover.unwrap_or_else(|| {
        if settings.disable_mpris_art_url || media_info.art_url.is_empty() {
            "missing-cover"
        } else {
            &media_info.art_url
        }
    });
    // Set activity
    let song_name: String = format!("{} - {}", media_info.artist, media_info.title);
    let title = if media_info.title.len() > 1 {
        utils::trim_to_max_bytes(media_info.title.clone(), 256)
    } else {
        format!("{} ", media_info.title) // Discord activity min 2 char len bug fix
    };
    let artist = match rpc_name {
        "artist" => {
            if media_info.artist.len() > 1 {
                utils::trim_to_max_bytes(media_info.artist.clone(), 256)
            } else {
                format!("{} ", media_info.artist) // Discord activity min 2 char len bug fix
            }
        }
        _ => utils::trim_to_max_bytes(format!("by: {}", media_info.artist), 256),
    };
    let album = utils::trim_to_max_bytes(format!("album: {}", display_album), 256);
    let status_text: String = if media_info.is_playing {
        "playing".to_string()
    } else {
        "paused".to_string()
    };

    let mut assets = activity::Assets::new().large_image(image.to_string());

    if !settings.hide_album_name {
        assets = assets.large_text(album.to_string());
    }

    // Icon displayed next to the album cover
    match small_image {
        "player" => {
            let small_icon_key = utils::map_player_icon(&player_id);
            if !settings.disable_mpris_art_url && image.contains("ytimg.com/") {
                assets = assets.small_image("youtube").small_text("YouTube")
            } else {
                assets = assets
                    .small_image(small_icon_key.to_owned())
                    .small_text(player_name.to_string())
            }
        }
        "lastfmAvatar" => {
            if !lastfm_avatar.is_empty() {
                assets = assets
                    .small_image(lastfm_avatar.to_string())
                    .small_text(lastfm_icon_text.to_string());
            }
        }
        "none" => {}
        _ => {
            assets = assets
                .small_image(status_text.to_string())
                .small_text(status_text.to_string())
        }
    }

    // Display paused icon anyway if playpack is paused or stopped
    if status_text != "playing" {
        assets = assets
            .small_image(status_text.to_string())
            .small_text(status_text.to_string())
    }

    let mut payload = activity::Activity::new()
        .name(if is_video_player { "Video" } else { "Music" })
        .details(title.to_string())
        .assets(assets)
        .activity_type(if is_video_player {
            activity::ActivityType::Watching
        } else {
            activity::ActivityType::Listening
        });

    // "Listening to ..."
    match rpc_name {
        "none" => payload = payload.status_display_type(StatusDisplayType::Name),
        "track" => payload = payload.status_display_type(StatusDisplayType::Details),
        _ => payload = payload.status_display_type(StatusDisplayType::State),
    }

    // Don't display Unknown Artist for videos
    if !(is_video_player && (artist.to_lowercase() == "by: unknown artist")
        || artist.to_lowercase() == "unknown artist")
    {
        payload = payload.state(artist.to_string());
    }

    payload = if media_info.is_track_position && (media_info.duration > 0) {
        let time_end =
            time_start.saturating_add(media_info.duration.min(i64::MAX as u64 - time_start));
        if media_info.is_playing {
            payload.timestamps(
                activity::Timestamps::new()
                    .start(time_start as i64)
                    .end(time_end as i64),
            )
        } else {
            payload.timestamps(activity::Timestamps::new().start(time_start as i64))
        }
    } else {
        payload.timestamps(activity::Timestamps::new().end(time_start as i64))
    };

    // Create urls for activity links
    let yt_url =
        utils::build_trimmed_url("https://www.youtube.com/results?search_query=", &song_name);
    let lastfm_url: String = format!(
        "https://www.last.fm/user/{}",
        url_escape::encode_component(lastfm_name)
    );
    let listenbrainz_url: String = format!(
        "https://listenbrainz.org/user/{}/",
        url_escape::encode_component(listenbrainz_name)
    );

    // Add YouTube URL to song title
    payload = payload.details_url(yt_url.to_string());

    // Add activity buttons
    let mut buttons = Vec::new();
    let mut first_button = "";
    for button in &settings.button {
        let initial_len = buttons.len();
        if initial_len == 2 {
            break;
        }

        // Make sure buttons wont repeat
        if initial_len > 0 && first_button == button {
            continue;
        }

        match button.as_str() {
            "yt" => {
                buttons.push(activity::Button::new(
                    "Search this song on YouTube",
                    yt_url.to_string(),
                ));
            }
            "lastfm" => {
                if !lastfm_name.is_empty() {
                    buttons.push(activity::Button::new(
                        "Last.fm profile",
                        lastfm_url.to_string(),
                    ));
                }
            }
            "listenbrainz" => {
                if !listenbrainz_name.is_empty() {
                    buttons.push(activity::Button::new(
                        "Listenbrainz profile",
                        listenbrainz_url.to_string(),
                    ));
                }
            }
            "mprisUrl" => {
                if media_info.url.is_empty() {
                    // if mpris url is empty or not set convert button to yt button
                    buttons.push(activity::Button::new(
                        "Search this song on YouTube",
                        yt_url.to_string(),
                    ));
                } else {
                    if is_video_player {
                        buttons.push(activity::Button::new(
                            "Watch Now",
                            media_info.url.to_string(),
                        ));
                    } else {
                        buttons.push(activity::Button::new(
                            "Play Now",
                            media_info.url.to_string(),
                        ));
                    }
                }
            }
            "shamelessAd" => {
                buttons.push(activity::Button::new(
                    "Get This RPC",
                    "https://github.com/patryk-ku/music-discord-rpc",
                ));
            }
            _ => continue,
        }

        // Make sure buttons wont repeat
        if initial_len < buttons.len() {
            first_button = button;
        }
    }

    payload = match buttons.is_empty() {
        false => payload.buttons(buttons),
        true => payload,
    };

    payload
}
