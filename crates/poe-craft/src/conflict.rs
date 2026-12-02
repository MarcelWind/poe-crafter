//! Crafting-exclusion keys for mods on one item.
//!
//! A mod's `group` is the PoB mod type/family. RePoE's `exclusive_groups` are
//! the game's crafting groups. Two mods conflict when they share either.

use std::collections::BTreeSet;

/// Conflict keys contributed by mods already on an item. Families and
/// exclusive groups stay in separate namespaces so a family name that happens
/// to equal another mod's group does not create a false conflict.
#[derive(Debug, Clone, Default)]
pub struct UsedMods<'a> {
    families: BTreeSet<&'a str>,
    groups: BTreeSet<&'a str>,
}

impl<'a> UsedMods<'a> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add one mod's family and exclusive groups.
    pub fn insert(&mut self, family: &'a str, groups: &'a [String]) {
        if !family.is_empty() {
            self.families.insert(family);
        }
        for group in groups {
            if !group.is_empty() {
                self.groups.insert(group.as_str());
            }
        }
    }

    /// Whether a candidate with this family/groups conflicts with the item.
    pub fn blocks(&self, family: &str, groups: &[String]) -> bool {
        (!family.is_empty() && self.families.contains(family))
            || groups
                .iter()
                .any(|group| !group.is_empty() && self.groups.contains(group.as_str()))
    }

    pub fn families(&self) -> impl Iterator<Item = &&'a str> {
        self.families.iter()
    }

    pub fn groups(&self) -> impl Iterator<Item = &&'a str> {
        self.groups.iter()
    }
}

/// The shared key that makes two mods mutually exclusive, if any. Exclusive
/// groups are preferred over a shared family for error messages.
pub fn conflict_key(
    left_family: &str,
    left_groups: &[String],
    right_family: &str,
    right_groups: &[String],
) -> Option<String> {
    if let Some(group) = left_groups
        .iter()
        .find(|group| !group.is_empty() && right_groups.iter().any(|other| other == *group))
    {
        return Some(group.clone());
    }
    if !left_family.is_empty() && left_family == right_family {
        return Some(left_family.to_string());
    }
    None
}

/// Whether two mods can appear on the same item together.
pub fn mods_conflict(
    left_family: &str,
    left_groups: &[String],
    right_family: &str,
    right_groups: &[String],
) -> bool {
    conflict_key(left_family, left_groups, right_family, right_groups).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn groups(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn shared_family_and_group_both_conflict() {
        assert!(mods_conflict("Life", &[], "Life", &[]));
        assert!(mods_conflict(
            "WeaponSpellDamage",
            &groups(&["WeaponCasterDamagePrefix"]),
            "FireDamageWeaponPrefix",
            &groups(&["WeaponCasterDamagePrefix"]),
        ));
        assert!(!mods_conflict(
            "GlobalChaosGemLevel",
            &groups(&["GlobalDamageTypeGemLevel"]),
            "GlobalSkillGemLevel",
            &groups(&["GlobalSkillGemLevel"]),
        ));
    }

    #[test]
    fn used_mods_blocks_family_and_groups() {
        let left_groups = groups(&["WeaponCasterDamagePrefix"]);
        let mut used = UsedMods::new();
        used.insert("WeaponSpellDamage", &left_groups);
        assert!(used.blocks("WeaponSpellDamage", &[]));
        assert!(used.blocks("FireDamageWeaponPrefix", &left_groups));
        assert!(!used.blocks("GlobalSkillGemLevel", &groups(&["GlobalSkillGemLevel"])));
    }

    #[test]
    fn conflict_key_prefers_exclusive_group() {
        assert_eq!(
            conflict_key(
                "WeaponSpellDamage",
                &groups(&["WeaponCasterDamagePrefix"]),
                "FireDamageWeaponPrefix",
                &groups(&["WeaponCasterDamagePrefix"]),
            ),
            Some("WeaponCasterDamagePrefix".to_string())
        );
    }
}
