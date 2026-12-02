use std::collections::{BTreeMap, BTreeSet};

use poe_session::{Currency, ProgressKind, SessionProgress};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanKey {
    pub path: String,
    pub legacy: bool,
    pub steps: usize,
    pub currencies: Vec<Currency>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttemptStats {
    pub attempts: u64,
    pub currency: BTreeMap<Currency, u64>,
}

#[derive(Debug, Clone, Default)]
pub struct StepStats {
    pub successes: u64,
    pub attempts: u64,
    pub currency: BTreeMap<Currency, u64>,
}

#[derive(Debug, Clone, Default)]
pub struct RunStats {
    plan: Option<PlanKey>,
    legacy: bool,
    pub current: AttemptStats,
    pub total_attempts: u64,
    pub total_successes: u64,
    pub steps: Vec<StepStats>,
    pub currencies: BTreeSet<Currency>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetOutcome {
    CurrentOnly,
    All,
}

impl RunStats {
    /// Configure stats for the selected plan. Returns true when a different
    /// plan layout was detected and all previous stats were cleared.
    pub fn configure(
        &mut self,
        key: PlanKey,
        steps: usize,
        currencies: Vec<Currency>,
        legacy: bool,
    ) -> bool {
        if self.plan.as_ref() == Some(&key) {
            return false;
        }
        self.plan = Some(key);
        self.legacy = legacy;
        self.steps = vec![StepStats::default(); steps.max(1)];
        self.currencies = currencies.into_iter().collect();
        self.current = AttemptStats::default();
        self.total_attempts = 0;
        self.total_successes = 0;
        true
    }

    pub fn record(&mut self, progress: &SessionProgress) {
        if progress.kind != ProgressKind::Applied {
            return;
        }
        let index = progress.step_index;
        if self.steps.len() <= index {
            self.steps.resize(index + 1, StepStats::default());
        }
        if let Some(currency) = progress.currency {
            if self.legacy {
                self.currencies.insert(currency);
            }
            *self.steps[index].currency.entry(currency).or_insert(0) += 1;
            *self.current.currency.entry(currency).or_insert(0) += 1;
        }
        if progress.primary {
            self.steps[index].attempts += 1;
            self.current.attempts += 1;
            self.total_attempts += 1;
        }
        if progress.accepted {
            self.steps[index].successes += 1;
        }
    }

    pub fn finish(&mut self, success: bool) {
        if !success || self.current.is_empty() {
            return;
        }
        self.total_successes += 1;
        if self.legacy {
            if let Some(step) = self.steps.first_mut() {
                step.successes += 1;
            }
        }
        self.current = AttemptStats::default();
    }

    pub fn reset(&mut self) -> ResetOutcome {
        if self.current.is_empty() {
            self.clear_all();
            ResetOutcome::All
        } else {
            self.current = AttemptStats::default();
            ResetOutcome::CurrentOnly
        }
    }

    pub fn is_configured(&self) -> bool {
        self.plan.is_some()
    }

    fn clear_all(&mut self) {
        self.current = AttemptStats::default();
        self.total_attempts = 0;
        self.total_successes = 0;
        for step in &mut self.steps {
            *step = StepStats::default();
        }
    }
}

impl AttemptStats {
    fn is_empty(&self) -> bool {
        self.attempts == 0 && self.currency.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(path: &str, legacy: bool, steps: usize, currencies: &[Currency]) -> PlanKey {
        PlanKey {
            path: path.to_string(),
            legacy,
            steps,
            currencies: currencies.to_vec(),
        }
    }

    fn applied(index: usize, currency: Currency, primary: bool, accepted: bool) -> SessionProgress {
        SessionProgress {
            kind: ProgressKind::Applied,
            step_index: index,
            currency_actions: 1,
            currency: Some(currency),
            evaluation: None,
            elapsed_seconds: 0.0,
            warning: None,
            primary,
            accepted,
        }
    }

    #[test]
    fn accumulates_attempts_currency_and_successes() {
        let mut stats = RunStats::default();
        assert!(stats.configure(
            key("plan.toml", false, 2, &[Currency::Alt, Currency::Aug]),
            2,
            vec![Currency::Alt, Currency::Aug],
            false,
        ));

        stats.record(&applied(0, Currency::Alt, true, true));
        stats.record(&applied(0, Currency::Alt, true, false));
        stats.record(&applied(1, Currency::Aug, true, false));

        assert_eq!(stats.current.attempts, 3);
        assert_eq!(stats.total_attempts, 3);
        assert_eq!(stats.steps[0].attempts, 2);
        assert_eq!(stats.steps[0].successes, 1);
        assert_eq!(stats.steps[0].currency.get(&Currency::Alt), Some(&2));
        assert_eq!(stats.steps[1].attempts, 1);
        assert_eq!(stats.steps[1].currency.get(&Currency::Aug), Some(&1));
    }

    #[test]
    fn success_resets_current_but_keeps_history() {
        let mut stats = RunStats::default();
        stats.configure(
            key("plan.toml", false, 1, &[Currency::Alt]),
            1,
            vec![Currency::Alt],
            false,
        );
        stats.record(&applied(0, Currency::Alt, true, true));

        stats.finish(true);
        assert_eq!(stats.total_successes, 1);
        assert!(stats.current.is_empty());
        assert_eq!(stats.total_attempts, 1);
        assert_eq!(stats.steps[0].attempts, 1);

        stats.record(&applied(0, Currency::Alt, true, false));
        stats.finish(false);
        assert_eq!(stats.total_successes, 1);
        assert_eq!(stats.current.attempts, 1);
    }

    #[test]
    fn reset_is_two_stage() {
        let mut stats = RunStats::default();
        stats.configure(
            key("plan.toml", false, 1, &[Currency::Alt]),
            1,
            vec![Currency::Alt],
            false,
        );
        stats.record(&applied(0, Currency::Alt, true, true));

        assert_eq!(stats.reset(), ResetOutcome::CurrentOnly);
        assert!(stats.current.is_empty());
        assert_eq!(stats.total_attempts, 1);
        assert_eq!(stats.total_successes, 0);
        assert_eq!(stats.steps[0].attempts, 1);
        assert_eq!(stats.steps[0].successes, 1);

        assert_eq!(stats.reset(), ResetOutcome::All);
        assert_eq!(stats.total_attempts, 0);
        assert_eq!(stats.total_successes, 0);
        assert_eq!(stats.steps[0].attempts, 0);
        assert_eq!(stats.steps[0].successes, 0);
        assert!(stats.currencies.contains(&Currency::Alt));
    }

    #[test]
    fn legacy_plan_observes_currencies_and_counts_success() {
        let mut stats = RunStats::default();
        stats.configure(key("legacy.toml", true, 1, &[]), 1, Vec::new(), true);
        stats.record(&applied(0, Currency::Alt, true, false));

        assert!(stats.currencies.contains(&Currency::Alt));
        stats.finish(true);
        assert_eq!(stats.total_successes, 1);
        assert_eq!(stats.steps[0].successes, 1);
    }

    #[test]
    fn ignores_repeated_success_with_empty_current_attempt() {
        let mut stats = RunStats::default();
        stats.configure(
            key("plan.toml", false, 1, &[Currency::Alt]),
            1,
            vec![Currency::Alt],
            false,
        );
        stats.finish(true);
        assert_eq!(stats.total_successes, 0);
    }

    #[test]
    fn changed_plan_clears_previous_stats() {
        let mut stats = RunStats::default();
        stats.configure(
            key("first.toml", false, 1, &[Currency::Alt]),
            1,
            vec![Currency::Alt],
            false,
        );
        stats.record(&applied(0, Currency::Alt, true, true));

        assert!(stats.configure(
            key("second.toml", false, 1, &[Currency::Aug]),
            1,
            vec![Currency::Aug],
            false,
        ));
        assert_eq!(stats.total_attempts, 0);
        assert_eq!(stats.total_successes, 0);
        assert!(stats.current.is_empty());
        assert!(!stats.currencies.contains(&Currency::Alt));
        assert!(stats.currencies.contains(&Currency::Aug));
    }
}
