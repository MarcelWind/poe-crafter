//! Serialized data model for the Path of Building snapshot.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DataVersion {
    pub source: String,
    pub commit: String,
    pub commit_date: String,
    pub files: usize,
    pub built_at: String,
    #[serde(default)]
    pub groups_source: String,
    #[serde(default)]
    pub groups_commit: String,
    #[serde(default)]
    pub groups_commit_date: String,
    #[serde(default)]
    pub groups_version: String,
    #[serde(default)]
    pub groups_matched: usize,
    #[serde(default)]
    pub groups_unmatched: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ModDomain {
    Explicit,
    Corrupted,
    Delve,
    Eldritch,
    Master,
    Veiled,
    Tincture,
    Flask,
    Jewel,
    JewelAbyss,
    JewelCharm,
    JewelCluster,
    ItemExclusive,
    Map,
    Unknown,
}

impl ModDomain {
    pub fn is_craftable(self) -> bool {
        matches!(
            self,
            ModDomain::Explicit
                | ModDomain::Delve
                | ModDomain::Master
                | ModDomain::Tincture
                | ModDomain::Flask
                | ModDomain::Jewel
                | ModDomain::JewelAbyss
                | ModDomain::JewelCharm
                | ModDomain::JewelCluster
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ModType {
    Prefix,
    Suffix,
    Implicit,
    Corrupted,
    Enchant,
    Unique,
    Veiled,
    Crucible,
    Unknown,
}

impl ModType {
    pub fn from_pob(value: &str) -> Self {
        match value {
            "Prefix" => ModType::Prefix,
            "Suffix" => ModType::Suffix,
            "Implicit" => ModType::Implicit,
            "Corrupted" => ModType::Corrupted,
            "Enchantment" | "Enchant" => ModType::Enchant,
            "Unique" => ModType::Unique,
            "Veiled" => ModType::Veiled,
            "Crucible" => ModType::Crucible,
            "Exarch" | "Eater" | "DelveImplicit" | "SearingExarch" | "EaterOfWorlds" => {
                ModType::Implicit
            }
            _ => ModType::Unknown,
        }
    }

    pub fn is_affix(self) -> bool {
        matches!(self, ModType::Prefix | ModType::Suffix)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TradeHash {
    pub hash: u64,
    pub texts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Mod {
    pub id: String,
    pub domain: ModDomain,
    pub mod_type: ModType,
    pub affix: String,
    pub stat_texts: Vec<String>,
    pub level: i64,
    pub group: String,
    /// RePoE `groups` for this mod: crafting-exclusion groups. The PoB `group`
    /// above is the finer mod type/family and is not used for exclusion.
    #[serde(default)]
    pub exclusive_groups: Vec<String>,
    pub weight_keys: Vec<String>,
    pub weight_values: Vec<i32>,
    #[serde(default)]
    pub weight_multiplier_keys: Vec<String>,
    #[serde(default)]
    pub weight_multiplier_values: Vec<i32>,
    pub tags: Vec<String>,
    pub trade_hashes: Vec<TradeHash>,
    /// Item classes this mod applies to, when the data provides `types` instead of weights.
    pub item_types: Vec<String>,
}

impl Mod {
    pub fn is_prefix(&self) -> bool {
        self.mod_type == ModType::Prefix
    }

    pub fn is_suffix(&self) -> bool {
        self.mod_type == ModType::Suffix
    }

    pub fn weight_for(&self, tag: &str) -> Option<i32> {
        self.weight_keys
            .iter()
            .position(|key| key == tag)
            .and_then(|index| self.weight_values.get(index).copied())
    }

    /// Spawn weight for a base with these tags. A matching item tag takes
    /// precedence over `default`, regardless of key order.
    pub fn spawn_weight(&self, tags: &[String]) -> Option<i32> {
        matching_weight(&self.weight_keys, &self.weight_values, tags)
    }

    /// Spawn-weight multiplier for a base with these tags. A matching item tag
    /// takes precedence over `default`, regardless of key order.
    pub fn spawn_weight_multiplier(&self, tags: &[String]) -> Option<i32> {
        matching_weight(
            &self.weight_multiplier_keys,
            &self.weight_multiplier_values,
            tags,
        )
    }

    /// Whether this mod has a positive chance to spawn on a base with these tags.
    pub fn spawns_on(&self, tags: &[String]) -> bool {
        if !self.item_types.is_empty() {
            return self
                .item_types
                .iter()
                .any(|item_type| tags.iter().any(|tag| tag == item_type));
        }
        self.spawn_weight(tags).is_some_and(|weight| weight > 0)
    }

    pub fn primary_text(&self) -> Option<&str> {
        self.stat_texts.first().map(String::as_str)
    }
}

fn matching_weight(keys: &[String], values: &[i32], tags: &[String]) -> Option<i32> {
    keys.iter()
        .zip(values)
        .find(|(key, _)| key.as_str() != "default" && tags.iter().any(|tag| tag == key.as_str()))
        .or_else(|| {
            keys.iter()
                .zip(values)
                .find(|(key, _)| key.as_str() == "default")
        })
        .map(|(_, value)| *value)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BaseItem {
    pub name: String,
    pub item_class: String,
    pub sub_type: Option<String>,
    pub tags: Vec<String>,
    /// Maps PoB influence keys (shaper, adjudicator, ...) to the base's
    /// influence tag used by mod spawn weights.
    #[serde(default)]
    pub influence_tags: BTreeMap<String, String>,
    pub implicit_mod_types: Vec<String>,
    pub implicit_ids: Vec<String>,
    pub level_req: Option<i64>,
    pub str_req: Option<i64>,
    pub dex_req: Option<i64>,
    pub int_req: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TradeStat {
    pub id: String,
    pub text: String,
    pub stat_type: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Essence {
    pub metadata: String,
    pub name: String,
    pub type_id: i64,
    pub tier: i64,
    pub mods: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClusterSkill {
    pub name: String,
    pub tag: String,
    #[serde(default)]
    pub enchant: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClusterJewel {
    pub size: String,
    #[serde(default)]
    pub skills: Vec<ClusterSkill>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PobData {
    pub version: DataVersion,
    pub mods: Vec<Mod>,
    pub bases: Vec<BaseItem>,
    pub trade_stats: Vec<TradeStat>,
    pub essences: Vec<Essence>,
    #[serde(default)]
    pub cluster_jewels: BTreeMap<String, ClusterJewel>,
}

impl PobData {
    pub fn mod_by_id(&self, id: &str) -> Option<&Mod> {
        self.mods.iter().find(|entry| entry.id == id)
    }

    pub fn base_by_name(&self, name: &str) -> Option<&BaseItem> {
        self.bases.iter().find(|entry| entry.name == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mod_with_weights(keys: &[&str], values: &[i32]) -> Mod {
        Mod {
            id: "Test".to_string(),
            domain: ModDomain::Explicit,
            mod_type: ModType::Prefix,
            affix: String::new(),
            stat_texts: vec!["Test".to_string()],
            level: 1,
            group: "Test".to_string(),
            exclusive_groups: Vec::new(),
            weight_keys: keys.iter().map(|key| (*key).to_string()).collect(),
            weight_values: values.to_vec(),
            weight_multiplier_keys: Vec::new(),
            weight_multiplier_values: Vec::new(),
            tags: Vec::new(),
            trade_hashes: Vec::new(),
            item_types: Vec::new(),
        }
    }

    #[test]
    fn influence_key_wins_over_default_regardless_of_order() {
        let entry = mod_with_weights(&["default", "ring_shaper"], &[0, 500]);
        let tags = vec!["ring".to_string(), "ring_shaper".to_string()];
        assert_eq!(entry.spawn_weight(&tags), Some(500));
        assert!(entry.spawns_on(&tags));

        let plain = vec!["ring".to_string()];
        assert_eq!(entry.spawn_weight(&plain), Some(0));
        assert!(!entry.spawns_on(&plain));
    }

    #[test]
    fn multiplier_uses_specific_key_first() {
        let mut entry = mod_with_weights(&["default"], &[100]);
        entry.weight_multiplier_keys = vec!["default".to_string(), "ring_shaper".to_string()];
        entry.weight_multiplier_values = vec![100, 0];
        let tags = vec!["ring_shaper".to_string()];
        assert_eq!(entry.spawn_weight_multiplier(&tags), Some(0));
    }
}
