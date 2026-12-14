use std::collections::hash_map::DefaultHasher;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use serde::Serialize;
use thiserror::Error;

use poe_craft::{
    evaluate, next_action, step_action_is_primary, CompiledFlow, Goal, GoalEvaluation, NextAction,
    PlanFile, StepRunner, StepTransition,
};
use poe_data::PobData;
use poe_item::{parse_item, Influence, ParsedItem, Rarity, Resolver};

use crate::currency::{currencies_for, Currency};
use crate::io::{GameIo, IoError};

/// Extra attempts after a verified "currency not consumed" result. A short
/// input lag spike can drop the click; retrying recovers without risking a
/// double application because the stack count proved nothing was consumed.
const MAX_CURRENCY_RETRIES: u32 = 2;

#[derive(Debug, Clone, Serialize)]
pub struct SessionConfig {
    pub max_steps: u32,
    pub max_currency_actions: u32,
    pub max_seconds: u64,
    pub max_cost: Option<f64>,
    pub max_same_fingerprint: u32,
    pub verify_currency: bool,
    pub hold_currency: bool,
    pub require_foreground: bool,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            max_steps: 10_000,
            max_currency_actions: 20_000,
            max_seconds: 3_600,
            max_cost: None,
            max_same_fingerprint: 3,
            verify_currency: true,
            hold_currency: true,
            require_foreground: true,
        }
    }
}

impl SessionConfig {
    pub fn validate(&self) -> Result<(), SessionError> {
        if self.max_steps == 0 {
            return Err(SessionError::InvalidConfig(
                "max_steps must be > 0".to_string(),
            ));
        }
        if self.max_currency_actions == 0 {
            return Err(SessionError::InvalidConfig(
                "max_currency_actions must be > 0".to_string(),
            ));
        }
        if self.max_same_fingerprint == 0 {
            return Err(SessionError::InvalidConfig(
                "max_same_fingerprint must be > 0".to_string(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    GoalReached,
    StepFailed,
    MaxSteps,
    MaxCurrencyActions,
    TimeBudget,
    CostBudget,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionReport {
    pub success: bool,
    pub stop_reason: StopReason,
    pub steps: u32,
    pub currency_actions: u32,
    pub currency_used: BTreeMap<String, u32>,
    pub elapsed_seconds: f64,
    pub final_item: ParsedItem,
    pub final_evaluation: GoalEvaluation,
    pub log_path: Option<PathBuf>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressKind {
    Started,
    Applied,
}

/// A live session update for a UI or another observer.
#[derive(Debug, Clone, Serialize)]
pub struct SessionProgress {
    pub kind: ProgressKind,
    pub step_index: usize,
    pub currency_actions: u32,
    pub currency: Option<Currency>,
    pub evaluation: Option<GoalEvaluation>,
    pub elapsed_seconds: f64,
    pub primary: bool,
    pub accepted: bool,
}

pub type ProgressSink = Box<dyn FnMut(SessionProgress)>;

#[derive(Debug, Error)]
pub enum SessionError {
    #[error(transparent)]
    Io(#[from] IoError),
    #[error("invalid session config: {0}")]
    InvalidConfig(String),
    #[error("invalid plan: {0}")]
    InvalidPlan(String),
    #[error("unsupported item: {0}")]
    UnsupportedItem(String),
    #[error("currency `{currency}` is not available")]
    CurrencyMissing { currency: Currency },
    #[error("currency `{currency}` was not consumed (before {before}, after {after})")]
    CurrencyNotConsumed {
        currency: Currency,
        before: u32,
        after: u32,
    },
    #[error("currency `{currency}` count changed unexpectedly (before {before}, after {after})")]
    CurrencyCountMismatch {
        currency: Currency,
        before: u32,
        after: u32,
    },
    #[error("target item changed unexpectedly")]
    ItemChanged,
    #[error("{0}")]
    InfluenceMismatch(String),
    #[error("no visible item progress after {count} identical results")]
    NoProgress { count: u32 },
    #[error("emergency stop")]
    EmergencyStop,
    #[error("cancelled")]
    Cancelled,
    #[error("game lost foreground")]
    FocusLost,
    #[error("session log error: {0}")]
    Log(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Identity {
    item_class: String,
    item_level: u32,
    sockets: Option<String>,
    influences: Vec<Influence>,
    implicit_signature: Vec<String>,
}

#[derive(Debug, Clone)]
struct Snapshot {
    text: String,
    parsed: ParsedItem,
    state: poe_craft::ItemState,
    evaluation: GoalEvaluation,
    identity: Identity,
}

#[derive(Debug, Clone, Serialize)]
pub struct PreviewReport {
    pub item: ParsedItem,
    pub evaluation: GoalEvaluation,
    pub min_score: i32,
    pub next_action: NextAction,
    pub currencies: Vec<Currency>,
    pub step_index: Option<usize>,
    pub step_name: Option<String>,
    pub step_total: Option<usize>,
}

#[derive(Debug, Serialize)]
struct SessionEvent {
    step: u32,
    action: u32,
    currency: String,
    before_text: String,
    after_text: String,
    currency_before: Option<u32>,
    currency_after: Option<u32>,
    evaluation: GoalEvaluation,
    elapsed_seconds: f64,
}

pub struct SessionLogger {
    writer: BufWriter<File>,
    path: PathBuf,
}

impl SessionLogger {
    pub fn create(path: &Path) -> Result<Self, SessionError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| SessionError::Log(format!("creating log dir: {error}")))?;
        }
        let file = File::create(path)
            .map_err(|error| SessionError::Log(format!("creating log: {error}")))?;
        Ok(Self {
            writer: BufWriter::new(file),
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn write_event(&mut self, event: &SessionEvent) -> Result<(), SessionError> {
        serde_json::to_writer(&mut self.writer, event)
            .map_err(|error| SessionError::Log(format!("serializing event: {error}")))?;
        self.writer
            .write_all(b"\n")
            .and_then(|_| self.writer.flush())
            .map_err(|error| SessionError::Log(format!("writing log: {error}")))
    }
}

struct HeldCurrency {
    currency: Currency,
    count_before: Option<u32>,
    uses: u32,
    last_item_changed: Option<bool>,
}

enum HeldCheck {
    Consumed,
    NotConsumed {
        currency: Currency,
        before: u32,
        after: u32,
    },
    CountMismatch {
        currency: Currency,
        before: u32,
        after: u32,
    },
}

pub struct CraftSession<'a> {
    plan: PlanFile,
    flow: Option<CompiledFlow>,
    runner: StepRunner,
    costs: poe_craft::Costs,
    resolver: Resolver<'a>,
    io: &'a mut dyn GameIo,
    config: SessionConfig,
    logger: Option<SessionLogger>,
    warnings: Vec<String>,
    held: Option<HeldCurrency>,
    progress: Option<ProgressSink>,
    cancel: Option<Arc<AtomicBool>>,
}

impl<'a> CraftSession<'a> {
    pub fn new(
        plan: PlanFile,
        data: &'a PobData,
        io: &'a mut dyn GameIo,
        config: SessionConfig,
        logger: Option<SessionLogger>,
    ) -> Result<Self, SessionError> {
        config.validate()?;
        let resolver = Resolver::new(data);
        let costs = *plan.costs();
        let (runner, flow) = match &plan {
            PlanFile::Steps(build) => {
                build
                    .validate_shape()
                    .map_err(|error| SessionError::InvalidPlan(error.to_string()))?;
                let flow = build
                    .compile()
                    .map_err(|error| SessionError::InvalidPlan(error.to_string()))?;
                (StepRunner::new(build.steps.len()), Some(flow))
            }
            PlanFile::Legacy(_) => (StepRunner::new(0), None),
        };
        Ok(Self {
            plan,
            flow,
            runner,
            costs,
            resolver,
            io,
            config,
            logger,
            warnings: Vec::new(),
            held: None,
            progress: None,
            cancel: None,
        })
    }

    pub fn set_progress_sink(&mut self, sink: ProgressSink) {
        self.progress = Some(sink);
    }

    pub fn set_cancel_flag(&mut self, flag: Arc<AtomicBool>) {
        self.io.set_cancel_flag(flag.clone());
        self.cancel = Some(flag);
    }

    fn emit(&mut self, progress: SessionProgress) {
        if let Some(sink) = self.progress.as_mut() {
            sink(progress);
        }
    }

    fn expected_influences(&self) -> &[Influence] {
        match &self.plan {
            PlanFile::Legacy(plan) => &plan.base.influences,
            PlanFile::Steps(plan) => &plan.base.influences,
        }
    }

    fn prepare_steps(&mut self, state: &poe_craft::ItemState) {
        if let (PlanFile::Steps(build), Some(flow)) = (&self.plan, &self.flow) {
            self.runner.settle(build, flow, state);
        }
    }

    fn current_goal(&self) -> Option<&Goal> {
        match &self.plan {
            PlanFile::Legacy(plan) => Some(&plan.goal),
            PlanFile::Steps(build) => self.runner.target_goal(build),
        }
    }

    fn current_evaluation(&self, state: &poe_craft::ItemState) -> GoalEvaluation {
        match self.current_goal() {
            Some(goal) => evaluate(goal, state),
            None => evaluate(&Goal::default(), state),
        }
    }

    fn current_action(&mut self, state: &poe_craft::ItemState) -> NextAction {
        match &self.plan {
            PlanFile::Legacy(plan) => next_action(plan, state),
            PlanFile::Steps(build) => match &self.flow {
                Some(flow) => self.runner.next_action(build, flow, state),
                None => NextAction::Stop,
            },
        }
    }

    fn after_action(
        &mut self,
        state: &poe_craft::ItemState,
        action: NextAction,
        applied: bool,
    ) -> Option<(bool, StepTransition)> {
        match &self.plan {
            PlanFile::Steps(build) => {
                let flow = self.flow.as_ref()?;
                let index = self.runner.current_step;
                let primary = build
                    .steps
                    .get(index)
                    .is_some_and(|step| step_action_is_primary(step.action, action));
                let transition = self
                    .runner
                    .after_action(build, flow, state, primary, applied);
                Some((primary, transition))
            }
            PlanFile::Legacy(_) => None,
        }
    }

    fn step_has_goal(&self, index: usize) -> bool {
        match &self.plan {
            PlanFile::Steps(build) => build.steps.get(index).is_some(),
            PlanFile::Legacy(_) => false,
        }
    }

    fn current_step_automatic_success(&self) -> bool {
        match &self.plan {
            PlanFile::Steps(build) => build
                .steps
                .get(self.runner.current_step)
                .is_some_and(|step| step.automatic_success),
            PlanFile::Legacy(_) => false,
        }
    }

    fn step_info(&self) -> Option<(usize, String, usize)> {
        match &self.plan {
            PlanFile::Steps(build) => build.steps.get(self.runner.current_step).map(|step| {
                (
                    self.runner.current_step,
                    step.name.clone(),
                    build.steps.len(),
                )
            }),
            PlanFile::Legacy(_) => None,
        }
    }

    fn current_step_index(&self) -> usize {
        match &self.plan {
            PlanFile::Steps(_) => self.runner.current_step,
            PlanFile::Legacy(_) => 0,
        }
    }

    fn failed(&self) -> Option<String> {
        self.runner.failed.clone()
    }

    fn is_finished(&self) -> bool {
        matches!(self.plan, PlanFile::Steps(_)) && self.runner.finished
    }

    pub fn preview(&mut self) -> Result<PreviewReport, SessionError> {
        self.check_gate()?;
        let text = self.io.read_item()?;
        if text.trim().is_empty() {
            return Err(SessionError::UnsupportedItem(
                "empty item clipboard text".to_string(),
            ));
        }
        let parsed = parse_item(&text);
        if !parsed.flags.identified {
            match parsed.rarity {
                Some(Rarity::Normal | Rarity::Magic | Rarity::Rare) => {}
                _ => {
                    return Err(SessionError::UnsupportedItem(
                        "item must be normal, magic, or rare".to_string(),
                    ));
                }
            }
            let state = poe_craft::ItemState::new(poe_craft::CraftRarity::Other, parsed.item_level);
            let evaluation = self.current_evaluation(&state);
            let (step_index, step_name, step_total) = match self.step_info() {
                Some((index, name, total)) => (Some(index), Some(name), Some(total)),
                None => (None, None, None),
            };
            return Ok(PreviewReport {
                item: parsed,
                evaluation,
                min_score: self.current_goal().map(|goal| goal.min_score).unwrap_or(0),
                next_action: NextAction::Identify,
                currencies: vec![Currency::WisdomScroll],
                step_index,
                step_name,
                step_total,
            });
        }
        let mut snapshot = self.snapshot_from_text(text)?;
        self.prepare_steps(&snapshot.state);
        let action = if self.is_finished() {
            NextAction::Stop
        } else {
            self.current_action(&snapshot.state)
        };
        snapshot.evaluation = self.current_evaluation(&snapshot.state);
        let (step_index, step_name, step_total) = match self.step_info() {
            Some((index, name, total)) => (Some(index), Some(name), Some(total)),
            None => (None, None, None),
        };
        Ok(PreviewReport {
            item: snapshot.parsed,
            evaluation: snapshot.evaluation,
            min_score: self.current_goal().map(|goal| goal.min_score).unwrap_or(0),
            next_action: action,
            currencies: currencies_for(action),
            step_index,
            step_name,
            step_total,
        })
    }

    pub fn run(&mut self) -> Result<SessionReport, SessionError> {
        let result = self.run_inner();
        let cleanup = self.end_held();
        match result {
            Ok(mut report) => {
                cleanup?;
                if report.success {
                    self.io.finish_success();
                }
                report.warnings = self.warnings.clone();
                Ok(report)
            }
            Err(error) => {
                let _ = cleanup;
                Err(error)
            }
        }
    }

    fn run_inner(&mut self) -> Result<SessionReport, SessionError> {
        let start = Instant::now();
        self.check_gate()?;
        let mut currency_actions = 0u32;
        let mut currency_used: BTreeMap<String, u32> = BTreeMap::new();
        let mut total_cost = 0.0f64;
        self.identify_if_needed(
            start,
            &mut currency_actions,
            &mut currency_used,
            &mut total_cost,
        )?;
        let mut current = self.read_snapshot()?;
        // Never choose a currency action from an unidentified snapshot. No
        // currency other than a Scroll of Wisdom is usable before
        // identification, so acting here would just fail or pick a scour.
        if !current.parsed.flags.identified {
            return Err(SessionError::UnsupportedItem(
                "item is unidentified; identification did not complete".to_string(),
            ));
        }
        self.prepare_steps(&current.state);
        current.evaluation = self.current_evaluation(&current.state);
        let mut current_fingerprint = fingerprint(&current.text);
        self.emit(SessionProgress {
            kind: ProgressKind::Started,
            step_index: self.current_step_index(),
            currency_actions,
            currency: None,
            evaluation: Some(current.evaluation.clone()),
            elapsed_seconds: start.elapsed().as_secs_f64(),
            primary: false,
            accepted: false,
        });
        let mut same_fingerprint = 0u32;
        let mut steps = 0u32;

        loop {
            self.check_gate()?;
            self.prepare_steps(&current.state);
            current.evaluation = self.current_evaluation(&current.state);
            if self.is_finished()
                || (matches!(self.plan, PlanFile::Legacy(_)) && current.evaluation.satisfied)
            {
                return Ok(self.report(
                    true,
                    StopReason::GoalReached,
                    start,
                    steps,
                    currency_actions,
                    currency_used,
                    &current,
                ));
            }
            if self.failed().is_some() {
                return Ok(self.report(
                    false,
                    StopReason::StepFailed,
                    start,
                    steps,
                    currency_actions,
                    currency_used,
                    &current,
                ));
            }
            if steps >= self.config.max_steps {
                return Ok(self.report(
                    false,
                    StopReason::MaxSteps,
                    start,
                    steps,
                    currency_actions,
                    currency_used,
                    &current,
                ));
            }
            if start.elapsed().as_secs() >= self.config.max_seconds {
                return Ok(self.report(
                    false,
                    StopReason::TimeBudget,
                    start,
                    steps,
                    currency_actions,
                    currency_used,
                    &current,
                ));
            }
            if self
                .config
                .max_cost
                .is_some_and(|limit| total_cost >= limit)
            {
                return Ok(self.report(
                    false,
                    StopReason::CostBudget,
                    start,
                    steps,
                    currency_actions,
                    currency_used,
                    &current,
                ));
            }

            let action = self.current_action(&current.state);
            let currencies = currencies_for(action);
            if currencies.is_empty() {
                let success = self.is_finished()
                    || (matches!(self.plan, PlanFile::Legacy(_)) && current.evaluation.satisfied);
                return Ok(self.report(
                    success,
                    if success {
                        StopReason::GoalReached
                    } else {
                        StopReason::StepFailed
                    },
                    start,
                    steps,
                    currency_actions,
                    currency_used,
                    &current,
                ));
            }

            steps += 1;

            if self.config.hold_currency
                && currencies.len() == 1
                && !self.current_step_automatic_success()
            {
                let currency = currencies[0];
                if currency_actions >= self.config.max_currency_actions {
                    return Ok(self.report(
                        false,
                        StopReason::MaxCurrencyActions,
                        start,
                        steps,
                        currency_actions,
                        currency_used,
                        &current,
                    ));
                }
                let before_text = current.text.clone();
                let before_fingerprint = current_fingerprint;
                let plan_step = self.current_step_index();
                let mut retries = 0u32;
                let resolved = loop {
                    self.begin_held(currency)?;
                    self.use_held()?;

                    let after = self.read_snapshot()?;
                    if after.identity != current.identity {
                        return Err(SessionError::ItemChanged);
                    }
                    let after_fingerprint = fingerprint(&after.text);
                    let item_changed = after_fingerprint != before_fingerprint;
                    if let Some(held) = self.held.as_mut() {
                        held.last_item_changed = Some(item_changed);
                    }
                    if item_changed {
                        break (after, after_fingerprint, item_changed);
                    }
                    // Unchanged text may be a valid same-text reroll or a
                    // dropped click. Release the stack so the count can tell
                    // them apart before deciding whether to retry.
                    match self.release_held()? {
                        HeldCheck::Consumed => break (after, after_fingerprint, item_changed),
                        HeldCheck::NotConsumed {
                            currency,
                            before,
                            after: count,
                        } if retries < MAX_CURRENCY_RETRIES => {
                            retries += 1;
                            self.warnings.push(format!(
                                "{currency} was not consumed ({count} of {before}); retrying ({retries}/{MAX_CURRENCY_RETRIES})"
                            ));
                        }
                        HeldCheck::NotConsumed {
                            currency,
                            before,
                            after: count,
                        } => {
                            return Err(SessionError::CurrencyNotConsumed {
                                currency,
                                before,
                                after: count,
                            });
                        }
                        HeldCheck::CountMismatch {
                            currency,
                            before,
                            after: count,
                        } => {
                            return Err(SessionError::CurrencyCountMismatch {
                                currency,
                                before,
                                after: count,
                            });
                        }
                    }
                };
                let (mut after, after_fingerprint, item_changed) = resolved;
                // The stack stays held in this path, so item growth is the
                // available signal that the application actually went through.
                let transition = self.after_action(&after.state, action, item_changed);
                after.evaluation = self.current_evaluation(&after.state);
                let (primary, accepted) = match transition {
                    Some((primary, transition)) => (
                        primary,
                        matches!(
                            transition,
                            StepTransition::Advanced | StepTransition::Finished
                        ) && self.step_has_goal(plan_step),
                    ),
                    None => (true, false),
                };
                if item_changed {
                    same_fingerprint = 0;
                } else {
                    same_fingerprint += 1;
                    if same_fingerprint >= self.config.max_same_fingerprint {
                        return Err(SessionError::NoProgress {
                            count: same_fingerprint,
                        });
                    }
                }

                currency_actions += 1;
                *currency_used.entry(currency.key().to_string()).or_insert(0) += 1;
                total_cost += currency.cost(&self.costs);

                if let Some(logger) = self.logger.as_mut() {
                    logger.write_event(&SessionEvent {
                        step: plan_step as u32 + 1,
                        action: currency_actions,
                        currency: currency.key().to_string(),
                        before_text,
                        after_text: after.text.clone(),
                        currency_before: None,
                        currency_after: None,
                        evaluation: after.evaluation.clone(),
                        elapsed_seconds: start.elapsed().as_secs_f64(),
                    })?;
                }

                self.emit(SessionProgress {
                    kind: ProgressKind::Applied,
                    step_index: plan_step,
                    currency_actions,
                    currency: Some(currency),
                    evaluation: Some(after.evaluation.clone()),
                    elapsed_seconds: start.elapsed().as_secs_f64(),
                    primary,
                    accepted,
                });

                current = after;
                current_fingerprint = after_fingerprint;

                if !item_changed {
                    // An unchanged item may be a valid same-text reroll or a
                    // missed click. Release the stack now so the count can
                    // distinguish the two before continuing.
                    self.end_held()?;
                }

                if self.is_finished()
                    || (matches!(self.plan, PlanFile::Legacy(_)) && current.evaluation.satisfied)
                {
                    return Ok(self.report(
                        true,
                        StopReason::GoalReached,
                        start,
                        steps,
                        currency_actions,
                        currency_used,
                        &current,
                    ));
                }
                if self.failed().is_some() {
                    return Ok(self.report(
                        false,
                        StopReason::StepFailed,
                        start,
                        steps,
                        currency_actions,
                        currency_used,
                        &current,
                    ));
                }
                if self
                    .config
                    .max_cost
                    .is_some_and(|limit| total_cost >= limit)
                {
                    return Ok(self.report(
                        false,
                        StopReason::CostBudget,
                        start,
                        steps,
                        currency_actions,
                        currency_used,
                        &current,
                    ));
                }
                continue;
            }

            self.end_held()?;

            let plan_step = self.current_step_index();
            let last_currency = currencies.last().copied();
            for currency in currencies {
                self.check_gate()?;
                if currency_actions >= self.config.max_currency_actions {
                    return Ok(self.report(
                        false,
                        StopReason::MaxCurrencyActions,
                        start,
                        steps,
                        currency_actions,
                        currency_used,
                        &current,
                    ));
                }

                let before_text = current.text.clone();
                let before_fingerprint = current_fingerprint;
                self.io.prepare_source(currency)?;
                let currency_before = if self.config.verify_currency {
                    Some(self.io.read_currency(currency)?)
                } else {
                    None
                };
                if currency_before == Some(0) {
                    return Err(SessionError::CurrencyMissing { currency });
                }

                let mut retries = 0u32;
                let (mut after, after_fingerprint, item_changed, currency_after, consumed) = loop {
                    self.io.apply_currency(currency)?;

                    let after = self.read_snapshot()?;
                    if after.identity != current.identity {
                        return Err(SessionError::ItemChanged);
                    }
                    let after_fingerprint = fingerprint(&after.text);
                    let item_changed = after_fingerprint != before_fingerprint;
                    // A changed item text proves the application went through,
                    // so re-reading the stack adds nothing and a stash stack
                    // that reflows while returning to its slot can only produce
                    // a false mismatch. Only verify when the item is unchanged.
                    let currency_after = if self.config.verify_currency && !item_changed {
                        Some(self.io.read_currency(currency)?)
                    } else {
                        None
                    };
                    let consumed = item_changed
                        || matches!(
                            (currency_before, currency_after),
                            (Some(before), Some(after_count)) if after_count < before
                        );
                    // Only a verified non-decrease proves nothing was applied,
                    // so it is safe to retry a dropped click. With verification
                    // disabled the click is assumed to have landed.
                    let not_consumed = !item_changed
                        && matches!(
                            (currency_before, currency_after),
                            (Some(before), Some(after_count)) if after_count >= before
                        );
                    if consumed || !not_consumed || retries >= MAX_CURRENCY_RETRIES {
                        break (
                            after,
                            after_fingerprint,
                            item_changed,
                            currency_after,
                            consumed,
                        );
                    }
                    retries += 1;
                    if let (Some(before), Some(after_count)) = (currency_before, currency_after) {
                        self.warnings.push(format!(
                            "{currency} was not consumed ({after_count} of {before}); retrying ({retries}/{MAX_CURRENCY_RETRIES})"
                        ));
                    }
                };
                let is_last = last_currency == Some(currency);
                let transition = if is_last {
                    self.after_action(&after.state, action, consumed || item_changed)
                } else {
                    None
                };
                let (primary, accepted) = if is_last {
                    match transition {
                        Some((primary, transition)) => (
                            primary,
                            matches!(
                                transition,
                                StepTransition::Advanced | StepTransition::Finished
                            ) && self.step_has_goal(plan_step),
                        ),
                        None => (true, false),
                    }
                } else {
                    (false, false)
                };
                after.evaluation = self.current_evaluation(&after.state);
                if let (Some(before), Some(after_count)) = (currency_before, currency_after) {
                    let exact = after_count.checked_add(1) == Some(before);
                    if !exact {
                        if after_count >= before {
                            return Err(SessionError::CurrencyNotConsumed {
                                currency,
                                before,
                                after: after_count,
                            });
                        } else {
                            return Err(SessionError::CurrencyCountMismatch {
                                currency,
                                before,
                                after: after_count,
                            });
                        }
                    }
                }

                if item_changed {
                    same_fingerprint = 0;
                } else {
                    same_fingerprint += 1;
                    if same_fingerprint >= self.config.max_same_fingerprint {
                        return Err(SessionError::NoProgress {
                            count: same_fingerprint,
                        });
                    }
                }

                currency_actions += 1;
                *currency_used.entry(currency.key().to_string()).or_insert(0) += 1;
                total_cost += currency.cost(&self.costs);

                if let Some(logger) = self.logger.as_mut() {
                    logger.write_event(&SessionEvent {
                        step: plan_step as u32 + 1,
                        action: currency_actions,
                        currency: currency.key().to_string(),
                        before_text,
                        after_text: after.text.clone(),
                        currency_before,
                        currency_after,
                        evaluation: after.evaluation.clone(),
                        elapsed_seconds: start.elapsed().as_secs_f64(),
                    })?;
                }

                self.emit(SessionProgress {
                    kind: ProgressKind::Applied,
                    step_index: plan_step,
                    currency_actions,
                    currency: Some(currency),
                    evaluation: Some(after.evaluation.clone()),
                    elapsed_seconds: start.elapsed().as_secs_f64(),
                    primary,
                    accepted,
                });

                current = after;
                current_fingerprint = after_fingerprint;

                if self.is_finished()
                    || (matches!(self.plan, PlanFile::Legacy(_)) && current.evaluation.satisfied)
                {
                    return Ok(self.report(
                        true,
                        StopReason::GoalReached,
                        start,
                        steps,
                        currency_actions,
                        currency_used,
                        &current,
                    ));
                }
                if self.failed().is_some() {
                    return Ok(self.report(
                        false,
                        StopReason::StepFailed,
                        start,
                        steps,
                        currency_actions,
                        currency_used,
                        &current,
                    ));
                }
                if self
                    .config
                    .max_cost
                    .is_some_and(|limit| total_cost >= limit)
                {
                    return Ok(self.report(
                        false,
                        StopReason::CostBudget,
                        start,
                        steps,
                        currency_actions,
                        currency_used,
                        &current,
                    ));
                }
            }
        }
    }

    fn begin_held(&mut self, currency: Currency) -> Result<(), SessionError> {
        if self
            .held
            .as_ref()
            .is_some_and(|held| held.currency == currency)
        {
            return Ok(());
        }
        self.end_held()?;
        self.io.prepare_source(currency)?;
        let count_before = if self.config.verify_currency {
            Some(self.io.read_currency(currency)?)
        } else {
            None
        };
        if count_before == Some(0) {
            return Err(SessionError::CurrencyMissing { currency });
        }
        self.held = Some(HeldCurrency {
            currency,
            count_before,
            uses: 0,
            last_item_changed: None,
        });
        if let Err(error) = self.io.begin_currency(currency) {
            let _ = self.end_held();
            return Err(error.into());
        }
        Ok(())
    }

    fn use_held(&mut self) -> Result<(), SessionError> {
        if self.held.is_none() {
            return Err(SessionError::InvalidConfig(
                "held currency was not initialized".to_string(),
            ));
        }
        self.io.use_currency()?;
        if let Some(held) = self.held.as_mut() {
            held.uses = held.uses.saturating_add(1);
        }
        Ok(())
    }

    fn end_held(&mut self) -> Result<(), SessionError> {
        match self.release_held()? {
            HeldCheck::Consumed => Ok(()),
            HeldCheck::NotConsumed {
                currency,
                before,
                after,
            } => Err(SessionError::CurrencyNotConsumed {
                currency,
                before,
                after,
            }),
            HeldCheck::CountMismatch {
                currency,
                before,
                after,
            } => Err(SessionError::CurrencyCountMismatch {
                currency,
                before,
                after,
            }),
        }
    }

    /// Release the held stack and classify whether its use was consumed. The
    /// caller can retry on `NotConsumed`, where the stack count proved the
    /// application did not happen.
    fn release_held(&mut self) -> Result<HeldCheck, SessionError> {
        let Some(held) = self.held.take() else {
            return Ok(HeldCheck::Consumed);
        };
        self.io.end_currency()?;
        if let Some(before) = held.count_before {
            // A changed item after the last use already proves the stack was
            // consumed. Reading it here adds nothing and can report a false
            // mismatch while a currency-tab stack reflows back into its slot.
            if held.last_item_changed == Some(true) {
                return Ok(HeldCheck::Consumed);
            }
            let after = self.io.read_currency(held.currency)?;
            let expected = before.saturating_sub(held.uses);
            if after != expected {
                if held.last_item_changed == Some(false) {
                    return Ok(if after >= before {
                        HeldCheck::NotConsumed {
                            currency: held.currency,
                            before,
                            after,
                        }
                    } else {
                        HeldCheck::CountMismatch {
                            currency: held.currency,
                            before,
                            after,
                        }
                    });
                }
                self.warnings.push(format!(
                    "{} count changed {before} -> {after} after {} uses",
                    held.currency, held.uses
                ));
            }
        }
        Ok(HeldCheck::Consumed)
    }

    fn identify_if_needed(
        &mut self,
        start: Instant,
        currency_actions: &mut u32,
        currency_used: &mut BTreeMap<String, u32>,
        total_cost: &mut f64,
    ) -> Result<(), SessionError> {
        let text = self.io.read_item()?;
        if text.trim().is_empty() {
            return Err(SessionError::UnsupportedItem(
                "empty item clipboard text".to_string(),
            ));
        }
        let parsed = parse_item(&text);
        if parsed.flags.identified {
            return Ok(());
        }
        match parsed.rarity {
            Some(Rarity::Normal | Rarity::Magic | Rarity::Rare) => {}
            _ => {
                return Err(SessionError::UnsupportedItem(
                    "item must be normal, magic, or rare".to_string(),
                ));
            }
        }

        self.check_gate()?;
        let currency = Currency::WisdomScroll;
        self.io.prepare_source(currency)?;
        let before = if self.config.verify_currency {
            Some(self.io.read_currency(currency)?)
        } else {
            None
        };
        if before == Some(0) {
            return Err(SessionError::CurrencyMissing { currency });
        }
        self.io.apply_currency(currency)?;

        let after = parse_item(&self.io.read_item()?);
        if !after.flags.identified {
            return Err(SessionError::UnsupportedItem(
                "item is still unidentified after using a Scroll of Wisdom".to_string(),
            ));
        }
        // The identified flag flipped from false to true, which proves the
        // scroll was consumed. Re-reading the stack here would only add
        // latency and reflow-related false mismatches.

        *currency_actions = (*currency_actions).saturating_add(1);
        *currency_used.entry(currency.key().to_string()).or_insert(0) += 1;
        *total_cost += currency.cost(&self.costs);
        self.emit(SessionProgress {
            kind: ProgressKind::Applied,
            step_index: self.current_step_index(),
            currency_actions: *currency_actions,
            currency: Some(currency),
            evaluation: None,
            elapsed_seconds: start.elapsed().as_secs_f64(),
            primary: false,
            accepted: false,
        });
        Ok(())
    }

    fn read_snapshot(&mut self) -> Result<Snapshot, SessionError> {
        let text = self.io.read_item()?;
        self.snapshot_from_text(text)
    }

    fn snapshot_from_text(&mut self, text: String) -> Result<Snapshot, SessionError> {
        if text.trim().is_empty() {
            return Err(SessionError::UnsupportedItem(
                "empty item clipboard text".to_string(),
            ));
        }
        let parsed = parse_item(&text);
        match parsed.rarity {
            Some(Rarity::Normal | Rarity::Magic | Rarity::Rare) => {}
            _ => {
                return Err(SessionError::UnsupportedItem(
                    "item must be normal, magic, or rare".to_string(),
                ));
            }
        }
        if let Some(message) =
            poe_craft::influence_mismatch(self.expected_influences(), &parsed.influences)
        {
            return Err(SessionError::InfluenceMismatch(message));
        }
        let item_class = parsed
            .item_class
            .clone()
            .ok_or_else(|| SessionError::UnsupportedItem("missing Item Class".to_string()))?;
        let item_level = parsed
            .item_level
            .ok_or_else(|| SessionError::UnsupportedItem("missing Item Level".to_string()))?;

        let resolved = self.resolver.resolve_item(&parsed);
        let state = poe_craft::ItemState::from_resolved(&resolved);
        let evaluation = self.current_evaluation(&state);
        let implicit_signature = resolved
            .item
            .implicit_groups()
            .flat_map(|group| {
                group
                    .lines
                    .iter()
                    .map(|line| line.normalized.template.clone())
            })
            .collect::<Vec<_>>();
        let identity = Identity {
            item_class,
            item_level,
            sockets: parsed.sockets.clone(),
            influences: parsed.influences.clone(),
            implicit_signature,
        };
        Ok(Snapshot {
            text,
            parsed,
            state,
            evaluation,
            identity,
        })
    }

    fn check_gate(&mut self) -> Result<(), SessionError> {
        if self
            .cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
        {
            return Err(SessionError::Cancelled);
        }
        if self.io.emergency_stop() {
            return Err(SessionError::EmergencyStop);
        }
        if self.config.require_foreground && !self.io.is_foreground()? {
            return Err(SessionError::FocusLost);
        }
        self.io.preflight()?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn report(
        &self,
        success: bool,
        stop_reason: StopReason,
        start: Instant,
        steps: u32,
        currency_actions: u32,
        currency_used: BTreeMap<String, u32>,
        current: &Snapshot,
    ) -> SessionReport {
        SessionReport {
            success,
            stop_reason,
            steps,
            currency_actions,
            currency_used,
            elapsed_seconds: start.elapsed().as_secs_f64(),
            final_item: current.parsed.clone(),
            final_evaluation: current.evaluation.clone(),
            log_path: self
                .logger
                .as_ref()
                .map(|logger| logger.path().to_path_buf()),
            warnings: self.warnings.clone(),
        }
    }
}

fn fingerprint(text: &str) -> u64 {
    let normalized = text.replace("\r\n", "\n");
    let mut hasher = DefaultHasher::new();
    normalized.trim().hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use poe_craft::Plan;
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::rc::Rc;

    use crate::currency::plan_currencies;
    use crate::mock::MockGame;
    use poe_data::{BaseItem, DataVersion, Mod, ModDomain, ModType, PobData};

    fn data() -> PobData {
        PobData {
            version: DataVersion::default(),
            mods: vec![
                Mod {
                    id: "Life".to_string(),
                    domain: ModDomain::Explicit,
                    mod_type: ModType::Prefix,
                    affix: "Hale".to_string(),
                    stat_texts: vec!["+(70-89) to maximum Life".to_string()],
                    level: 1,
                    group: "Life".to_string(),
                    exclusive_groups: vec![],
                    weight_keys: vec!["ring".to_string(), "default".to_string()],
                    weight_values: vec![1000, 0],
                    weight_multiplier_keys: vec![],
                    weight_multiplier_values: vec![],
                    tags: vec![],
                    trade_hashes: vec![],
                    item_types: vec![],
                },
                Mod {
                    id: "Cold".to_string(),
                    domain: ModDomain::Explicit,
                    mod_type: ModType::Suffix,
                    affix: "of the Cloud".to_string(),
                    stat_texts: vec!["+(40-45)% to Cold Resistance".to_string()],
                    level: 1,
                    group: "ColdRes".to_string(),
                    exclusive_groups: vec![],
                    weight_keys: vec!["ring".to_string(), "default".to_string()],
                    weight_values: vec![1000, 0],
                    weight_multiplier_keys: vec![],
                    weight_multiplier_values: vec![],
                    tags: vec![],
                    trade_hashes: vec![],
                    item_types: vec![],
                },
            ],
            bases: vec![BaseItem {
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
            }],
            trade_stats: vec![],
            essences: vec![],
            cluster_jewels: Default::default(),
        }
    }

    fn plan() -> PlanFile {
        PlanFile::Legacy(
            Plan::from_toml(
                r#"
schema = 1
name = "session test"

[base]
item_class = "Ring"
base_names = ["Test Ring"]
item_level = 86

[goal]
min_prefixes = 1

[[goal.required]]
slot = "prefix"
group = "Life"

[strategy]
method = "alt_regal"
max_attempts = 100
regal_when_score = 1

[costs]
alt = 0.1
transmute = 0.01
"#,
            )
            .unwrap(),
        )
    }

    fn influence_plan() -> PlanFile {
        PlanFile::Legacy(
            Plan::from_toml(
                r#"
schema = 1
name = "influence session test"

[base]
item_class = "Ring"
base_names = ["Test Ring"]
item_level = 86
influences = ["shaper"]

[goal]
min_prefixes = 1

[[goal.required]]
slot = "prefix"
group = "Life"

[strategy]
method = "alt_regal"
max_attempts = 100
regal_when_score = 1

[costs]
alt = 0.1
transmute = 0.01
"#,
            )
            .unwrap(),
        )
    }

    fn step_plan() -> PlanFile {
        PlanFile::from_toml(
            r#"
schema = 2
name = "step session test"
start = "normal"

[base]
item_class = "Ring"
base_names = ["Test Ring"]
item_level = 86

[[steps]]
name = "life"
action = "alt"
max_attempts = 100

[steps.goal]
min_prefixes = 1

[[steps.goal.required]]
slot = "prefix"
group = "Life"

[costs]
alt = 0.1
transmute = 0.01
"#,
        )
        .unwrap()
    }

    fn config() -> SessionConfig {
        SessionConfig {
            max_steps: 10,
            max_currency_actions: 20,
            max_seconds: 60,
            max_cost: None,
            max_same_fingerprint: 3,
            verify_currency: true,
            hold_currency: true,
            require_foreground: true,
        }
    }

    fn check_plan() -> PlanFile {
        PlanFile::from_toml(
            r#"
schema = 2
name = "check session test"
start = "normal"

[base]
item_class = "Ring"
base_names = ["Test Ring"]
item_level = 86

[[steps]]
name = "life"
action = "alt"
on_success = "cold"
on_fail = "repeat"

[steps.goal]
min_prefixes = 1

[[steps.goal.required]]
slot = "prefix"
group = "Life"

[[steps]]
name = "cold"
action = "check"
on_success = "halt"
on_fail = "life"

[steps.goal]

[[steps.goal.required]]
slot = "suffix"
group = "ColdRes"

[costs]
alt = 0.1
transmute = 0.01
"#,
        )
        .unwrap()
    }

    fn automatic_plan() -> PlanFile {
        PlanFile::from_toml(
            r#"
schema = 2
name = "automatic success session test"
start = "normal"

[base]
item_class = "Ring"
base_names = ["Test Ring"]
item_level = 86

[[steps]]
name = "apply"
action = "alt"
automatic_success = true
on_success = "halt"
on_fail = "restart"

[costs]
alt = 0.1
transmute = 0.01
"#,
        )
        .unwrap()
    }

    fn item(rarity: &str, name: &str, mods: &[&str]) -> String {
        format!(
            "Item Class: Rings\nRarity: {rarity}\n{name}\n--------\nItem Level: 86\n--------\n{}\n",
            mods.join("\n")
        )
    }

    fn no_life() -> String {
        item("Magic", "Test of the Cloud", &["+40% to Cold Resistance"])
    }

    fn with_life() -> String {
        item("Magic", "Hale Test", &["+80 to maximum Life"])
    }

    fn with_life_and_cold() -> String {
        item(
            "Magic",
            "Hale Test of the Cloud",
            &["+80 to maximum Life", "+40% to Cold Resistance"],
        )
    }

    fn currencies(alt: u32) -> BTreeMap<Currency, u32> {
        let mut map = BTreeMap::new();
        map.insert(Currency::Alt, alt);
        map
    }

    fn session<'a>(data: &'a PobData, game: &'a mut MockGame) -> CraftSession<'a> {
        CraftSession::new(plan(), data, game, config(), None).unwrap()
    }

    #[test]
    fn applies_currency_and_reaches_goal() {
        let data = data();
        let mut game = MockGame::new(no_life(), vec![with_life()], currencies(10));
        let report = session(&data, &mut game).run().unwrap();
        assert!(report.success);
        assert_eq!(report.stop_reason, StopReason::GoalReached);
        assert_eq!(report.steps, 1);
        assert_eq!(report.currency_used.get("alt"), Some(&1));
        assert_eq!(game.applied, vec![Currency::Alt]);
        assert_eq!(game.currencies.get(&Currency::Alt), Some(&9));
    }

    #[test]
    fn step_plan_reaches_final_step() {
        let data = data();
        let mut game = MockGame::new(no_life(), vec![with_life()], currencies(10));
        let report = CraftSession::new(step_plan(), &data, &mut game, config(), None)
            .unwrap()
            .run()
            .unwrap();
        assert!(report.success);
        assert_eq!(report.stop_reason, StopReason::GoalReached);
        assert_eq!(report.currency_used.get("alt"), Some(&1));
    }

    #[test]
    fn check_step_rerolls_until_both_conditions_hold() {
        let data = data();
        let mut game = MockGame::new(
            no_life(),
            vec![with_life(), with_life_and_cold()],
            currencies(10),
        );
        let report = CraftSession::new(check_plan(), &data, &mut game, config(), None)
            .unwrap()
            .run()
            .unwrap();
        assert!(report.success);
        assert_eq!(report.currency_used.get("alt"), Some(&2));
        assert_eq!(game.applied, vec![Currency::Alt, Currency::Alt]);
    }

    #[test]
    fn automatic_success_step_finishes_after_application() {
        let data = data();
        let mut game = MockGame::new(no_life(), vec![with_life()], currencies(10));
        let report = CraftSession::new(automatic_plan(), &data, &mut game, config(), None)
            .unwrap()
            .run()
            .unwrap();
        assert!(report.success);
        assert_eq!(report.stop_reason, StopReason::GoalReached);
        assert_eq!(report.currency_used.get("alt"), Some(&1));
    }

    #[test]
    fn plan_currencies_covers_runtime_choices() {
        let alt = plan_currencies(&step_plan()).unwrap();
        for currency in [Currency::Alt, Currency::Transmute, Currency::Scour] {
            assert!(alt.contains(&currency), "alt plan missing {currency:?}");
        }

        let chaos = PlanFile::from_toml(
            r#"
schema = 2
name = "chaos currency coverage"
start = "normal"

[base]
item_class = "Ring"
base_names = ["Test Ring"]
item_level = 86

[[steps]]
name = "chaos"
action = "chaos"
max_attempts = 100

[steps.goal]
min_prefixes = 1

[[steps.goal.required]]
slot = "prefix"
group = "Life"

[costs]
alch = 0.1
regal = 0.2
chaos = 0.3
scour = 0.05
"#,
        )
        .unwrap();
        let chaos = plan_currencies(&chaos).unwrap();
        for currency in [
            Currency::Alch,
            Currency::Regal,
            Currency::Chaos,
            Currency::Scour,
        ] {
            assert!(chaos.contains(&currency), "chaos plan missing {currency:?}");
        }
    }

    #[test]
    fn prepares_source_only_before_pickup() {
        let data = data();
        let mut game = MockGame::new(no_life(), vec![with_life()], currencies(10));
        session(&data, &mut game).run().unwrap();
        assert_eq!(game.prepared, vec![Currency::Alt]);
        assert!(game.prepared_while_held.is_empty());
    }

    #[test]
    fn aborts_when_currency_is_missing() {
        let data = data();
        let mut game = MockGame::new(no_life(), vec![with_life()], currencies(0));
        let result = session(&data, &mut game).run();
        assert!(matches!(result, Err(SessionError::CurrencyMissing { .. })));
        assert!(game.applied.is_empty());
    }

    #[test]
    fn aborts_when_currency_was_not_consumed() {
        let data = data();
        let mut game = MockGame::new(no_life(), vec![with_life()], currencies(10));
        game.consume_currency = false;
        let result = session(&data, &mut game).run();
        assert!(matches!(
            result,
            Err(SessionError::CurrencyNotConsumed { .. })
        ));
    }

    #[test]
    fn aborts_on_repeated_unchanged_item() {
        let data = data();
        let mut game = MockGame::new(no_life(), vec![no_life()], currencies(10));
        let mut config = config();
        config.max_same_fingerprint = 2;
        let result = CraftSession::new(plan(), &data, &mut game, config, None)
            .unwrap()
            .run();
        assert!(matches!(result, Err(SessionError::NoProgress { .. })));
    }

    #[test]
    fn aborts_when_game_loses_foreground() {
        let data = data();
        let mut game = MockGame::new(no_life(), vec![with_life()], currencies(10));
        game.foreground = false;
        let result = session(&data, &mut game).run();
        assert!(matches!(result, Err(SessionError::FocusLost)));
    }

    #[test]
    fn aborts_on_emergency_stop() {
        let data = data();
        let mut game = MockGame::new(no_life(), vec![with_life()], currencies(10));
        game.emergency = true;
        let result = session(&data, &mut game).run();
        assert!(matches!(result, Err(SessionError::EmergencyStop)));
    }

    #[test]
    fn stops_at_max_steps() {
        let data = data();
        let mut game = MockGame::new(no_life(), Vec::new(), currencies(10));
        let mut config = config();
        config.max_steps = 2;
        config.max_same_fingerprint = 10;
        let report = CraftSession::new(plan(), &data, &mut game, config, None)
            .unwrap()
            .run()
            .unwrap();
        assert!(!report.success);
        assert_eq!(report.stop_reason, StopReason::MaxSteps);
        assert_eq!(report.steps, 2);
        assert_eq!(game.applied.len(), 2);
    }

    #[test]
    fn applies_currency_with_held_shift_stack() {
        let data = data();
        let mut game = MockGame::new(no_life(), vec![with_life()], currencies(10));
        let mut config = config();
        config.hold_currency = true;
        let report = CraftSession::new(plan(), &data, &mut game, config, None)
            .unwrap()
            .run()
            .unwrap();
        assert!(report.success);
        assert_eq!(report.currency_used.get("alt"), Some(&1));
        assert_eq!(game.applied, vec![Currency::Alt]);
        assert_eq!(game.currencies.get(&Currency::Alt), Some(&9));
        assert!(report.warnings.is_empty());
    }

    #[test]
    fn held_currency_is_reused_across_uses() {
        let data = data();
        let mut game = MockGame::new(no_life(), vec![no_life(), with_life()], currencies(10));
        let mut config = config();
        config.hold_currency = true;
        let report = CraftSession::new(plan(), &data, &mut game, config, None)
            .unwrap()
            .run()
            .unwrap();
        assert!(report.success);
        assert_eq!(report.currency_used.get("alt"), Some(&2));
        assert_eq!(game.applied, vec![Currency::Alt, Currency::Alt]);
        assert_eq!(game.currencies.get(&Currency::Alt), Some(&8));
        assert!(report.warnings.is_empty());
    }

    #[test]
    fn changed_item_skips_post_apply_currency_read() {
        let data = data();
        let mut game = MockGame::new(no_life(), vec![with_life()], currencies(100));
        game.currency_drop = 31;
        let report = session(&data, &mut game).run().unwrap();
        assert!(report.success);
        assert!(report.warnings.is_empty());
        assert_eq!(report.currency_used.get("alt"), Some(&1));
        // Only the pre-apply stack read is needed once the item text changed.
        assert_eq!(game.currency_reads, vec![Currency::Alt]);
    }

    #[test]
    fn unchanged_count_with_changed_item_skips_currency_read() {
        let data = data();
        let mut game = MockGame::new(no_life(), vec![with_life()], currencies(100));
        game.currency_drop = 0;
        let report = session(&data, &mut game).run().unwrap();
        assert!(report.success);
        assert!(report.warnings.is_empty());
        assert_eq!(game.currency_reads, vec![Currency::Alt]);
    }

    #[test]
    fn retries_dropped_click_without_hold() {
        let data = data();
        let mut game = MockGame::new(no_life(), vec![with_life()], currencies(100));
        game.missed_applications = 2;
        let mut config = config();
        config.hold_currency = false;
        let report = CraftSession::new(plan(), &data, &mut game, config, None)
            .unwrap()
            .run()
            .unwrap();
        assert!(report.success);
        assert_eq!(report.currency_used.get("alt"), Some(&1));
        assert_eq!(game.applied, vec![Currency::Alt; 3]);
        assert_eq!(game.currencies.get(&Currency::Alt), Some(&99));
        assert!(!report.warnings.is_empty());
    }

    #[test]
    fn retries_dropped_click_with_hold() {
        let data = data();
        let mut game = MockGame::new(no_life(), vec![with_life()], currencies(100));
        game.missed_applications = 2;
        let report = session(&data, &mut game).run().unwrap();
        assert!(report.success);
        assert_eq!(report.currency_used.get("alt"), Some(&1));
        assert_eq!(game.applied, vec![Currency::Alt; 3]);
        assert_eq!(game.currencies.get(&Currency::Alt), Some(&99));
        assert!(!report.warnings.is_empty());
    }

    #[test]
    fn gives_up_after_currency_retries() {
        let data = data();
        let mut game = MockGame::new(no_life(), vec![with_life()], currencies(100));
        game.missed_applications = MAX_CURRENCY_RETRIES + 1;
        let mut config = config();
        config.hold_currency = false;
        let result = CraftSession::new(plan(), &data, &mut game, config, None)
            .unwrap()
            .run();
        assert!(matches!(
            result,
            Err(SessionError::CurrencyNotConsumed { .. })
        ));
        assert_eq!(game.applied.len(), MAX_CURRENCY_RETRIES as usize + 1);
    }

    #[test]
    fn rejects_count_mismatch_without_item_change() {
        let data = data();
        let mut game = MockGame::new(no_life(), vec![no_life()], currencies(100));
        game.currency_drop = 31;
        let result = session(&data, &mut game).run();
        assert!(matches!(
            result,
            Err(SessionError::CurrencyCountMismatch { .. })
        ));
    }

    #[test]
    fn aborts_when_target_item_changes() {
        let data = data();
        let changed =
            "Item Class: Boots\nRarity: Magic\nHale Boots\n--------\nItem Level: 86\n--------\n+80 to maximum Life\n"
                .to_string();
        let mut game = MockGame::new(no_life(), vec![changed], currencies(10));
        let result = session(&data, &mut game).run();
        assert!(matches!(result, Err(SessionError::ItemChanged)));
    }

    #[test]
    fn influence_mismatch_blocks_before_currency() {
        let mut data = data();
        data.bases[0]
            .influence_tags
            .insert("shaper".to_string(), "ring_shaper".to_string());
        let plain = item("Magic", "Hale Test", &["+80 to maximum Life"]);
        let mut game = MockGame::new(plain, Vec::new(), currencies(10));
        let error = CraftSession::new(influence_plan(), &data, &mut game, config(), None)
            .unwrap()
            .preview()
            .unwrap_err();
        assert!(matches!(error, SessionError::InfluenceMismatch(_)));
        assert!(game.applied.is_empty());
    }

    #[test]
    fn matching_influences_allow_preview() {
        let mut data = data();
        data.bases[0]
            .influence_tags
            .insert("shaper".to_string(), "ring_shaper".to_string());
        let influenced = item(
            "Magic",
            "Hale Test",
            &["+80 to maximum Life", "Shaper Item"],
        );
        let mut game = MockGame::new(influenced, Vec::new(), currencies(10));
        let preview = CraftSession::new(influence_plan(), &data, &mut game, config(), None)
            .unwrap()
            .preview()
            .unwrap();
        assert_eq!(preview.item.influences, vec![Influence::Shaper]);
    }

    #[test]
    fn preview_does_not_apply_currency() {
        let data = data();
        let mut game = MockGame::new(no_life(), vec![with_life()], currencies(10));
        let preview = session(&data, &mut game).preview().unwrap();
        assert_eq!(preview.currencies, vec![Currency::Alt]);
        assert!(game.applied.is_empty());
        assert_eq!(game.current, no_life());
    }

    #[test]
    fn preview_through_check_routes_back_to_reroll() {
        let data = data();
        let mut game = MockGame::new(with_life(), Vec::new(), currencies(10));
        let preview = CraftSession::new(check_plan(), &data, &mut game, config(), None)
            .unwrap()
            .preview()
            .unwrap();
        assert_eq!(preview.next_action, NextAction::Alt);
        assert_eq!(preview.step_index, Some(0));
    }

    #[test]
    fn preview_reports_identify_for_unidentified_item() {
        let data = data();
        let unidentified =
            "Item Class: Rings\nRarity: Magic\nTest of the Cloud\n--------\nUnidentified\n--------\n";
        let mut wallet = currencies(10);
        wallet.insert(Currency::WisdomScroll, 1);
        let mut game = MockGame::new(unidentified, Vec::new(), wallet);
        let preview = session(&data, &mut game).preview().unwrap();
        assert_eq!(preview.next_action, NextAction::Identify);
        assert_eq!(preview.currencies, vec![Currency::WisdomScroll]);
        assert!(game.applied.is_empty());
    }

    #[test]
    fn identifies_unidentified_item_before_crafting() {
        let data = data();
        let unidentified =
            "Item Class: Rings\nRarity: Magic\nTest of the Cloud\n--------\nUnidentified\n--------\n";
        let mut wallet = currencies(10);
        wallet.insert(Currency::WisdomScroll, 1);
        let mut game = MockGame::new(unidentified, vec![no_life(), with_life()], wallet);
        let report = session(&data, &mut game).run().unwrap();
        assert!(report.success);
        assert_eq!(game.applied, vec![Currency::WisdomScroll, Currency::Alt]);
        assert_eq!(report.currency_used.get("wisdom_scroll"), Some(&1));
        assert_eq!(report.currency_used.get("alt"), Some(&1));
        assert_eq!(game.currencies.get(&Currency::WisdomScroll), Some(&0));
    }

    #[test]
    fn plan_currencies_include_exalt_and_annulment_but_not_wisdom() {
        let plan = PlanFile::from_toml(
            r#"
schema = 2
name = "rare orbs"
start = "rare"

[base]
item_class = "Ring"
base_names = ["Test Ring"]
item_level = 86

[[steps]]
name = "exalt"
action = "exalt"

[steps.goal]
min_prefixes = 1

[[steps.goal.required]]
slot = "prefix"
group = "Life"

[[steps]]
name = "annul"
action = "annul"

[steps.goal]
min_prefixes = 1

[[steps.goal.required]]
slot = "prefix"
group = "Life"
"#,
        )
        .unwrap();
        let currencies = plan_currencies(&plan).unwrap();
        assert!(currencies.contains(&Currency::Exalted));
        assert!(currencies.contains(&Currency::Annulment));
        assert!(!currencies.contains(&Currency::WisdomScroll));
    }

    #[test]
    fn external_cancel_aborts_before_actions() {
        let data = data();
        let mut game = MockGame::new(no_life(), vec![with_life()], currencies(10));
        let cancel = Arc::new(AtomicBool::new(true));
        let mut session = session(&data, &mut game);
        session.set_cancel_flag(cancel);
        let result = session.run();
        assert!(matches!(result, Err(SessionError::Cancelled)));
        assert!(game.applied.is_empty());
    }

    #[test]
    fn emits_started_and_applied_progress() {
        let data = data();
        let mut game = MockGame::new(no_life(), vec![with_life()], currencies(10));
        let seen = Rc::new(RefCell::new(Vec::new()));
        let sink = seen.clone();
        let mut session = CraftSession::new(step_plan(), &data, &mut game, config(), None).unwrap();
        session.set_progress_sink(Box::new(move |progress| {
            sink.borrow_mut().push(progress);
        }));
        let report = session.run().unwrap();
        assert!(report.success);
        let progress = seen.borrow();
        assert_eq!(progress.len(), 2);
        assert_eq!(progress[0].kind, ProgressKind::Started);
        assert_eq!(progress[0].step_index, 0);
        assert_eq!(progress[1].kind, ProgressKind::Applied);
        assert_eq!(progress[1].step_index, 0);
        assert_eq!(progress[1].currency, Some(Currency::Alt));
        assert_eq!(progress[1].currency_actions, 1);
        assert!(progress[1].primary);
        assert!(progress[1].accepted);
    }
}
