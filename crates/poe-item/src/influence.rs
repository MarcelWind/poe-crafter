//! Classic item influences and their Path of Building spawn-weight keys.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Influence {
    Shaper,
    Elder,
    Crusader,
    Redeemer,
    Hunter,
    Warlord,
}

impl Influence {
    /// Internal key used by PoB `influenceTags` on base items.
    pub fn pob_key(self) -> &'static str {
        match self {
            Influence::Shaper => "shaper",
            Influence::Elder => "elder",
            Influence::Crusader => "crusader",
            Influence::Redeemer => "eyrie",
            Influence::Hunter => "basilisk",
            Influence::Warlord => "adjudicator",
        }
    }

    pub fn display(self) -> &'static str {
        match self {
            Influence::Shaper => "Shaper",
            Influence::Elder => "Elder",
            Influence::Crusader => "Crusader",
            Influence::Redeemer => "Redeemer",
            Influence::Hunter => "Hunter",
            Influence::Warlord => "Warlord",
        }
    }

    pub fn from_item_line(line: &str) -> Option<Self> {
        match line {
            "Shaper Item" => Some(Influence::Shaper),
            "Elder Item" => Some(Influence::Elder),
            "Crusader Item" => Some(Influence::Crusader),
            "Redeemer Item" => Some(Influence::Redeemer),
            "Hunter Item" => Some(Influence::Hunter),
            "Warlord Item" => Some(Influence::Warlord),
            _ => None,
        }
    }

    pub const ALL: [Influence; 6] = [
        Influence::Shaper,
        Influence::Elder,
        Influence::Crusader,
        Influence::Redeemer,
        Influence::Hunter,
        Influence::Warlord,
    ];
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_display_names_and_pob_keys() {
        assert_eq!(Influence::Shaper.pob_key(), "shaper");
        assert_eq!(Influence::Elder.pob_key(), "elder");
        assert_eq!(Influence::Crusader.pob_key(), "crusader");
        assert_eq!(Influence::Redeemer.pob_key(), "eyrie");
        assert_eq!(Influence::Hunter.pob_key(), "basilisk");
        assert_eq!(Influence::Warlord.pob_key(), "adjudicator");

        for (line, influence) in [
            ("Shaper Item", Influence::Shaper),
            ("Elder Item", Influence::Elder),
            ("Crusader Item", Influence::Crusader),
            ("Redeemer Item", Influence::Redeemer),
            ("Hunter Item", Influence::Hunter),
            ("Warlord Item", Influence::Warlord),
        ] {
            assert_eq!(Influence::from_item_line(line), Some(influence));
        }
    }
}
