//! The color an avatar without a picture takes: a hue on `Avatar`'s color
//! wheel (ui/components/avatar.slint), picked from the person's or the
//! account's address. The same address gets the same hue in every view, from
//! the mail list and the reader to Contacts and the sidebars, and across
//! launches.
//!
//! A conversation may adjust a participant's hue when two of them would look
//! alike, so everyone in one thread stays distinguishable: see
//! [`conversation_tones`].

use std::collections::{BTreeSet, HashMap};

/// The closest two hues in one conversation may be, in degrees. Hues 24°
/// apart read as different colors even on a small avatar.
pub(crate) const MIN_TONE_SEPARATION: i32 = 24;

/// `address`, trimmed and lowercased, as the tone functions and the avatar
/// caches key it. Unicode lowercasing can depend on surrounding characters
/// (Greek sigma), so non-ASCII addresses go through the full lowercase.
pub(crate) fn address_key(address: &str) -> String {
    let address = address.trim();
    if address.is_ascii() {
        address.to_ascii_lowercase()
    } else {
        address.to_lowercase()
    }
}

/// The hue, in degrees from 0 to 359, for `address`. Case and surrounding
/// space don't change it.
pub(crate) fn avatar_tone(address: &str) -> i32 {
    // FNV-1a gives a stable, inexpensive hue.
    let mut hash = 0x811c_9dc5_u32;
    for byte in address_key(address).bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    (hash % 360) as i32
}

/// How far apart two hues are on the wheel, in degrees.
fn tone_distance(a: i32, b: i32) -> i32 {
    let distance = (a - b).rem_euclid(360);
    distance.min(360 - distance)
}

pub(crate) fn resolved_tone(tones: &HashMap<String, i32>, address: &str) -> i32 {
    tones
        .get(&address_key(address))
        .copied()
        .unwrap_or_else(|| avatar_tone(address))
}

/// The hue of every participant of one conversation, kept at least
/// [`MIN_TONE_SEPARATION`] apart while the wheel has room for them.
///
/// Addresses are visited in sorted order, so the result depends only on who
/// takes part, not on the order the messages arrived in. A participant whose
/// own hue would sit too close to one already assigned moves forward to the
/// first free hue. When that packing leaves two hues too close but the wheel
/// could hold everyone (up to fifteen people), the hues are spread evenly
/// instead. Past that, separation is best effort.
pub(crate) fn conversation_tones<'a>(
    addresses: impl IntoIterator<Item = &'a str>,
) -> HashMap<String, i32> {
    let addresses = addresses
        .into_iter()
        .map(address_key)
        .filter(|address| !address.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let assigned = assign_tones(&addresses);
    addresses.into_iter().zip(assigned).collect()
}

/// How many hues fit on the wheel at [`MIN_TONE_SEPARATION`].
pub(crate) const MAX_SEPARATED_TONES: usize = (360 / MIN_TONE_SEPARATION) as usize;

fn assign_tones(addresses: &[String]) -> Vec<i32> {
    let mut assigned = Vec::with_capacity(addresses.len());
    for address in addresses {
        let base = avatar_tone(address);
        let mut hue = base;
        for offset in 0..360 {
            let candidate = (base + offset).rem_euclid(360);
            if assigned
                .iter()
                .all(|other| tone_distance(candidate, *other) >= MIN_TONE_SEPARATION)
            {
                hue = candidate;
                break;
            }
        }
        assigned.push(hue);
    }
    let separated = || {
        assigned.iter().enumerate().all(|(index, a)| {
            assigned[index + 1..]
                .iter()
                .all(|b| tone_distance(*a, *b) >= MIN_TONE_SEPARATION)
        })
    };
    if addresses.len() <= MAX_SEPARATED_TONES && !separated() {
        // Even slots around the wheel, anchored on the first address's hue.
        let anchor = avatar_tone(&addresses[0]);
        let count = i32::try_from(addresses.len()).unwrap_or(i32::MAX);
        assigned = (0..count)
            .map(|index| (anchor + index * 360 / count).rem_euclid(360))
            .collect();
    }
    assigned
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_keeps_its_color_whatever_its_case() {
        let tone = avatar_tone("person@example.com");
        assert_eq!(tone, avatar_tone("  Person@Example.COM  "));
        assert!((0..360).contains(&tone));
    }

    #[test]
    fn different_addresses_land_on_mostly_different_hues() {
        let hues = (0..64)
            .map(|index| avatar_tone(&format!("person{index}@example.com")))
            .collect::<std::collections::HashSet<_>>();
        assert!(
            hues.len() >= 54,
            "64 addresses should spread over the wheel, got {} hues",
            hues.len()
        );
    }

    #[test]
    fn a_conversation_stays_distinguishable() {
        for count in [10, 12, 14, 15] {
            let addresses = (0..count)
                .map(|index| format!("person{index}@example.com"))
                .collect::<Vec<_>>();
            let tones = conversation_tones(addresses.iter().map(String::as_str));
            let assigned = tones.values().copied().collect::<Vec<_>>();
            assert_eq!(assigned.len(), addresses.len());
            for (index, a) in assigned.iter().enumerate() {
                for b in &assigned[index + 1..] {
                    assert!(
                        tone_distance(*a, *b) >= MIN_TONE_SEPARATION,
                        "{count} people: {a} and {b} are too close"
                    );
                }
            }
        }
    }

    #[test]
    fn a_conversation_keeps_its_tones_whatever_the_message_order() {
        let first = conversation_tones(["b@example.com", "a@example.com", "c@example.com"]);
        let second = conversation_tones(["c@example.com", "b@example.com", "a@example.com"]);
        assert_eq!(first, second);
    }

    #[test]
    fn one_address_keeps_its_plain_hue() {
        let tones = conversation_tones(["person@example.com"]);
        assert_eq!(
            tones.get("person@example.com").copied(),
            Some(avatar_tone("person@example.com"))
        );
    }
}
