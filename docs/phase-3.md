# Phase 3: live crafting safety layer

Status: implemented and verified in-game for single-item runs, including the
Shift-held currency flow and randomized action delay. The session core is
covered by mock tests; the Windows layer compiles on Windows.

New crates:

- `poe-session` - platform-independent session state machine, budgets,
  verification, logging, and mock test harness.
- `poe-input` - Windows window/process detection, clipboard, SendInput, and
  normalized calibration.

## Safety model

The session treats the clipboard and currency counts as ground truth.

Before each action:

- The configured emergency-stop hotkey is checked.
- The game window must be foreground.
- The item must parse as normal, magic, or rare with an item class and item
  level.
- The item identity must stay stable across the run: item class, item level,
  sockets, and implicit modifier signature.
- If currency verification is enabled, the currency stack must exist.

After each item use while Shift is held:

- The item must be re-read and still parse.
- The item identity must be unchanged.
- The item text fingerprint must change; if it does not, the run aborts after
  `max_same_fingerprint` repeats.
- The goal is re-evaluated after every use.

When the held currency is released:

- The currency count is read and compared with the starting count minus the
  number of uses. Mismatches are warnings because currency-tab stacks can
  reflow; if the item never changed and the stack did not decrease, the run
  aborts.

For the most reliable count verification, keep currency stacks in the player
inventory. Currency tabs can merge or move stacks while returning the remaining
stack, making the count at the calibrated point ambiguous. Tab-based sources are
supported; the hovered stack's display name is verified before clicking.

If a plan uses a tab source, the item must stay visible: keep it in the player
inventory unless every tab source used by the plan resolves to the item's own
tab (no tab switch). The session rejects an item anchor inside a different tab.

Budgets:

- `--max-steps` plan actions per run.
- `max_currency_actions = max_steps * 2` (a scour + transmute/regal is one step).
- `--max-seconds`.
- `--max-cost` using the plan's cost table.
- `--once` stops after one plan step.
- Logs are written as JSONL after every verified currency action.

## Calibration

Default path: `.\calibration.toml` in the current working directory.

Capture one target at a time:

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

For slot targets, focus Path of Exile, hover the target slot, and press the
configured calibrate key (F8 by default). For `panel`, hover a stable pixel on
the open panel instead. Progress is saved immediately.
`poe craft calibrate --list` shows captured points and configured tabs.
`poe craft calibrate --check` focuses the game and reports the live image-guard
score and selected tab without clicking.

The preferred guard is an image template configured in the UI Calibrate tab
(see `docs/phase-4.md`). It matches a stable stash/inventory chrome region with
translation and scale tolerance before each client action. The legacy `panel`
probe is still accepted as a single-pixel fallback. A mismatch aborts before the
next click; runs without any guard are allowed with a warning.

The primary UI calibration is the Currency tab layout editor: capture a stash
screenshot or load the comparison pattern, then drag each supported currency's
square to its slot. The manual target points at the top of the page remain the
fallback. Guard, strip, tab-template, and strip-scroll-button setup is in the
collapsed advanced section at the bottom. The CLI keeps point capture for legacy
targets and prints saved currency-layout positions with `--list`.

Coordinates are normalized to the game client area, so moving the window does
not invalidate them. Use windowed or borderless mode; exclusive fullscreen is
not supported.

Currency can live in the player inventory or in a configured stash tab. The
target item may be in the player inventory, or in the currently selected stash
tab when no tab switch is required. The stash/inventory must stay open during
the run. Tab sources must be mapped to a `(tab, column, row)` grid cell in the
UI Calibrate tab.

Enable Advanced Mod Descriptions in the game options. Item and currency reads
use the game's built-in `Ctrl+C` copy; with Advanced Mod Descriptions enabled,
item copies include the affix headers, tiers, and roll ranges.

## Hotkeys

Hotkeys live in `config.toml` and can be edited in the UI Settings tab or
supplied to CLI commands with `--config`:

```toml
[hotkeys]
start = "F9"
stop = "F12"
calibrate = "F8"
```

Defaults are used when the file is absent. Start is a UI-only global shortcut;
stop and calibrate apply to both CLI and UI sessions. Item and currency text is
read with the game's built-in `Ctrl+C` copy. A missing or invalid config aborts
before any click.

## Commands

```
poe craft doctor
poe craft calibrate --list
poe craft run --plan plans\es-boots-alt.toml --dry-run --item-at-cursor
poe craft run --plan plans\es-boots-alt.toml --once --item-at-cursor
poe craft run --plan plans\es-boots-alt.toml --max-steps 1000
poe-ui
```

`poe-ui` is the desktop shell; it exposes the same calibration, inspection,
plan, simulation, and run operations with live session events and a Stop button.

Real runs start immediately. The CLI and UI bring Path of Exile to the
foreground automatically. Dry runs do the same before reading the item. If
Windows blocks the focus change, focus the game manually and retry.

`--dry-run` reads the current item, evaluates the goal, and prints the next
action without clicking. It only requires the item slot calibration.

Useful flags:

- `--delays delays.toml` selects a Gaussian delay profile; built-in defaults
  are used when the file is absent.
- `--max-seconds` and `--max-cost` bound a run.
- `--no-currency-verify` disables stack-count checks; item text, tab-source
  names, and empty tab slots are still verified, but this is less safe.
- `--no-hold-currency` re-picks the currency for every use instead of holding
  Shift.
- `--item-at-cursor` focuses the game and captures the hovered item with the
  calibrate hotkey; without it a legacy calibrated `item` point is used.
- `--json` prints the final session report as JSON.

## Currency interaction

By default the tool uses the Shift technique:

1. Reads the currency stack and right-clicks it.
2. Holds Shift so the same stack stays on the cursor.
3. Left-clicks the item once per use, reading and verifying the item after each
   click while Shift remains held.
4. Releases Shift on goal/stop/error so the remaining stack returns to its slot.
5. Re-reads the currency count after release and reports any mismatch.

No extra click is sent to the currency slot after applying. Clicking it again
would pick the remaining stack back up and leave it attached to the cursor.
Use `--no-hold-currency` to fall back to re-picking the currency for every use.
Validate the interaction with `--once` before a long run.

## Random delays

One delay profile controls the pause between client actions:

- after picking up the currency and before clicking the item;
- between consecutive applications of the held currency.

Copy `delays.example.toml` to `delays.toml` and pass it with
`--delays delays.toml`. The default is:

```toml
post_click_ms = 150

[action]
mean_ms = 60
deviation_ms = 10
```

Delay samples are Gaussian and clamped to `mean_ms - deviation_ms` ..
`mean_ms + deviation_ms`, so 60ms with 10ms deviation stays within 50-70ms.
Set `deviation_ms = 0` for a fixed delay. `post_click_ms` is the wait after
clicking the item before reading it back; lower is faster but too low may read
the item before the game applies the currency.
`delays.toml` is local and git-ignored; the example file is tracked.

Small fixed settle times remain around mouse movement, button down/up, key
presses, and clipboard polling; they are not part of the between-action delay.

## Emergency stop and failure behavior

- The configured stop hotkey cancels the session (F12 by default).
- Losing game focus aborts.
- Missing calibration aborts before any click.
- A missing currency, unchanged currency count, unreadable item, changed item
  identity, or repeated unchanged fingerprint aborts.
- The tool never retries a failed currency application blindly; it stops so the
  item/cursor state can be inspected manually.

## Known limits

- Panel detection is template matching, not OCR. It tolerates small shifts,
  blur, and scale drift, but a resolution/UI-scale change or game patch can
  invalidate templates; recalibrate when the doctor reports a size mismatch.
- Tab navigation is template-guided with bounded scroll retries. The vertical
  strip's hide/show button is not automated; keep at least one strip visible.
- `--item-at-cursor` captures the hovered item with the calibrate hotkey. The
  fixed `item` point remains as a fallback for scripted runs.
- There is no cursor-item guard. If a click is missed while a stack is held,
  the stop hotkey or a session abort releases Shift; inspect the cursor before
  retrying.
- Only normal, magic, and rare items are accepted.
- Only the Phase 2 action set is implemented: transmute, alt, aug, regal,
  alchemy, scouring, and chaos. Essence, fossil, bench, eldritch, and veiled
  actions are future work.
- The game process must be discoverable as a PoE1 `PathOfExile*.exe`; launcher
  and Path of Exile 2 windows are rejected. Run the tool at the same privilege
  level as the game.
- The process is system-DPI aware, not per-monitor. Multi-monitor setups with
  different scaling factors may need re-calibration or a single-scale display.
- Hotkey polling and SendInput are global. Automation is a game Terms of
  Service and ban risk.
- Logs contain raw item text; `/logs/` is ignored by git.
