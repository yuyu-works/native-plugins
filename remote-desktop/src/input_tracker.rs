//! Platform-independent keyboard & mouse input state machine, over the keys of Windows or macOS
//! ([`KeyLayout`]).
//!
//! Tracks every synthetic key, modifier, and mouse button pressed by a remote viewer session so
//! that:
//! - Modifier keys (`ControlLeft/Right`, `ShiftLeft/Right`, `AltLeft/Right`, `MetaLeft/Right`)
//!   always emit symmetric Down/Up pairs with identical `(vk, extended)` flags (no double
//!   injection of `VK_CONTROL` + `VK_LWIN`, no phantom stuck left modifiers on `Up`).
//! - Smart primary modifier mapping (`Meta` -> `Ctrl` when `map_primary_modifier` is enabled)
//!   releases the exact `WindowsKeySpec` that was pressed even if `modifiers` is empty on `Up`
//!   or `map_primary_modifier` changes mid-hold.
//! - Implicit modifiers synthesized from `event.modifiers` (when a client held a modifier prior
//!   to focus, or during `AltGr` combos) are automatically released as soon as the non-modifier
//!   key lifts or the modifier disappears from subsequent events.
//! - Stale modifiers whose `keyup` was dropped by the viewer OS (`Alt+Tab`, `Cmd+Tab`, `Win+D`,
//!   `Cmd+W`, or window blur) are automatically reconciled on the next key or mouse event, before
//!   Unicode `Text` injection, and immediately on disconnect / `View` mode / pause / explicit
//!   `input.releaseAll` / shutdown.

#![allow(dead_code)]

use crate::keymap::{
    modifier_to_windows_spec, resolve_windows_key_spec, w3c_code_modifier_key,
    windows_modifier_specs, windows_vk_modifier_family, WindowsKeySpec, WindowsModifierFamily,
};
use rd_protocol::{KeyAction, ModifierKey, MouseButton, MouseButtonAction};
use std::collections::HashMap;
use std::hash::Hash;
use std::time::{Duration, Instant};

/// The keys of one operating system, for [`InputTracker`].
pub trait KeyLayout {
    /// How the system names a key.
    type Key: Copy + Ord + Hash;

    /// The modifier of the system's own shortcuts. While a viewer holds it, the smart modifier map
    /// leaves the other system's one as it is.
    const SHORTCUT: ModifierKey;

    /// The key for a W3C `KeyboardEvent.code`.
    fn resolve(
        code: &str,
        modifiers: &[ModifierKey],
        map_primary_modifier: bool,
        shortcut_held: bool,
    ) -> Option<Self::Key>;

    /// The key pressed for a modifier that comes without a key of its own.
    fn modifier(
        modifier: ModifierKey,
        map_primary_modifier: bool,
        shortcut_held: bool,
    ) -> Self::Key;

    /// The keys pressed for all of `modifiers`, each once.
    fn modifiers(modifiers: &[ModifierKey], map_primary_modifier: bool) -> Vec<Self::Key>;

    /// Which modifier `key` is, if it is one: `Shift`, `Ctrl`, `Alt` or `Meta`.
    fn family(key: Self::Key) -> Option<ModifierKey>;
}

/// The keys of Windows, by virtual-key code.
#[derive(Debug)]
pub struct WindowsKeys;

impl KeyLayout for WindowsKeys {
    type Key = WindowsKeySpec;

    const SHORTCUT: ModifierKey = ModifierKey::Ctrl;

    fn resolve(
        code: &str,
        modifiers: &[ModifierKey],
        map_primary_modifier: bool,
        shortcut_held: bool,
    ) -> Option<WindowsKeySpec> {
        resolve_windows_key_spec(code, modifiers, map_primary_modifier, shortcut_held)
    }

    fn modifier(
        modifier: ModifierKey,
        map_primary_modifier: bool,
        shortcut_held: bool,
    ) -> WindowsKeySpec {
        modifier_to_windows_spec(modifier, map_primary_modifier, shortcut_held)
    }

    fn modifiers(modifiers: &[ModifierKey], map_primary_modifier: bool) -> Vec<WindowsKeySpec> {
        windows_modifier_specs(modifiers, map_primary_modifier)
    }

    fn family(key: WindowsKeySpec) -> Option<ModifierKey> {
        windows_vk_modifier_family(key.vk).map(|family| match family {
            WindowsModifierFamily::Shift => ModifierKey::Shift,
            WindowsModifierFamily::Ctrl => ModifierKey::Ctrl,
            WindowsModifierFamily::Alt => ModifierKey::Alt,
            WindowsModifierFamily::Win => ModifierKey::Meta,
        })
    }
}

/// A single low-level keyboard event produced by [`InputTracker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent<K> {
    pub spec: K,
    pub is_up: bool,
}

impl<K> KeyEvent<K> {
    #[inline]
    pub const fn down(spec: K) -> Self {
        Self { spec, is_up: false }
    }

    #[inline]
    pub const fn up(spec: K) -> Self {
        Self { spec, is_up: true }
    }
}

/// A Windows keyboard event (`SendInput` `INPUT_KEYBOARD`).
pub type WinKeyEvent = KeyEvent<WindowsKeySpec>;
/// The tracker for Windows.
pub type WindowsInputTracker = InputTracker<WindowsKeys>;

/// Planned key transitions surrounding a `MouseButton` event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MouseButtonKeyPlan<K> {
    /// Key events to inject BEFORE the mouse move/button action (stale modifier releases +
    /// temporary modifier downs not already held).
    pub pre_keys: Vec<KeyEvent<K>>,
    /// Key events to inject AFTER the mouse button action (releasing only the temporary
    /// modifiers pressed in `pre_keys`, never disturbing modifiers actively held via `Key`).
    pub post_keys: Vec<KeyEvent<K>>,
}

/// Result of [`InputTracker::release_all`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAllPlan<K> {
    pub key_ups: Vec<KeyEvent<K>>,
    pub mouse_ups: Vec<MouseButton>,
}

impl<K> ReleaseAllPlan<K> {
    pub fn is_empty(&self) -> bool {
        self.key_ups.is_empty() && self.mouse_ups.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TrackedCode<K> {
    spec: K,
    modifier_key: Option<ModifierKey>,
    /// True when the `Down` event that pressed this modifier reported the modifier itself in
    /// `event.modifiers` (true for browser/desktop viewer `keydown` events), allowing safe stale
    /// reconciliation if the OS later swallows `keyup` during a window switch or blur.
    reported_in_modifiers: bool,
}

#[derive(Debug, Default)]
struct WheelAxis {
    last: Option<Instant>,
    negative: bool,
    remainder: f64,
}

impl WheelAxis {
    fn advance(&mut self, delta: f64, now: Instant) -> i32 {
        if delta == 0.0 {
            return 0;
        }
        // Rounding can leave a remainder opposite to the direction of travel.
        // Compare the incoming direction with the last actual delta instead.
        let negative = delta.is_sign_negative();
        if self.negative != negative
            || self
                .last
                .is_some_and(|last| now.duration_since(last) >= Duration::from_millis(200))
        {
            self.remainder = 0.0;
        }
        self.last = Some(now);
        self.negative = negative;
        let total = (delta + self.remainder).clamp(i32::MIN as f64, i32::MAX as f64);
        let whole = total.round();
        self.remainder = total - whole;
        whole as i32
    }
}

/// Stateful per-host input tracker guaranteeing symmetric press/release of every synthetic key and
/// mouse button.
#[derive(Debug)]
pub struct InputTracker<L: KeyLayout> {
    pressed_codes: HashMap<String, TrackedCode<L::Key>>,
    implicit_mods: Vec<(ModifierKey, L::Key)>,
    held_vk_counts: HashMap<L::Key, u32>,
    held_mouse_buttons: Vec<MouseButton>,
    wheel_x: WheelAxis,
    wheel_y: WheelAxis,
}

impl<L: KeyLayout> Default for InputTracker<L> {
    fn default() -> Self {
        Self {
            pressed_codes: HashMap::new(),
            implicit_mods: Vec::new(),
            held_vk_counts: HashMap::new(),
            held_mouse_buttons: Vec::new(),
            wheel_x: WheelAxis::default(),
            wheel_y: WheelAxis::default(),
        }
    }
}

impl<L: KeyLayout> InputTracker<L> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns true if any synthetic key, modifier, or mouse button is currently tracked as held.
    pub fn has_held_inputs(&self) -> bool {
        !self.held_vk_counts.is_empty() || !self.held_mouse_buttons.is_empty()
    }

    /// Returns a sorted snapshot of all currently held keys (useful for diagnostics and tests).
    pub fn held_keys(&self) -> Vec<L::Key> {
        let mut keys: Vec<L::Key> = self.held_vk_counts.keys().copied().collect();
        keys.sort();
        keys
    }

    /// The mouse button pressed last of those still held.
    pub fn held_mouse_button(&self) -> Option<MouseButton> {
        self.held_mouse_buttons.last().copied()
    }

    /// Accumulate after converting to native units so both axes retain sub-unit movement.
    pub fn plan_wheel(&mut self, dx: f64, dy: f64, now: Instant) -> (i32, i32) {
        (self.wheel_x.advance(dx, now), self.wheel_y.advance(dy, now))
    }

    fn has_modifier_family(&self, family: ModifierKey) -> bool {
        self.held_vk_counts
            .keys()
            .any(|&spec| L::family(spec) == Some(family))
    }

    fn has_explicit_shortcut_held(&self) -> bool {
        self.pressed_codes
            .values()
            .any(|t| t.modifier_key == Some(L::SHORTCUT))
    }

    fn has_non_modifier_code_held(&self) -> bool {
        self.pressed_codes.values().any(|t| t.modifier_key.is_none())
    }

    fn acquire_vk(&mut self, spec: L::Key, ops: &mut Vec<KeyEvent<L::Key>>) {
        let entry = self.held_vk_counts.entry(spec).or_insert(0);
        if *entry == 0 {
            ops.push(KeyEvent::down(spec));
        }
        *entry += 1;
    }

    fn release_vk(&mut self, spec: L::Key, ops: &mut Vec<KeyEvent<L::Key>>) {
        if let Some(count) = self.held_vk_counts.get_mut(&spec) {
            if *count <= 1 {
                self.held_vk_counts.remove(&spec);
                ops.push(KeyEvent::up(spec));
            } else {
                *count -= 1;
            }
        }
    }

    fn modifier_present_in_list(modifiers: &[ModifierKey], kind: ModifierKey) -> bool {
        match kind {
            ModifierKey::Ctrl => {
                modifiers.contains(&ModifierKey::Ctrl) || modifiers.contains(&ModifierKey::Primary)
            }
            ModifierKey::Primary => {
                modifiers.contains(&ModifierKey::Primary) || modifiers.contains(&ModifierKey::Ctrl)
            }
            other => modifiers.contains(&other),
        }
    }

    /// Releases any tracked modifier whose `keyup` was missed by the client (e.g., `Alt+Tab`,
    /// `Cmd+Tab`, `Cmd+W`, or window blur) whenever a newer browser event reports that modifier
    /// is no longer held.
    fn reconcile_stale_modifiers(
        &mut self,
        modifiers: &[ModifierKey],
        exclude_code: Option<&str>,
        ops: &mut Vec<KeyEvent<L::Key>>,
    ) {
        let mut stale_codes: Vec<String> = self
            .pressed_codes
            .iter()
            .filter_map(|(code, tracked)| {
                if exclude_code == Some(code.as_str()) {
                    return None;
                }
                if !tracked.reported_in_modifiers {
                    return None;
                }
                let mod_key = tracked.modifier_key?;
                if !Self::modifier_present_in_list(modifiers, mod_key) {
                    Some(code.clone())
                } else {
                    None
                }
            })
            .collect();
        stale_codes.sort();

        for code in stale_codes {
            if let Some(tracked) = self.pressed_codes.remove(&code) {
                self.release_vk(tracked.spec, ops);
            }
        }

        let mut retained = Vec::with_capacity(self.implicit_mods.len());
        let implicit = std::mem::take(&mut self.implicit_mods);
        for (mod_key, spec) in implicit {
            if Self::modifier_present_in_list(modifiers, mod_key) {
                retained.push((mod_key, spec));
            } else {
                self.release_vk(spec, ops);
            }
        }
        self.implicit_mods = retained;
    }

    fn release_all_implicit_mods(&mut self, ops: &mut Vec<KeyEvent<L::Key>>) {
        let implicit = std::mem::take(&mut self.implicit_mods);
        for (_, spec) in implicit.into_iter().rev() {
            self.release_vk(spec, ops);
        }
    }

    /// Plans low-level key events for a `RemoteDesktopInputEvent::Key`.
    pub fn plan_key(
        &mut self,
        code: &str,
        action: KeyAction,
        modifiers: &[ModifierKey],
        map_primary_modifier: bool,
    ) -> Vec<KeyEvent<L::Key>> {
        let mut ops = Vec::new();
        let self_mod = w3c_code_modifier_key(code);

        match action {
            KeyAction::Down => {
                self.reconcile_stale_modifiers(modifiers, Some(code), &mut ops);

                if let Some(&existing) = self.pressed_codes.get(code) {
                    // Suppress OS key-repeat for already-held modifier keys (prevents duplicate
                    // modifier downs and refcount inflation); allow repeat for regular keys.
                    if existing.modifier_key.is_none() {
                        ops.push(KeyEvent::down(existing.spec));
                    }
                    return ops;
                }

                let shortcut_held = self.has_explicit_shortcut_held();
                let Some(spec) = L::resolve(code, modifiers, map_primary_modifier, shortcut_held)
                else {
                    return ops;
                };

                if let Some(mod_key) = self_mod {
                    // Standalone modifier key: press ONLY its own resolved spec (never inject
                    // `event.modifiers` on top of it, preventing `MetaLeft` from injecting both
                    // `VK_CONTROL` and `VK_LWIN` or `AltRight` from leaking `VK_LCONTROL`).
                    let reported_in_modifiers = Self::modifier_present_in_list(modifiers, mod_key);
                    self.pressed_codes.insert(
                        code.to_string(),
                        TrackedCode {
                            spec,
                            modifier_key: Some(mod_key),
                            reported_in_modifiers,
                        },
                    );
                    self.acquire_vk(spec, &mut ops);
                } else {
                    // Non-modifier key: synthesize any modifier reported in `event.modifiers`
                    // that is not already covered by an active physical modifier key, tracking
                    // it in `implicit_mods` so it is guaranteed to be released on key-up.
                    let shortcut_held = shortcut_held || modifiers.contains(&L::SHORTCUT);
                    for &m in modifiers {
                        let mod_spec = L::modifier(m, map_primary_modifier, shortcut_held);
                        let family = L::family(mod_spec);
                        let already_held = family
                            .map(|f| self.has_modifier_family(f))
                            .unwrap_or(false);
                        if !already_held {
                            self.implicit_mods.push((m, mod_spec));
                            self.acquire_vk(mod_spec, &mut ops);
                        }
                    }

                    self.pressed_codes.insert(
                        code.to_string(),
                        TrackedCode {
                            spec,
                            modifier_key: None,
                            reported_in_modifiers: false,
                        },
                    );
                    self.acquire_vk(spec, &mut ops);
                }
            }
            KeyAction::Up => {
                if let Some(tracked) = self.pressed_codes.remove(code) {
                    // Always release the EXACT key that was pressed for `code`, even
                    // if `map_primary_modifier` changed or `modifiers` is empty on `keyup`.
                    self.release_vk(tracked.spec, &mut ops);
                } else if let Some(mod_key) = self_mod {
                    // If a modifier was held implicitly (pressed before viewer gained focus) and
                    // is now explicitly released, clear that implicit hold cleanly.
                    let mut retained = Vec::with_capacity(self.implicit_mods.len());
                    let implicit = std::mem::take(&mut self.implicit_mods);
                    for (m, spec) in implicit {
                        if m == mod_key {
                            self.release_vk(spec, &mut ops);
                        } else {
                            retained.push((m, spec));
                        }
                    }
                    self.implicit_mods = retained;
                }

                self.reconcile_stale_modifiers(modifiers, None, &mut ops);

                // Once no non-modifier keys remain pressed, release any temporary implicit
                // modifiers so they can never outlive the chord that synthesized them.
                if !self.has_non_modifier_code_held() {
                    self.release_all_implicit_mods(&mut ops);
                }
            }
            KeyAction::Press => {
                // Atomic press+release (typically programmatic shortcuts): synthesize only
                // modifiers that are neither the key itself nor already held, then release them
                // symmetrically in reverse order.
                let shortcut_held = self.has_explicit_shortcut_held();
                let Some(spec) = L::resolve(code, modifiers, map_primary_modifier, shortcut_held)
                else {
                    return ops;
                };
                let self_family = L::family(spec);
                let mut temp_mods = Vec::new();
                for mod_spec in L::modifiers(modifiers, map_primary_modifier) {
                    let family = L::family(mod_spec);
                    if self_family.is_some() && family == self_family {
                        continue;
                    }
                    let already_held = family
                        .map(|f| self.has_modifier_family(f))
                        .unwrap_or(false);
                    if !already_held && !temp_mods.contains(&mod_spec) {
                        temp_mods.push(mod_spec);
                    }
                }

                for &m in &temp_mods {
                    ops.push(KeyEvent::down(m));
                }
                ops.push(KeyEvent::down(spec));
                ops.push(KeyEvent::up(spec));
                for &m in temp_mods.iter().rev() {
                    ops.push(KeyEvent::up(m));
                }
            }
        }

        ops
    }

    /// Plans modifier reconciliation/wrapping and tracks mouse button state for a
    /// `RemoteDesktopInputEvent::MouseButton`.
    pub fn plan_mouse_button(
        &mut self,
        button: MouseButton,
        action: MouseButtonAction,
        modifiers: &[ModifierKey],
        map_primary_modifier: bool,
    ) -> MouseButtonKeyPlan<L::Key> {
        let mut plan = MouseButtonKeyPlan {
            pre_keys: Vec::new(),
            post_keys: Vec::new(),
        };

        // Clicking back into the viewer with `modifiers: []` immediately heals any stale
        // modifier whose `keyup` was missed while unfocused.
        self.reconcile_stale_modifiers(modifiers, None, &mut plan.pre_keys);

        let mut temp_mods = Vec::new();
        for mod_spec in L::modifiers(modifiers, map_primary_modifier) {
            let family = L::family(mod_spec);
            let already_held = family
                .map(|f| self.has_modifier_family(f))
                .unwrap_or(false);
            if !already_held && !temp_mods.contains(&mod_spec) {
                temp_mods.push(mod_spec);
            }
        }

        for &m in &temp_mods {
            plan.pre_keys.push(KeyEvent::down(m));
        }
        for &m in temp_mods.iter().rev() {
            plan.post_keys.push(KeyEvent::up(m));
        }

        match action {
            MouseButtonAction::Down => {
                if !self.held_mouse_buttons.contains(&button) {
                    self.held_mouse_buttons.push(button);
                }
            }
            MouseButtonAction::Up | MouseButtonAction::Click | MouseButtonAction::DoubleClick => {
                self.held_mouse_buttons.retain(|&b| b != button);
            }
        }

        plan
    }

    /// Releases any currently held `Ctrl`, `Alt`, or `Win` / `Command` modifiers before injecting
    /// Unicode text. This prevents `Cmd+V` / `Ctrl+V` clipboard pastes (when the viewer
    /// sent `MetaLeft`/`ControlLeft` `Down` before handling native paste as `Text`) from either
    /// interfering with text injection or stranding the modifier if focus shifts.
    pub fn plan_before_text(&mut self) -> Vec<KeyEvent<L::Key>> {
        let mut ops = Vec::new();
        let mut to_release: Vec<String> = self
            .pressed_codes
            .iter()
            .filter_map(|(code, tracked)| {
                let family = L::family(tracked.spec)?;
                if family != ModifierKey::Shift {
                    Some(code.clone())
                } else {
                    None
                }
            })
            .collect();
        to_release.sort();

        for code in to_release {
            if let Some(tracked) = self.pressed_codes.remove(&code) {
                self.release_vk(tracked.spec, &mut ops);
            }
        }

        let mut retained = Vec::with_capacity(self.implicit_mods.len());
        let implicit = std::mem::take(&mut self.implicit_mods);
        for (m, spec) in implicit {
            if L::family(spec) == Some(ModifierKey::Shift) {
                retained.push((m, spec));
            } else {
                self.release_vk(spec, &mut ops);
            }
        }
        self.implicit_mods = retained;

        ops
    }

    /// Releases EVERY currently held key, modifier, and mouse button cleanly and resets tracking
    /// state. Idempotent: calling twice produces an empty plan on the second call.
    pub fn release_all(&mut self) -> ReleaseAllPlan<L::Key> {
        let mut non_mod_specs = Vec::new();
        let mut mod_specs = Vec::new();

        for &spec in self.held_vk_counts.keys() {
            if L::family(spec).is_some() {
                mod_specs.push(spec);
            } else {
                non_mod_specs.push(spec);
            }
        }
        non_mod_specs.sort();
        mod_specs.sort();

        let mut key_ups = Vec::with_capacity(non_mod_specs.len() + mod_specs.len());
        for spec in non_mod_specs {
            key_ups.push(KeyEvent::up(spec));
        }
        for spec in mod_specs {
            key_ups.push(KeyEvent::up(spec));
        }

        let mouse_ups: Vec<MouseButton> = self.held_mouse_buttons.drain(..).rev().collect();

        self.pressed_codes.clear();
        self.implicit_mods.clear();
        self.held_vk_counts.clear();
        self.wheel_x = WheelAxis::default();
        self.wheel_y = WheelAxis::default();

        ReleaseAllPlan { key_ups, mouse_ups }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::{
        VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN,
    };

    const LCTRL: WindowsKeySpec = WindowsKeySpec { vk: VK_LCONTROL, extended: false };
    const RCTRL: WindowsKeySpec = WindowsKeySpec { vk: VK_RCONTROL, extended: true };
    const LALT: WindowsKeySpec = WindowsKeySpec { vk: VK_LMENU, extended: false };
    const RALT: WindowsKeySpec = WindowsKeySpec { vk: VK_RMENU, extended: true };
    const LSHIFT: WindowsKeySpec = WindowsKeySpec { vk: VK_LSHIFT, extended: false };
    const RSHIFT: WindowsKeySpec = WindowsKeySpec { vk: VK_RSHIFT, extended: false };
    const LWIN: WindowsKeySpec = WindowsKeySpec { vk: VK_LWIN, extended: true };
    const RWIN: WindowsKeySpec = WindowsKeySpec { vk: VK_RWIN, extended: true };
    const KEY_C: WindowsKeySpec = WindowsKeySpec { vk: b'C' as u16, extended: false };
    const KEY_V: WindowsKeySpec = WindowsKeySpec { vk: b'V' as u16, extended: false };
    const KEY_A: WindowsKeySpec = WindowsKeySpec { vk: b'A' as u16, extended: false };
    const KEY_Q: WindowsKeySpec = WindowsKeySpec { vk: b'Q' as u16, extended: false };

    #[test]
    fn side_buttons_drag_and_release_in_reverse_order() {
        use MouseButton::{Back, Forward};
        let mut tracker = WindowsInputTracker::new();
        for button in [Back, Forward] {
            tracker.plan_mouse_button(button, MouseButtonAction::Down, &[], false);
            assert_eq!(tracker.held_mouse_button(), Some(button));
        }
        assert_eq!(tracker.release_all().mouse_ups, [Forward, Back]);
        assert_eq!(tracker.held_mouse_button(), None);
        assert!(tracker.release_all().is_empty());
    }

    #[test]
    fn wheel_carries_fractions_separately_until_a_pause_reversal_or_release() {
        let mut tracker = WindowsInputTracker::new();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        assert_eq!(tracker.plan_wheel(0.25, -0.25, at(0)), (0, 0));
        assert_eq!(tracker.plan_wheel(0.0, -0.75, at(100)), (0, -1));
        assert_eq!(tracker.plan_wheel(0.75, 0.0, at(199)), (1, 0));

        assert_eq!(tracker.plan_wheel(0.25, -0.25, at(200)), (0, 0));
        assert_eq!(tracker.plan_wheel(-0.25, -0.25, at(210)), (0, -1));
        assert_eq!(tracker.plan_wheel(-0.375, -0.5, at(220)), (-1, 0));
        assert_eq!(tracker.plan_wheel(0.25, 0.25, at(230)), (0, 0));
        assert_eq!(tracker.plan_wheel(0.375, 0.375, at(430)), (0, 0));
        tracker.release_all();
        assert_eq!(tracker.plan_wheel(0.25, 0.25, at(440)), (0, 0));
    }

    #[test]
    fn tiny_wheel_deltas_add_up_without_bias_after_rounding() {
        let mut tracker = WindowsInputTracker::new();
        let now = Instant::now();
        let mut sum = (0, 0);
        for _ in 0..200 {
            let (x, y) = tracker.plan_wheel(0.005, -0.625, now);
            sum.0 += x;
            sum.1 += y;
        }
        assert_eq!(sum, (1, -125));
    }

    #[test]
    fn meta_left_smart_mapping_press_and_release_never_sticks_ctrl_or_win() {
        // Regression test for KettuAI/Kettu#6069:
        // Pressing MetaLeft (Cmd on macOS) with `map_primary_modifier = true` previously injected
        // BOTH VK_CONTROL and VK_LWIN on Down, and only released VK_LWIN on Up (because DOM
        // keyup reports empty `modifiers: []`), leaving VK_LCONTROL permanently stuck!
        let mut tracker = WindowsInputTracker::new();

        let down = tracker.plan_key("MetaLeft", KeyAction::Down, &[ModifierKey::Meta], true);
        assert_eq!(down, vec![WinKeyEvent::down(LCTRL)]);

        let c_down = tracker.plan_key("KeyC", KeyAction::Down, &[ModifierKey::Meta], true);
        assert_eq!(c_down, vec![WinKeyEvent::down(KEY_C)]);

        let c_up = tracker.plan_key("KeyC", KeyAction::Up, &[ModifierKey::Meta], true);
        assert_eq!(c_up, vec![WinKeyEvent::up(KEY_C)]);

        // Ctrl stays held so a follow-up Cmd+V works without re-pressing Ctrl.
        let v_down = tracker.plan_key("KeyV", KeyAction::Down, &[ModifierKey::Meta], true);
        assert_eq!(v_down, vec![WinKeyEvent::down(KEY_V)]);

        let v_up = tracker.plan_key("KeyV", KeyAction::Up, &[ModifierKey::Meta], true);
        assert_eq!(v_up, vec![WinKeyEvent::up(KEY_V)]);

        // Browser keyup for MetaLeft sends empty `modifiers: []` -> releases LCTRL symmetrically.
        let up = tracker.plan_key("MetaLeft", KeyAction::Up, &[], true);
        assert_eq!(up, vec![WinKeyEvent::up(LCTRL)]);
        assert!(!tracker.has_held_inputs());
    }

    #[test]
    fn meta_left_without_primary_mapping_uses_extended_lwin_symmetrically() {
        let mut tracker = WindowsInputTracker::new();

        let down = tracker.plan_key("MetaLeft", KeyAction::Down, &[ModifierKey::Meta], false);
        assert_eq!(down, vec![WinKeyEvent::down(LWIN)]);

        // Auto-repeat while holding Win must not emit duplicate downs or leak refcounts.
        let repeat = tracker.plan_key("MetaLeft", KeyAction::Down, &[ModifierKey::Meta], false);
        assert!(repeat.is_empty());

        let up = tracker.plan_key("MetaLeft", KeyAction::Up, &[], false);
        assert_eq!(up, vec![WinKeyEvent::up(LWIN)]);
        assert!(!tracker.has_held_inputs());
    }

    #[test]
    fn left_and_right_modifiers_preserve_extended_flags_symmetrically() {
        let mut tracker = WindowsInputTracker::new();
        let cases = [
            ("ControlLeft", ModifierKey::Ctrl, LCTRL),
            ("ControlRight", ModifierKey::Ctrl, RCTRL),
            ("AltLeft", ModifierKey::Alt, LALT),
            ("AltRight", ModifierKey::Alt, RALT),
            ("ShiftLeft", ModifierKey::Shift, LSHIFT),
            ("ShiftRight", ModifierKey::Shift, RSHIFT),
            ("MetaLeft", ModifierKey::Meta, LWIN),
            ("MetaRight", ModifierKey::Meta, RWIN),
        ];

        for (code, mod_key, expected) in cases {
            let down = tracker.plan_key(code, KeyAction::Down, &[mod_key], false);
            assert_eq!(down, vec![WinKeyEvent::down(expected)], "down for {code}");

            // Pressing a letter while holding a right-side modifier must NOT inject the left-side
            // sibling modifier!
            let a_down = tracker.plan_key("KeyA", KeyAction::Down, &[mod_key], false);
            assert_eq!(a_down, vec![WinKeyEvent::down(KEY_A)], "KeyA down under {code}");
            let a_up = tracker.plan_key("KeyA", KeyAction::Up, &[mod_key], false);
            assert_eq!(a_up, vec![WinKeyEvent::up(KEY_A)], "KeyA up under {code}");

            let up = tracker.plan_key(code, KeyAction::Up, &[], false);
            assert_eq!(up, vec![WinKeyEvent::up(expected)], "up for {code}");
            assert!(!tracker.has_held_inputs(), "nothing held after {code}");
        }
    }

    #[test]
    fn ctrl_plus_meta_held_together_releases_both_cleanly() {
        let mut tracker = WindowsInputTracker::new();

        assert_eq!(
            tracker.plan_key("ControlLeft", KeyAction::Down, &[ModifierKey::Ctrl], true),
            vec![WinKeyEvent::down(LCTRL)]
        );
        // With Ctrl explicitly held, MetaLeft resolves to VK_LWIN (extended) even with smart map on.
        assert_eq!(
            tracker.plan_key(
                "MetaLeft",
                KeyAction::Down,
                &[ModifierKey::Ctrl, ModifierKey::Meta],
                true
            ),
            vec![WinKeyEvent::down(LWIN)]
        );
        // Even if map_primary_modifier flips mid-hold, releasing MetaLeft releases exact LWIN.
        assert_eq!(
            tracker.plan_key("MetaLeft", KeyAction::Up, &[ModifierKey::Ctrl], false),
            vec![WinKeyEvent::up(LWIN)]
        );
        assert_eq!(
            tracker.plan_key("ControlLeft", KeyAction::Up, &[], false),
            vec![WinKeyEvent::up(LCTRL)]
        );
        assert!(!tracker.has_held_inputs());
    }

    #[test]
    fn altgr_ctrl_alt_combo_never_leaks_ctrl_or_alt() {
        let mut tracker = WindowsInputTracker::new();

        // On European layouts, AltGr sends AltRight with [Ctrl, Alt].
        let gr_down = tracker.plan_key(
            "AltRight",
            KeyAction::Down,
            &[ModifierKey::Ctrl, ModifierKey::Alt],
            true,
        );
        assert_eq!(gr_down, vec![WinKeyEvent::down(RALT)]);

        let q_down = tracker.plan_key(
            "KeyQ",
            KeyAction::Down,
            &[ModifierKey::Ctrl, ModifierKey::Alt],
            true,
        );
        assert_eq!(q_down, vec![WinKeyEvent::down(LCTRL), WinKeyEvent::down(KEY_Q)]);

        // Lifting KeyQ immediately releases the implicit LCTRL while RALT remains held.
        let q_up = tracker.plan_key(
            "KeyQ",
            KeyAction::Up,
            &[ModifierKey::Ctrl, ModifierKey::Alt],
            true,
        );
        assert_eq!(q_up, vec![WinKeyEvent::up(KEY_Q), WinKeyEvent::up(LCTRL)]);

        let gr_up = tracker.plan_key("AltRight", KeyAction::Up, &[], true);
        assert_eq!(gr_up, vec![WinKeyEvent::up(RALT)]);
        assert!(!tracker.has_held_inputs());
    }

    #[test]
    fn dropped_modifier_keyup_heals_on_next_key_click_text_and_release_all() {
        // 1. Heal on next regular key after missed Alt+Tab / Cmd+Tab keyup.
        let mut tracker = WindowsInputTracker::new();
        tracker.plan_key("AltLeft", KeyAction::Down, &[ModifierKey::Alt], true);
        tracker.plan_key("MetaLeft", KeyAction::Down, &[ModifierKey::Alt, ModifierKey::Meta], true);
        // Browser drops both keyups on window switch; next regular key arrives with modifiers=[].
        let ops = tracker.plan_key("KeyA", KeyAction::Down, &[], true);
        assert_eq!(
            ops,
            vec![
                WinKeyEvent::up(LALT),
                WinKeyEvent::up(LCTRL),
                WinKeyEvent::down(KEY_A),
            ]
        );
        tracker.plan_key("KeyA", KeyAction::Up, &[], true);
        assert!(!tracker.has_held_inputs());

        // 2. Heal on next mouse click with modifiers=[].
        tracker.plan_key("ControlLeft", KeyAction::Down, &[ModifierKey::Ctrl], true);
        let click_plan =
            tracker.plan_mouse_button(MouseButton::Left, MouseButtonAction::Click, &[], true);
        assert_eq!(click_plan.pre_keys, vec![WinKeyEvent::up(LCTRL)]);
        assert!(click_plan.post_keys.is_empty());
        assert!(!tracker.has_held_inputs());

        // 3. Heal on native paste (`Text`) after Cmd+V where viewer sent MetaLeft Down then Text.
        tracker.plan_key("MetaLeft", KeyAction::Down, &[ModifierKey::Meta], true);
        let pre_text = tracker.plan_before_text();
        assert_eq!(pre_text, vec![WinKeyEvent::up(LCTRL)]);
        assert!(!tracker.has_held_inputs());

        // 4. `release_all` releases held non-modifiers, modifiers, and mouse buttons cleanly.
        tracker.plan_key("ControlLeft", KeyAction::Down, &[ModifierKey::Ctrl], false);
        tracker.plan_key("MetaLeft", KeyAction::Down, &[ModifierKey::Ctrl, ModifierKey::Meta], false);
        tracker.plan_key("KeyC", KeyAction::Down, &[ModifierKey::Ctrl, ModifierKey::Meta], false);
        tracker.plan_mouse_button(
            MouseButton::Left,
            MouseButtonAction::Down,
            &[ModifierKey::Ctrl, ModifierKey::Meta],
            false,
        );
        assert!(tracker.has_held_inputs());

        let released = tracker.release_all();
        assert_eq!(
            released.key_ups,
            vec![
                WinKeyEvent::up(KEY_C),
                WinKeyEvent::up(LWIN),
                WinKeyEvent::up(LCTRL),
            ]
        );
        assert_eq!(released.mouse_ups, vec![MouseButton::Left]);
        assert!(!tracker.has_held_inputs());
        // Idempotent second call.
        assert!(tracker.release_all().is_empty());
    }

    #[test]
    fn mouse_click_respects_held_modifiers_and_wraps_ephemeral_modifiers_with_extended_flags() {
        let mut tracker = WindowsInputTracker::new();

        // When ShiftLeft is already held, Shift+Click does NOT prematurely release ShiftLeft!
        tracker.plan_key("ShiftLeft", KeyAction::Down, &[ModifierKey::Shift], false);
        let shift_click = tracker.plan_mouse_button(
            MouseButton::Left,
            MouseButtonAction::Down,
            &[ModifierKey::Shift],
            false,
        );
        assert!(shift_click.pre_keys.is_empty());
        assert!(shift_click.post_keys.is_empty());

        // Ephemeral Meta+Click (with map_primary=false) wraps with extended LWIN Down/Up cleanly.
        let win_click = tracker.plan_mouse_button(
            MouseButton::Left,
            MouseButtonAction::Click,
            &[ModifierKey::Shift, ModifierKey::Meta],
            false,
        );
        assert_eq!(win_click.pre_keys, vec![WinKeyEvent::down(LWIN)]);
        assert_eq!(win_click.post_keys, vec![WinKeyEvent::up(LWIN)]);
        assert_eq!(tracker.held_keys(), vec![LSHIFT]);

        tracker.plan_key("ShiftLeft", KeyAction::Up, &[], false);
        assert!(!tracker.has_held_inputs());
    }

    #[test]
    fn atomic_press_shortcut_is_symmetric_and_leaves_zero_held_state() {
        let mut tracker = WindowsInputTracker::new();

        let press_meta_c = tracker.plan_key("KeyC", KeyAction::Press, &[ModifierKey::Meta], true);
        assert_eq!(
            press_meta_c,
            vec![
                WinKeyEvent::down(LCTRL),
                WinKeyEvent::down(KEY_C),
                WinKeyEvent::up(KEY_C),
                WinKeyEvent::up(LCTRL),
            ]
        );
        assert!(!tracker.has_held_inputs());

        // Pressing a standalone modifier via `KeyAction::Press` must not double-press it.
        let press_win = tracker.plan_key("MetaLeft", KeyAction::Press, &[ModifierKey::Meta], false);
        assert_eq!(press_win, vec![WinKeyEvent::down(LWIN), WinKeyEvent::up(LWIN)]);
        assert!(!tracker.has_held_inputs());
    }
}
