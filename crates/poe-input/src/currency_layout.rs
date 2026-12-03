//! Built-in slot layout for the standard Path of Exile currency tab.
//!
//! The currency tab is not a uniform grid: the center ornament splits some
//! rows and the slot rows have different widths. Slot coordinates are
//! normalized to the stash-panel content crop used by the calibration overlay.
//! Place that overlay over the live stash content; the client slot point is
//! then `rect.origin + slot * rect.size`.
//!
//! Update this file when the game changes the currency-tab layout.

use std::collections::BTreeMap;

use crate::calibration::{NormPoint, NormRect, TabLayout};

/// Column centers inside the reference panel crop, left to right.
const COLUMNS: [f32; 8] = [
    0.0427, 0.1402, 0.2378, 0.4146, 0.5183, 0.6402, 0.7622, 0.8841,
];

/// Row centers inside the reference panel crop, top to bottom.
const ROWS: [f32; 5] = [0.1393, 0.2869, 0.4344, 0.5820, 0.7295];

/// Standard currency-tab rows in reading order. The first four rows have eight
/// slots; the fifth row has six because the center ornament occupies two.
const ROW_0: [&str; 8] = [
    "wisdom_fragment",
    "wisdom_scroll",
    "hinekora_lock",
    "mirror",
    "whetstone",
    "armourers_scrap",
    "glassblowers_bauble",
    "gemcutters_prism",
];
const ROW_1: [&str; 8] = [
    "transmute",
    "alt",
    "aug",
    "divine",
    "mirror_shard",
    "alch",
    "chaos",
    "blessing",
];
const ROW_2: [&str; 8] = [
    "sacred",
    "transmute_shard",
    "alt_shard",
    "regal",
    "annulment",
    "exalted",
    "alch_shard",
    "jewellers",
];
const ROW_3: [&str; 8] = [
    "fusing",
    "chromatic",
    "fracturing",
    "instilling",
    "enkindling",
    "scour",
    "regret",
    "unmaking",
];
const ROW_4: [(&str, usize); 6] = [
    ("fracturing_shard", 0),
    ("ancient", 1),
    ("chance", 2),
    ("stacked_deck", 5),
    ("vaal", 6),
    ("reflecting_mist", 7),
];

pub fn currency_tab_slots() -> BTreeMap<String, NormPoint> {
    let mut slots = BTreeMap::new();
    for (row_index, row) in [ROW_0, ROW_1, ROW_2, ROW_3].iter().enumerate() {
        for (column_index, key) in row.iter().enumerate() {
            slots.insert(
                (*key).to_string(),
                NormPoint::new(COLUMNS[column_index], ROWS[row_index]),
            );
        }
    }
    for (key, column_index) in ROW_4 {
        slots.insert(
            key.to_string(),
            NormPoint::new(COLUMNS[column_index], ROWS[4]),
        );
    }
    slots
}

/// Build a currency-tab layout anchored at the overlay rectangle.
pub fn currency_tab_layout(rect: NormRect) -> TabLayout {
    TabLayout {
        reference: None,
        rect,
        slots: currency_tab_slots(),
    }
}

/// Default client-normalized positions for the supported currencies.
/// These are derived from the reference screenshot's stash-panel crop and are
/// intended as a starting point; drag them in the UI to match the live game.
pub fn currency_tab_supported_defaults() -> BTreeMap<String, NormPoint> {
    let panel = NormRect::new(
        60.0 / 1129.0,
        180.0 / 1031.0,
        820.0 / 1129.0,
        610.0 / 1031.0,
    );
    let layout = currency_tab_layout(panel);
    [
        "transmute",
        "alt",
        "aug",
        "regal",
        "alch",
        "scour",
        "chaos",
        "wisdom_scroll",
        "exalted",
        "annulment",
    ]
    .iter()
    .filter_map(|key| {
        layout
            .slot_point(key)
            .map(|point| ((*key).to_string(), point))
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn currency_layout_has_all_slots_and_supported_keys() {
        let slots = currency_tab_slots();
        assert_eq!(slots.len(), 38);
        for key in [
            "transmute",
            "alt",
            "aug",
            "regal",
            "alch",
            "scour",
            "chaos",
            "wisdom_scroll",
            "exalted",
            "annulment",
        ] {
            assert!(slots.contains_key(key), "missing {key}");
        }
        for slot in slots.values() {
            assert!(slot.is_valid());
        }
    }

    #[test]
    fn supported_defaults_cover_the_bot_currencies() {
        let defaults = currency_tab_supported_defaults();
        assert_eq!(defaults.len(), 10);
        for key in [
            "transmute",
            "alt",
            "aug",
            "regal",
            "alch",
            "scour",
            "chaos",
            "wisdom_scroll",
            "exalted",
            "annulment",
        ] {
            let point = defaults.get(key).unwrap();
            assert!(point.is_valid());
        }
    }

    #[test]
    fn layout_transforms_slot_into_client_space() {
        let layout = currency_tab_layout(NormRect::new(0.1, 0.2, 0.6, 0.4));
        let point = layout.slot_point("chaos").unwrap();
        let slot = layout.slots.get("chaos").unwrap();
        assert!((point.x - (0.1 + slot.x * 0.6)).abs() < 1e-6);
        assert!((point.y - (0.2 + slot.y * 0.4)).abs() < 1e-6);
    }
}
