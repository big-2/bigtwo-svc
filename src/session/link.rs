//! One-time codes for using a player on another device. Kept in memory: there is one server.

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use rand::Rng;

pub const CODE_LIFETIME: Duration = Duration::from_secs(10 * 60);
/// No 0, O, 1, I or L, which are easily mistaken for each other.
const ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
const CODE_LEN: usize = 8;
const MAX_FAILURES: u32 = 10;
const FAILURE_WINDOW: Duration = Duration::from_secs(10 * 60);
const MAX_TRACKED_FAILURES: usize = 10_000;

#[derive(Debug, PartialEq, Eq)]
pub enum LinkError {
    UnknownCode,
    TooManyTries,
}

#[derive(Clone)]
pub struct LinkCode {
    pub player_id: String,
    expires: Instant,
}

#[derive(Default)]
struct State {
    codes: HashMap<String, LinkCode>,
    /// Failed tries per player, and when the first of them was.
    failures: HashMap<String, (u32, Instant)>,
}

#[derive(Default)]
pub struct LinkCodes(Mutex<State>);

/// The stored form of a typed code: case, spaces and dashes do not matter.
pub fn normalize(code: &str) -> String {
    code.chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

impl LinkCodes {
    /// A new code for the player, replacing their last one. Shown as `ABCD-EFGH`.
    pub fn create(&self, player_id: &str, now: Instant) -> String {
        let mut rng = rand::rng();
        let mut code: String = (0..CODE_LEN)
            .map(|_| ALPHABET[rng.random_range(0..ALPHABET.len())] as char)
            .collect();
        let mut state = self.0.lock().unwrap();
        state
            .codes
            .retain(|_, entry| entry.player_id != player_id && now < entry.expires);
        state.codes.insert(
            code.clone(),
            LinkCode {
                player_id: player_id.to_string(),
                expires: now + CODE_LIFETIME,
            },
        );
        code.insert(CODE_LEN / 2, '-');
        code
    }

    /// Looks up a normalized code without using it. Wrong codes count against `caller`.
    pub fn find(&self, caller: &str, code: &str, now: Instant) -> Result<LinkCode, LinkError> {
        let mut state = self.0.lock().unwrap();
        state
            .failures
            .retain(|_, (_, since)| now < *since + FAILURE_WINDOW);
        if matches!(state.failures.get(caller), Some((count, _)) if *count >= MAX_FAILURES) {
            return Err(LinkError::TooManyTries);
        }
        if let Some(entry) = state.codes.get(code).filter(|entry| now < entry.expires) {
            return Ok(entry.clone());
        }
        if state.failures.len() >= MAX_TRACKED_FAILURES && !state.failures.contains_key(caller) {
            let oldest = state
                .failures
                .iter()
                .min_by_key(|(_, (_, since))| *since)
                .map(|(player, _)| player.clone());
            if let Some(oldest) = oldest {
                state.failures.remove(&oldest);
            }
        }
        state
            .failures
            .entry(caller.to_string())
            .or_insert((0, now))
            .0 += 1;
        Err(LinkError::UnknownCode)
    }

    /// Uses the code. False if someone else just did.
    pub fn take(&self, code: &str) -> bool {
        self.0.lock().unwrap().codes.remove(code).is_some()
    }

    /// Makes a taken code usable again after linking failed, unless a newer one replaced it.
    pub fn put_back(&self, code: &str, entry: LinkCode) {
        let mut state = self.0.lock().unwrap();
        if !state
            .codes
            .values()
            .any(|other| other.player_id == entry.player_id)
        {
            state.codes.insert(code.to_string(), entry);
        }
    }

    pub fn remove_player(&self, player_id: &str) {
        self.0
            .lock()
            .unwrap()
            .codes
            .retain(|_, entry| entry.player_id != player_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_use_the_clear_alphabet_and_work_once() {
        let codes = LinkCodes::default();
        let now = Instant::now();
        let shown = codes.create("a", now);
        assert_eq!(shown.len(), 9);
        assert_eq!(&shown[4..5], "-");
        let code = normalize(&format!(" {} ", shown.to_lowercase()));
        assert!(code.bytes().all(|b| ALPHABET.contains(&b)));
        assert_eq!(codes.find("b", &code, now).ok().unwrap().player_id, "a");
        assert!(codes.take(&code));
        assert!(!codes.take(&code));
        assert!(codes.find("b", &code, now).is_err());
    }

    #[test]
    fn a_new_code_replaces_the_old_one_and_codes_expire() {
        let codes = LinkCodes::default();
        let now = Instant::now();
        let old = normalize(&codes.create("a", now));
        let new = normalize(&codes.create("a", now));
        assert!(codes.find("b", &old, now).is_err());
        assert!(codes.find("b", &new, now).is_ok());
        assert!(codes.find("b", &new, now + CODE_LIFETIME).is_err());
    }

    #[test]
    fn a_failed_link_leaves_the_code_usable() {
        let codes = LinkCodes::default();
        let now = Instant::now();
        let code = normalize(&codes.create("a", now));
        let entry = codes.find("b", &code, now).ok().unwrap();
        codes.take(&code);
        codes.put_back(&code, entry);
        assert!(codes.find("b", &code, now).is_ok());
    }

    #[test]
    fn failed_tries_are_limited_per_player_for_a_while() {
        let codes = LinkCodes::default();
        let now = Instant::now();
        let code = normalize(&codes.create("a", now));
        for _ in 0..MAX_FAILURES {
            assert_eq!(
                codes.find("b", "WRONG", now).err(),
                Some(LinkError::UnknownCode)
            );
        }
        assert_eq!(
            codes.find("b", &code, now).err(),
            Some(LinkError::TooManyTries)
        );
        assert!(codes.find("c", &code, now).is_ok());
        let later = now + FAILURE_WINDOW;
        assert_eq!(
            codes.find("b", "WRONG", later).err(),
            Some(LinkError::UnknownCode)
        );
    }

    #[test]
    fn tracked_failures_stay_bounded() {
        let codes = LinkCodes::default();
        let now = Instant::now();
        for i in 0..MAX_TRACKED_FAILURES + 5 {
            let _ = codes.find(&i.to_string(), "WRONG", now);
        }
        assert_eq!(codes.0.lock().unwrap().failures.len(), MAX_TRACKED_FAILURES);
    }
}
