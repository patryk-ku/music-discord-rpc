use crate::{covers, platform::MediaInfo, settings::Cli};
use pickledb::{PickleDb, PickleDbDumpPolicy, SerializationMethod};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Track {
    player: String,
    #[cfg(target_os = "linux")]
    source: String,
    #[cfg(target_os = "linux")]
    id: String,
    artist: String,
    title: String,
    album_artist: String,
    album: String,
}

impl From<&MediaInfo> for Track {
    fn from(m: &MediaInfo) -> Self {
        Self {
            player: m.player_id.clone(),
            #[cfg(target_os = "linux")]
            source: m.source.clone(),
            #[cfg(target_os = "linux")]
            id: m.track_id.clone(),
            artist: m.artist.clone(),
            title: m.title.clone(),
            album_artist: m.album_artist.clone(),
            album: m.album.clone(),
        }
    }
}

impl Track {
    fn key(&self) -> String {
        if self.album == "Unknown Album" {
            format!("{} - {} - Unknown Album", self.album_artist, self.title)
        } else {
            format!("{} - {}", self.album_artist, self.album)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub generation: u64,
    pub track: Track,
}

pub enum Result {
    Avatar(String),
    Cover(Request, String, Option<String>),
}

type Index = HashMap<String, String>;
const MAX_KEYS: usize = 20_000;
const MAX_BYTES: u64 = 32 * 1024 * 1024;

fn load(path: Option<PathBuf>) -> Option<PickleDb> {
    let path = path?;
    let policy = PickleDbDumpPolicy::DumpUponRequest;
    crate::utils::private_dir(path.parent()?).ok()?;
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let dir = path.parent()?.symlink_metadata().ok()?;
        if !dir.is_dir()
            || dir.uid() != rustix::process::geteuid().as_raw()
            || dir.mode() & 0o022 != 0
            || path.to_str().is_none()
        {
            return None;
        }
    }
    if path.try_exists().ok()? {
        let metadata = path.symlink_metadata().ok()?;
        if !metadata.is_file() || metadata.len() > MAX_BYTES {
            return None;
        }
        PickleDb::load(path, policy, SerializationMethod::Json).ok()
    } else {
        if path.is_symlink() {
            return None;
        }
        Some(PickleDb::new(path, policy, SerializationMethod::Json))
    }
}

pub struct Worker {
    latest: Arc<AtomicU64>,
    pending: Arc<Mutex<Option<Request>>>,
    thread: thread::Thread,
    pub results: mpsc::Receiver<Result>,
    cache: Arc<Mutex<Index>>,
    ready: mpsc::Receiver<()>,
    debug: bool,
}

impl Worker {
    pub fn new(path: Option<PathBuf>, settings: &Cli, main: crate::wake::Wake) -> Self {
        let (initialized, ready) = mpsc::sync_channel(1);
        let cache = Arc::new(Mutex::new(Index::new()));
        let pending = Arc::new(Mutex::new(None::<Request>));
        let latest = Arc::new(AtomicU64::new(0));
        let (tx, results) = mpsc::sync_channel(2);
        let jobs = pending.clone();
        let current = latest.clone();
        let shared = cache.clone();
        let debug = settings.debug_log;
        let key = settings.lastfm_api_key.clone().unwrap_or_default();
        let avatar = settings
            .lastfm_name
            .clone()
            .filter(|_| settings.small_image.as_deref() == Some("lastfmAvatar"));
        let disable_mb = settings.disable_musicbrainz_cover;
        let thread = thread::spawn(move || {
            let mut bytes = path
                .as_ref()
                .and_then(|p| p.metadata().ok())
                .map_or(0, |m| m.len());
            let mut db = load(path);
            let mut index = Index::new();
            if let Some(db) = &db {
                for key in db.get_all() {
                    if let Some(url) = db
                        .get::<String>(&key)
                        .and_then(|s| covers::public_image(&s))
                    {
                        index.insert(key, url);
                    }
                }
            }

            *shared.lock().unwrap() = index;
            let _ = initialized.send(());
            drop(initialized);
            // An oversized startup index can finish after first publication.
            // Wake the main loop before a configured avatar request starts.
            main.notify();
            let mut provider = None;
            if let Some(name) = avatar.filter(|s| !s.trim().is_empty() && !key.trim().is_empty()) {
                let Some(mut client) = covers::Provider::new(current.clone()) else {
                    return;
                };
                client.generation = current.load(Ordering::Relaxed);
                let url = covers::get_lastfm_avatar(&mut client, &name, &key);
                provider = Some(client);
                let _ = tx.send(Result::Avatar(url));
                main.notify();
            }
            loop {
                let job = jobs.lock().unwrap().take();
                let Some(request) = job else {
                    thread::park();
                    continue;
                };

                let track = &request.track;
                let original = track.key();
                let mut album = track.album.clone();
                let cached = shared.lock().unwrap().get(&original).cloned();
                if cached.is_some() {
                    crate::debug_log!(debug, "Artwork cache hit after initialization");
                }
                let url = cached.or_else(|| {
                    if provider.is_none() {
                        provider = covers::Provider::new(current.clone());
                    }
                    let client = provider.as_mut()?;
                    client.generation = request.generation;
                    covers::fetch_cover(
                        client,
                        &mut album,
                        &track.album_artist,
                        &track.title,
                        &key,
                        disable_mb,
                    )
                });
                if current.load(Ordering::Relaxed) != request.generation {
                    continue;
                }
                let resolved = format!("{} - {}", track.album_artist, album);
                if tx.send(Result::Cover(request, album, url.clone())).is_err() {
                    return;
                }
                main.notify();
                if let (Some(db), Some(url)) = (&mut db, url) {
                    let mut dirty = false;
                    for id in [original, resolved] {
                        // Conservative upper bound including JSON escaping in PickleDB.
                        let growth = 6 * (id.len() + url.len()) as u64 + 32;
                        if bytes + growth > MAX_BYTES {
                            continue;
                        }
                        if db.total_keys() >= MAX_KEYS
                            || id.len() > 4096
                            || shared.lock().unwrap().contains_key(&id)
                        {
                            continue;
                        }
                        if db.set(&id, &url).is_ok() {
                            bytes += growth;
                            dirty = true;
                            shared.lock().unwrap().insert(id, url.clone());
                        }
                    }
                    if dirty && db.dump().is_err() {
                        eprintln!("Could not persist artwork cache.");
                    }
                }
            }
        })
        .thread()
        .clone();
        Self {
            latest,
            pending,
            thread,
            results,
            cache,
            ready,
            debug,
        }
    }

    pub fn cached(&self, track: &Track) -> Option<String> {
        let hit = self.cache.lock().unwrap().get(&track.key()).cloned();
        if hit.is_some() {
            crate::debug_log!(self.debug, "Artwork cache hit");
        }
        hit
    }

    // A single replaceable slot keeps rapid skips from queuing obsolete searches.
    pub fn change(&self, generation: u64, track: Option<&Track>) -> Option<String> {
        self.latest.store(generation, Ordering::Relaxed);
        // Give an already warm cache one small startup window. Large files
        // never block publication for the duration of parsing or indexing.
        let _ = self
            .ready
            .recv_timeout(std::time::Duration::from_millis(10));
        let hit = track.and_then(|t| self.cached(t));
        *self.pending.lock().unwrap() = track.filter(|_| hit.is_none()).map(|t| Request {
            generation,
            track: t.clone(),
        });
        self.thread.unpark();
        hit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_album_and_unknown_album_keys() {
        let mut m = MediaInfo {
            title: "Track".into(),
            album_artist: "Artist".into(),
            album: "Unknown Album".into(),
            ..Default::default()
        };
        assert_eq!(Track::from(&m).key(), "Artist - Track - Unknown Album");
        m.album = "Album".into();
        assert_eq!(Track::from(&m).key(), "Artist - Album");
    }

    #[test]
    fn existing_pickledb_json_can_be_read() {
        let dir = std::env::temp_dir().join(format!("music-rpc-test-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("album_cache.db");
        std::fs::write(
            &path,
            br#"[{"Artist - Album":"\"https://i.scdn.co/image/a\""},{}]"#,
        )
        .unwrap();
        let db = load(Some(path.clone())).unwrap();
        assert_eq!(
            db.get::<String>("Artist - Album").as_deref(),
            Some("https://i.scdn.co/image/a")
        );
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
