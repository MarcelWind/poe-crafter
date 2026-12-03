//! Executable step-based build plans (schema 2).

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::Path;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

use poe_data::PobData;

use crate::plan::{
    AugmentMode, BaseSpec, Costs, Goal, Influence, Plan, PlanError, Slot, StartRarity,
};
use crate::pool::{Pool, PoolError};
use crate::state::CraftRarity;

pub const BUILD_SCHEMA: u32 = 2;

#[derive(Debug, Error)]
pub enum BuildError {
    #[error("toml parse error: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("toml encode error: {0}")]
    TomlEncode(#[from] toml::ser::Error),
    #[error(transparent)]
    Plan(#[from] PlanError),
    #[error(transparent)]
    Pool(#[from] PoolError),
    #[error("{0}")]
    Invalid(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildPlan {
    pub schema: u32,
    pub name: String,
    #[serde(default)]
    pub start: StartRarity,
    pub base: BaseSpec,
    #[serde(default)]
    pub options: BuildOptions,
    pub steps: Vec<PlanStep>,
    #[serde(default)]
    pub costs: Costs,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildOptions {
    #[serde(default = "default_confidence")]
    pub confidence: f64,
    #[serde(default)]
    pub compute_costs: bool,
    #[serde(default = "default_magic_weights")]
    pub magic_mod_weights: [f64; 2],
    #[serde(default = "default_rare_weights")]
    pub rare_mod_weights: [f64; 3],
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            confidence: default_confidence(),
            compute_costs: false,
            magic_mod_weights: default_magic_weights(),
            rare_mod_weights: default_rare_weights(),
        }
    }
}

fn default_confidence() -> f64 {
    1.0 - 1.0 / std::f64::consts::E
}

fn default_magic_weights() -> [f64; 2] {
    [1.0, 1.0]
}

fn default_rare_weights() -> [f64; 3] {
    [8.0, 3.0, 1.0]
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanStep {
    pub name: String,
    pub action: StepAction,
    #[serde(default)]
    pub goal: Goal,
    /// Accept the step when the currency application succeeds, without
    /// evaluating the goal. The stored goal is preserved and ignored.
    #[serde(default, skip_serializing_if = "is_false")]
    pub automatic_success: bool,
    #[serde(default = "target_next")]
    pub on_success: StepTarget,
    #[serde(default = "target_restart")]
    pub on_fail: StepTarget,
    /// Deprecated and ignored. Kept so old plans still deserialize; the presence
    /// of a value marks a legacy loop step during migration.
    #[serde(default, skip_serializing)]
    pub max_attempts: Option<u32>,
    #[serde(default)]
    pub augment: AugmentMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepAction {
    Transmute,
    Alt,
    AltAug,
    Augment,
    Regal,
    Alch,
    Exalt,
    Scour,
    ScourAlch,
    Chaos,
    Annul,
    Check,
}

impl StepAction {
    /// Metadata only: the routed execution model applies one action per step.
    pub fn is_loop(self) -> bool {
        matches!(
            self,
            StepAction::Alt | StepAction::AltAug | StepAction::ScourAlch | StepAction::Chaos
        )
    }

    pub fn output_rarity(self, input: CraftRarity) -> CraftRarity {
        match self {
            StepAction::Transmute | StepAction::Alt | StepAction::AltAug | StepAction::Augment => {
                CraftRarity::Magic
            }
            StepAction::Regal
            | StepAction::Alch
            | StepAction::ScourAlch
            | StepAction::Chaos
            | StepAction::Exalt => CraftRarity::Rare,
            StepAction::Scour => CraftRarity::Normal,
            StepAction::Annul | StepAction::Check => input,
        }
    }

    pub fn input_allowed(self, rarity: CraftRarity) -> bool {
        match self {
            StepAction::Transmute | StepAction::Alch => rarity == CraftRarity::Normal,
            StepAction::Augment | StepAction::Regal => rarity == CraftRarity::Magic,
            StepAction::Exalt => rarity == CraftRarity::Rare,
            StepAction::Annul => matches!(rarity, CraftRarity::Magic | CraftRarity::Rare),
            StepAction::Scour => {
                matches!(
                    rarity,
                    CraftRarity::Normal
                        | CraftRarity::Magic
                        | CraftRarity::Rare
                        | CraftRarity::Other
                )
            }
            StepAction::Alt
            | StepAction::AltAug
            | StepAction::ScourAlch
            | StepAction::Chaos
            | StepAction::Check => true,
        }
    }

    pub fn caps(self, input: CraftRarity) -> (u8, u8) {
        self.output_rarity(input).caps()
    }

    pub fn label(self) -> &'static str {
        match self {
            StepAction::Transmute => "transmute",
            StepAction::Alt => "alt",
            StepAction::AltAug => "alt + aug",
            StepAction::Augment => "augment",
            StepAction::Regal => "regal",
            StepAction::Alch => "alchemy",
            StepAction::Exalt => "exalt",
            StepAction::Scour => "scour",
            StepAction::ScourAlch => "scour + alchemy",
            StepAction::Chaos => "chaos",
            StepAction::Annul => "annul",
            StepAction::Check => "condition check",
        }
    }
}

/// A routed outcome of a step.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum StepTarget {
    Next,
    Repeat,
    Restart,
    Halt,
    Step(String),
}

impl StepTarget {
    pub fn is_restart(&self) -> bool {
        matches!(self, StepTarget::Restart)
    }
}

impl fmt::Display for StepTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StepTarget::Next => formatter.write_str("next"),
            StepTarget::Repeat => formatter.write_str("repeat"),
            StepTarget::Restart => formatter.write_str("restart"),
            StepTarget::Halt => formatter.write_str("halt"),
            StepTarget::Step(name) => formatter.write_str(name),
        }
    }
}

impl std::str::FromStr for StepTarget {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "next" | "continue" => Ok(StepTarget::Next),
            "repeat" => Ok(StepTarget::Repeat),
            "restart" => Ok(StepTarget::Restart),
            "halt" => Ok(StepTarget::Halt),
            "success" => Err("`success` was renamed to `halt`".to_string()),
            "abort" => Err(
                "`abort` was removed; use `repeat`, `restart`, `halt`, or a step name".to_string(),
            ),
            "" => Err("target must not be empty".to_string()),
            other => Ok(StepTarget::Step(other.to_string())),
        }
    }
}

impl Serialize for StepTarget {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for StepTarget {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        value.parse().map_err(serde::de::Error::custom)
    }
}

fn target_next() -> StepTarget {
    StepTarget::Next
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn target_restart() -> StepTarget {
    StepTarget::Restart
}

pub fn is_reserved_target(name: &str) -> bool {
    matches!(
        name,
        "next" | "continue" | "repeat" | "restart" | "halt" | "success" | "abort"
    )
}

/// A resolved target, used by runners and simulation so they never look up
/// step names per iteration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Step(usize),
    Repeat,
    Restart,
    Halt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompiledStep {
    pub on_success: Route,
    pub on_fail: Route,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledFlow {
    pub steps: Vec<CompiledStep>,
}

impl BuildPlan {
    pub fn from_toml(source: &str) -> Result<Self, BuildError> {
        let mut plan: BuildPlan = toml::from_str(source)?;
        plan.normalize_legacy();
        plan.validate_shape()?;
        Ok(plan)
    }

    pub fn to_toml(&self) -> Result<String, BuildError> {
        Ok(toml::to_string_pretty(self)?)
    }

    /// Non-fatal migration notices, such as an ignored `max_attempts`.
    pub fn warnings(&self) -> Vec<String> {
        self.steps
            .iter()
            .enumerate()
            .filter_map(|(index, step)| {
                step.max_attempts.map(|_| {
                    format!(
                        "steps[{index}] `{}`: max_attempts is ignored; remove it and use on_fail = \"repeat\" to loop",
                        step.name
                    )
                })
            })
            .collect()
    }

    pub fn validate_shape(&self) -> Result<(), BuildError> {
        let mut errors = Vec::new();
        if self.schema != BUILD_SCHEMA {
            errors.push(format!(
                "unsupported schema {} (expected {BUILD_SCHEMA})",
                self.schema
            ));
        }
        if self.name.trim().is_empty() {
            errors.push("name must not be empty".to_string());
        }
        if !(1..=100).contains(&self.base.item_level) {
            errors.push(format!(
                "item_level {} is outside 1..=100",
                self.base.item_level
            ));
        }
        if self.base.base_names.is_empty() && self.base.tags.is_empty() {
            errors.push("base must set base_names or tags".to_string());
        }
        if self.base.influences.len() > 2 {
            errors.push("base.influences supports at most two influences".to_string());
        }
        for (index, influence) in self.base.influences.iter().enumerate() {
            if self.base.influences[..index].contains(influence) {
                errors.push(format!(
                    "base.influences contains duplicate {}",
                    influence.display()
                ));
            }
        }
        if !self.base.influences.is_empty() && self.base.base_names.is_empty() {
            errors.push("base.influences requires base_names".to_string());
        }
        if self.steps.is_empty() {
            errors.push("steps must not be empty".to_string());
        }
        if !(0.0..1.0).contains(&self.options.confidence) || self.options.confidence <= 0.0 {
            errors.push("options.confidence must be in 0..1".to_string());
        }
        validate_weights(
            "options.magic_mod_weights",
            &self.options.magic_mod_weights,
            &mut errors,
        );
        validate_weights(
            "options.rare_mod_weights",
            &self.options.rare_mod_weights,
            &mut errors,
        );
        validate_costs(&self.costs, &mut errors);

        for (index, step) in self.steps.iter().enumerate() {
            if step.action == StepAction::Check && step.automatic_success {
                errors.push(format!(
                    "steps[{index}] `{}`: check steps cannot use automatic_success",
                    step.name
                ));
            }
            if !step.automatic_success {
                Plan::validate_goal_shape(&step.goal, &mut errors);
            }
        }

        let flow = match self.resolve_targets() {
            Ok(flow) => Some(flow),
            Err(target_errors) => {
                errors.extend(target_errors);
                None
            }
        };
        if let Some(flow) = &flow {
            self.validate_graph(flow, &mut errors);
            self.validate_rarity_and_caps(flow, &mut errors);
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(BuildError::Invalid(errors.join("; ")))
        }
    }

    /// Resolve every routed target once for execution and simulation.
    pub fn compile(&self) -> Result<CompiledFlow, BuildError> {
        self.resolve_targets()
            .map_err(|errors| BuildError::Invalid(errors.join("; ")))
    }

    fn normalize_legacy(&mut self) {
        for step in &mut self.steps {
            if step.max_attempts.is_some()
                && step.action.is_loop()
                && matches!(step.on_fail, StepTarget::Restart | StepTarget::Next)
            {
                step.on_fail = StepTarget::Repeat;
            }
        }
    }

    fn resolve_targets(&self) -> Result<CompiledFlow, Vec<String>> {
        let mut errors = Vec::new();
        let mut indices: HashMap<String, usize> = HashMap::new();
        for (index, step) in self.steps.iter().enumerate() {
            let name = step.name.trim();
            if name.is_empty() {
                errors.push(format!("steps[{index}].name must not be empty"));
                continue;
            }
            if is_reserved_target(name) {
                errors.push(format!(
                    "steps[{index}].name `{name}` is a reserved target word"
                ));
            }
            if indices.insert(name.to_string(), index).is_some() {
                errors.push(format!("steps[{index}].name `{name}` is not unique"));
            }
        }

        let mut compiled = Vec::with_capacity(self.steps.len());
        for (index, step) in self.steps.iter().enumerate() {
            let on_success =
                self.resolve_target(index, &step.on_success, true, &indices, &mut errors);
            let on_fail = self.resolve_target(index, &step.on_fail, false, &indices, &mut errors);
            if let (Some(on_success), Some(on_fail)) = (on_success, on_fail) {
                compiled.push(CompiledStep {
                    on_success,
                    on_fail,
                });
            }
        }

        if errors.is_empty() {
            Ok(CompiledFlow { steps: compiled })
        } else {
            Err(errors)
        }
    }

    fn resolve_target(
        &self,
        index: usize,
        target: &StepTarget,
        success_outcome: bool,
        indices: &HashMap<String, usize>,
        errors: &mut Vec<String>,
    ) -> Option<Route> {
        let label = format!("steps[{index}] `{}`", self.steps[index].name);
        match target {
            StepTarget::Next => {
                if index + 1 < self.steps.len() {
                    Some(Route::Step(index + 1))
                } else if success_outcome {
                    Some(Route::Halt)
                } else {
                    errors.push(format!(
                        "{label}: on_fail = `next` has no target after the last step; use repeat, restart, halt, or a step name"
                    ));
                    None
                }
            }
            StepTarget::Repeat => Some(Route::Repeat),
            StepTarget::Restart => Some(Route::Restart),
            StepTarget::Halt => {
                if success_outcome {
                    Some(Route::Halt)
                } else {
                    errors.push(format!(
                        "{label}: on_fail cannot target `halt`; use repeat, restart, or a step name"
                    ));
                    None
                }
            }
            StepTarget::Step(name) => match indices.get(name) {
                Some(target_index) if *target_index == index => {
                    errors.push(format!(
                        "{label}: a step cannot target itself; use `repeat`"
                    ));
                    None
                }
                Some(target_index) => Some(Route::Step(*target_index)),
                None => {
                    errors.push(format!("{label}: unknown target step `{name}`"));
                    None
                }
            },
        }
    }

    fn validate_graph(&self, flow: &CompiledFlow, errors: &mut Vec<String>) {
        let count = self.steps.len();
        if count == 0 {
            return;
        }
        let edges = self.graph_edges(flow);
        let reachable = reachable_steps(&edges, 0);
        for index in 0..count {
            if !reachable.contains(&index) {
                errors.push(format!(
                    "steps[{index}] `{}` is unreachable from step 0",
                    self.steps[index].name
                ));
            }
        }

        let success_reachable = self.steps_that_reach_success(flow);
        for index in reachable.iter().copied() {
            if !success_reachable.contains(&index) {
                errors.push(format!(
                    "steps[{index}] `{}` cannot reach success",
                    self.steps[index].name
                ));
            }
        }

        if self.has_check_only_cycle(flow, &reachable) {
            errors.push(
                "plan contains a cycle of only `check` steps; it cannot change the item"
                    .to_string(),
            );
        }
    }

    fn graph_edges(&self, flow: &CompiledFlow) -> Vec<Vec<usize>> {
        flow.steps
            .iter()
            .enumerate()
            .map(|(index, compiled)| {
                let mut edges = Vec::new();
                for route in active_routes(&self.steps[index], compiled)
                    .into_iter()
                    .flatten()
                {
                    match route {
                        Route::Step(target) => edges.push(target),
                        Route::Repeat => edges.push(index),
                        Route::Restart => edges.push(0),
                        Route::Halt => {}
                    }
                }
                edges
            })
            .collect()
    }

    fn steps_that_reach_success(&self, flow: &CompiledFlow) -> HashSet<usize> {
        let count = flow.steps.len();
        let mut reverse = vec![Vec::new(); count];
        let mut seeds = Vec::new();
        for (index, compiled) in flow.steps.iter().enumerate() {
            for route in active_routes(&self.steps[index], compiled)
                .into_iter()
                .flatten()
            {
                match route {
                    Route::Step(target) => reverse[target].push(index),
                    Route::Repeat => reverse[index].push(index),
                    Route::Restart => reverse[0].push(index),
                    Route::Halt => seeds.push(index),
                }
            }
        }

        let mut result = HashSet::new();
        let mut queue = VecDeque::new();
        for seed in seeds {
            if result.insert(seed) {
                queue.push_back(seed);
            }
        }
        while let Some(index) = queue.pop_front() {
            for predecessor in &reverse[index] {
                if result.insert(*predecessor) {
                    queue.push_back(*predecessor);
                }
            }
        }
        result
    }

    fn has_check_only_cycle(&self, flow: &CompiledFlow, reachable: &HashSet<usize>) -> bool {
        fn visit(index: usize, plan: &BuildPlan, flow: &CompiledFlow, state: &mut [u8]) -> bool {
            state[index] = 1;
            for route in active_routes(&plan.steps[index], &flow.steps[index])
                .into_iter()
                .flatten()
            {
                let target = match route {
                    Route::Step(target) => target,
                    Route::Repeat => index,
                    Route::Restart => 0,
                    Route::Halt => continue,
                };
                if plan
                    .steps
                    .get(target)
                    .is_none_or(|step| step.action != StepAction::Check)
                {
                    continue;
                }
                match state[target] {
                    0 => {
                        if visit(target, plan, flow, state) {
                            return true;
                        }
                    }
                    1 => return true,
                    _ => {}
                }
            }
            state[index] = 2;
            false
        }

        let mut state = vec![0u8; flow.steps.len()];
        for index in 0..flow.steps.len() {
            if !reachable.contains(&index)
                || self.steps[index].action != StepAction::Check
                || state[index] != 0
            {
                continue;
            }
            if visit(index, self, flow, &mut state) {
                return true;
            }
        }
        false
    }

    fn reachable_rarities(&self, flow: &CompiledFlow) -> Vec<HashSet<CraftRarity>> {
        let count = self.steps.len();
        let mut rarities = vec![HashSet::new(); count];
        if count == 0 {
            return rarities;
        }

        let start = start_rarity(self.start);
        rarities[0].insert(start);
        let mut queue = VecDeque::new();
        queue.push_back((0usize, start));

        while let Some((index, input)) = queue.pop_front() {
            let step = &self.steps[index];
            let output = if step.action == StepAction::Check {
                input
            } else {
                if !step.action.input_allowed(input) {
                    continue;
                }
                step.action.output_rarity(input)
            };

            for route in active_routes(step, &flow.steps[index])
                .into_iter()
                .flatten()
            {
                let next = match route {
                    Route::Step(target) => Some((target, output)),
                    Route::Repeat => Some((index, output)),
                    Route::Restart => {
                        let first = &self.steps[0];
                        let can_start = first.action.input_allowed(output);
                        let target_rarity = if can_start || output == CraftRarity::Normal {
                            output
                        } else {
                            CraftRarity::Normal
                        };
                        Some((0, target_rarity))
                    }
                    Route::Halt => None,
                };
                if let Some((target, rarity)) = next {
                    if rarities[target].insert(rarity) {
                        queue.push_back((target, rarity));
                    }
                }
            }
        }
        rarities
    }

    fn validate_rarity_and_caps(&self, flow: &CompiledFlow, errors: &mut Vec<String>) {
        let rarities = self.reachable_rarities(flow);
        let mut checked: HashSet<(usize, (u8, u8))> = HashSet::new();
        for (index, set) in rarities.iter().enumerate() {
            let step = &self.steps[index];
            let label = format!("steps[{index}]");
            for input in set {
                let caps = if step.action == StepAction::Check {
                    input.caps()
                } else if !step.action.input_allowed(*input) {
                    errors.push(format!(
                        "{label} action {} cannot start from {:?}",
                        step.action.label(),
                        input
                    ));
                    continue;
                } else {
                    step.action.caps(*input)
                };
                if step.automatic_success {
                    continue;
                }
                if checked.insert((index, caps)) {
                    validate_goal_for_caps(&step.goal, caps, &label, errors);
                }
            }
        }
    }

    /// Validate the base, influence set, and every step goal against the pool.
    pub fn validate_pool(&self, data: &PobData) -> Result<Pool, BuildError> {
        let pool = Pool::from_spec(data, &self.base)?;
        let flow = self.compile()?;
        let rarities = self.reachable_rarities(&flow);
        let mut checked: HashSet<(usize, (u8, u8))> = HashSet::new();
        for (index, set) in rarities.iter().enumerate() {
            let step = &self.steps[index];
            for input in set {
                if step.action != StepAction::Check && !step.action.input_allowed(*input) {
                    continue;
                }
                let caps = if step.action == StepAction::Check {
                    input.caps()
                } else {
                    step.action.caps(*input)
                };
                if step.automatic_success {
                    continue;
                }
                if checked.insert((index, caps)) {
                    pool.validate_goal(&step.goal, caps, Some(&step.name))?;
                }
            }
        }
        Ok(pool)
    }

    pub fn validate(&self, data: &PobData) -> Result<BuildSummary, BuildError> {
        self.validate_shape()?;
        let pool = self.validate_pool(data)?;
        Ok(BuildSummary {
            base: pool.base_label.clone(),
            base_tags: pool.base_tags.clone(),
            item_level: pool.item_level,
            prefixes: pool.prefixes.len(),
            suffixes: pool.suffixes.len(),
            steps: self.steps.len(),
        })
    }

    pub fn pool(&self, data: &PobData) -> Result<Pool, BuildError> {
        Pool::from_spec(data, &self.base).map_err(BuildError::from)
    }
}

fn reachable_steps(edges: &[Vec<usize>], start: usize) -> HashSet<usize> {
    let mut seen = HashSet::new();
    let mut queue = VecDeque::new();
    if start < edges.len() {
        seen.insert(start);
        queue.push_back(start);
    }
    while let Some(index) = queue.pop_front() {
        for target in &edges[index] {
            if seen.insert(*target) {
                queue.push_back(*target);
            }
        }
    }
    seen
}

/// Auto-accept steps have no failure outcome, so their `on_fail` route is dead.
fn active_routes(step: &PlanStep, compiled: &CompiledStep) -> [Option<Route>; 2] {
    if step.automatic_success {
        [Some(compiled.on_success), None]
    } else {
        [Some(compiled.on_success), Some(compiled.on_fail)]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildSummary {
    pub base: String,
    pub base_tags: Vec<String>,
    pub item_level: u32,
    pub prefixes: usize,
    pub suffixes: usize,
    pub steps: usize,
}

#[derive(Debug, Clone)]
pub enum PlanFile {
    Legacy(Plan),
    Steps(BuildPlan),
}

impl PlanFile {
    pub fn from_toml(source: &str) -> Result<Self, PlanError> {
        let value: toml::Value = toml::from_str(source)?;
        let schema = value
            .get("schema")
            .and_then(toml::Value::as_integer)
            .unwrap_or(0);
        match schema {
            1 => Plan::from_toml(source).map(PlanFile::Legacy),
            2 => BuildPlan::from_toml(source)
                .map(PlanFile::Steps)
                .map_err(|error| PlanError::Invalid(error.to_string())),
            other => Err(PlanError::Invalid(format!(
                "unsupported schema {other} (expected 1 or 2)"
            ))),
        }
    }

    pub fn load(path: &Path) -> Result<Self, PlanError> {
        let source = std::fs::read_to_string(path).map_err(|error| {
            PlanError::Invalid(format!("cannot read {}: {error}", path.display()))
        })?;
        Self::from_toml(&source)
    }

    pub fn costs(&self) -> &Costs {
        match self {
            PlanFile::Legacy(plan) => &plan.costs,
            PlanFile::Steps(plan) => &plan.costs,
        }
    }

    pub fn as_steps(&self) -> Option<&BuildPlan> {
        match self {
            PlanFile::Steps(plan) => Some(plan),
            PlanFile::Legacy(_) => None,
        }
    }
}

fn start_rarity(rarity: StartRarity) -> CraftRarity {
    match rarity {
        StartRarity::Normal => CraftRarity::Normal,
        StartRarity::Magic => CraftRarity::Magic,
        StartRarity::Rare => CraftRarity::Rare,
    }
}

fn validate_weights<const N: usize>(label: &str, weights: &[f64; N], errors: &mut Vec<String>) {
    let mut total = 0.0;
    for (index, weight) in weights.iter().enumerate() {
        if !weight.is_finite() || *weight < 0.0 {
            errors.push(format!("{label}[{index}] must be finite and >= 0"));
        } else {
            total += *weight;
        }
    }
    if total <= 0.0 {
        errors.push(format!("{label} must have a positive total"));
    }
}

fn validate_costs(costs: &Costs, errors: &mut Vec<String>) {
    for (name, value) in [
        ("transmute", costs.transmute),
        ("alt", costs.alt),
        ("aug", costs.aug),
        ("regal", costs.regal),
        ("alch", costs.alch),
        ("scour", costs.scour),
        ("wisdom_scroll", costs.wisdom_scroll),
        ("exalted", costs.exalted),
        ("annulment", costs.annulment),
    ] {
        if !value.is_finite() || value < 0.0 {
            errors.push(format!("costs.{name} must be finite and >= 0"));
        }
    }
}

fn validate_goal_for_caps(goal: &Goal, caps: (u8, u8), label: &str, errors: &mut Vec<String>) {
    let (prefix_cap, suffix_cap) = caps;
    if prefix_cap == 0 && suffix_cap == 0 {
        errors.push(format!("{label}.goal cannot match mods on a normal item"));
        return;
    }
    if goal.min_prefixes.unwrap_or(0) > prefix_cap {
        errors.push(format!("{label}.goal.min_prefixes exceeds {prefix_cap}"));
    }
    if goal.max_prefixes.unwrap_or(prefix_cap) > prefix_cap {
        errors.push(format!("{label}.goal.max_prefixes exceeds {prefix_cap}"));
    }
    if goal.min_suffixes.unwrap_or(0) > suffix_cap {
        errors.push(format!("{label}.goal.min_suffixes exceeds {suffix_cap}"));
    }
    if goal.max_suffixes.unwrap_or(suffix_cap) > suffix_cap {
        errors.push(format!("{label}.goal.max_suffixes exceeds {suffix_cap}"));
    }
    if goal.min_open_prefixes.unwrap_or(0) > prefix_cap {
        errors.push(format!(
            "{label}.goal.min_open_prefixes exceeds {prefix_cap}"
        ));
    }
    if goal.min_open_suffixes.unwrap_or(0) > suffix_cap {
        errors.push(format!(
            "{label}.goal.min_open_suffixes exceeds {suffix_cap}"
        ));
    }
    let required_prefixes = goal
        .required
        .iter()
        .filter(|requirement| requirement.slot == Slot::Prefix)
        .count();
    let required_suffixes = goal
        .required
        .iter()
        .filter(|requirement| requirement.slot == Slot::Suffix)
        .count();
    if required_prefixes > usize::from(prefix_cap) {
        errors.push(format!(
            "{label}.goal has {required_prefixes} required prefixes; cap is {prefix_cap}"
        ));
    }
    if required_suffixes > usize::from(suffix_cap) {
        errors.push(format!(
            "{label}.goal has {required_suffixes} required suffixes; cap is {suffix_cap}"
        ));
    }
    if required_prefixes + usize::from(goal.min_open_prefixes.unwrap_or(0))
        > usize::from(prefix_cap)
    {
        errors.push(format!(
            "{label}.goal requires {required_prefixes} prefixes and {} open prefixes; cap is {prefix_cap}",
            goal.min_open_prefixes.unwrap_or(0)
        ));
    }
    if required_suffixes + usize::from(goal.min_open_suffixes.unwrap_or(0))
        > usize::from(suffix_cap)
    {
        errors.push(format!(
            "{label}.goal requires {required_suffixes} suffixes and {} open suffixes; cap is {suffix_cap}",
            goal.min_open_suffixes.unwrap_or(0)
        ));
    }
}

/// Supported base classes for the phase-1 builder.
pub fn supported_classes(data: &PobData) -> Vec<String> {
    let mut classes = BTreeSet::new();
    for base in &data.bases {
        if is_supported_base(base) {
            classes.insert(base.item_class.clone());
        }
    }
    classes.into_iter().collect()
}

pub fn bases_for_class<'a>(data: &'a PobData, item_class: &str) -> Vec<&'a poe_data::BaseItem> {
    data.bases
        .iter()
        .filter(|base| {
            is_supported_base(base) && crate::pool::class_matches(&base.item_class, item_class)
        })
        .collect()
}

pub fn is_supported_base(base: &poe_data::BaseItem) -> bool {
    if base.item_class.is_empty() {
        return false;
    }
    if base.item_class.eq_ignore_ascii_case("Flask")
        || base.item_class.eq_ignore_ascii_case("Tincture")
    {
        return false;
    }
    if base
        .sub_type
        .as_deref()
        .is_some_and(|sub_type| sub_type.eq_ignore_ascii_case("Cluster"))
    {
        return false;
    }
    true
}

/// Influence keys supported by a concrete base.
pub fn base_influences(base: &poe_data::BaseItem) -> Vec<Influence> {
    Influence::ALL
        .into_iter()
        .filter(|influence| base.influence_tags.contains_key(influence.pob_key()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::Requirement;

    fn minimal_plan() -> BuildPlan {
        BuildPlan {
            schema: 2,
            name: "test".to_string(),
            start: StartRarity::Normal,
            base: BaseSpec {
                item_class: Some("Ring".to_string()),
                base_names: vec!["Test Ring".to_string()],
                tags: vec![],
                item_level: 86,
                unrestricted: false,
                influences: vec![],
            },
            options: BuildOptions::default(),
            steps: vec![PlanStep {
                name: "life".to_string(),
                action: StepAction::Alt,
                goal: Goal {
                    min_prefixes: Some(1),
                    required: vec![Requirement {
                        slot: Slot::Prefix,
                        group: Some("Life".to_string()),
                        ..Requirement::default()
                    }],
                    ..Goal::default()
                },
                automatic_success: false,
                on_success: StepTarget::Next,
                on_fail: StepTarget::Restart,
                max_attempts: None,
                augment: AugmentMode::Never,
            }],
            costs: Costs::default(),
        }
    }

    fn step(name: &str, action: StepAction, goal: Goal) -> PlanStep {
        PlanStep {
            name: name.to_string(),
            action,
            goal,
            automatic_success: false,
            on_success: StepTarget::Next,
            on_fail: StepTarget::Restart,
            max_attempts: None,
            augment: AugmentMode::Never,
        }
    }

    #[test]
    fn parses_schema_two_plan() {
        let plan = minimal_plan();
        let text = plan.to_toml().unwrap();
        let parsed = BuildPlan::from_toml(&text).unwrap();
        assert_eq!(parsed, plan);
    }

    #[test]
    fn parses_check_and_named_targets() {
        let text = r#"
schema = 2
name = "flow"
start = "normal"

[base]
base_names = ["Test Ring"]
item_level = 86

[[steps]]
name = "roll"
action = "alt"
on_success = "check"
on_fail = "repeat"

[steps.goal]
min_prefixes = 1

[[steps.goal.required]]
slot = "prefix"
group = "Life"

[[steps]]
name = "check"
action = "check"
on_success = "halt"
on_fail = "roll"

[steps.goal]

[[steps.goal.required]]
group = "Life"
"#;
        let plan = BuildPlan::from_toml(text).unwrap();
        assert_eq!(plan.steps[0].on_fail, StepTarget::Repeat);
        assert_eq!(
            plan.steps[0].on_success,
            StepTarget::Step("check".to_string())
        );
        let flow = plan.compile().unwrap();
        assert_eq!(flow.steps[0].on_fail, Route::Repeat);
        assert_eq!(flow.steps[0].on_success, Route::Step(1));
        assert_eq!(flow.steps[1].on_success, Route::Halt);
        assert_eq!(flow.steps[1].on_fail, Route::Step(0));
    }

    #[test]
    fn continue_is_an_alias_for_next() {
        assert_eq!("continue".parse::<StepTarget>().unwrap(), StepTarget::Next);
    }

    #[test]
    fn rejects_abort_token() {
        let text = r#"
schema = 2
name = "abort"
start = "normal"

[base]
base_names = ["Test Ring"]
item_level = 86

[[steps]]
name = "roll"
action = "alt"
on_fail = "abort"

[steps.goal]
min_prefixes = 1

[[steps.goal.required]]
slot = "prefix"
group = "Life"
"#;
        let error = BuildPlan::from_toml(text).unwrap_err().to_string();
        assert!(error.contains("abort"));
    }

    #[test]
    fn rejects_duplicate_and_reserved_names() {
        let mut plan = minimal_plan();
        plan.steps.push(plan.steps[0].clone());
        assert!(plan.validate_shape().is_err());

        let mut plan = minimal_plan();
        plan.steps[0].name = "halt".to_string();
        assert!(plan.validate_shape().is_err());
    }

    #[test]
    fn rejects_unknown_target() {
        let mut plan = minimal_plan();
        plan.steps[0].on_success = StepTarget::Step("missing".to_string());
        assert!(plan.validate_shape().is_err());
    }

    #[test]
    fn rejects_self_target() {
        let mut plan = minimal_plan();
        plan.steps[0].on_success = StepTarget::Step("life".to_string());
        let error = plan.validate_shape().unwrap_err().to_string();
        assert!(error.contains("cannot target itself"));
    }

    #[test]
    fn rejects_unreachable_step() {
        let mut plan = minimal_plan();
        plan.steps[0].on_success = StepTarget::Halt;
        plan.steps
            .push(step("orphan", StepAction::Alt, plan.steps[0].goal.clone()));
        assert!(plan.validate_shape().is_err());
    }

    #[test]
    fn rejects_no_path_to_success() {
        let mut plan = minimal_plan();
        plan.steps[0].on_success = StepTarget::Restart;
        plan.steps[0].on_fail = StepTarget::Restart;
        assert!(plan.validate_shape().is_err());
    }

    #[test]
    fn rejects_check_only_cycle() {
        let mut plan = minimal_plan();
        let goal = plan.steps[0].goal.clone();
        let mut first = step("a", StepAction::Check, goal.clone());
        first.on_success = StepTarget::Step("b".to_string());
        first.on_fail = StepTarget::Step("b".to_string());
        let mut second = step("b", StepAction::Check, goal);
        second.on_success = StepTarget::Step("a".to_string());
        second.on_fail = StepTarget::Step("a".to_string());
        plan.steps = vec![first, second];
        let error = plan.validate_shape().unwrap_err().to_string();
        assert!(error.contains("cycle of only"));
    }

    #[test]
    fn rejects_last_step_on_fail_next() {
        let mut plan = minimal_plan();
        plan.steps[0].on_fail = StepTarget::Next;
        assert!(plan.validate_shape().is_err());
    }

    #[test]
    fn allows_forward_step_targets() {
        let mut plan = minimal_plan();
        plan.steps[0].name = "first".to_string();
        plan.steps[0].on_success = StepTarget::Step("third".to_string());
        plan.steps[0].on_fail = StepTarget::Step("second".to_string());

        let mut second = step("second", StepAction::Alt, plan.steps[0].goal.clone());
        second.on_success = StepTarget::Step("third".to_string());
        second.on_fail = StepTarget::Repeat;

        let mut third = step("third", StepAction::Alt, plan.steps[0].goal.clone());
        third.on_success = StepTarget::Halt;
        third.on_fail = StepTarget::Restart;

        plan.steps.push(second);
        plan.steps.push(third);
        plan.validate_shape().unwrap();
        let flow = plan.compile().unwrap();
        assert_eq!(flow.steps[0].on_success, Route::Step(2));
        assert_eq!(flow.steps[0].on_fail, Route::Step(1));
    }

    #[test]
    fn rejects_halt_on_fail() {
        let mut plan = minimal_plan();
        plan.steps[0].on_fail = StepTarget::Halt;
        let error = plan.validate_shape().unwrap_err().to_string();
        assert!(error.contains("on_fail") && error.contains("halt"));
    }

    #[test]
    fn automatic_success_ignores_the_stored_goal() {
        let mut plan = minimal_plan();
        plan.steps[0].automatic_success = true;
        plan.steps[0].on_success = StepTarget::Halt;
        // The non-empty goal is preserved but ignored while auto-accept is on.
        assert!(plan.validate_shape().is_ok());
    }

    #[test]
    fn auto_accept_ignores_on_fail_for_reachability() {
        let mut plan = minimal_plan();
        plan.steps[0].name = "auto".to_string();
        plan.steps[0].automatic_success = true;
        plan.steps[0].goal = Goal::default();
        plan.steps[0].on_success = StepTarget::Restart;
        plan.steps[0].on_fail = StepTarget::Step("later".to_string());

        let mut later = step(
            "later",
            StepAction::Alt,
            minimal_plan().steps[0].goal.clone(),
        );
        later.on_success = StepTarget::Halt;
        later.on_fail = StepTarget::Restart;
        plan.steps.push(later);

        let error = plan.validate_shape().unwrap_err().to_string();
        assert!(error.contains("unreachable"));
    }

    #[test]
    fn check_step_rejects_automatic_success() {
        let mut plan = minimal_plan();
        plan.steps[0].action = StepAction::Check;
        plan.steps[0].automatic_success = true;
        plan.steps[0].goal = Goal::default();
        let error = plan.validate_shape().unwrap_err().to_string();
        assert!(error.contains("check steps cannot use automatic_success"));
    }

    #[test]
    fn legacy_max_attempts_normalizes_loop_on_fail() {
        let text = r#"
schema = 2
name = "legacy"
start = "normal"

[base]
base_names = ["Test Ring"]
item_level = 86

[[steps]]
name = "roll"
action = "alt"
on_fail = "restart"
max_attempts = 1000

[steps.goal]
min_prefixes = 1

[[steps.goal.required]]
slot = "prefix"
group = "Life"
"#;
        let plan = BuildPlan::from_toml(text).unwrap();
        assert_eq!(plan.steps[0].on_fail, StepTarget::Repeat);
        assert_eq!(plan.steps[0].max_attempts, Some(1000));
        assert!(!plan.warnings().is_empty());
    }

    #[test]
    fn rejects_rare_only_goal_reachable_at_magic() {
        let mut plan = minimal_plan();
        plan.steps[0].on_success = StepTarget::Step("check".to_string());
        let mut check = step("check", StepAction::Check, plan.steps[0].goal.clone());
        check.goal.min_prefixes = Some(2);
        check.on_success = StepTarget::Halt;
        check.on_fail = StepTarget::Step("roll".to_string());
        plan.steps[0].name = "roll".to_string();
        plan.steps.push(check);
        assert!(plan.validate_shape().is_err());
    }

    #[test]
    fn check_preserves_rarity_and_accepts_any_input() {
        assert_eq!(
            StepAction::Check.output_rarity(CraftRarity::Magic),
            CraftRarity::Magic
        );
        assert_eq!(StepAction::Check.caps(CraftRarity::Rare), (3, 3));
        assert!(StepAction::Check.input_allowed(CraftRarity::Normal));
    }

    #[test]
    fn rejects_magic_step_that_needs_required_and_open_prefixes() {
        let mut plan = minimal_plan();
        plan.steps[0].goal.min_open_prefixes = Some(1);
        assert!(plan.validate_shape().is_err());
    }

    #[test]
    fn rejects_magic_step_with_two_prefixes() {
        let mut plan = minimal_plan();
        plan.steps[0].goal.required.push(Requirement {
            slot: Slot::Prefix,
            group: Some("Life2".to_string()),
            ..Requirement::default()
        });
        assert!(plan.validate_shape().is_err());
    }

    #[test]
    fn exalt_requires_rare_input() {
        let mut plan = minimal_plan();
        plan.steps[0].action = StepAction::Exalt;

        plan.start = StartRarity::Normal;
        assert!(plan.validate_shape().is_err());
        plan.start = StartRarity::Magic;
        assert!(plan.validate_shape().is_err());
        plan.start = StartRarity::Rare;
        assert!(plan.validate_shape().is_ok());
    }

    #[test]
    fn annul_preserves_rarity_and_accepts_magic_or_rare() {
        let mut plan = minimal_plan();
        plan.steps[0].action = StepAction::Annul;

        plan.start = StartRarity::Normal;
        assert!(plan.validate_shape().is_err());
        plan.start = StartRarity::Magic;
        assert!(plan.validate_shape().is_ok());
        plan.start = StartRarity::Rare;
        assert!(plan.validate_shape().is_ok());

        assert_eq!(
            StepAction::Annul.output_rarity(CraftRarity::Magic),
            CraftRarity::Magic
        );
        assert_eq!(
            StepAction::Annul.output_rarity(CraftRarity::Rare),
            CraftRarity::Rare
        );
        assert_eq!(StepAction::Annul.caps(CraftRarity::Magic), (1, 1));
        assert_eq!(StepAction::Annul.caps(CraftRarity::Rare), (3, 3));
    }

    #[test]
    fn plan_file_detects_schema() {
        let text = minimal_plan().to_toml().unwrap();
        let file = PlanFile::from_toml(&text).unwrap();
        assert!(file.as_steps().is_some());
    }
}
