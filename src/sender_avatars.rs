//! Sender avatars: the saved contact's photo for an address, or the photo
//! the mail server has, decoded once for the sizes the avatar shows at and
//! kept for the session.
//!
//! Contact photos are local data and server photos come from the account's
//! own mail server, so loading them needs no remote-image opt-in. A photo
//! that is missing is remembered as missing, and the address keeps its
//! initials and hue instead. A failed load is retried with a growing delay.

use crate::{ProfileAvatarImages, UiSender, avatar_tone, favicon, mail::CoreMailSource};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    time::Instant,
};
use tokio::runtime::Handle;

/// How many sender photos load at once, like the sender icons.
const CONCURRENCY: usize = 4;
/// Decoded photos kept for the session before the oldest give way. Each is a
/// few kilobytes.
const MAX_CACHED: usize = 512;

pub(crate) struct SenderAvatarUpdate {
    email: String,
    pixel_sides: (u32, u32),
    generation: u64,
    images: Option<ProfileAvatarImages>,
    /// The load errored, so it is worth trying again rather than remembering
    /// the address as having no photo.
    failed: bool,
}

/// The decoded sender photos, with the negative cache of addresses that have
/// none and the backoff of the ones that failed.
#[derive(Default)]
pub(crate) struct SenderAvatars {
    images: HashMap<String, ProfileAvatarImages>,
    /// The order photos were last used in, so the least recently shown can
    /// give way.
    order: RefCell<VecDeque<String>>,
    pending: HashSet<String>,
    missing: HashSet<String>,
    /// When a failed address may be asked again, with its attempt count.
    retry: HashMap<String, (u8, Instant)>,
    pixel_sides: (u32, u32),
    generation: u64,
    /// Where loaded photos go; absent in tests that never load any.
    tx: Option<UiSender<SenderAvatarUpdate>>,
}

impl SenderAvatars {
    pub(crate) fn new(tx: UiSender<SenderAvatarUpdate>) -> Self {
        Self {
            tx: Some(tx),
            ..Self::default()
        }
    }

    /// The sender photo loaded for `address`, if any. Showing it keeps it
    /// from being the next to give way.
    pub(crate) fn images_for(&self, address: &str) -> Option<&ProfileAvatarImages> {
        let key = avatar_tone::address_key(address);
        let images = self.images.get(&key)?;
        let mut order = self.order.borrow_mut();
        if let Some(position) = order.iter().position(|entry| entry == &key) {
            order.remove(position);
        }
        order.push_back(key);
        Some(images)
    }

    /// When the earliest failed load may be tried again.
    pub(crate) fn next_retry(&self) -> Option<Instant> {
        self.retry.values().map(|(_, retry_at)| *retry_at).min()
    }

    /// Forget every loaded photo: the address book changed. Returns whether
    /// any row had one to forget.
    pub(crate) fn invalidate(&mut self) -> bool {
        let had = !self.images.is_empty();
        self.generation = self.generation.wrapping_add(1);
        self.clear();
        had
    }

    fn clear(&mut self) {
        self.images.clear();
        self.order.borrow_mut().clear();
        self.pending.clear();
        self.missing.clear();
        self.retry.clear();
    }

    /// Take one load result. Returns whether the caller should refresh its
    /// rows: an accepted answer means another address may now be asked for.
    pub(crate) fn apply(&mut self, update: SenderAvatarUpdate) -> bool {
        if update.pixel_sides != self.pixel_sides || update.generation != self.generation {
            return false;
        }
        self.pending.remove(&update.email);
        if update.failed {
            let attempts = self
                .retry
                .get(&update.email)
                .map_or(1, |(attempts, _)| attempts.saturating_add(1));
            let retry_at = Instant::now() + crate::favicon_retry_delay(attempts);
            self.retry.insert(update.email, (attempts, retry_at));
            return true;
        }
        self.retry.remove(&update.email);
        match update.images {
            Some(images) => {
                self.missing.remove(&update.email);
                if self.images.insert(update.email.clone(), images).is_none() {
                    self.order.borrow_mut().push_back(update.email);
                }
                let mut order = self.order.borrow_mut();
                while order.len() > MAX_CACHED {
                    if let Some(oldest) = order.pop_front() {
                        self.images.remove(&oldest);
                    }
                }
            }
            None => {
                self.missing.insert(update.email);
            }
        }
        true
    }

    /// Start loading sender photos for `addresses` that have none yet.
    pub(crate) fn schedule(
        &mut self,
        core: &CoreMailSource,
        runtime: &Handle,
        addresses: impl IntoIterator<Item = (String, i64)>,
        pixel_sides: (u32, u32),
    ) {
        let Some(tx) = self.tx.clone() else {
            return;
        };
        if self.pixel_sides != pixel_sides {
            self.pixel_sides = pixel_sides;
            self.generation = self.generation.wrapping_add(1);
            self.clear();
        }
        let slots = CONCURRENCY.saturating_sub(self.pending.len());
        if slots == 0 {
            return;
        }
        let now = Instant::now();
        let mut seen = HashSet::new();
        let mut to_fetch = Vec::new();
        for (address, account_id) in addresses {
            let email = avatar_tone::address_key(&address);
            if email.is_empty() || !seen.insert(email.clone()) {
                continue;
            }
            if self.images.contains_key(&email)
                || self.missing.contains(&email)
                || self.pending.contains(&email)
                || self
                    .retry
                    .get(&email)
                    .is_some_and(|(_, retry_at)| *retry_at > now)
            {
                continue;
            }
            self.pending.insert(email.clone());
            to_fetch.push((email, account_id));
            if to_fetch.len() == slots {
                break;
            }
        }
        for (email, account_id) in to_fetch {
            let core = core.clone();
            let tx = tx.clone();
            let generation = self.generation;
            runtime.spawn(async move {
                let (images, failed) = match core.sender_photo(account_id, email.clone()).await {
                    Ok(Some(bytes)) => (
                        favicon::decode_profile_avatars(bytes, pixel_sides.0, pixel_sides.1)
                            .await
                            .ok(),
                        false,
                    ),
                    Ok(None) => (None, false),
                    Err(_) => (None, true),
                };
                let _ = tx
                    .send(SenderAvatarUpdate {
                        email,
                        pixel_sides,
                        generation,
                        images,
                        failed,
                    })
                    .await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::favicon::FaviconImage;

    fn images() -> ProfileAvatarImages {
        let image = || FaviconImage {
            width: 1,
            height: 1,
            pixels: [0, 0, 0, 0].into(),
        };
        ProfileAvatarImages {
            small: image(),
            regular: image(),
        }
    }

    fn update(email: &str, pixel_sides: (u32, u32), generation: u64) -> SenderAvatarUpdate {
        SenderAvatarUpdate {
            email: email.to_owned(),
            pixel_sides,
            generation,
            images: Some(images()),
            failed: false,
        }
    }

    #[test]
    fn a_loaded_photo_is_kept_by_any_case_of_its_address() {
        let mut avatars = SenderAvatars {
            pixel_sides: (20, 30),
            ..Default::default()
        };
        assert!(avatars.apply(update("person@example.com", (20, 30), 0)));
        assert!(avatars.images_for(" Person@Example.COM ").is_some());
    }

    #[test]
    fn a_photo_of_another_size_or_an_older_address_book_is_dropped() {
        let mut avatars = SenderAvatars {
            pixel_sides: (20, 30),
            ..Default::default()
        };
        assert!(!avatars.apply(update("a@example.com", (10, 10), 0)));
        assert!(avatars.images_for("a@example.com").is_none());
        avatars.invalidate();
        assert!(!avatars.apply(update("b@example.com", (20, 30), 0)));
        assert!(avatars.images_for("b@example.com").is_none());
    }

    #[test]
    fn an_address_without_a_photo_still_lets_the_next_one_load() {
        let mut avatars = SenderAvatars {
            pixel_sides: (20, 30),
            ..Default::default()
        };
        let mut none = update("a@example.com", (20, 30), 0);
        none.images = None;
        // The answer must ask the caller to refresh, which starts the next
        // address: a `false` would leave the queue stalled.
        assert!(avatars.apply(none));
        assert!(avatars.apply(update("b@example.com", (20, 30), 0)));
    }

    #[test]
    fn the_photo_shown_last_gives_way_last() {
        let mut avatars = SenderAvatars {
            pixel_sides: (20, 30),
            ..Default::default()
        };
        for index in 0..MAX_CACHED {
            assert!(avatars.apply(update(&format!("{index}@example.com"), (20, 30), 0)));
        }
        // Showing the first again makes the second the next to go.
        assert!(avatars.images_for("0@example.com").is_some());
        assert!(avatars.apply(update("extra@example.com", (20, 30), 0)));
        assert!(avatars.images_for("0@example.com").is_some());
        assert!(avatars.images_for("1@example.com").is_none());
    }

    #[test]
    fn a_failed_load_is_retried_later_not_remembered_as_missing() {
        let mut avatars = SenderAvatars {
            pixel_sides: (20, 30),
            ..Default::default()
        };
        let mut failed = update("a@example.com", (20, 30), 0);
        failed.failed = true;
        failed.images = None;
        assert!(avatars.apply(failed));
        assert!(avatars.retry.contains_key("a@example.com"));
        assert!(!avatars.missing.contains("a@example.com"));
        // A later success clears the backoff.
        assert!(avatars.apply(update("a@example.com", (20, 30), 0)));
        assert!(!avatars.retry.contains_key("a@example.com"));
    }
}
