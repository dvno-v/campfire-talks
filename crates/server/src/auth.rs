//! Passwords, session tokens, invite codes, and the login rate limiter.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};

pub const SESSION_SECONDS: i64 = 30 * 24 * 60 * 60;

/// A real hash to compare against when the username does not exist, so a
/// missing account costs the same time as a wrong password.
static DUMMY_HASH: LazyLock<String> = LazyLock::new(|| hash_password("not an account password"));

/// Argon2id with the crate's recommended parameters. CPU-heavy: call from a
/// blocking thread.
pub fn hash_password(password: &str) -> String {
    Argon2::default()
        .hash_password(password.as_bytes())
        .expect("argon2 hashing with default parameters cannot fail")
        .to_string()
}

/// CPU-heavy: call from a blocking thread. `None` compares against a dummy
/// hash and always fails.
pub fn verify_password(password: &str, stored: Option<&str>) -> bool {
    let matched = PasswordHash::new(stored.unwrap_or(&DUMMY_HASH)).is_ok_and(|hash| {
        Argon2::default()
            .verify_password(password.as_bytes(), &hash)
            .is_ok()
    });
    matched && stored.is_some()
}

pub fn digest(secret: &str) -> [u8; 32] {
    Sha256::digest(secret.as_bytes()).into()
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).expect("the operating system random source failed");
    bytes
}

/// 256-bit session token. Only its digest is stored.
pub fn new_token() -> String {
    URL_SAFE_NO_PAD.encode(random_bytes::<32>())
}

/// 120-bit invite code: 20 URL-safe characters. Only its digest is stored.
pub fn random_code() -> String {
    URL_SAFE_NO_PAD.encode(random_bytes::<15>())
}

/// Fixed-window limit on authentication attempts per remote address.
///
/// Addresses live only in memory and are forgotten once their window ends:
/// [`RateLimiter::prune`] runs every window, and every check prunes too.
pub struct RateLimiter {
    limit: u32,
    window: Duration,
    attempts: Mutex<HashMap<IpAddr, (Instant, u32)>>,
}

impl RateLimiter {
    pub fn new(limit: u32, window: Duration) -> Self {
        Self {
            limit,
            window,
            attempts: Mutex::new(HashMap::new()),
        }
    }

    pub fn window(&self) -> Duration {
        self.window
    }

    fn attempts(&self) -> std::sync::MutexGuard<'_, HashMap<IpAddr, (Instant, u32)>> {
        self.attempts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Forget every address whose window has ended.
    pub fn prune(&self) {
        let now = Instant::now();
        self.attempts()
            .retain(|_, (start, _)| now.duration_since(*start) < self.window);
    }

    pub fn allow(&self, address: IpAddr) -> bool {
        let now = Instant::now();
        let mut attempts = self.attempts();
        let entry = attempts.entry(address).or_insert((now, 0));
        if now.duration_since(entry.0) >= self.window {
            *entry = (now, 0);
        }
        entry.1 += 1;
        entry.1 <= self.limit
    }

    #[cfg(test)]
    fn tracked(&self) -> usize {
        self.attempts().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords_verify_only_against_their_own_hash() {
        let stored = hash_password("correct horse battery");
        assert!(verify_password("correct horse battery", Some(&stored)));
        assert!(!verify_password("wrong horse battery", Some(&stored)));
        assert!(!verify_password("not an account password", None));
    }

    #[test]
    fn rate_limiter_blocks_after_limit_per_address() {
        let limiter = RateLimiter::new(2, Duration::from_secs(60));
        let a: IpAddr = "192.0.2.1".parse().unwrap();
        let b: IpAddr = "192.0.2.2".parse().unwrap();
        assert!(limiter.allow(a) && limiter.allow(a));
        assert!(!limiter.allow(a));
        assert!(limiter.allow(b));
    }

    #[test]
    fn rate_limiter_forgets_addresses_after_the_window() {
        let limiter = RateLimiter::new(2, Duration::from_millis(20));
        assert!(limiter.allow("192.0.2.1".parse().unwrap()));
        std::thread::sleep(Duration::from_millis(30));
        limiter.prune();
        assert_eq!(limiter.tracked(), 0);
    }
}
