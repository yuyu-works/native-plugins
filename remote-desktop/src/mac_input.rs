//! Which events a viewer's keys, clicks and text become on macOS.
//!
//! Windows works out a shortcut from the keys that are down. macOS reads it from the flags of each
//! event, and takes the flags of the last event posted, by anyone, for the modifiers still held. So
//! a shortcut presses its modifiers and lets go of them like a keyboard, and every event names what
//! is held at that moment, even when that is nothing.

#![allow(dead_code)]

use crate::input_tracker::{InputTracker, KeyEvent, KeyLayout};
use crate::keymap::{
    macos_key_flags, macos_modifier_family, w3c_code_to_macos_keycode, MAC_COMMAND_LEFT,
    MAC_COMMAND_RIGHT, MAC_CONTROL_LEFT, MAC_OPTION_LEFT, MAC_SHIFT_LEFT,
};
use rd_protocol::{KeyAction, ModifierKey, MouseButton, MouseButtonAction, ZoomPhase};
use std::time::Instant;

/// The keys of macOS, by `CGKeyCode`.
#[derive(Debug)]
pub struct MacKeys;

impl KeyLayout for MacKeys {
    type Key = u16;

    const SHORTCUT: ModifierKey = ModifierKey::Meta;

    fn resolve(
        code: &str,
        modifiers: &[ModifierKey],
        map_primary_modifier: bool,
        shortcut_held: bool,
    ) -> Option<u16> {
        if map_primary_modifier && !shortcut_held && !modifiers.contains(&ModifierKey::Meta) {
            match code {
                "ControlLeft" => return Some(MAC_COMMAND_LEFT),
                "ControlRight" => return Some(MAC_COMMAND_RIGHT),
                _ => {}
            }
        }
        w3c_code_to_macos_keycode(code)
    }

    fn modifier(modifier: ModifierKey, map_primary_modifier: bool, shortcut_held: bool) -> u16 {
        match modifier {
            ModifierKey::Meta => MAC_COMMAND_LEFT,
            ModifierKey::Primary if map_primary_modifier => MAC_COMMAND_LEFT,
            ModifierKey::Ctrl if map_primary_modifier && !shortcut_held => MAC_COMMAND_LEFT,
            ModifierKey::Primary | ModifierKey::Ctrl => MAC_CONTROL_LEFT,
            ModifierKey::Alt => MAC_OPTION_LEFT,
            ModifierKey::Shift => MAC_SHIFT_LEFT,
        }
    }

    fn modifiers(modifiers: &[ModifierKey], map_primary_modifier: bool) -> Vec<u16> {
        let shortcut_held = modifiers.contains(&ModifierKey::Meta);
        let mut keys = Vec::with_capacity(modifiers.len());
        for &modifier in modifiers {
            let key = Self::modifier(modifier, map_primary_modifier, shortcut_held);
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        keys
    }

    fn family(key: u16) -> Option<ModifierKey> {
        macos_modifier_family(key)
    }
}

/// One key event to post, with the `CGEventFlags` it carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MacKeyEvent {
    pub keycode: u16,
    pub is_up: bool,
    pub flags: u64,
}

/// The flags a click or a text carries, with the keys to post before and after it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MacPlan {
    pub before: Vec<MacKeyEvent>,
    pub flags: u64,
    pub after: Vec<MacKeyEvent>,
}

/// One `mouseButton` event to post.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MacClickPlan {
    pub keys: MacPlan,
    /// Which click in a row its press and its release are. A `DoubleClick` is the first and the
    /// second, whatever this says.
    pub click_state: u8,
}

/// What remote viewers hold on this Mac.
#[derive(Debug, Default)]
pub struct MacInput {
    tracker: InputTracker<MacKeys>,
    /// The modifier keys that are down after the events planned so far.
    modifiers: Vec<u16>,
    /// Which click in a row the buttons that are down were pressed as.
    pressed_as: Vec<(MouseButton, u8)>,
    zoom_active: bool,
}

impl MacInput {
    pub fn key(
        &mut self,
        code: &str,
        action: KeyAction,
        modifiers: &[ModifierKey],
        map_primary_modifier: bool,
    ) -> Vec<MacKeyEvent> {
        let events = self
            .tracker
            .plan_key(code, action, modifiers, map_primary_modifier);
        self.with_flags(events)
    }

    pub fn mouse_button(
        &mut self,
        button: MouseButton,
        action: MouseButtonAction,
        modifiers: &[ModifierKey],
        map_primary_modifier: bool,
        clicks: Option<u8>,
    ) -> MacClickPlan {
        let plan = self
            .tracker
            .plan_mouse_button(button, action, modifiers, map_primary_modifier);
        let before = self.with_flags(plan.pre_keys);
        let flags = self.held_flags();
        let after = self.with_flags(plan.post_keys);
        MacClickPlan {
            keys: MacPlan {
                before,
                flags,
                after,
            },
            click_state: self.click_state(button, action, clicks),
        }
    }

    /// macOS takes the count from the event and does not count itself. A release belongs to the
    /// press before it, so it repeats that count unless it brings its own.
    fn click_state(
        &mut self,
        button: MouseButton,
        action: MouseButtonAction,
        clicks: Option<u8>,
    ) -> u8 {
        let pressed_as = self
            .pressed_as
            .iter()
            .position(|(held, _)| *held == button)
            .map(|at| self.pressed_as.swap_remove(at).1);
        match action {
            MouseButtonAction::Down => {
                let state = clicks.unwrap_or(1);
                self.pressed_as.push((button, state));
                state
            }
            MouseButtonAction::Up => clicks.or(pressed_as).unwrap_or(1),
            MouseButtonAction::Click => clicks.unwrap_or(1),
            MouseButtonAction::DoubleClick => 1,
        }
    }

    pub fn text(&mut self) -> MacPlan {
        let events = self.tracker.plan_before_text();
        MacPlan {
            before: self.with_flags(events),
            flags: self.held_flags(),
            after: Vec::new(),
        }
    }

    /// The button a pointer move drags with.
    pub fn held_button(&self) -> Option<MouseButton> {
        self.tracker.held_mouse_button()
    }

    pub fn wheel(&mut self, dx: f64, dy: f64, now: Instant) -> (i32, i32) {
        let (x, y) = self.tracker.plan_wheel(-dx, -dy, now);
        (x.clamp(-10000, 10000), y.clamp(-10000, 10000))
    }

    /// A change can be the first event after control resumes. Start the gesture at
    /// the same point before applying that delta, and end only a gesture we started.
    pub fn zoom(
        &mut self,
        phase: ZoomPhase,
        amount: f64,
        mut post: impl FnMut(i64, f64) -> bool,
    ) {
        const BEGAN: i64 = 1;
        const CHANGED: i64 = 2;
        const ENDED: i64 = 4;
        if phase == ZoomPhase::End {
            if std::mem::take(&mut self.zoom_active) {
                post(ENDED, 0.0);
            }
            return;
        }
        if !self.zoom_active {
            self.zoom_active = post(BEGAN, 0.0);
        }
        if self.zoom_active && phase == ZoomPhase::Change {
            post(CHANGED, amount);
        }
    }

    /// End any open gesture and return every key and button to release.
    pub fn release_all(
        &mut self,
        post_zoom: impl FnMut(i64, f64) -> bool,
    ) -> (Vec<MacKeyEvent>, Vec<MouseButton>) {
        self.zoom(ZoomPhase::End, 0.0, post_zoom);
        let plan = self.tracker.release_all();
        self.pressed_as.clear();
        (self.with_flags(plan.key_ups), plan.mouse_ups)
    }

    fn with_flags(&mut self, events: Vec<KeyEvent<u16>>) -> Vec<MacKeyEvent> {
        let mut planned = Vec::with_capacity(events.len());
        for KeyEvent { spec, is_up } in events {
            if macos_modifier_family(spec).is_some() {
                self.modifiers.retain(|&held| held != spec);
                if !is_up {
                    self.modifiers.push(spec);
                }
            }
            // A key brings its marks on the way down only, or fn would stay held after an arrow.
            let own = if is_up { 0 } else { macos_key_flags(spec) };
            planned.push(MacKeyEvent {
                keycode: spec,
                is_up,
                flags: self.held_flags() | own,
            });
        }
        planned
    }

    fn held_flags(&self) -> u64 {
        self.modifiers
            .iter()
            .fold(0, |flags, &key| flags | macos_key_flags(key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use KeyAction::{Down, Press, Up};
    use ModifierKey::{Ctrl, Meta, Shift};

    const SHIFT: u64 = 0x2_0000;
    const CONTROL: u64 = 0x4_0000;
    const OPTION: u64 = 0x8_0000;
    const COMMAND: u64 = 0x10_0000;
    const KEYPAD: u64 = 0x20_0000;
    const FN: u64 = 0x80_0000;

    const KEY_A: u16 = 0;
    const KEY_C: u16 = 8;
    const ENTER: u16 = 36;
    const COMMAND_LEFT: u16 = 55;
    const CONTROL_LEFT: u16 = 59;
    const F11: u16 = 103;
    const ARROW_UP: u16 = 126;

    /// What macOS makes of the events, as measured on macOS 27: the flags of the last event posted
    /// are the modifiers it takes for held, and an event whose own flags are left alone starts
    /// from those.
    #[derive(Default)]
    struct FakeMac {
        held: u64,
        keys: Vec<(u16, bool, u64)>,
    }

    impl FakeMac {
        fn post(&mut self, flags: impl Into<Option<u64>>, left_alone: u64) -> u64 {
            self.held = flags.into().unwrap_or(left_alone);
            self.held
        }

        fn keys(&mut self, events: &[MacKeyEvent]) {
            for event in events {
                let modifier = match event.keycode {
                    54 | COMMAND_LEFT => COMMAND,
                    56 | 60 => SHIFT,
                    58 | 61 => OPTION,
                    CONTROL_LEFT | 62 => CONTROL,
                    _ => 0,
                };
                let own = match event.keycode {
                    F11 => FN,
                    123..=126 => FN | KEYPAD,
                    _ => modifier,
                };
                let left_alone = if event.is_up {
                    self.held & !modifier
                } else {
                    self.held | own
                };
                let carried = self.post(event.flags, left_alone);
                self.keys.push((event.keycode, event.is_up, carried));
            }
        }

        /// The flags the click or the text itself carries.
        fn plan(&mut self, plan: &MacPlan) -> u64 {
            self.keys(&plan.before);
            let carried = self.post(plan.flags, self.held);
            self.keys(&plan.after);
            carried
        }

        /// The flags `keycode` went down with last.
        fn down(&self, keycode: u16) -> Option<u64> {
            let pressed = |key: &&(u16, bool, u64)| key.0 == keycode && !key.1;
            self.keys.iter().rev().find(pressed).map(|key| key.2)
        }
    }

    fn click(
        input: &mut MacInput,
        action: MouseButtonAction,
        modifiers: &[ModifierKey],
    ) -> MacPlan {
        input
            .mouse_button(MouseButton::Left, action, modifiers, false, None)
            .keys
    }

    /// The count of each event, for a row of `(action, clicks)` with the left button.
    fn click_states(events: &[(MouseButtonAction, Option<u8>)]) -> Vec<u8> {
        let mut input = MacInput::default();
        events
            .iter()
            .map(|&(action, clicks)| {
                input
                    .mouse_button(MouseButton::Left, action, &[], false, clicks)
                    .click_state
            })
            .collect()
    }

    #[test]
    fn a_click_carries_the_count_the_viewer_gives() {
        use MouseButtonAction::{Click, Down, Up};
        assert_eq!(
            click_states(&[(Click, Some(1)), (Click, Some(2)), (Click, Some(3))]),
            [1, 2, 3]
        );
        // A release without a count is of the press before it, and of no other.
        assert_eq!(
            click_states(&[(Down, Some(2)), (Up, None), (Up, None), (Down, None), (Up, None)]),
            [2, 2, 1, 1, 1]
        );
        assert_eq!(click_states(&[(Down, Some(1)), (Up, Some(3))]), [1, 3]);
    }

    #[test]
    fn each_button_keeps_its_own_count() {
        let mut input = MacInput::default();
        let mut state = |button, action, clicks| {
            input
                .mouse_button(button, action, &[], false, clicks)
                .click_state
        };
        state(MouseButton::Left, MouseButtonAction::Down, Some(2));
        state(MouseButton::Right, MouseButtonAction::Down, Some(1));
        assert_eq!(state(MouseButton::Left, MouseButtonAction::Up, None), 2);
        assert_eq!(state(MouseButton::Right, MouseButtonAction::Up, None), 1);
    }

    // An older app sends a real double click as two presses and a `DoubleClick` on top.
    #[test]
    fn clicks_without_a_count_are_all_first_ones() {
        use MouseButtonAction::{Click, DoubleClick, Down, Up};
        assert_eq!(
            click_states(&[
                (Down, None),
                (Up, None),
                (Down, None),
                (Up, None),
                (DoubleClick, None),
                (Click, None),
                (Click, None),
            ]),
            [1; 7]
        );
    }

    #[test]
    fn a_shortcut_is_over_once_it_is_sent() {
        let (mut input, mut mac) = (MacInput::default(), FakeMac::default());

        mac.keys(&input.key("KeyA", Press, &[Meta], false));
        assert_eq!(mac.down(KEY_A), Some(COMMAND));
        assert_eq!(mac.held, 0, "Command stays down after Command+A");

        assert_eq!(mac.plan(&input.text()), 0);
        mac.keys(&input.key("Enter", Press, &[], false));
        assert_eq!(mac.down(ENTER), Some(0));
        assert_eq!(
            mac.plan(&click(&mut input, MouseButtonAction::Click, &[])),
            0
        );
    }

    #[test]
    fn a_click_with_command_is_over_once_it_is_sent() {
        let (mut input, mut mac) = (MacInput::default(), FakeMac::default());

        assert_eq!(
            mac.plan(&click(&mut input, MouseButtonAction::Click, &[Meta])),
            COMMAND
        );
        assert_eq!(mac.held, 0, "Command stays down after a click with it");
        assert_eq!(
            mac.plan(&click(&mut input, MouseButtonAction::Click, &[])),
            0
        );
    }

    // Mission Control answers to Control+Up only when the arrow carries its fn flag.
    #[test]
    fn a_shortcut_keeps_the_flags_the_key_carries_itself() {
        let (mut input, mut mac) = (MacInput::default(), FakeMac::default());

        mac.keys(&input.key("ArrowUp", Press, &[Ctrl], false));
        assert_eq!(mac.down(ARROW_UP), Some(CONTROL | FN | KEYPAD));
        assert_eq!(mac.held, 0);

        mac.keys(&input.key("F11", Press, &[], false));
        assert_eq!(mac.down(F11), Some(FN));
        assert_eq!(mac.held, 0, "fn stays down after F11");
        assert_eq!(mac.plan(&input.text()), 0);
    }

    #[test]
    fn wheel_accumulates_in_pixels_and_keeps_native_direction_and_limits() {
        let mut input = MacInput::default();
        let now = Instant::now();
        assert_eq!(input.wheel(0.25, -0.25, now), (0, 0));
        assert_eq!(input.wheel(0.25, -0.25, now), (-1, 1));
        assert_eq!(input.wheel(20000.0, -20000.0, now), (-10000, 10000));
    }

    #[test]
    fn zoom_repairs_missing_begin_and_ends_once_on_disconnect() {
        use rd_protocol::ZoomPhase::{Begin, Change, End};
        let mut input = MacInput::default();
        let mut events = Vec::new();
        let mut record = |phase, amount| {
            events.push((phase, amount));
            true
        };
        input.zoom(Change, -0.05, &mut record);
        input.zoom(Change, 0.1, &mut record);
        input.release_all(&mut record);
        input.release_all(&mut record);
        input.zoom(Begin, 0.0, &mut record);
        input.zoom(End, 0.0, &mut record);
        input.release_all(&mut record);
        assert_eq!(
            events,
            [(1, 0.0), (2, -0.05), (2, 0.1), (4, 0.0), (1, 0.0), (4, 0.0)]
        );
    }

    #[test]
    fn releasing_everything_lets_go_of_keys_and_buttons() {
        let (mut input, mut mac) = (MacInput::default(), FakeMac::default());
        mac.keys(&input.key("MetaLeft", Down, &[Meta], false));
        mac.keys(&input.key("KeyC", Down, &[Meta], false));
        mac.plan(&click(&mut input, MouseButtonAction::Down, &[Meta]));
        assert_eq!(input.held_button(), Some(MouseButton::Left));

        let (keys, buttons) = input.release_all(|_, _| panic!("unexpected zoom"));
        mac.keys(&keys);
        let released: Vec<u16> = keys
            .iter()
            .filter(|key| key.is_up)
            .map(|key| key.keycode)
            .collect();
        assert_eq!(released, [KEY_C, COMMAND_LEFT]);
        assert_eq!(buttons, [MouseButton::Left]);
        assert_eq!(mac.held, 0);

        assert_eq!(input.held_button(), None);
        assert_eq!(
            input.release_all(|_, _| panic!("unexpected zoom")),
            (Vec::new(), Vec::new())
        );
    }

    #[test]
    fn a_modifier_the_viewer_holds_stays_down_until_it_lets_go() {
        let (mut input, mut mac) = (MacInput::default(), FakeMac::default());

        mac.keys(&input.key("ShiftLeft", Down, &[Shift], false));
        assert_eq!(
            mac.plan(&click(&mut input, MouseButtonAction::Click, &[Shift])),
            SHIFT
        );
        assert_eq!(mac.held, SHIFT);
        mac.keys(&input.key("KeyA", Down, &[Shift], false));
        mac.keys(&input.key("KeyA", Up, &[Shift], false));
        assert_eq!(mac.down(KEY_A), Some(SHIFT));
        assert_eq!(mac.held, SHIFT);
        mac.keys(&input.key("ShiftLeft", Up, &[], false));
        assert_eq!(mac.held, 0);
        assert_eq!(mac.keys.len(), 4, "a held modifier is not pressed again");
    }

    // The smart map gives someone on a Windows keyboard Command for Control.
    #[test]
    fn control_turned_into_command_is_let_go_as_command() {
        let (mut input, mut mac) = (MacInput::default(), FakeMac::default());

        mac.keys(&input.key("ControlLeft", Down, &[Ctrl], true));
        mac.keys(&input.key("KeyC", Down, &[Ctrl], true));
        mac.keys(&input.key("KeyC", Up, &[Ctrl], true));
        assert_eq!(mac.down(KEY_C), Some(COMMAND));
        mac.keys(&input.key("ControlLeft", Up, &[], true));
        assert_eq!(mac.held, 0, "Command stays down after Control goes up");

        // With Command named as well, Control stays itself.
        mac.keys(&input.key("KeyC", Press, &[Ctrl, Meta], true));
        assert_eq!(mac.down(KEY_C), Some(CONTROL | COMMAND));
        mac.keys(&input.key("KeyC", Press, &[Ctrl], false));
        assert_eq!(mac.down(KEY_C), Some(CONTROL));
        assert_eq!(mac.held, 0);
    }
}
