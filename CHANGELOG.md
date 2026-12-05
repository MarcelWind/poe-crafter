# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed

- The standard title-bar minimize and maximize buttons are visible again while
  the window stays out of the taskbar.

## [0.3.3] - 2026-12-05

### Changed

- Currency calibration now uses explicit per-currency default positions
  captured from a 2560x1440 client instead of deriving them from a row/column
  grid; `calibration.toml` `[currency_layout.positions]` still overrides them.
- The calibration tab saves the currency layout automatically after a drag, a
  coordinate edit, a tab change, or a new screenshot. The pattern-image input
  and the manual save/remove layout controls were removed.
- The Plan tab uses the main scroll area for the mod list, adds new steps
  directly as Alt without an action dropdown, and drops the Base and Steps
  headings.
- `calibration.toml` is now tracked in the repository.

### Fixed

- File dialogs are owned by the application window, so they no longer open
  behind it in always-on-top mode.
- Starting a session with unsaved Plan tab edits, or with the Plan tab loaded
  from a different file, is now blocked instead of silently running the last
  saved plan.

## [0.3.2] - 2026-12-03

### Added

- Classic item influences (Shaper, Elder, Crusader, Redeemer, Hunter, Warlord)
  in plans and live items: up to two per equipment item, with influence-gated
  PoB mod pools and their own spawn weights.
- Plan-tab influence selection that switches to a concrete base and only offers
  influences supported by that base.
- Parsed item influence reporting and resolver base tags for influence mods.
- Influence mismatch warnings in `plan check` and a hard block before live
  sessions spend currency on a mismatched item.

### Changed

- Schema-2 steps are now nodes in a routed flow. Each step has an `on_success`
  and `on_fail` target (`next`, `repeat`, `restart`, `halt`, or another step by
  name). `halt` ends the craft successfully and is only valid on `on_success`.
- Added condition-check steps (`action = "check"`) that evaluate a goal without
  spending currency, enabling conditional branches and explicit success checks.
- Added `automatic_success = true` for currency steps (shown as **auto accept**):
  the step is accepted as soon as the application succeeds, without evaluating
  its goal. The stored goal is preserved but hidden/ignored, so unchecking the
  option restores the selection. Auto-accept steps have no `on_fail` outcome;
  the route is hidden and unused, and an application that cannot go through
  stops the run. This decouples currency application from condition checks so
  that multiple paths can converge on the same check step.
- `on_fail = "repeat"` is now the loop mechanism for currency steps. Steps
  apply one action per evaluation; there is no separate loop/single-use
  execution mode.
- Removed the per-step `max_attempts` cap and the `abort` target. Plans are
  validated for reachability, a path to `halt`, no check-only cycles, no
  `halt` on `on_fail`, ignored goals on auto-accept steps, and goal/rarity
  compatibility. Existing plans with `max_attempts` still load; loop actions
  are migrated to `on_fail = "repeat"` with a warning.
- Plan-tab step editing now exposes `on_success`/`on_fail` target pickers,
  condition-check steps, rename-safe references, auto-accept steps, and `halt`
  routing; a step's own name is not offered as a target.

## [0.3.1] - 2026-12-02

### Added

- Exclusive mod-group data from RePoE, merged onto PoB mods by id/type, with
  the pinned RePoE source embedded in the binary for binary-only updates.
- Plan validation and simulation honor game mod groups such as
  `WeaponCasterDamagePrefix` and `GlobalDamageTypeGemLevel`.
- Plan editor warnings for conflicting required/weighted rows and picker
  entries, without blocking selection.
- RePoE lock tooling (`tools/lock_repoe_data.py`) and `data/repoe-lock.json`.
- Conflict indexes keep slot selection fast while enforcing exclusivity.

### Changed

- Cache schema is now 6; the first run rebuilds and fetches the pinned RePoE
  `mods.json` (reused if already present).
- `poe data build` now requires the exclusive-groups file and errors instead of
  silently writing a groups-less cache.
- Analytic two-mod estimates account for exclusive groups.

### Fixed

- Plan validation rejects required mod combinations that share an exclusive mod
  group, including weighted goals whose `min_score` requires conflicting mods.
- Simulation no longer produces items containing mutually exclusive mods.
- Conflict checks enforce prefix/suffix caps and use the same candidate set in
  the editor and validator.
- Offline builds and binary-only updates can locate the pinned RePoE lock.

## [0.3.0] - 2026-12-02

### Added

- Rebuilt the Plan tab around mandatory step goals and mod-driven constraints.
- Mod search selection now supports Required/Weighted targeting, cross-list
  moves, duplicate prevention, tier replacement, and click-to-toggle removal.
- Accepted tier ranges are highlighted in mod search; selecting T4 marks T1-T4.
- Prefix/suffix count constraints are authored as pseudo-mods in the step goal.
- Special multi-value handling: armour and weapon hybrids use the relevant
  value, added damage uses the average of the roll pair, and other multi-value
  mods keep an explicit value selector.
- `Min Weight` is shown in the weighted section and aligned with the per-mod
  weight columns.
- Descriptive plan validation messages with step names, mod identities, base
  availability, item-level requirements, tier gaps, value feasibility, and
  slot-layout reasons.
- Live simulation progress with cancellation/stop support.
- Break-aware Run tab stats for attempts, currency, and per-step successes.
- Tray icon and window controls: hidden taskbar entry, tray menu, global
  minimize/restore hotkeys, and an always-on-top setting.
- Horizontal menu option and footer status.
- Automatic settings saving.
- Optional cost computation with persisted per-currency prices and a toggle
  between chaos-per-currency and currency-per-chaos price entry.

### Changed

- Restructured the Plan and Simulate tabs.
- Plan step goals are now mandatory; the `Accept goal` checkbox is gone.
- Removed the per-step `Max attempts` control from the Plan editor.
- `Min score` is now `Min Weight`.
- Run controls were simplified, and activation latency was reduced with a
  configurable post-click settle time.
- Timing bounds are derived from `mean_ms` and `deviation_ms`; legacy
  `min_ms`/`max_ms` fields are ignored.
- Item and currency reads always use the game's built-in `Ctrl+C`; the copy
  hotkey is no longer configurable.
- Improved live run log clarity.

### Fixed

- Restart steps that accept the current rarity now reuse the existing item
  instead of unnecessarily restarting.
- Tier numbers now use the full base-eligible tier ladder, so low item levels
  show the true tier of the highest rollable mod instead of renumbering it to
  T1. Live item tier estimation follows the same rule.
- Plan validation now distinguishes mods that do not exist on the base from
  mods that require a higher item level.
- Fixed Plan tab row layouts so mod text, tier/value controls, and the
  `Min Weight`/weight columns stay readable and aligned.
- Release packaging now includes `CHANGELOG.md` and no longer expects the
  untracked local `plans/` directory.

### Removed

- Removed obsolete advanced stash helper resources and tracked example plans
  from the repository.

[0.3.3]: https://github.com/MarcelWind/poe-crafter/compare/v0.3.2...v0.3.3
[0.3.2]: https://github.com/MarcelWind/poe-crafter/compare/v0.3.1...v0.3.2
[0.3.1]: https://github.com/MarcelWind/poe-crafter/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/MarcelWind/poe-crafter/compare/v0.2.0...v0.3.0
