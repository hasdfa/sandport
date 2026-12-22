use axum::http::{HeaderMap, header};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tokio::sync::watch;

pub const SESSION_TTL: Duration = Duration::from_secs(12 * 60 * 60);
pub const MAX_SESSIONS: usize = 32;
pub const FAILURE_WINDOW: Duration = Duration::from_secs(60);
pub const MAX_FAILURES: usize = 10;
const TOKEN_BYTES: usize = 32;

pub struct Sessions {
    ttl: Duration,
    state: Mutex<State>,
    /// Bumped whenever a session is removed so open terminals can recheck theirs.
    revoked: watch::Sender<()>,
}

#[derive(Default)]
struct State {
    /// SHA-256 of the cookie token -> absolute expiry.
    live: HashMap<[u8; 32], Instant>,
    failures: VecDeque<Instant>,
}

impl Sessions {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            state: Mutex::default(),
            revoked: watch::Sender::new(()),
        }
    }

    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Creates a session, evicting expired ones and then the oldest when full.
    pub fn create(&self) -> String {
        let mut bytes = [0u8; TOKEN_BYTES];
        getrandom::fill(&mut bytes).expect("operating system random source");
        let token = hex::encode(bytes);
        let now = Instant::now();
        let mut state = self.state();
        let before = state.live.len();
        state.live.retain(|_, expiry| *expiry > now);
        while state.live.len() >= MAX_SESSIONS {
            let oldest = state.live.iter().min_by_key(|(_, e)| **e).map(|(k, _)| *k);
            oldest.map(|k| state.live.remove(&k));
        }
        if state.live.len() < before {
            self.revoked.send_replace(());
        }
        state.live.insert(digest(&token), now + self.ttl);
        token
    }

    pub fn valid(&self, token: Option<&str>) -> bool {
        self.expiry(token).is_some()
    }

    /// Returns the session's absolute expiry while it is still valid.
    pub fn expiry(&self, token: Option<&str>) -> Option<Instant> {
        let key = digest(token?);
        let mut state = self.state();
        match state.live.get(&key) {
            Some(expiry) if *expiry > Instant::now() => Some(*expiry),
            Some(_) => {
                state.live.remove(&key);
                None
            }
            None => None,
        }
    }

    pub fn remove(&self, token: Option<&str>) {
        if let Some(token) = token
            && self.state().live.remove(&digest(token)).is_some()
        {
            self.revoked.send_replace(());
        }
    }

    pub fn revocations(&self) -> watch::Receiver<()> {
        self.revoked.subscribe()
    }

    /// Global failed-login throttle; a single operator does not need per-client buckets.
    pub fn throttled(&self) -> bool {
        let mut state = self.state();
        let cutoff = Instant::now().checked_sub(FAILURE_WINDOW);
        while state
            .failures
            .front()
            .is_some_and(|t| cutoff.is_some_and(|c| *t < c))
        {
            state.failures.pop_front();
        }
        state.failures.len() >= MAX_FAILURES
    }

    pub fn record_failure(&self) {
        self.state().failures.push_back(Instant::now());
    }
}

fn digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

pub fn password_matches(expected: &[u8; 32], candidate: &str) -> bool {
    let candidate: [u8; 32] = Sha256::digest(candidate.as_bytes()).into();
    expected.ct_eq(&candidate).into()
}

pub fn cookie_name(secure: bool) -> &'static str {
    // The __Host- prefix makes browsers refuse the cookie unless it is Secure, host-only and Path=/.
    if secure {
        "__Host-sandport_dashboard"
    } else {
        "sandport_dashboard"
    }
}

pub fn read_cookie(headers: &HeaderMap, secure: bool) -> Option<&str> {
    let name = cookie_name(secure);
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v)
        .filter(|v| v.len() == TOKEN_BYTES * 2 && v.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub fn set_cookie(secure: bool, token: Option<&str>, ttl: Duration) -> String {
    let (value, age) = match token {
        Some(t) => (t, ttl.as_secs()),
        None => ("", 0),
    };
    // Loopback can share a host with Sandport's /preview routes on a different port.
    let path = if secure { "/" } else { "/api" };
    format!(
        "{}={value}; Path={path}; Max-Age={age}; HttpOnly; SameSite=Strict{}",
        cookie_name(secure),
        if secure { "; Secure" } else { "" }
    )
}
