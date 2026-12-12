//! Sender avatars from the address book: the saved contact's photo for an
//! address, decoded once for the sizes the avatar shows at and kept for the
//! session.
//!
//! Contact photos are local data, so loading them needs no remote-image
//! opt-in. A photo that is missing or fails to decode is remembered as
//! missing, and the address keeps its initials and hue instead.

use crate::{ProfileAvatarImages, UiSender, avatar_tone, favicon, mail::CoreMailSource};
use std::collections::{HashMap, HashSet};
use tokio::runtime::Handle;

/// How many contact photos load at once, like the sender icons.
const CONCURRENCY: usize = 4;

pub(crate) struct SenderAvatarUpdate {
    email: String,
    pixel_sides: (u32, u32),
    generation: u64,
    images: Option<ProfileAvatarImages>,
}

/// The decoded contact photos of sender addresses, with the negative cache
/// of addresses that have none.
#[derive(Default)]
pub(crate) struct SenderAvatars {
    images: HashMap<String, ProfileAvatarImages>,
    pending: HashSet<String>,
    missing: HashSet<String>,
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

    /// The contact photo loaded for `address`, if any.
    pub(crate) fn images_for(&self, address: &str) -> Option<&ProfileAvatarImages> {
        self.images.get(&avatar_tone::address_key(address))
    }

    /// Forget every loaded photo: the address book changed. Returns whether
    /// any row had one to forget.
    pub(crate) fn invalidate(&mut self) -> bool {
        let had = !self.images.is_empty();
        self.generation = self.generation.wrapping_add(1);
        self.images.clear();
        self.pending.clear();
        self.missing.clear();
        had
    }

    /// Take one loaded photo. Returns whether a row now shows one that did
    /// not before.
    pub(crate) fn apply(&mut self, update: SenderAvatarUpdate) -> bool {
        if update.pixel_sides != self.pixel_sides || update.generation != self.generation {
            return false;
        }
        self.pending.remove(&update.email);
        match update.images {
            Some(images) => {
                self.missing.remove(&update.email);
                self.images.insert(update.email, images);
                true
            }
            None => {
                self.missing.insert(update.email);
                false
            }
        }
    }

    /// Start loading contact photos for `addresses` that have none yet.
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
            self.images.clear();
            self.pending.clear();
            self.missing.clear();
        }
        let slots = CONCURRENCY.saturating_sub(self.pending.len());
        if slots == 0 {
            return;
        }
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
                let images = match core.sender_photo(account_id, email.clone()).await {
                    Ok(Some(bytes)) => {
                        favicon::decode_profile_avatars(bytes, pixel_sides.0, pixel_sides.1)
                            .await
                            .ok()
                    }
                    _ => None,
                };
                let _ = tx
                    .send(SenderAvatarUpdate {
                        email,
                        pixel_sides,
                        generation,
                        images,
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
}
