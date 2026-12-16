use discord_rich_presence::activity::Activity;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const APP: &str = "1129859263741837373";
const WINDOW: Duration = Duration::from_secs(20);

#[derive(Default)]
struct Gate {
    submitted: Option<Vec<u8>>,
    revision: u64,
    calls: VecDeque<Instant>,
    retry: Option<Instant>,
    failures: u32,
}

impl Gate {
    fn deadline(&mut self, now: Instant, optional: bool) -> Option<Instant> {
        while self
            .calls
            .front()
            .is_some_and(|at| now.duration_since(*at) >= WINDOW)
        {
            self.calls.pop_front();
        }
        // Keep two slots available for a track change, pause or clear.
        let limit = if optional { 3 } else { 5 };
        let rate = if self.calls.len() >= limit {
            Some(self.calls[self.calls.len() - limit] + WINDOW)
        } else {
            None
        };
        rate.max(self.retry).filter(|at| *at > now)
    }
    fn failed(&mut self, now: Instant) {
        self.submitted = None;
        self.retry = Some(now + Duration::from_secs((1 << self.failures).min(30)));
        self.failures = (self.failures + 1).min(5);
    }
    fn record(&mut self, now: Instant, key: Option<Vec<u8>>, revision: u64) {
        self.revision = revision;
        self.calls.push_back(now);
        self.submitted = key;
        self.retry = None;
    }
}

#[derive(Default)]
pub struct Discord {
    gate: Gate,
    client: Option<transport::Client>,
    debug: bool,
}

impl Discord {
    pub fn new(debug: bool) -> Self {
        Self {
            debug,
            ..Self::default()
        }
    }

    pub fn wait(&self, wake: &crate::wake::Wake, until: Instant) {
        #[cfg(target_os = "linux")]
        let until = self
            .client
            .as_ref()
            .and_then(|c| c.expiry())
            .map_or(until, |at| at.min(until));
        let delay = until.saturating_duration_since(Instant::now());
        #[cfg(target_os = "linux")]
        wake.wait(delay, self.client.as_ref().map(|c| &c.stream));
        #[cfg(not(target_os = "linux"))]
        {
            let _ = wake;
            std::thread::park_timeout(delay);
        }
    }

    fn failed(&mut self) {
        self.client = None;
        self.gate.failed(Instant::now());
        crate::debug_log!(
            self.debug,
            "Discord unavailable or request failed, reconnect deferred"
        );
    }

    pub fn check(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(client) = self.client.as_mut() {
            match client.receive(self.debug) {
                Ok(true) => self.gate.failures = 0,
                Ok(false) => {}
                Err(()) => self.failed(),
            }
        }
    }

    pub fn update(&mut self, payload: Option<Activity<'static>>, revision: u64) -> Option<Instant> {
        let key = payload
            .as_ref()
            .map(|p| serde_json::to_vec(p).expect("serializable activity"));
        self.submit(payload, key, revision)
    }

    fn submit(
        &mut self,
        payload: Option<Activity<'static>>,
        key: Option<Vec<u8>>,
        revision: u64,
    ) -> Option<Instant> {
        if self.gate.submitted == key {
            self.gate.revision = revision;
            return None;
        }
        let optional =
            payload.is_some() && self.gate.submitted.is_some() && self.gate.revision == revision;
        if let Some(at) = self.gate.deadline(Instant::now(), optional) {
            crate::debug_log!(
                self.debug,
                "RPC deferred by rate limit or reconnect backoff (optional={})",
                optional
            );
            return Some(at);
        }
        if self.client.is_none() {
            crate::debug_log!(self.debug, "Connecting to Discord IPC");
            self.client = transport::Client::connect();
        }
        if let Some(client) = &mut self.client {
            // Charge every attempted activity write, even on partial writes,
            // timeouts, explicit rejection or reconnect.
            #[cfg(target_os = "linux")]
            if let Some(at) = client.handshake {
                return Some(at);
            }
            let ok = client.submit(payload);
            self.gate.record(Instant::now(), key, revision);
            if ok {
                crate::debug_log!(self.debug, "RPC submitted (optional={})", optional);
                #[cfg(not(target_os = "linux"))]
                {
                    self.gate.failures = 0;
                }
                return None;
            }
        }
        self.failed();
        self.gate.retry
    }
}

#[cfg(not(target_os = "linux"))]
mod transport {
    use super::*;
    use discord_rich_presence::{DiscordIpc, DiscordIpcClient};
    pub struct Client(DiscordIpcClient);
    impl Client {
        pub fn connect() -> Option<Self> {
            let mut client = DiscordIpcClient::new(APP);
            client.connect().ok()?;
            Some(Self(client))
        }

        pub fn submit(&mut self, payload: Option<Activity<'static>>) -> bool {
            match payload {
                Some(p) => self.0.set_activity(p),
                None => self.0.clear_activity(),
            }
            .is_ok()
        }
    }
}

// The crate's Unix client hides its socket and reads an unbounded handshake.
// Keep its activity schema but bound IPC reads and notice idle disconnects.
#[cfg(target_os = "linux")]
mod transport {
    use super::*;
    use serde_json::json;
    use std::{
        env,
        io::{self, Read, Write},
        os::unix::net::UnixStream,
        path::PathBuf,
    };

    pub struct Client {
        pub(super) stream: UnixStream,
        pub(super) handshake: Option<Instant>,
        outstanding: VecDeque<(u64, Instant)>,
        accepted: u64,
        nonce: u64,
        pending: Vec<u8>,
    }

    fn open() -> Option<UnixStream> {
        for key in ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"] {
            let Some(dir) = env::var_os(key) else {
                continue;
            };
            let mut dir = PathBuf::from(dir);
            if key == "XDG_RUNTIME_DIR" && env::var_os("SNAP").is_some() {
                dir.pop();
            }
            for i in 0..10 {
                for sub in [
                    "",
                    "app/com.discordapp.Discord",
                    "app/dev.vencord.Vesktop",
                    ".flatpak/com.discordapp.Discord/xdg-run",
                    ".flatpak/dev.vencord.Vesktop/xdg-run",
                    "snap.discord-canary",
                    "snap.discord",
                ] {
                    let path = dir.join(sub).join(format!("discord-ipc-{i}"));
                    use rustix::net::{
                        self, AddressFamily, SocketAddrUnix, SocketFlags, SocketType,
                    };
                    if !path.exists() {
                        continue;
                    }
                    let Ok(addr) = SocketAddrUnix::new(&path) else {
                        continue;
                    };
                    let socket = net::socket_with(
                        AddressFamily::UNIX,
                        SocketType::STREAM,
                        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
                        None,
                    )
                    .ok()?;
                    if net::connect(&socket, &addr).is_ok() {
                        let s = UnixStream::from(socket);
                        if rustix::net::sockopt::socket_peercred(&s)
                            .is_ok_and(|cred| cred.uid == rustix::process::geteuid())
                        {
                            return Some(s);
                        }
                    }
                }
            }
        }
        None
    }

    impl Client {
        fn write(&mut self, opcode: u32, value: serde_json::Value) -> io::Result<()> {
            let bytes = value.to_string();
            if bytes.len() > 65536 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            self.stream.write_all(&opcode.to_le_bytes())?;
            self.stream.write_all(&(bytes.len() as u32).to_le_bytes())?;
            self.stream.write_all(bytes.as_bytes())
        }

        pub fn connect() -> Option<Self> {
            let mut c = Self {
                stream: open()?,
                handshake: Some(Instant::now() + Duration::from_secs(2)),
                nonce: 0,
                outstanding: VecDeque::new(),
                accepted: 0,
                pending: Vec::new(),
            };
            c.write(0, json!({"v":1,"client_id":APP})).ok()?;
            Some(c)
        }

        pub fn expiry(&self) -> Option<Instant> {
            self.handshake.or_else(|| {
                self.outstanding
                    .front()
                    .map(|(_, at)| *at + Duration::from_secs(4))
            })
        }

        pub fn receive(&mut self, debug: bool) -> Result<bool, ()> {
            let previous = self.accepted;

            if self.expiry().is_some_and(|at| Instant::now() >= at) {
                crate::debug_log!(debug, "Discord handshake or acknowledgement timed out");
                return Err(());
            }
            let mut buf = [0; 8192];
            for _ in 0..16 {
                match self.stream.read(&mut buf) {
                    Ok(0) => return Err(()),
                    Ok(n) => {
                        self.pending.extend_from_slice(&buf[..n]);
                        self.process_frames(debug)?;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => return Err(()),
                }
            }

            Ok(self.accepted != previous)
        }

        fn process_frames(&mut self, debug: bool) -> Result<(), ()> {
            let mut offset = 0;
            while self.pending.len() - offset >= 8 {
                let bytes = &self.pending[offset..];
                let op = u32::from_le_bytes(bytes[..4].try_into().unwrap());
                let len = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
                if len > 65536 || !matches!(op, 1 | 3 | 4) {
                    return Err(());
                }
                if bytes.len() < len + 8 {
                    break;
                }
                let body: serde_json::Value =
                    serde_json::from_slice(&bytes[8..8 + len]).map_err(|_| ())?;
                offset += 8 + len;
                match op {
                    3 => self.write(4, body).map_err(|_| ())?,
                    4 => {}
                    _ if self.handshake.is_some() => {
                        if body["cmd"] != "DISPATCH"
                            || body["evt"] != "READY"
                            || !body["data"].is_object()
                        {
                            return Err(());
                        }
                        self.handshake = None;
                        crate::debug_log!(debug, "Discord IPC ready");
                    }
                    _ if body["cmd"] == "DISPATCH" && body["evt"].is_string() => {}
                    _ => {
                        if body["cmd"] != "SET_ACTIVITY" {
                            return Err(());
                        }
                        let token = body["nonce"].as_str().ok_or(())?;
                        let Some(i) = self
                            .outstanding
                            .iter()
                            .position(|(n, _)| n.to_string() == token)
                        else {
                            crate::debug_log!(debug, "Ignoring unmatched RPC acknowledgement");
                            continue;
                        };
                        if !body["evt"].is_null()
                            || body
                                .get("data")
                                .is_none_or(|v| !v.is_object() && !v.is_null())
                        {
                            crate::debug_log!(debug, "RPC acknowledgement rejected or malformed");
                            return Err(());
                        }
                        let (nonce, _) = self.outstanding.remove(i).unwrap();
                        self.accepted = self.accepted.max(nonce);
                        crate::debug_log!(debug, "RPC acknowledgement accepted (nonce={})", nonce);
                    }
                }
            }
            self.pending.drain(..offset);
            Ok(())
        }
        pub fn submit(&mut self, payload: Option<Activity<'static>>) -> bool {
            if self.outstanding.len() >= 5 {
                return false;
            }
            self.nonce += 1;
            let frame = json!({
                "cmd":"SET_ACTIVITY",
                "args":{"pid":std::process::id(),"activity":payload},
                "nonce":self.nonce.to_string()
            });
            if self.write(1, frame).is_err() {
                return false;
            }
            self.outstanding.push_back((self.nonce, Instant::now()));
            true
        }
    }
    #[cfg(test)]
    mod tests {
        use super::*;

        fn client() -> Client {
            Client {
                stream: UnixStream::pair().unwrap().0,
                nonce: 2,
                handshake: None,
                accepted: 0,
                outstanding: VecDeque::from([(1, Instant::now()), (2, Instant::now())]),
                pending: vec![],
            }
        }

        fn frame(value: serde_json::Value) -> Vec<u8> {
            let data = value.to_string();
            [
                1u32.to_le_bytes().as_slice(),
                &(data.len() as u32).to_le_bytes(),
                data.as_bytes(),
            ]
            .concat()
        }

        #[test]
        fn acknowledgements_must_match_outstanding_requests() {
            let mut c = client();
            let ack = |nonce| frame(json!({"cmd":"SET_ACTIVITY","nonce":nonce,"data":{}}));
            c.pending = ack("9");
            c.process_frames(false).unwrap();
            assert_eq!(c.accepted, 0);
            assert_eq!(c.outstanding.len(), 2);
            let bytes = ack("2");
            c.pending.extend(&bytes[..10]);
            c.process_frames(false).unwrap();
            assert_eq!(c.accepted, 0);
            c.pending.extend(&bytes[10..]);
            c.pending.extend(ack("2"));
            c.pending.extend(ack("1"));
            c.process_frames(false).unwrap();
            assert_eq!(c.accepted, 2);
            assert!(c.outstanding.is_empty() && c.expiry().is_none());
        }

        #[test]
        fn malformed_or_rejected_replies_never_acknowledge() {
            for bytes in [
                vec![1, 0, 0, 0, 1, 0, 0, 0, 255],
                vec![1, 0, 0, 0, 1, 0, 1, 0],
                vec![2, 0, 0, 0, 0, 0, 0, 0],
                frame(json!({"cmd":"SET_ACTIVITY","nonce":"1","evt":"ERROR","data":{}})),
                frame(json!({"cmd":"SET_ACTIVITY","nonce":"1"})),
                frame(json!({"cmd":"SET_ACTIVITY","data":{}})),
                frame(json!({"cmd":"OTHER","nonce":"1","data":{}})),
            ] {
                let mut c = client();
                c.pending = bytes;
                assert!(c.process_frames(false).is_err());
                assert_eq!(c.accepted, 0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn artwork_cannot_consume_reserved_slots() {
        let mut gate = Gate::default();
        let t = Instant::now();
        for n in 0..3 {
            gate.record(t, Some(vec![1]), n);
        }
        assert_eq!(gate.deadline(t, true), Some(t + WINDOW));
        assert_eq!(gate.deadline(t, false), None);
        gate.record(t, Some(vec![2]), 4);
        assert_eq!(gate.deadline(t, false), None);
        gate.record(t, None, 5);
        assert_eq!(gate.deadline(t, false), Some(t + WINDOW));
        assert_eq!(gate.deadline(t + WINDOW, true), None);
    }

    #[test]
    fn rolling_limit_survives_reconnect() {
        let mut g = Gate::default();
        let t = Instant::now();
        for n in 0..5 {
            let now = t + Duration::from_secs(n);
            assert_eq!(g.deadline(now, false), None);
            g.record(now, Some(vec![n as u8]), n);
        }
        g.failed(t + Duration::from_secs(5));
        assert_eq!(
            g.deadline(t + Duration::from_secs(6), false),
            Some(t + WINDOW)
        );
        assert_eq!(g.deadline(t + WINDOW, false), None);
        g.record(t + WINDOW, None, 6);
        assert_eq!(
            g.deadline(t + WINDOW, false),
            Some(t + WINDOW + Duration::from_secs(1))
        );
    }

    #[test]
    fn reconnect_replays_unchanged_presence_and_resets_backoff() {
        let mut g = Gate::default();
        let mut t = Instant::now();
        let activity = Some(vec![1]);
        g.record(t, activity.clone(), 1);
        g.failures = 0;
        assert_eq!(g.submitted, activity);
        for secs in [1, 2, 4, 8, 16, 30, 30] {
            g.failed(t);
            assert_ne!(g.submitted, activity);
            let retry = t + Duration::from_secs(secs);
            assert_eq!(g.deadline(t, false), Some(retry));
            assert_eq!(g.deadline(retry, false), None);
            t = retry;
        }
        g.record(t, activity.clone(), 1);
        g.failures = 0;
        assert_eq!(g.submitted, activity);
        g.failed(t);
        assert_eq!(g.deadline(t, false), Some(t + Duration::from_secs(1)));
    }

    #[test]
    fn duplicate_submission_does_not_open_a_socket() {
        let mut d = Discord::default();
        let activity = Activity::new().details("தமிழ்");
        d.gate.record(
            Instant::now(),
            Some(serde_json::to_vec(&activity).unwrap()),
            1,
        );
        assert_eq!(d.update(Some(activity), 1), None);
        assert_eq!(d.gate.calls.len(), 1);
        assert!(d.client.is_none());
    }
}
