use crate::platform::MediaInfo;
use crate::utils::get_config_path;
use dbus::blocking::{stdintf::org_freedesktop_dbus::Properties, Connection};
use std::fs;
use std::process;
use std::time::Duration;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    thread,
    time::Instant,
};

pub fn is_systemd_present() {
    match process::Command::new("ps")
        .arg("-p")
        .arg("1")
        .arg("-o")
        .arg("comm=")
        .output()
    {
        Ok(output) => {
            let init_process = String::from_utf8_lossy(&output.stdout);
            if init_process.trim() == "systemd" {
                return;
            }
            println!("\x1b[33;1mINFO: Most likely systemd is not available on your system.\x1b[0m");
        }
        Err(_) => {
            println!(
                "\x1b[33;1mINFO: Could not detect if systemd is available on your system.\x1b[0m"
            )
        }
    }
    println!(
        "You can try using XDG Autostart instead to add the application to autostart without systemd."
    );
    println!("Use the \x1b[32;1m--xdg\x1b[0m flag with the subcommands like this: \x1b[32;1mmusic-discord-rpc enable --xdg\x1b[0m.");
}

pub fn enable_service() {
    match process::Command::new("systemctl")
        .arg("--user")
        .arg("daemon-reload")
        .status()
    {
        Ok(_) => println!("Reloaded user systemd services."),
        Err(_) => {
            println!("Failed to reload user systemd services.");
            is_systemd_present();
            process::exit(1);
        }
    }

    match process::Command::new("systemctl")
        .arg("--user")
        .arg("enable")
        .arg("--now")
        .arg("music-discord-rpc.service")
        .status()
    {
        Ok(_) => println!("Enabled and started user systemd service."),
        Err(_) => {
            println!("Failed to enable and start user systemd service.");
            is_systemd_present();
            process::exit(1);
        }
    }

    process::exit(0);
}

pub fn disable_service() {
    match process::Command::new("systemctl")
        .arg("--user")
        .arg("disable")
        .arg("--now")
        .arg("music-discord-rpc.service")
        .status()
    {
        Ok(_) => println!("Stopped and disabled user systemd service."),
        Err(_) => {
            println!("Failed to stop and disable user systemd service.");
            is_systemd_present();
            process::exit(1);
        }
    }

    process::exit(0);
}

pub fn restart_service() {
    match process::Command::new("systemctl")
        .arg("--user")
        .arg("restart")
        .arg("music-discord-rpc.service")
        .status()
    {
        Ok(_) => println!("Restarted user systemd service."),
        Err(_) => {
            println!("Failed to restart user systemd service.");
            process::exit(1);
        }
    }
    process::exit(0);
}

pub fn add_xdg_autostart() {
    let mut desktopt_file_path = match get_config_path() {
        Some(path) => path,
        None => {
            println!("\x1b[31mWARNING: Failed to determine user config directory.\x1b[0m");
            process::exit(1);
        }
    };
    desktopt_file_path.push("autostart");
    desktopt_file_path.push("music-discord-rpc.desktop");

    let desktop_file_content = r#"[Desktop Entry]
Name=music-discord-rpc
Type=Application
Exec=music-discord-rpc
X-GNOME-Autostart-enabled=true
Hidden=false
StartupNotify=false
Terminal=false
"#;

    match fs::write(&desktopt_file_path, desktop_file_content) {
        Ok(_) => {
            println!(
                "Created file: \x1b[32;1m{}\x1b[0m ",
                desktopt_file_path.display()
            );
            println!("This RPC should now start automatically with your system if your DE/WM supports XDG Autostart.");
        }
        Err(_) => {
            println!("\x1b[31mERROR: Failed to create autostart .desktop file.\x1b[0m");
            process::exit(1);
        }
    }

    process::exit(0);
}

pub fn remove_xdg_autostart() {
    let mut desktopt_file_path = match get_config_path() {
        Some(path) => path,
        None => {
            println!("\x1b[31mWARNING: Failed to determine user config directory.\x1b[0m");
            process::exit(1);
        }
    };
    desktopt_file_path.push("autostart");
    desktopt_file_path.push("music-discord-rpc.desktop");

    match fs::remove_file(&desktopt_file_path) {
        Ok(_) => println!(
            "Removed file: \x1b[32;1m{}\x1b[0m ",
            desktopt_file_path.display()
        ),
        Err(_) => {
            println!("\x1b[31mERROR: Failed to remove autostart .desktop file.\x1b[0m");
            process::exit(1);
        }
    }

    process::exit(0);
}

const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const PATH: &str = "/org/mpris/MediaPlayer2";
const BUS: &str = "org.freedesktop.DBus";

#[derive(Default)]
pub struct Events {
    pub owners_changed: bool,
    first: Option<Instant>,
    last: Option<Instant>,
    seek: Option<(String, u64)>,
}

impl Events {
    fn signal(&mut self, now: Instant, seek: Option<(String, u64)>) {
        self.first.get_or_insert(now);
        self.last = Some(now);
        if seek.is_some() {
            self.seek = seek;
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        Some(
            (self.last? + Duration::from_millis(150)).min(self.first? + Duration::from_millis(400)),
        )
    }

    pub fn take(&mut self) -> Option<(String, u64)> {
        std::mem::take(self).seek
    }
}

// Player::events blocks on a single owner. Watch all players, including new
// owners, on a dedicated connection so property reads cannot delay detection.
pub fn watch(debug: bool, main: crate::wake::Wake) -> Arc<Mutex<Events>> {
    let events = Arc::new(Mutex::new(Events::default()));
    let pending = events.clone();

    thread::spawn(move || {
        let mut delay = 1;
        loop {
            let start = Instant::now();
            let _ = listen(|seek, owners_changed, metadata| {
                crate::debug_log!(debug, "MPRIS signal");
                let mut e = pending.lock().unwrap();
                e.owners_changed |= owners_changed;
                if metadata || owners_changed {
                    e.seek = None;
                }
                e.signal(Instant::now(), seek);
                drop(e);
                main.notify();
            });
            if start.elapsed() > Duration::from_secs(30) {
                delay = 1;
            }
            crate::debug_log!(debug, "D-Bus monitor unavailable, retry in {}s", delay);
            thread::sleep(Duration::from_secs(delay));
            delay = (delay * 2).min(30);
        }
    });
    events
}

fn listen(mut notify: impl FnMut(Option<(String, u64)>, bool, bool)) -> Result<(), dbus::Error> {
    let conn = Connection::new_session()?;
    conn.add_match_no_cb("type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0namespace='org.mpris.MediaPlayer2'")?;
    conn.add_match_no_cb("type='signal',path='/org/mpris/MediaPlayer2',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',arg0='org.mpris.MediaPlayer2.Player'")?;
    conn.add_match_no_cb("type='signal',path='/org/mpris/MediaPlayer2',interface='org.mpris.MediaPlayer2.Player',member='Seeked'")?;
    // Close the race between initial enumeration and installing matches.
    notify(None, true, false);
    loop {
        let Some(msg) = conn
            .channel()
            .blocking_pop_message(Duration::from_secs(60))?
        else {
            continue;
        };
        if msg.msg_type() != dbus::MessageType::Signal {
            continue;
        }
        match msg.member().as_deref() {
            Some("PropertiesChanged") => {
                let Ok((_, changed, invalidated)) =
                    msg.read3::<String, dbus::arg::PropMap, Vec<String>>()
                else {
                    continue;
                };
                if changed
                    .keys()
                    .chain(&invalidated)
                    .any(|k| matches!(k.as_str(), "Metadata" | "PlaybackStatus" | "Position"))
                {
                    notify(
                        None,
                        false,
                        changed.contains_key("Metadata")
                            || invalidated.iter().any(|k| k == "Metadata"),
                    )
                }
            }
            Some("Seeked") => {
                if let (Some(sender), Some(pos)) = (msg.sender(), msg.get1::<i64>()) {
                    notify(
                        Some((sender.to_string(), pos.max(0) as u64 / 1_000_000)),
                        false,
                        false,
                    )
                }
            }
            Some("NameOwnerChanged") => notify(None, true, false),
            _ => {}
        }
    }
}

#[derive(Default)]
pub struct Reader {
    connection: Option<Connection>,
    players: Vec<(String, String)>,
    identities: HashMap<String, String>,
    refresh: bool,
}

// An empty snapshot is only provisional for the same live player.
// Absence, Stopped and a hidden pause always take effect immediately.
#[derive(Default)]
pub struct Gap(Option<Instant>);
impl Gap {
    pub fn hold(
        &mut self,
        previous: Option<&MediaInfo>,
        next: Option<&MediaInfo>,
        only_playing: bool,
        now: Instant,
    ) -> Option<Instant> {
        if let (Some(old), Some(new)) = (previous, next) {
            if old.source == new.source && (new.is_playing || !only_playing) && !new.valid() {
                let end = *self.0.get_or_insert(now + Duration::from_millis(700));
                if now < end {
                    return Some(end);
                }
            }
        }
        self.0 = None;
        None
    }
}

impl Reader {
    pub fn read(
        &mut self,
        allow: &[String],
        seek: Option<(String, u64)>,
        refresh: bool,
        previous: Option<&MediaInfo>,
    ) -> Option<MediaInfo> {
        if self.connection.is_none() {
            self.connection = Connection::new_session().ok();
            self.refresh = true;
        }
        let conn = self.connection.as_ref()?;
        // Re-enumerate on ownership changes and fallback checks only. No
        // sequence of unresponsive players should block a whole poll interval.
        let end = Instant::now() + Duration::from_millis(300);
        let timeout = || {
            end.saturating_duration_since(Instant::now())
                .min(Duration::from_millis(90))
                .max(Duration::from_millis(1))
        };
        if refresh || self.refresh {
            let bus = || conn.with_proxy(BUS, "/org/freedesktop/DBus", timeout());
            let Ok((mut names,)): Result<(Vec<String>,), _> =
                bus().method_call(BUS, "ListNames", ())
            else {
                self.connection = None;
                self.players.clear();
                self.identities.clear();
                return None;
            };
            names.retain(|n| {
                n.starts_with("org.mpris.MediaPlayer2.") && n != "org.mpris.MediaPlayer2.playerctld"
            });
            names.sort();
            self.players.clear();
            self.refresh = false;
            for name in names {
                if Instant::now() >= end {
                    self.refresh = true;
                    break;
                }
                if let Ok((owner,)) =
                    bus().method_call::<(String,), _, _, _>(BUS, "GetNameOwner", (&name,))
                {
                    self.players.push((name, owner));
                }
            }
            let owners: std::collections::HashSet<_> =
                self.players.iter().map(|(_, owner)| owner).collect();
            self.identities.retain(|owner, _| owners.contains(owner));
        }
        let mut best = None;
        for (name, owner) in &self.players {
            if Instant::now() >= end {
                break;
            }
            let proxy = || conn.with_proxy(owner.as_str(), PATH, timeout());
            if !self.identities.contains_key(owner) {
                let Ok(identity) = proxy().get::<String>("org.mpris.MediaPlayer2", "Identity")
                else {
                    continue;
                };
                if identity.len() > 4096 {
                    continue;
                }
                self.identities.insert(owner.clone(), identity);
            }
            let identity = &self.identities[owner];
            let rank = allow.iter().position(|n| n == identity);
            if !allow.is_empty() && rank.is_none() {
                continue;
            }
            let Ok(status) = proxy().get::<String>(PLAYER, "PlaybackStatus") else {
                continue;
            };
            let playing = match status.as_str() {
                "Playing" => true,
                "Paused" => false,
                _ => continue,
            };
            let Ok(values) =
                proxy().get::<HashMap<String, mpris::MetadataValue>>(PLAYER, "Metadata")
            else {
                continue;
            };
            let mut info = parse(mpris::Metadata::from(values), playing);
            info.player_id = identity.clone();
            info.source = format!("{name}/{owner}");
            let current = previous.is_some_and(|p| p.source == info.source);
            if !info.valid() && !current {
                continue;
            }
            let incomplete = info.album == "Unknown Album" || info.artist == "Unknown Artist";
            let priority = (
                !playing,
                !info.valid(),
                !allow.is_empty() && incomplete,
                rank,
            );
            if best.as_ref().is_some_and(|(p, _, _)| *p <= priority) {
                continue;
            }
            let first = allow.is_empty() && playing && info.valid();
            best = Some((priority, info, owner));
            if first {
                break;
            }
        }
        let (_, mut info, owner) = best?;
        // Read the chosen player's position once. A delayed signal may refer
        // to a previous track even if the bus owner did not change.
        let signal = seek.filter(|(sender, _)| {
            sender == owner
                && previous.is_some_and(|old| {
                    old.source == info.source
                        && old.track_id == info.track_id
                        && old.title == info.title
                        && old.artist == info.artist
                        && old.album == info.album
                })
        });
        let position = conn
            .with_proxy(owner.as_str(), PATH, timeout())
            .get::<i64>(PLAYER, "Position")
            .ok()
            .map(|p| p.max(0) as u64 / 1_000_000)
            .or_else(|| signal.as_ref().map(|(_, p)| *p));
        info.seeked = signal.is_some();
        info.position = position.unwrap_or_default();
        info.is_track_position = position.is_some();
        Some(info)
    }
}

fn parse(metadata: mpris::Metadata, is_playing: bool) -> MediaInfo {
    let artist = metadata
        .artists()
        .and_then(|a| a.first().copied())
        .unwrap_or("Unknown Artist");
    let album_artist = metadata
        .album_artists()
        .and_then(|a| a.first().copied())
        .filter(|s| !s.is_empty() && *s != "Unknown Artist")
        .unwrap_or(artist);
    MediaInfo {
        title: metadata.title().unwrap_or("Unknown Title").into(),
        album: metadata
            .album_name()
            .filter(|s| !s.is_empty())
            .unwrap_or("Unknown Album")
            .into(),
        artist: artist.into(),
        album_artist: album_artist.into(),
        is_playing,
        duration: metadata
            .length_in_microseconds()
            .filter(|v| *v <= i64::MAX as u64)
            .unwrap_or_default()
            / 1_000_000,
        art_url: metadata.art_url().unwrap_or_default().into(),
        url: metadata.url().unwrap_or_default().into(),
        track_id: metadata
            .get("mpris:trackid")
            .and_then(|v| v.as_str())
            .filter(|id| id.len() <= 4096)
            .unwrap_or_default()
            .into(),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_same_player_metadata_loss_has_a_bounded_grace_period() {
        let t = Instant::now();
        let old = MediaInfo {
            source: "test/:1.2".into(),
            title: "歌".into(),
            artist: "Иван".into(),
            is_playing: true,
            ..Default::default()
        };
        let empty = MediaInfo {
            title: String::new(),
            ..old.clone()
        };
        let mut gap = Gap::default();
        for ms in [0, 50, 150, 300, 500] {
            assert_eq!(
                gap.hold(
                    Some(&old),
                    Some(&empty),
                    true,
                    t + Duration::from_millis(ms)
                ),
                Some(t + Duration::from_millis(700))
            );
        }
        assert!(gap
            .hold(
                Some(&old),
                Some(&empty),
                true,
                t + Duration::from_millis(700)
            )
            .is_none());
        assert!(gap.hold(Some(&old), Some(&empty), true, t).is_some());
        assert!(gap.hold(Some(&old), None, false, t).is_none());
        let paused = MediaInfo {
            is_playing: false,
            ..empty.clone()
        };
        assert!(gap.hold(Some(&old), Some(&paused), true, t).is_none());
        let restarted = MediaInfo {
            source: "test/:1.3".into(),
            ..empty
        };
        assert!(gap.hold(Some(&old), Some(&restarted), false, t).is_none());
        assert!(gap.hold(Some(&old), Some(&old), false, t).is_none());
    }

    #[test]
    fn debounce_bursts_keep_latest_seek_and_bound_starvation() {
        let mut e = Events::default();
        let t = Instant::now();
        let at = |ms| t + Duration::from_millis(ms);
        e.signal(t, None);
        assert_eq!(e.deadline(), Some(at(150)));
        e.signal(at(100), Some((":1.1".into(), 50)));
        assert_eq!(e.deadline(), Some(at(250)));
        e.signal(at(220), Some((":1.1".into(), 10)));
        e.signal(at(340), None);
        assert_eq!(e.deadline(), Some(at(400)));
        assert_eq!(e.take(), Some((":1.1".into(), 10)));
        assert_eq!(e.deadline(), None);
    }
}
