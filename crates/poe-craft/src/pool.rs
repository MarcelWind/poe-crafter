//! Eligible explicit mod pool for a base and item level.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use poe_data::{BaseItem, Mod, ModDomain, ModType, PobData};
use poe_item::normalize_mod_text;
use thiserror::Error;

use crate::conflict::{conflict_key, mods_conflict, UsedMods};
use crate::plan::{BaseSpec, Goal, Plan, Requirement, Slot};
use crate::state::StateMod;
use poe_timing::Rng;

#[derive(Debug, Error)]
pub enum PoolError {
    #[error("base not found: {0}")]
    UnknownBase(String),
    #[error("base {name} is not an item class matching {class}")]
    ClassMismatch { name: String, class: String },
    #[error("no base tags resolved; set base_names or tags")]
    NoBaseTags,
    #[error("no eligible prefix or suffix mods for this base and item level")]
    NoMods,
    #[error("{label}: {reason}")]
    ImpossibleRequirement { label: String, reason: String },
    #[error("{label} conflicts with {other}: both use mod group {group}")]
    ConflictingRequirements {
        label: String,
        other: String,
        group: String,
    },
    #[error("base {base} does not support the {influence} influence")]
    InfluenceUnsupported { base: String, influence: String },
}

#[derive(Debug, Clone, PartialEq)]
struct BaseModInfo {
    slot: Slot,
    group: String,
    affix: String,
    level: i64,
    tier: u32,
}

#[derive(Debug, Clone)]
pub struct ConflictProfile {
    pub group: String,
    pub exclusive_groups: Vec<String>,
    pub slot: Slot,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StatLine {
    pub template: String,
    pub ranges: Vec<(f64, f64)>,
    pub flat: Vec<f64>,
    pub unscalable: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PoolMod {
    pub mod_id: String,
    pub slot: Slot,
    pub group: String,
    pub exclusive_groups: Vec<String>,
    pub affix: String,
    pub level: i64,
    pub tier: u32,
    pub weight: f64,
    pub stat_lines: Vec<StatLine>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RolledMod {
    pub mod_id: String,
    pub slot: Slot,
    pub group: String,
    pub exclusive_groups: Vec<String>,
    pub affix: String,
    pub tier: u32,
    pub values: Vec<f64>,
    pub percentiles: Vec<f64>,
}

impl RolledMod {
    pub fn to_state(&self) -> StateMod {
        StateMod {
            slot: self.slot,
            group: self.group.clone(),
            exclusive_groups: self.exclusive_groups.clone(),
            affix: self.affix.clone(),
            tier: Some(self.tier),
            values: self.values.clone(),
            percentiles: self.percentiles.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Pool {
    pub base_label: String,
    pub base_tags: Vec<String>,
    pub item_level: u32,
    pub prefixes: Vec<PoolMod>,
    pub suffixes: Vec<PoolMod>,
    pub prefix_weight: f64,
    pub suffix_weight: f64,
    prefix_cumulative: Vec<f64>,
    suffix_cumulative: Vec<f64>,
    prefix_conflicts: ConflictIndex,
    suffix_conflicts: ConflictIndex,
    excluded_mods: Vec<BaseModInfo>,
}

impl Pool {
    pub fn from_plan(data: &PobData, plan: &Plan) -> Result<Self, PoolError> {
        let pool = Self::from_spec(data, &plan.base)?;
        pool.validate_requirements(plan)?;
        Ok(pool)
    }

    pub fn from_spec(data: &PobData, spec: &BaseSpec) -> Result<Self, PoolError> {
        let (base_label, base_tags) = resolve_base(data, spec)?;
        let item_level = spec.item_level;
        let max_mod_level = if spec.unrestricted {
            u32::MAX
        } else {
            item_level
        };

        let mut candidate_mods: Vec<(ModType, &Mod, f64)> = Vec::new();
        let mut excluded_raw: Vec<(ModType, &Mod)> = Vec::new();
        let mut levels: BTreeMap<(ModType, String), BTreeSet<i64>> = BTreeMap::new();
        let jewel_domain = jewel_domain(&base_tags);
        for entry in &data.mods {
            if !entry.mod_type.is_affix()
                || (entry.domain != ModDomain::Explicit && Some(entry.domain) != jewel_domain)
                || entry.stat_texts.is_empty()
            {
                continue;
            }
            let weight = weight_for(entry, &base_tags);
            if weight <= 0.0 {
                continue;
            }
            levels
                .entry((entry.mod_type, entry.group.clone()))
                .or_default()
                .insert(entry.level);
            if entry.level <= max_mod_level as i64 {
                candidate_mods.push((entry.mod_type, entry, weight));
            } else {
                excluded_raw.push((entry.mod_type, entry));
            }
        }

        let excluded_mods = excluded_raw
            .into_iter()
            .map(|(mod_type, entry)| BaseModInfo {
                slot: slot_for_mod_type(mod_type),
                group: entry.group.clone(),
                affix: entry.affix.clone(),
                level: entry.level,
                tier: tier_for(&levels, mod_type, &entry.group, entry.level),
            })
            .collect::<Vec<_>>();

        let mut prefixes = Vec::new();
        let mut suffixes = Vec::new();
        for (mod_type, entry, weight) in candidate_mods {
            let tier = tier_for(&levels, mod_type, &entry.group, entry.level);
            let stat_lines = entry
                .stat_texts
                .iter()
                .map(|text| parse_stat_line(text))
                .collect::<Vec<_>>();
            let pool_mod = PoolMod {
                mod_id: entry.id.clone(),
                slot: if mod_type == ModType::Prefix {
                    Slot::Prefix
                } else {
                    Slot::Suffix
                },
                group: entry.group.clone(),
                exclusive_groups: entry.exclusive_groups.clone(),
                affix: entry.affix.clone(),
                level: entry.level,
                tier,
                weight,
                stat_lines,
            };
            match mod_type {
                ModType::Prefix => prefixes.push(pool_mod),
                ModType::Suffix => suffixes.push(pool_mod),
                _ => {}
            }
        }

        prefixes.sort_by(|left, right| left.mod_id.cmp(&right.mod_id));
        suffixes.sort_by(|left, right| left.mod_id.cmp(&right.mod_id));

        if prefixes.is_empty() && suffixes.is_empty() {
            return Err(PoolError::NoMods);
        }

        let prefix_weight = prefixes.iter().map(|entry| entry.weight).sum();
        let suffix_weight = suffixes.iter().map(|entry| entry.weight).sum();
        let pool = Self {
            base_label,
            base_tags,
            item_level,
            prefix_cumulative: cumulative(&prefixes),
            suffix_cumulative: cumulative(&suffixes),
            prefix_conflicts: ConflictIndex::new(&prefixes),
            suffix_conflicts: ConflictIndex::new(&suffixes),
            prefix_weight,
            suffix_weight,
            prefixes,
            suffixes,
            excluded_mods,
        };

        Ok(pool)
    }

    pub fn validate_requirements(&self, plan: &Plan) -> Result<(), PoolError> {
        self.validate_goal(&plan.goal, (3, 3), None)
    }

    pub fn validate_goal(
        &self,
        goal: &Goal,
        caps: (u8, u8),
        step_name: Option<&str>,
    ) -> Result<(), PoolError> {
        let step = step_prefix(step_name);
        for requirement in &goal.required {
            self.validate_requirement(
                requirement,
                &format!("{step}{}", requirement_label(requirement, "required")),
            )?;
        }
        for requirement in &goal.weighted {
            self.validate_requirement(
                requirement,
                &format!("{step}{}", requirement_label(requirement, "weighted")),
            )?;
        }
        self.validate_required_layout(goal, caps, step_name)?;
        self.validate_conflicts_and_score(goal, caps, step_name)
    }

    /// Per-requirement conflict profiles shared with the Plan editor so the
    /// warnings use the same candidate set as validation.
    pub fn requirement_conflict_profiles(&self, requirement: &Requirement) -> Vec<ConflictProfile> {
        self.requirement_profiles(requirement)
    }

    fn validate_conflicts_and_score(
        &self,
        goal: &Goal,
        caps: (u8, u8),
        step_name: Option<&str>,
    ) -> Result<(), PoolError> {
        let step = step_prefix(step_name);
        let required_profiles = goal
            .required
            .iter()
            .map(|requirement| self.requirement_profiles(requirement))
            .collect::<Vec<_>>();
        if required_profiles.iter().any(Vec::is_empty) {
            // Individual requirement validation reports these.
            return Ok(());
        }

        let needs_score = goal.min_score > 0 && !goal.weighted.is_empty();
        let weighted_profiles = if needs_score {
            goal.weighted
                .iter()
                .map(|requirement| self.requirement_profiles(requirement))
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        if weighted_profiles.iter().any(Vec::is_empty) {
            return Ok(());
        }

        let max_prefixes =
            usize::from(goal.max_prefixes.unwrap_or(caps.0)).min(usize::from(caps.0));
        let max_suffixes =
            usize::from(goal.max_suffixes.unwrap_or(caps.1)).min(usize::from(caps.1));
        let required_weight = goal
            .required
            .iter()
            .map(|requirement| i64::from(requirement.weight))
            .sum::<i64>();
        let mut chosen = Vec::new();
        let mut best = None;
        search_required_assignments(
            &required_profiles,
            &weighted_profiles,
            &goal.weighted,
            required_weight,
            0,
            0,
            0,
            max_prefixes,
            max_suffixes,
            &mut chosen,
            &mut best,
        );

        match best {
            Some(score) => {
                if needs_score && i64::from(goal.min_score) > score {
                    return Err(PoolError::ImpossibleRequirement {
                        label: format!("{step}goal"),
                        reason: format!(
                            "min_score {} exceeds conflict-free reachable score {score}",
                            goal.min_score
                        ),
                    });
                }
                Ok(())
            }
            None => {
                if goal.required.len() >= 2 {
                    return Err(required_conflict_error(
                        &goal.required,
                        &required_profiles,
                        &step,
                    ));
                }
                Ok(())
            }
        }
    }

    fn requirement_profiles(&self, requirement: &Requirement) -> Vec<ConflictProfile> {
        let mut profiles = Vec::new();
        for entry in self.candidates(requirement.slot) {
            if !matches_group_affix(requirement, entry) {
                continue;
            }
            if let Some(min_tier) = requirement.min_tier {
                if entry.tier > min_tier {
                    continue;
                }
            }
            if (requirement.min_value.is_some() || requirement.min_percentile.is_some())
                && !value_reachable(
                    entry,
                    requirement.value_index,
                    requirement.min_value,
                    requirement.value_average,
                )
            {
                continue;
            }
            if !profiles.iter().any(|profile: &ConflictProfile| {
                profile.group == entry.group
                    && profile.exclusive_groups == entry.exclusive_groups
                    && profile.slot == entry.slot
            }) {
                profiles.push(ConflictProfile {
                    group: entry.group.clone(),
                    exclusive_groups: entry.exclusive_groups.clone(),
                    slot: entry.slot,
                });
            }
        }
        profiles
    }

    fn validate_required_layout(
        &self,
        goal: &Goal,
        caps: (u8, u8),
        step_name: Option<&str>,
    ) -> Result<(), PoolError> {
        let step = step_prefix(step_name);
        let mut options: Vec<Vec<Slot>> = Vec::with_capacity(goal.required.len());
        for requirement in &goal.required {
            let mut slots = Vec::new();
            if matches!(requirement.slot, Slot::Prefix | Slot::Any)
                && self
                    .prefixes
                    .iter()
                    .any(|entry| matches_group_affix(requirement, entry))
            {
                slots.push(Slot::Prefix);
            }
            if matches!(requirement.slot, Slot::Suffix | Slot::Any)
                && self
                    .suffixes
                    .iter()
                    .any(|entry| matches_group_affix(requirement, entry))
            {
                slots.push(Slot::Suffix);
            }
            if slots.is_empty() {
                return Err(PoolError::ImpossibleRequirement {
                    label: format!("{step}{}", requirement_label(requirement, "required")),
                    reason: "is not available in a prefix or suffix slot on this base".to_string(),
                });
            }
            options.push(slots);
        }

        let max_prefixes =
            usize::from(goal.max_prefixes.unwrap_or(caps.0)).min(usize::from(caps.0));
        let max_suffixes =
            usize::from(goal.max_suffixes.unwrap_or(caps.1)).min(usize::from(caps.1));
        let min_open_prefixes = usize::from(goal.min_open_prefixes.unwrap_or(0));
        let min_open_suffixes = usize::from(goal.min_open_suffixes.unwrap_or(0));

        let feasible = feasible_required_layout(
            &options,
            0,
            0,
            0,
            max_prefixes,
            max_suffixes,
            usize::from(caps.0),
            usize::from(caps.1),
            min_open_prefixes,
            min_open_suffixes,
        );
        if !feasible {
            return Err(PoolError::ImpossibleRequirement {
                label: format!("{step}required mods"),
                reason: "cannot fit into the item's prefix/suffix slots".to_string(),
            });
        }
        Ok(())
    }

    fn validate_requirement(
        &self,
        requirement: &Requirement,
        label: &str,
    ) -> Result<(), PoolError> {
        let candidates = self.candidates(requirement.slot);
        let mut matching = candidates
            .iter()
            .filter(|entry| matches_group_affix(requirement, entry))
            .collect::<Vec<_>>();
        let excluded_matching = self
            .excluded_mods
            .iter()
            .filter(|entry| matches_base_mod(requirement, entry))
            .collect::<Vec<_>>();
        if matching.is_empty() {
            let reason = excluded_matching
                .iter()
                .map(|entry| entry.level)
                .min()
                .map(|level| {
                    format!(
                        "requires item level {level} (current item level {})",
                        self.item_level
                    )
                })
                .unwrap_or_else(|| "is not available on this base".to_string());
            return Err(PoolError::ImpossibleRequirement {
                label: label.to_string(),
                reason,
            });
        }
        if let Some(min_tier) = requirement.min_tier {
            let best_available = matching.iter().map(|entry| entry.tier).min();
            matching.retain(|entry| entry.tier <= min_tier);
            if matching.is_empty() {
                let required_level = excluded_matching
                    .iter()
                    .filter(|entry| entry.tier <= min_tier)
                    .map(|entry| entry.level)
                    .min();
                let best = best_available.unwrap_or(0);
                let reason = match required_level {
                    Some(level) => format!(
                        "tier {min_tier} or better requires item level {level} (current item level {}); best available: T{best}",
                        self.item_level
                    ),
                    None => format!(
                        "tier {min_tier} or better does not exist for this base; best available: T{best}"
                    ),
                };
                return Err(PoolError::ImpossibleRequirement {
                    label: label.to_string(),
                    reason,
                });
            }
        }
        if requirement.min_value.is_some() || requirement.min_percentile.is_some() {
            let mut reachable = false;
            for entry in &matching {
                if value_reachable(
                    entry,
                    requirement.value_index,
                    requirement.min_value,
                    requirement.value_average,
                ) {
                    reachable = true;
                    break;
                }
            }
            if !reachable {
                let reason = if let Some(min_value) = requirement.min_value {
                    if requirement.value_average {
                        format!("cannot roll an average value of at least {min_value}")
                    } else {
                        format!("cannot roll a value of at least {min_value}")
                    }
                } else if let Some(min_percentile) = requirement.min_percentile {
                    format!("cannot roll a percentile of at least {min_percentile}")
                } else {
                    "cannot roll the requested value".to_string()
                };
                return Err(PoolError::ImpossibleRequirement {
                    label: label.to_string(),
                    reason,
                });
            }
        }
        for check in &requirement.value_checks {
            if check.min_value > 0.0 {
                let reachable = matching.iter().any(|entry| {
                    value_reachable(
                        entry,
                        check.value_index,
                        Some(check.min_value),
                        check.value_average,
                    )
                });
                if !reachable {
                    let check_label = check
                        .label
                        .clone()
                        .unwrap_or_else(|| format!("value {}", check.value_index + 1));
                    let reason = if check.value_average {
                        format!(
                            "cannot roll {check_label} averaging at least {}",
                            check.min_value
                        )
                    } else {
                        format!("cannot roll {check_label} of at least {}", check.min_value)
                    };
                    return Err(PoolError::ImpossibleRequirement {
                        label: label.to_string(),
                        reason,
                    });
                }
            }
        }
        Ok(())
    }

    pub fn total_weight(&self) -> f64 {
        self.prefix_weight + self.suffix_weight
    }

    pub fn candidates(&self, slot: Slot) -> Vec<&PoolMod> {
        match slot {
            Slot::Prefix => self.prefixes.iter().collect(),
            Slot::Suffix => self.suffixes.iter().collect(),
            Slot::Any => self.prefixes.iter().chain(self.suffixes.iter()).collect(),
        }
    }

    /// Highest tier number the requirement's mod group has on this base.
    /// The pool always keeps the highest-numbered (lowest-level) tier of every
    /// eligible group, so this is the top of the group's tier ladder.
    pub fn requirement_max_tier(&self, requirement: &Requirement) -> Option<u32> {
        if requirement.group.is_none() && requirement.affix.is_none() {
            return None;
        }
        self.candidates(requirement.slot)
            .into_iter()
            .filter(|entry| matches_group_affix(requirement, entry))
            .map(|entry| entry.tier)
            .max()
    }

    /// Inclusive range of values this requirement's selected stat index can
    /// roll across every available tier of its mod group.
    pub fn requirement_value_bounds(&self, requirement: &Requirement) -> Option<(f64, f64)> {
        if requirement.group.is_none() && requirement.affix.is_none() {
            return None;
        }
        let mut bounds: Option<(f64, f64)> = None;
        for entry in self.candidates(requirement.slot) {
            if !matches_group_affix(requirement, entry) {
                continue;
            }
            let Some(pair) = requirement_value_pair(entry, requirement) else {
                continue;
            };
            bounds = Some(match bounds {
                Some((low, high)) => (low.min(pair.0), high.max(pair.1)),
                None => pair,
            });
        }
        bounds
    }

    /// Case-insensitive token/substring search over group, affix, and stat text.
    /// Empty queries return the first `limit` eligible mods.
    pub fn search(&self, query: &str, slot: Slot, limit: usize) -> Vec<&PoolMod> {
        let tokens = query
            .to_ascii_lowercase()
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let mut matches = self
            .candidates(slot)
            .into_iter()
            .filter_map(|entry| {
                let group = entry.group.to_ascii_lowercase();
                let affix = entry.affix.to_ascii_lowercase();
                let stats = entry
                    .stat_lines
                    .iter()
                    .map(|line| line.template.to_ascii_lowercase())
                    .collect::<Vec<_>>();
                let mut score = 0i32;
                for token in &tokens {
                    let mut token_score = 0i32;
                    if group == *token {
                        token_score = 100;
                    } else if group.starts_with(token) {
                        token_score = 80;
                    } else if group.contains(token) {
                        token_score = 60;
                    }
                    if affix.starts_with(token) {
                        token_score = token_score.max(70);
                    } else if affix.contains(token) {
                        token_score = token_score.max(45);
                    }
                    if stats.iter().any(|line| line.contains(token)) {
                        token_score = token_score.max(35);
                    }
                    if token_score == 0 {
                        return None;
                    }
                    score += token_score;
                }
                Some((score, entry))
            })
            .collect::<Vec<_>>();
        matches.sort_by(|left, right| {
            right
                .0
                .cmp(&left.0)
                .then_with(|| left.1.group.cmp(&right.1.group))
                .then_with(|| left.1.tier.cmp(&right.1.tier))
        });
        matches
            .into_iter()
            .take(limit)
            .map(|(_, entry)| entry)
            .collect()
    }

    pub fn pick<'s>(
        &'s self,
        slot: Slot,
        rng: &mut Rng,
        used: &UsedMods<'_>,
    ) -> Option<&'s PoolMod> {
        let (candidates, cumulative, total) = match slot {
            Slot::Prefix => (&self.prefixes, &self.prefix_cumulative, self.prefix_weight),
            Slot::Suffix => (&self.suffixes, &self.suffix_cumulative, self.suffix_weight),
            Slot::Any => return None,
        };
        if total <= 0.0 || candidates.is_empty() {
            return None;
        }

        // Rejection sampling is cheap because an item has at most six mods.
        for _ in 0..12 {
            let roll = rng.next_f64() * total;
            let index = cumulative
                .partition_point(|value| *value < roll)
                .min(candidates.len() - 1);
            let entry = &candidates[index];
            if !used.blocks(&entry.group, &entry.exclusive_groups) {
                return Some(entry);
            }
        }

        // Fallback for very restrictive group sets.
        let available = candidates
            .iter()
            .filter(|entry| !used.blocks(&entry.group, &entry.exclusive_groups))
            .map(|entry| entry.weight)
            .sum::<f64>();
        if available <= 0.0 {
            return None;
        }
        let mut roll = rng.next_f64() * available;
        for entry in candidates {
            if used.blocks(&entry.group, &entry.exclusive_groups) {
                continue;
            }
            roll -= entry.weight;
            if roll <= 0.0 {
                return Some(entry);
            }
        }
        None
    }

    pub fn choose_slot(
        &self,
        rng: &mut Rng,
        used: &UsedMods<'_>,
        open_prefixes: u8,
        open_suffixes: u8,
    ) -> Option<Slot> {
        let prefix_weight = if open_prefixes > 0 {
            (self.prefix_weight - self.prefix_conflicts.blocked_weight(&self.prefixes, used))
                .max(0.0)
        } else {
            0.0
        };
        let suffix_weight = if open_suffixes > 0 {
            (self.suffix_weight - self.suffix_conflicts.blocked_weight(&self.suffixes, used))
                .max(0.0)
        } else {
            0.0
        };
        let total = prefix_weight + suffix_weight;
        if total <= 0.0 {
            return None;
        }
        if rng.next_f64() * total < prefix_weight {
            Some(Slot::Prefix)
        } else {
            Some(Slot::Suffix)
        }
    }
}

#[derive(Debug, Clone, Default)]
struct ConflictIndex {
    families: HashMap<String, Vec<usize>>,
    groups: HashMap<String, Vec<usize>>,
}

impl ConflictIndex {
    fn new(entries: &[PoolMod]) -> Self {
        let mut index = Self::default();
        for (position, entry) in entries.iter().enumerate() {
            if !entry.group.is_empty() {
                index
                    .families
                    .entry(entry.group.clone())
                    .or_insert_with(Vec::new)
                    .push(position);
            }
            for group in &entry.exclusive_groups {
                if !group.is_empty() {
                    index
                        .groups
                        .entry(group.clone())
                        .or_insert_with(Vec::new)
                        .push(position);
                }
            }
        }
        index
    }

    fn blocked_weight(&self, entries: &[PoolMod], used: &UsedMods<'_>) -> f64 {
        let mut blocked = Vec::new();
        for family in used.families() {
            if let Some(positions) = self.families.get(*family) {
                blocked.extend_from_slice(positions);
            }
        }
        for group in used.groups() {
            if let Some(positions) = self.groups.get(*group) {
                blocked.extend_from_slice(positions);
            }
        }
        blocked.sort_unstable();
        blocked.dedup();
        blocked
            .into_iter()
            .map(|position| entries[position].weight)
            .sum()
    }
}

fn required_conflict_error(
    requirements: &[Requirement],
    profiles: &[Vec<ConflictProfile>],
    step: &str,
) -> PoolError {
    for (left_index, left_profiles) in profiles.iter().enumerate() {
        for (right_index, right_profiles) in profiles.iter().enumerate().skip(left_index + 1) {
            let mut all_conflict = true;
            let mut shared = None;
            for left in left_profiles {
                for right in right_profiles {
                    match conflict_key(
                        &left.group,
                        &left.exclusive_groups,
                        &right.group,
                        &right.exclusive_groups,
                    ) {
                        Some(key) => {
                            shared.get_or_insert(key);
                        }
                        None => all_conflict = false,
                    }
                }
            }
            if all_conflict {
                if let Some(group) = shared {
                    return PoolError::ConflictingRequirements {
                        label: format!(
                            "{step}{}",
                            requirement_label(&requirements[left_index], "required")
                        ),
                        other: requirement_label(&requirements[right_index], "required"),
                        group,
                    };
                }
            }
        }
    }
    PoolError::ImpossibleRequirement {
        label: format!("{step}required mods"),
        reason: "contain mutually exclusive mod groups".to_string(),
    }
}

fn profile_conflicts(left: &ConflictProfile, right: &ConflictProfile) -> bool {
    mods_conflict(
        &left.group,
        &left.exclusive_groups,
        &right.group,
        &right.exclusive_groups,
    )
}

fn profile_slot_fits(
    profile: &ConflictProfile,
    prefixes: usize,
    suffixes: usize,
    max_prefixes: usize,
    max_suffixes: usize,
) -> bool {
    match profile.slot {
        Slot::Prefix => prefixes < max_prefixes,
        Slot::Suffix => suffixes < max_suffixes,
        Slot::Any => false,
    }
}

fn add_profile_slot(profile: &ConflictProfile, prefixes: &mut usize, suffixes: &mut usize) {
    match profile.slot {
        Slot::Prefix => *prefixes += 1,
        Slot::Suffix => *suffixes += 1,
        Slot::Any => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn search_required_assignments(
    required: &[Vec<ConflictProfile>],
    weighted: &[Vec<ConflictProfile>],
    weighted_requirements: &[Requirement],
    required_weight: i64,
    index: usize,
    prefixes: usize,
    suffixes: usize,
    max_prefixes: usize,
    max_suffixes: usize,
    chosen: &mut Vec<ConflictProfile>,
    best: &mut Option<i64>,
) {
    if index == required.len() {
        let mut weighted_best = 0i64;
        search_weighted(
            weighted,
            weighted_requirements,
            0,
            prefixes,
            suffixes,
            max_prefixes,
            max_suffixes,
            0,
            chosen,
            &mut weighted_best,
        );
        let total = required_weight + weighted_best;
        *best = Some(best.map_or(total, |current| current.max(total)));
        return;
    }

    for profile in &required[index] {
        if !profile_slot_fits(profile, prefixes, suffixes, max_prefixes, max_suffixes) {
            continue;
        }
        if chosen.iter().any(|other| profile_conflicts(profile, other)) {
            continue;
        }
        let mut next_prefixes = prefixes;
        let mut next_suffixes = suffixes;
        add_profile_slot(profile, &mut next_prefixes, &mut next_suffixes);
        chosen.push(profile.clone());
        search_required_assignments(
            required,
            weighted,
            weighted_requirements,
            required_weight,
            index + 1,
            next_prefixes,
            next_suffixes,
            max_prefixes,
            max_suffixes,
            chosen,
            best,
        );
        chosen.pop();
    }
}

#[allow(clippy::too_many_arguments)]
fn search_weighted(
    weighted: &[Vec<ConflictProfile>],
    requirements: &[Requirement],
    index: usize,
    prefixes: usize,
    suffixes: usize,
    max_prefixes: usize,
    max_suffixes: usize,
    current: i64,
    chosen: &mut Vec<ConflictProfile>,
    best: &mut i64,
) {
    if index == weighted.len() {
        *best = (*best).max(current);
        return;
    }

    let remaining = requirements[index..]
        .iter()
        .map(|requirement| i64::from(requirement.weight).max(0))
        .sum::<i64>();
    if current + remaining <= *best {
        return;
    }

    search_weighted(
        weighted,
        requirements,
        index + 1,
        prefixes,
        suffixes,
        max_prefixes,
        max_suffixes,
        current,
        chosen,
        best,
    );
    for profile in &weighted[index] {
        if !profile_slot_fits(profile, prefixes, suffixes, max_prefixes, max_suffixes) {
            continue;
        }
        if chosen.iter().any(|other| profile_conflicts(profile, other)) {
            continue;
        }
        let mut next_prefixes = prefixes;
        let mut next_suffixes = suffixes;
        add_profile_slot(profile, &mut next_prefixes, &mut next_suffixes);
        chosen.push(profile.clone());
        search_weighted(
            weighted,
            requirements,
            index + 1,
            next_prefixes,
            next_suffixes,
            max_prefixes,
            max_suffixes,
            current + i64::from(requirements[index].weight),
            chosen,
            best,
        );
        chosen.pop();
    }
}

fn slot_for_mod_type(mod_type: ModType) -> Slot {
    if mod_type == ModType::Prefix {
        Slot::Prefix
    } else {
        Slot::Suffix
    }
}

fn tier_for(
    levels: &BTreeMap<(ModType, String), BTreeSet<i64>>,
    mod_type: ModType,
    group: &str,
    level: i64,
) -> u32 {
    levels
        .get(&(mod_type, group.to_string()))
        .and_then(|levels| {
            levels
                .iter()
                .rev()
                .position(|candidate| *candidate == level)
                .map(|position| position as u32 + 1)
        })
        .unwrap_or(1)
}

fn cumulative(entries: &[PoolMod]) -> Vec<f64> {
    let mut total = 0.0;
    entries
        .iter()
        .map(|entry| {
            total += entry.weight;
            total
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn feasible_required_layout(
    options: &[Vec<Slot>],
    index: usize,
    prefixes: usize,
    suffixes: usize,
    max_prefixes: usize,
    max_suffixes: usize,
    prefix_cap: usize,
    suffix_cap: usize,
    min_open_prefixes: usize,
    min_open_suffixes: usize,
) -> bool {
    if index == options.len() {
        return prefixes <= max_prefixes
            && suffixes <= max_suffixes
            && prefix_cap.saturating_sub(prefixes) >= min_open_prefixes
            && suffix_cap.saturating_sub(suffixes) >= min_open_suffixes;
    }
    for slot in &options[index] {
        match slot {
            Slot::Prefix if prefixes < max_prefixes => {
                if feasible_required_layout(
                    options,
                    index + 1,
                    prefixes + 1,
                    suffixes,
                    max_prefixes,
                    max_suffixes,
                    prefix_cap,
                    suffix_cap,
                    min_open_prefixes,
                    min_open_suffixes,
                ) {
                    return true;
                }
            }
            Slot::Suffix if suffixes < max_suffixes => {
                if feasible_required_layout(
                    options,
                    index + 1,
                    prefixes,
                    suffixes + 1,
                    max_prefixes,
                    max_suffixes,
                    prefix_cap,
                    suffix_cap,
                    min_open_prefixes,
                    min_open_suffixes,
                ) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn step_prefix(step_name: Option<&str>) -> String {
    step_name
        .map(|name| format!("step \"{name}\": "))
        .unwrap_or_default()
}

fn requirement_label(requirement: &Requirement, list: &str) -> String {
    let slot = match requirement.slot {
        Slot::Prefix => "prefix ",
        Slot::Suffix => "suffix ",
        Slot::Any => "",
    };
    let identity = requirement
        .group
        .as_deref()
        .or(requirement.affix.as_deref())
        .unwrap_or("unknown mod");
    format!("{list} {slot}mod \"{identity}\"")
}

fn matches_base_mod(requirement: &Requirement, entry: &BaseModInfo) -> bool {
    (requirement.slot == Slot::Any || requirement.slot == entry.slot)
        && requirement
            .group
            .as_ref()
            .is_none_or(|group| group == &entry.group)
        && requirement
            .affix
            .as_ref()
            .is_none_or(|affix| affix == &entry.affix)
}

fn matches_group_affix(requirement: &Requirement, entry: &PoolMod) -> bool {
    if let Some(group) = &requirement.group {
        if &entry.group != group {
            return false;
        }
    }
    if let Some(affix) = &requirement.affix {
        if &entry.affix != affix {
            return false;
        }
    }
    true
}

/// Inclusive roll range for a flattened stat value. Flats have a single value.
fn value_range(entry: &PoolMod, value_index: usize) -> Option<(f64, f64)> {
    let mut index = 0usize;
    for line in &entry.stat_lines {
        for (min, max) in &line.ranges {
            if index == value_index {
                return Some(((*min).min(*max), (*min).max(*max)));
            }
            index += 1;
        }
        for flat in &line.flat {
            if index == value_index {
                return Some((*flat, *flat));
            }
            index += 1;
        }
    }
    None
}

fn value_max(entry: &PoolMod, value_index: usize) -> Option<f64> {
    value_range(entry, value_index).map(|(_, max)| max)
}

/// Roll range for the requirement's selected value, combining both rolls when
/// the requirement checks an added-damage average.
fn requirement_value_pair(entry: &PoolMod, requirement: &Requirement) -> Option<(f64, f64)> {
    if requirement.value_average {
        let (first_min, first_max) = value_range(entry, requirement.value_index)?;
        let (second_min, second_max) = value_range(entry, requirement.value_index + 1)?;
        Some((
            (first_min + second_min) / 2.0,
            (first_max + second_max) / 2.0,
        ))
    } else {
        value_range(entry, requirement.value_index)
    }
}

fn value_reachable(
    entry: &PoolMod,
    value_index: usize,
    min_value: Option<f64>,
    average: bool,
) -> bool {
    let Some(min_value) = min_value else {
        return true;
    };
    if average {
        let Some(first) = value_max(entry, value_index) else {
            return false;
        };
        let Some(second) = value_max(entry, value_index + 1) else {
            return false;
        };
        (first + second) / 2.0 >= min_value
    } else {
        value_max(entry, value_index).is_some_and(|value| value >= min_value)
    }
}

fn parse_stat_line(text: &str) -> StatLine {
    let mut text = text.trim().to_string();
    let mut unscalable = false;
    for marker in ["\u{2014} Unscalable Value", "- Unscalable Value"] {
        if let Some(position) = text.find(marker) {
            text.truncate(position);
            text = text.trim_end().to_string();
            unscalable = true;
            break;
        }
    }
    let normalized = normalize_mod_text(&text);
    StatLine {
        template: normalized.template,
        ranges: normalized.ranges,
        flat: normalized.values,
        unscalable,
    }
}

fn jewel_domain(tags: &[String]) -> Option<ModDomain> {
    if tags.iter().any(|tag| tag.starts_with("expansion_jewel_")) {
        Some(ModDomain::JewelCluster)
    } else if tags.iter().any(|tag| tag == "abyss_jewel") {
        Some(ModDomain::JewelAbyss)
    } else if tags.iter().any(|tag| tag == "charm") {
        Some(ModDomain::JewelCharm)
    } else if tags.iter().any(|tag| tag == "jewel") {
        Some(ModDomain::Jewel)
    } else {
        None
    }
}

fn weight_for(entry: &Mod, base_tags: &[String]) -> f64 {
    let base = if !entry.item_types.is_empty() {
        if entry
            .item_types
            .iter()
            .any(|item_type| base_tags.iter().any(|tag| tag == item_type))
        {
            1000.0
        } else {
            0.0
        }
    } else {
        entry
            .spawn_weight(base_tags)
            .map(|value| value.max(0) as f64)
            .unwrap_or(0.0)
    };
    if base <= 0.0 {
        return 0.0;
    }
    let multiplier = entry
        .spawn_weight_multiplier(base_tags)
        .map(|value| value.max(0) as f64 / 100.0)
        .unwrap_or(1.0);
    base * multiplier
}

fn resolve_base(data: &PobData, spec: &BaseSpec) -> Result<(String, Vec<String>), PoolError> {
    if !spec.base_names.is_empty() {
        let mut tags = BTreeSet::new();
        let mut label = String::new();
        for (index, name) in spec.base_names.iter().enumerate() {
            let base: &BaseItem = data
                .base_by_name(name)
                .ok_or_else(|| PoolError::UnknownBase(name.clone()))?;
            if let Some(class) = &spec.item_class {
                if !class_matches(class, &base.item_class) {
                    return Err(PoolError::ClassMismatch {
                        name: name.clone(),
                        class: class.clone(),
                    });
                }
            }
            if index == 0 {
                label = name.clone();
            }
            tags.extend(base.tags.iter().cloned());
            for influence in &spec.influences {
                let Some(tag) = base.influence_tags.get(influence.pob_key()) else {
                    return Err(PoolError::InfluenceUnsupported {
                        base: name.clone(),
                        influence: influence.display().to_string(),
                    });
                };
                tags.insert(tag.clone());
            }
        }
        tags.extend(spec.tags.iter().cloned());
        return Ok((label, tags.into_iter().collect()));
    }

    if !spec.tags.is_empty() {
        let label = spec.tags.join("+");
        return Ok((label, spec.tags.clone()));
    }

    Err(PoolError::NoBaseTags)
}

pub fn class_matches(item_class: &str, base_class: &str) -> bool {
    let left = normalize_class(item_class);
    let right = normalize_class(base_class);
    left == right || left.contains(&right) || right.contains(&left)
}

fn normalize_class(value: &str) -> String {
    let mut value = value.trim().to_ascii_lowercase();
    if value.ends_with('s') {
        value.pop();
    }
    value
}

pub fn roll_value(rng: &mut Rng, min: f64, max: f64) -> f64 {
    let min_rounded = min.round();
    let max_rounded = max.round();
    if (min - min_rounded).abs() < 1e-9 && (max - max_rounded).abs() < 1e-9 {
        rng.range_i64(min_rounded as i64, max_rounded as i64) as f64
    } else {
        rng.range_f64(min, max)
    }
}

pub fn percentile(value: f64, min: f64, max: f64) -> f64 {
    let delta = max - min;
    if delta.abs() < f64::EPSILON {
        0.5
    } else {
        ((value - min) / delta).clamp(0.0, 1.0)
    }
}

impl PoolMod {
    fn roll_values(&self, rng: &mut Rng) -> (Vec<f64>, Vec<f64>) {
        let mut values = Vec::new();
        let mut percentiles = Vec::new();
        for line in &self.stat_lines {
            for (min, max) in &line.ranges {
                let value = roll_value(rng, *min, *max);
                values.push(value);
                percentiles.push(percentile(value, *min, *max));
            }
            for flat in &line.flat {
                values.push(*flat);
                percentiles.push(1.0);
            }
        }
        (values, percentiles)
    }

    pub fn roll(&self, rng: &mut Rng) -> RolledMod {
        let (values, percentiles) = self.roll_values(rng);
        RolledMod {
            mod_id: self.mod_id.clone(),
            slot: self.slot,
            group: self.group.clone(),
            exclusive_groups: self.exclusive_groups.clone(),
            affix: self.affix.clone(),
            tier: self.tier,
            values,
            percentiles,
        }
    }

    pub fn roll_state(&self, rng: &mut Rng) -> StateMod {
        let (values, percentiles) = self.roll_values(rng);
        StateMod {
            slot: self.slot,
            group: self.group.clone(),
            exclusive_groups: self.exclusive_groups.clone(),
            affix: self.affix.clone(),
            tier: Some(self.tier),
            values,
            percentiles,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{AugmentMode, Goal, Influence, Method, Strategy, ValueCheck};
    use crate::state::{CraftRarity, ItemState};
    use poe_data::{BaseItem, DataVersion, ModDomain, ModType, PobData};

    fn base() -> BaseItem {
        BaseItem {
            name: "Test Ring".to_string(),
            item_class: "Ring".to_string(),
            sub_type: None,
            tags: vec!["default".to_string(), "ring".to_string()],
            influence_tags: BTreeMap::new(),
            implicit_mod_types: vec![],
            implicit_ids: vec![],
            level_req: None,
            str_req: None,
            dex_req: None,
            int_req: None,
        }
    }

    fn test_mod(
        id: &str,
        mod_type: ModType,
        group: &str,
        affix: &str,
        level: i64,
        text: &str,
        weight: i32,
    ) -> Mod {
        Mod {
            id: id.to_string(),
            domain: ModDomain::Explicit,
            mod_type,
            affix: affix.to_string(),
            stat_texts: vec![text.to_string()],
            level,
            group: group.to_string(),
            exclusive_groups: vec![],
            weight_keys: vec!["ring".to_string(), "default".to_string()],
            weight_values: vec![weight, 0],
            weight_multiplier_keys: vec![],
            weight_multiplier_values: vec![],
            tags: vec![],
            trade_hashes: vec![],
            item_types: vec![],
        }
    }

    fn data() -> PobData {
        PobData {
            version: DataVersion::default(),
            mods: vec![
                test_mod(
                    "Life1",
                    ModType::Prefix,
                    "Life",
                    "Hale",
                    10,
                    "+(80-90) to maximum Life",
                    1000,
                ),
                test_mod(
                    "Life2",
                    ModType::Prefix,
                    "Life",
                    "Healthy",
                    1,
                    "+(50-60) to maximum Life",
                    1000,
                ),
                test_mod(
                    "Cold1",
                    ModType::Suffix,
                    "ColdRes",
                    "of Haast",
                    10,
                    "+(40-45)% to Cold Resistance",
                    1000,
                ),
                test_mod(
                    "Zero",
                    ModType::Suffix,
                    "ZeroRes",
                    "of Zero",
                    1,
                    "+(1-2)% to Fire Resistance",
                    0,
                ),
            ],
            bases: vec![base()],
            trade_stats: vec![],
            essences: vec![],
            cluster_jewels: Default::default(),
        }
    }

    fn plan() -> Plan {
        Plan {
            schema: 1,
            name: "test".to_string(),
            base: BaseSpec {
                item_class: Some("Ring".to_string()),
                base_names: vec!["Test Ring".to_string()],
                tags: vec![],
                item_level: 86,
                unrestricted: false,
                influences: vec![],
            },
            goal: Goal {
                min_prefixes: Some(1),
                required: vec![Requirement {
                    group: Some("Life".to_string()),
                    ..Requirement::default()
                }],
                ..Goal::default()
            },
            strategy: Strategy {
                method: Method::AltAugRegal,
                max_attempts: 1000,
                augment: AugmentMode::IfNeeded,
                regal_when_score: 1,
                magic_two_mod_chance: 1.0,
                chaos_mod_counts: vec![4, 5, 6],
                start: crate::plan::StartRarity::Normal,
            },
            costs: Default::default(),
        }
    }

    #[test]
    fn influence_selection_gates_influence_mods() {
        let mut data = data();
        data.bases[0]
            .influence_tags
            .insert("shaper".to_string(), "ring_shaper".to_string());
        data.mods.push(Mod {
            id: "ShaperLife".to_string(),
            domain: ModDomain::Explicit,
            mod_type: ModType::Prefix,
            affix: "of the Shaper".to_string(),
            stat_texts: vec!["+(20-30) to maximum Life".to_string()],
            level: 80,
            group: "ShaperLife".to_string(),
            exclusive_groups: vec![],
            weight_keys: vec!["ring_shaper".to_string(), "default".to_string()],
            weight_values: vec![1000, 0],
            weight_multiplier_keys: vec![],
            weight_multiplier_values: vec![],
            tags: vec![],
            trade_hashes: vec![],
            item_types: vec![],
        });
        let mut spec = plan().base;
        spec.influences = vec![Influence::Shaper];
        let pool = Pool::from_spec(&data, &spec).unwrap();
        assert!(pool
            .prefixes
            .iter()
            .any(|entry| entry.group == "ShaperLife"));
        assert!(pool.base_tags.iter().any(|tag| tag == "ring_shaper"));

        spec.influences.clear();
        let pool = Pool::from_spec(&data, &spec).unwrap();
        assert!(!pool
            .prefixes
            .iter()
            .any(|entry| entry.group == "ShaperLife"));
    }

    #[test]
    fn dual_influence_opens_both_influence_pools() {
        let mut data = data();
        data.bases[0]
            .influence_tags
            .insert("shaper".to_string(), "ring_shaper".to_string());
        data.bases[0]
            .influence_tags
            .insert("basilisk".to_string(), "ring_basilisk".to_string());
        for (id, affix, group, tag, weight) in [
            (
                "ShaperLife",
                "of the Shaper",
                "ShaperLife",
                "ring_shaper",
                500,
            ),
            (
                "HunterLife",
                "of the Hunt",
                "HunterLife",
                "ring_basilisk",
                300,
            ),
        ] {
            data.mods.push(Mod {
                id: id.to_string(),
                domain: ModDomain::Explicit,
                mod_type: ModType::Prefix,
                affix: affix.to_string(),
                stat_texts: vec!["+(20-30) to maximum Life".to_string()],
                level: 1,
                group: group.to_string(),
                exclusive_groups: vec![],
                weight_keys: vec![tag.to_string(), "default".to_string()],
                weight_values: vec![weight, 0],
                weight_multiplier_keys: vec![],
                weight_multiplier_values: vec![],
                tags: vec![],
                trade_hashes: vec![],
                item_types: vec![],
            });
        }

        let mut spec = plan().base;
        spec.influences = vec![Influence::Shaper, Influence::Hunter];
        let pool = Pool::from_spec(&data, &spec).unwrap();
        assert!(pool.base_tags.iter().any(|tag| tag == "ring_shaper"));
        assert!(pool.base_tags.iter().any(|tag| tag == "ring_basilisk"));
        for (group, weight) in [("ShaperLife", 500.0), ("HunterLife", 300.0)] {
            let entry = pool
                .prefixes
                .iter()
                .find(|entry| entry.group == group)
                .unwrap();
            assert_eq!(entry.weight, weight);
        }
    }

    #[test]
    fn unsupported_influence_is_rejected() {
        let data = data();
        let mut spec = plan().base;
        spec.influences = vec![Influence::Elder];
        let error = Pool::from_spec(&data, &spec).unwrap_err();
        assert!(matches!(error, PoolError::InfluenceUnsupported { .. }));
    }

    #[test]
    fn unrestricted_item_level_includes_all_tiers() {
        let mut data = data();
        data.mods.push(test_mod(
            "HighLife",
            ModType::Prefix,
            "HighLife",
            "Hale",
            95,
            "+(100-110) to maximum Life",
            1000,
        ));
        let mut spec = plan().base;
        let restricted = Pool::from_spec(&data, &spec).unwrap();
        assert!(!restricted
            .prefixes
            .iter()
            .any(|entry| entry.group == "HighLife"));

        spec.unrestricted = true;
        let unrestricted = Pool::from_spec(&data, &spec).unwrap();
        assert!(unrestricted
            .prefixes
            .iter()
            .any(|entry| entry.group == "HighLife"));
    }

    #[test]
    fn builds_pool_and_tiers() {
        let pool = Pool::from_plan(&data(), &plan()).unwrap();
        assert_eq!(pool.prefixes.len(), 2);
        assert_eq!(pool.suffixes.len(), 1);
        assert_eq!(
            pool.prefixes
                .iter()
                .find(|entry| entry.mod_id == "Life1")
                .unwrap()
                .tier,
            1
        );
        assert_eq!(
            pool.prefixes
                .iter()
                .find(|entry| entry.mod_id == "Life2")
                .unwrap()
                .tier,
            2
        );
        assert!(pool.suffixes.iter().all(|entry| entry.mod_id != "Zero"));
    }

    #[test]
    fn rolls_values_within_ranges() {
        let pool = Pool::from_plan(&data(), &plan()).unwrap();
        let mut rng = Rng::new(7);
        let life = pool
            .prefixes
            .iter()
            .find(|entry| entry.mod_id == "Life1")
            .unwrap();
        for _ in 0..100 {
            let rolled = life.roll(&mut rng);
            assert!((80.0..=90.0).contains(&rolled.values[0]));
            assert!((0.0..=1.0).contains(&rolled.percentiles[0]));
        }
    }

    #[test]
    fn rejects_impossible_group() {
        let mut plan = plan();
        plan.goal.required[0].group = Some("DoesNotExist".to_string());
        assert!(Pool::from_plan(&data(), &plan).is_err());
    }

    #[test]
    fn validation_message_explains_item_level_tier_gap() {
        let mut plan = plan();
        plan.base.item_level = 5;
        plan.goal.required[0].slot = Slot::Prefix;
        plan.goal.required[0].group = Some("Life".to_string());
        plan.goal.required[0].min_tier = Some(1);
        let pool = Pool::from_spec(&data(), &plan.base).unwrap();
        let error = pool
            .validate_goal(&plan.goal, (3, 3), Some("Alt spam"))
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "step \"Alt spam\": required prefix mod \"Life\": tier 1 or better requires item level 10 (current item level 5); best available: T2"
        );
    }

    #[test]
    fn validation_message_explains_missing_base_mod() {
        let mut plan = plan();
        plan.goal.required[0].slot = Slot::Prefix;
        plan.goal.required[0].group = Some("DoesNotExist".to_string());
        let pool = Pool::from_spec(&data(), &plan.base).unwrap();
        let error = pool
            .validate_goal(&plan.goal, (3, 3), Some("Alt spam"))
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "step \"Alt spam\": required prefix mod \"DoesNotExist\": is not available on this base"
        );
    }

    #[test]
    fn validation_message_explains_item_level_requirement() {
        let mut data = data();
        data.mods.push(test_mod(
            "HighLife",
            ModType::Prefix,
            "HighLife",
            "Hale",
            95,
            "+(100-110) to maximum Life",
            1000,
        ));
        let mut plan = plan();
        plan.base.item_level = 5;
        plan.goal.required[0].slot = Slot::Prefix;
        plan.goal.required[0].group = Some("HighLife".to_string());
        let pool = Pool::from_spec(&data, &plan.base).unwrap();
        let error = pool
            .validate_goal(&plan.goal, (3, 3), Some("Alt spam"))
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "step \"Alt spam\": required prefix mod \"HighLife\": requires item level 95 (current item level 5)"
        );
    }

    #[test]
    fn validation_message_explains_combined_value_check() {
        let mut plan = plan();
        plan.goal.required[0].slot = Slot::Prefix;
        plan.goal.required[0].group = Some("Life".to_string());
        plan.goal.required[0].value_checks = vec![ValueCheck {
            value_index: 0,
            min_value: 1_000.0,
            label: Some("Life".to_string()),
            ..ValueCheck::default()
        }];
        let pool = Pool::from_spec(&data(), &plan.base).unwrap();
        let error = pool
            .validate_goal(&plan.goal, (3, 3), Some("Alt spam"))
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "step \"Alt spam\": required prefix mod \"Life\": cannot roll Life of at least 1000"
        );
    }

    #[test]
    fn validation_message_explains_value_requirement() {
        let mut plan = plan();
        plan.goal.required[0].slot = Slot::Prefix;
        plan.goal.required[0].group = Some("Life".to_string());
        plan.goal.required[0].min_value = Some(1_000.0);
        let pool = Pool::from_spec(&data(), &plan.base).unwrap();
        let error = pool
            .validate_goal(&plan.goal, (3, 3), Some("Alt spam"))
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "step \"Alt spam\": required prefix mod \"Life\": cannot roll a value of at least 1000"
        );
    }

    #[test]
    fn rejects_required_layout_that_cannot_fit_slots() {
        let mut plan = plan();
        plan.goal.required = (0..4)
            .map(|_| Requirement {
                slot: Slot::Any,
                group: Some("Life".to_string()),
                ..Requirement::default()
            })
            .collect();
        assert!(Pool::from_plan(&data(), &plan).is_err());

        plan.goal.required = vec![Requirement {
            slot: Slot::Any,
            group: Some("ColdRes".to_string()),
            ..Requirement::default()
        }];
        assert!(Pool::from_plan(&data(), &plan).is_ok());
    }

    #[test]
    fn average_value_reachability_uses_pair_maxima() {
        let entry = PoolMod {
            mod_id: "Test".to_string(),
            slot: Slot::Prefix,
            group: "AddedPhysicalDamage".to_string(),
            exclusive_groups: vec![],
            affix: String::new(),
            level: 1,
            tier: 1,
            weight: 1.0,
            stat_lines: vec![StatLine {
                template: "Adds # to # Physical Damage to Attacks".to_string(),
                ranges: vec![(1.0, 5.0), (2.0, 6.0)],
                flat: vec![],
                unscalable: false,
            }],
        };
        assert_eq!(value_max(&entry, 0), Some(5.0));
        assert_eq!(value_max(&entry, 1), Some(6.0));
        assert!(value_reachable(&entry, 0, Some(5.5), true));
        assert!(!value_reachable(&entry, 0, Some(5.6), true));
        assert!(value_reachable(&entry, 0, Some(5.0), false));
        assert!(!value_reachable(&entry, 0, Some(5.1), false));
    }

    #[test]
    fn value_range_reports_pair_and_flat_bounds() {
        let entry = PoolMod {
            mod_id: "Test".to_string(),
            slot: Slot::Prefix,
            group: "AddedPhysicalDamage".to_string(),
            exclusive_groups: vec![],
            affix: String::new(),
            level: 1,
            tier: 1,
            weight: 1.0,
            stat_lines: vec![StatLine {
                template: "Adds # to # Physical Damage to Attacks".to_string(),
                ranges: vec![(1.0, 5.0), (2.0, 6.0)],
                flat: vec![0.4],
                unscalable: false,
            }],
        };
        assert_eq!(value_range(&entry, 0), Some((1.0, 5.0)));
        assert_eq!(value_range(&entry, 1), Some((2.0, 6.0)));
        assert_eq!(value_range(&entry, 2), Some((0.4, 0.4)));
        assert_eq!(value_range(&entry, 3), None);

        let requirement = Requirement {
            value_average: true,
            value_index: 0,
            ..Requirement::default()
        };
        assert_eq!(
            requirement_value_pair(&entry, &requirement),
            Some((1.5, 5.5))
        );
    }

    #[test]
    fn requirement_bounds_follow_available_tiers() {
        let pool = Pool::from_plan(&data(), &plan()).unwrap();
        let requirement = Requirement {
            slot: Slot::Prefix,
            group: Some("Life".to_string()),
            ..Requirement::default()
        };
        assert_eq!(pool.requirement_max_tier(&requirement), Some(2));
        assert_eq!(
            pool.requirement_value_bounds(&requirement),
            Some((50.0, 90.0))
        );

        let mut spec = plan().base;
        spec.item_level = 5;
        let pool = Pool::from_spec(&data(), &spec).unwrap();
        assert_eq!(pool.requirement_max_tier(&requirement), Some(2));
        assert_eq!(
            pool.requirement_value_bounds(&requirement),
            Some((50.0, 60.0))
        );
    }

    #[test]
    fn low_item_level_keeps_true_tier_numbers() {
        let mut spec = plan().base;
        spec.item_level = 5;
        let pool = Pool::from_spec(&data(), &spec).unwrap();
        assert!(!pool.prefixes.iter().any(|entry| entry.mod_id == "Life1"));
        let life2 = pool
            .prefixes
            .iter()
            .find(|entry| entry.mod_id == "Life2")
            .unwrap();
        assert_eq!(life2.tier, 2);
    }

    #[test]
    fn picks_avoid_used_groups() {
        let pool = Pool::from_plan(&data(), &plan()).unwrap();
        let mut rng = Rng::new(1);
        let picked = pool.pick(Slot::Prefix, &mut rng, &UsedMods::new()).unwrap();
        let mut used = UsedMods::new();
        used.insert(&picked.group, &picked.exclusive_groups);
        let next = pool.pick(Slot::Prefix, &mut rng, &used);
        assert!(next.is_none());
    }

    fn exclusive_mod(id: &str, group: &str, affix: &str, text: &str, exclusive: &str) -> Mod {
        let mut entry = test_mod(id, ModType::Prefix, group, affix, 1, text, 1000);
        entry.exclusive_groups = vec![exclusive.to_string()];
        entry
    }

    #[test]
    fn exclusive_group_conflict_fails_validation() {
        let mut data = data();
        data.mods.push(exclusive_mod(
            "Spell",
            "WeaponSpellDamage",
            "Apprentice's",
            "10% increased Spell Damage",
            "WeaponCasterDamagePrefix",
        ));
        data.mods.push(exclusive_mod(
            "Fire",
            "FireDamageWeaponPrefix",
            "Searing",
            "10% increased Fire Damage",
            "WeaponCasterDamagePrefix",
        ));

        let mut plan = plan();
        plan.goal.required = vec![
            Requirement {
                slot: Slot::Prefix,
                group: Some("WeaponSpellDamage".to_string()),
                ..Requirement::default()
            },
            Requirement {
                slot: Slot::Prefix,
                group: Some("FireDamageWeaponPrefix".to_string()),
                ..Requirement::default()
            },
        ];
        plan.goal.min_prefixes = Some(2);
        plan.goal.max_prefixes = Some(2);

        match Pool::from_plan(&data, &plan) {
            Err(PoolError::ConflictingRequirements { group, .. }) => {
                assert_eq!(group, "WeaponCasterDamagePrefix");
            }
            other => panic!("expected an exclusive-group conflict, got {other:?}"),
        }
    }

    #[test]
    fn exclusive_group_allows_separate_groups() {
        let mut data = data();
        data.mods.push(exclusive_mod(
            "ChaosGems",
            "GlobalChaosGemLevel",
            "Provocateur's",
            "+1 to Level of all Chaos Skill Gems",
            "GlobalDamageTypeGemLevel",
        ));
        data.mods.push(exclusive_mod(
            "AllGems",
            "GlobalSkillGemLevel",
            "Exalter's",
            "+1 to Level of all Skill Gems",
            "GlobalSkillGemLevel",
        ));

        let mut plan = plan();
        plan.goal.required = vec![
            Requirement {
                slot: Slot::Prefix,
                group: Some("GlobalChaosGemLevel".to_string()),
                ..Requirement::default()
            },
            Requirement {
                slot: Slot::Prefix,
                group: Some("GlobalSkillGemLevel".to_string()),
                ..Requirement::default()
            },
        ];
        plan.goal.min_prefixes = Some(2);
        plan.goal.max_prefixes = Some(2);

        assert!(Pool::from_plan(&data, &plan).is_ok());
    }

    #[test]
    fn conflicting_weighted_mods_cannot_reach_min_score() {
        let mut data = data();
        data.mods.push(exclusive_mod(
            "Spell",
            "WeaponSpellDamage",
            "Apprentice's",
            "10% increased Spell Damage",
            "WeaponCasterDamagePrefix",
        ));
        data.mods.push(exclusive_mod(
            "Fire",
            "FireDamageWeaponPrefix",
            "Searing",
            "10% increased Fire Damage",
            "WeaponCasterDamagePrefix",
        ));

        let weighted = |group: &str| Requirement {
            slot: Slot::Prefix,
            group: Some(group.to_string()),
            weight: 10,
            ..Requirement::default()
        };
        let mut plan = plan();
        plan.goal.required.clear();
        plan.goal.weighted = vec![
            weighted("WeaponSpellDamage"),
            weighted("FireDamageWeaponPrefix"),
        ];
        plan.goal.min_score = 20;
        plan.goal.max_prefixes = Some(3);

        match Pool::from_plan(&data, &plan) {
            Err(PoolError::ImpossibleRequirement { reason, .. }) => {
                assert!(reason.contains("conflict-free reachable score"));
            }
            other => panic!("expected an unreachable min_score, got {other:?}"),
        }
    }

    #[test]
    fn compatible_weighted_mods_can_reach_min_score() {
        let mut data = data();
        data.mods.push(exclusive_mod(
            "Spell",
            "WeaponSpellDamage",
            "Apprentice's",
            "10% increased Spell Damage",
            "WeaponCasterDamagePrefix",
        ));

        let weighted = |group: &str| Requirement {
            slot: Slot::Prefix,
            group: Some(group.to_string()),
            weight: 10,
            ..Requirement::default()
        };
        let mut plan = plan();
        plan.goal.required.clear();
        plan.goal.weighted = vec![weighted("Life"), weighted("WeaponSpellDamage")];
        plan.goal.min_score = 20;
        plan.goal.max_prefixes = Some(3);

        if let Err(error) = Pool::from_plan(&data, &plan) {
            panic!("expected a reachable min_score, got {error}");
        }
    }

    #[test]
    fn conflict_validation_respects_slot_caps() {
        let mut data = data();
        data.mods
            .push(exclusive_mod("A", "GroupA", "A", "A prefix", "Shared"));
        data.mods.push(test_mod(
            "B",
            ModType::Prefix,
            "GroupB",
            "B",
            1,
            "B prefix",
            1000,
        ));
        let mut suffix = test_mod("C", ModType::Suffix, "GroupB", "C", 1, "C suffix", 1000);
        suffix.exclusive_groups = vec!["Shared".to_string()];
        data.mods.push(suffix);

        let mut plan = plan();
        plan.goal.required = vec![
            Requirement {
                slot: Slot::Prefix,
                group: Some("GroupA".to_string()),
                ..Requirement::default()
            },
            Requirement {
                slot: Slot::Any,
                group: Some("GroupB".to_string()),
                ..Requirement::default()
            },
        ];
        plan.goal.min_prefixes = Some(1);
        plan.goal.max_prefixes = Some(1);
        plan.goal.max_suffixes = Some(3);

        assert!(Pool::from_plan(&data, &plan).is_err());
    }

    #[test]
    fn picks_avoid_exclusive_group_peers() {
        let mut data = data();
        data.mods = vec![
            exclusive_mod(
                "Spell",
                "WeaponSpellDamage",
                "Apprentice's",
                "10% increased Spell Damage",
                "WeaponCasterDamagePrefix",
            ),
            exclusive_mod(
                "Fire",
                "FireDamageWeaponPrefix",
                "Searing",
                "10% increased Fire Damage",
                "WeaponCasterDamagePrefix",
            ),
        ];
        let pool = Pool::from_spec(&data, &plan().base).unwrap();
        let mut rng = Rng::new(7);
        let picked = pool.pick(Slot::Prefix, &mut rng, &UsedMods::new()).unwrap();

        let mut used = UsedMods::new();
        used.insert(&picked.group, &picked.exclusive_groups);
        assert!(pool.pick(Slot::Prefix, &mut rng, &used).is_none());
    }

    #[test]
    fn state_counts_follow_rarity() {
        let mut state = ItemState::new(CraftRarity::Magic, Some(86));
        assert_eq!(state.open_prefixes(), 1);
        assert_eq!(state.open_suffixes(), 1);
        state.mods.push(
            RolledMod {
                mod_id: "Life1".to_string(),
                slot: Slot::Prefix,
                group: "Life".to_string(),
                exclusive_groups: vec![],
                affix: "Hale".to_string(),
                tier: 1,
                values: vec![85.0],
                percentiles: vec![0.5],
            }
            .to_state(),
        );
        assert_eq!(state.open_prefixes(), 0);
        assert_eq!(state.open_suffixes(), 1);
    }

    #[test]
    fn jewel_domains_gate_expected_mod_domains() {
        assert_eq!(
            jewel_domain(&["expansion_jewel_small".to_string(), "jewel".to_string()]),
            Some(ModDomain::JewelCluster)
        );
        assert_eq!(
            jewel_domain(&["abyss_jewel".to_string()]),
            Some(ModDomain::JewelAbyss)
        );
        assert_eq!(jewel_domain(&["jewel".to_string()]), Some(ModDomain::Jewel));
        assert_eq!(jewel_domain(&["ring".to_string()]), None);
    }

    #[test]
    fn weight_multipliers_distinguish_rune_daggers_and_warstaves() {
        let caster = Mod {
            id: "Caster".to_string(),
            domain: ModDomain::Explicit,
            mod_type: ModType::Prefix,
            affix: "Test".to_string(),
            stat_texts: vec!["Test".to_string()],
            level: 1,
            group: "Test".to_string(),
            exclusive_groups: vec![],
            weight_keys: vec!["default".to_string()],
            weight_values: vec![100],
            weight_multiplier_keys: vec![
                "attack_dagger".to_string(),
                "dagger".to_string(),
                "warstaff".to_string(),
                "staff".to_string(),
                "default".to_string(),
            ],
            weight_multiplier_values: vec![0, 100, 0, 100, 100],
            tags: vec![],
            trade_hashes: vec![],
            item_types: vec![],
        };
        assert_eq!(
            weight_for(
                &caster,
                &["attack_dagger".to_string(), "dagger".to_string()]
            ),
            0.0
        );
        assert_eq!(weight_for(&caster, &["dagger".to_string()]), 100.0);
        assert_eq!(
            weight_for(&caster, &["warstaff".to_string(), "staff".to_string()]),
            0.0
        );
        assert_eq!(weight_for(&caster, &["staff".to_string()]), 100.0);
    }
}
