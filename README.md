# PoE Crafter

A lightweight Path of Exile 1 crafting planner and verified live-crafting tool.
It parses advanced item copies, builds crafting plans from pinned Path of
Building data, simulates outcomes, and can run a calibrated currency loop with
postcondition checks.

This is not affiliated with Grinding Gear Games. Automation is a game Terms of
Service and ban risk. Test with `--dry-run` and `--once` first.

## Quick start

```powershell
# Desktop UI. The first run downloads and builds the pinned data cache.
cargo run -p poe-ui

# Inspect an item and validate a plan.
cargo run -p poe-cli -- inspect `
  --cache target/poe-data.msgpack `
  samples/items/capture-20261126-123149-advanced-8.txt
cargo run -p poe-cli -- plan validate `
  --plan plans/es-boots-alt.toml
```

If `target/poe-data.msgpack` is missing, the CLI and UI automatically:

1. Read `data/pob-lock.json` and `data/repoe-lock.json`.
2. Download missing pinned files from the locked Path of Building and RePoE
   commits into `data/pob` and `data/repoe`.
3. Verify each file’s size and SHA-256.
4. Import the data, merge RePoE's exclusive mod groups, and write the cache.

Existing valid files are reused, so an interrupted download resumes. An
existing cache is never overwritten automatically; delete it to rebuild.

Offline/manual builds remain available:

```powershell
python tools/lock-pob-data.py --cache data/pob
python -m tools.lock_repoe_data
cargo run -p poe-cli -- data build `
  --pob-dir data/pob `
  --groups data/repoe/data/mods.json `
  --out target/poe-data.msgpack `
  --lock data/pob-lock.json `
  --groups-lock data/repoe-lock.json
```

The UI and CLI use `target/poe-data.msgpack`, `calibration.toml`, `delays.toml`,
and `plans/*.toml` by default. Local calibration, delays, logs, and the data
directory are git-ignored.

## Hotkeys

Copy `config.example.toml` to `config.toml` or use the UI Settings tab. Defaults:

```toml
[hotkeys]
start = "F9"
stop = "F12"
calibrate = "F8"
minimize = "Ctrl+F9"
restore = "Ctrl+F10"

[window]
always_on_top = false
```

- **Start** starts the current UI run. It is global while `poe-ui` is running,
  so it works while Path of Exile is focused.
- **Stop** cancels a CLI or UI session and releases held Shift.
- **Calibrate** captures a point while Calibrate/`craft calibrate` is waiting.
- **Minimize** hides the UI window. **Restore** shows and focuses it. Both are
  global, so they work while the UI is hidden and Path of Exile is focused.
- Window hotkeys take priority over start/stop. While minimize or restore is
  held, start and stop are suppressed. Duplicate key combinations are rejected.

The UI has no normal taskbar button. Use the notification-area tray icon to
show or hide the window, or its right-click menu to show, hide, or exit.
The title-bar minimize button minimizes the window; use the tray icon or the
restore hotkey to bring it back. Closing with the title-bar X exits the
process. `always_on_top` keeps the UI above other windows and can also be
changed in Settings.

Item and currency text is read with the game's built-in `Ctrl+C` copy, so it is
not configurable.

Shortcut names support letters, digits, `F1`-`F24`, modifiers (`Ctrl`, `Alt`,
`Shift`, `Win`), and common keys such as `Space`, `Enter`, `Escape`, arrows, and
navigation keys. `config.toml` is local and git-ignored.

The same file controls the startup update check:

```toml
[update]
check_on_startup = true
```

## Auto-updates

`poe-ui` checks the latest stable GitHub release on startup. A newer release is
downloaded and staged, then a helper waits for the old UI to exit, replaces only
`poe-ui.exe` and `poe.exe`, and restarts the app. `config.toml`, calibration,
delays, plans, logs, and the data cache are preserved. Use **Settings > Check
for updates** to check manually; disable the startup check in Settings with
`update.check_on_startup = false`.

Debug builds check but do not install updates. Set
`POE_CRAFTER_ALLOW_DEBUG_UPDATE=1` only when testing the updater from a debug
build. The first release with the updater must be installed manually.

Release publishing is documented in `docs/releasing.md`. Release history is
documented in `CHANGELOG.md`.

## Calibration

Enable Advanced Mod Descriptions in the game, keep the client in English, and
use windowed or borderless mode. Capture each target by focusing Path of Exile,
hovering the target slot, and pressing the calibrate hotkey (F8 by default):

```
poe craft calibrate --target item
poe craft calibrate --target panel
poe craft calibrate --target alt
poe craft calibrate --target transmute
poe craft calibrate --target aug
poe craft calibrate --target regal
poe craft calibrate --target alch
poe craft calibrate --target scour
poe craft calibrate --target chaos
```

`panel` is optional but recommended: hover a stable pixel on the open
stash/inventory panel. The run aborts before the next action if that pixel no
longer matches. Without it, a closed panel is not detected until the item read
fails.

## Live crafting

```
poe craft run --plan plans/es-boots-alt.toml --dry-run
poe craft run --plan plans/es-boots-alt.toml --once
poe craft run --plan plans/es-boots-alt.toml --max-steps 1000
```

The default currency flow picks up the stack with a right-click, holds Shift,
and left-clicks the item once per use. It verifies the item identity and text
fingerprint after every use; currency counts are compared when the stack is
released. The configured stop hotkey cancels the run and releases Shift.

The action delay is one Gaussian profile bounded by its mean and deviation.
`post_click_ms` controls how long to wait after clicking the item before reading
it back:

```toml
post_click_ms = 150

[action]
mean_ms = 60
deviation_ms = 10
```

## Workspace

- `poe-data` - PoB Lua / RePoE importer and MessagePack cache.
- `poe-item` - item parser, text normalization, and affix resolver.
- `poe-craft` - plans, goal evaluation, mod pools, and Monte Carlo simulation.
- `poe-session` - platform-independent verified session state machine.
- `poe-input` - Windows window, clipboard, input, and calibration layer.
- `poe-timing` - shared RNG and Gaussian delay profiles.
- `poe-update` - GitHub release checks and the Windows self-updater.
- `poe-cli` - `poe` command-line interface.
- `poe-ui` - `poe-ui` desktop shell.

## Validation

```
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

See `docs/phase-3.md` and `docs/phase-4.md` for the safety model and UI notes.


## Step plans (schema 2)

Plans describe a routed currency flow. Every step has a goal and two outcomes:
`on_success` and `on_fail`. A currency step applies one action and then checks
its goal; `on_fail = "repeat"` is how a step keeps rolling until the goal is
hit. A `check` step applies no currency and only evaluates its goal.

```toml
schema = 2
name = "ES boots"

[base]
item_class = "Boots"
base_names = ["Sorcerer Boots"]
item_level = 86
unrestricted = false
influences = [] # shaper | elder | crusader | redeemer | hunter | warlord, max 2

[[steps]]
name = "ES% prefix"
action = "alt"
on_success = "Check life"
on_fail = "repeat" # keep applying alt until the goal passes

[steps.goal]
min_prefixes = 1

[[steps.goal.required]]
slot = "prefix"
group = "LocalEnergyShieldPercent"
min_tier = 2

[[steps]]
name = "Check life"
action = "check"
on_success = "halt" # end the craft successfully
on_fail = "ES% prefix" # otherwise reroll

[steps.goal]

[[steps.goal.required]]
group = "IncreasedLife"
min_value = 80
```

Targets are `next`, `repeat` (re-enter the same step), `restart` (step 0 with
the usual reset/scour behavior), `halt`, or another step's name. `halt` is only
valid on `on_success`; it ends the craft and marks it a success. Steps are
referenced by name, so names must be unique and may not be one of those reserved
words. A step's own name is not offered as one of its targets; use `repeat` for
a self-loop. `on_success` defaults to `next`; `on_fail` defaults to `restart`.
When a step is already satisfied on entry it advances without spending currency,
except when the flow routes back to it, in which case it applies the action
again. `on_fail = "continue"` is accepted as an alias for `next`.

Set `automatic_success = true` on a currency step (shown as **auto accept** in
the Plan tab) to accept it as soon as the currency application itself succeeds,
without evaluating its goal. The goal is preserved but ignored while the option
is on, so unchecking it restores the hidden mod selection. Auto-accept steps
have no `on_fail` outcome: the route is hidden and unused, and a currency that
cannot be applied stops the run instead of taking a failure branch. This
decouples the currency application from condition checks and lets several
currency paths converge on the same `check` step.

```toml
[[steps]]
name = "Transmute attempt"
action = "transmute"
automatic_success = true
on_success = "Check the result"
on_fail = "restart"
```

The plan is validated as a flow before it runs or simulates:

- every name resolves and every step is reachable,
- every step can reach `halt` (there is no `abort` terminal),
- `on_fail` cannot target `halt`,
- there is no cycle made only of `check` steps,
- a goal is valid for every item rarity that can reach its step,
- `automatic_success` is not a `check` step (its goal is ignored),
- `on_fail = "next"` on the last step is rejected.

`max_attempts` is no longer used. Old plans still load; a loop action with a
`max_attempts` value is migrated to `on_fail = "repeat"`, the count is ignored,
and validation prints a warning. Use `on_fail = "repeat"` explicitly. The live
session's step/currency/time budgets remain the hard runtime backstop.

Run `poe plan validate plans/es-boots-alt-regal-steps.toml` for validation and analytic estimates, or `poe plan simulate ...` for Monte Carlo per-step probabilities. The UI **Plan** tab authors and saves schema 2 plans, and the **Simulate** tab validates and simulates them.

When the plan uses a concrete base, up to two distinct classic influences can be selected. An influence adds that base's PoB influence spawn tags to the explicit pool, enabling the matching influence-specific mods with their own weights. Live runs block an item whose influence set differs from the plan; `poe plan check` reports the mismatch as a warning.

Valid step actions: `transmute`, `alt`, `alt_aug`, `augment`, `regal`, `alch`, `exalt`, `scour`, `scour_alch`, `chaos`, `annul`, `check`. `exalt` is a single-use step that adds a mod to a Rare item from the remaining weighted pool; `annul` is a single-use step that removes one random explicit mod from a Magic or Rare item; `check` evaluates its goal without spending currency. Live runs automatically use one Scroll of Wisdom first when the starting item is unidentified.

Schema 1 plans remain supported. Old data caches are rebuilt automatically because the cache now carries a schema header.
