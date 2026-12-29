//! Platform-independent decisions, also runnable with rustc --test.
pub fn supported(build: Option<u32>) -> bool {
    matches!(build, Some(19041..))
}

#[derive(PartialEq)]
pub enum Layer {
    Owner,
    Panel,
    Other,
}

/// Front to back. On inversion raise the panel, then restore all
/// reminders through the returned last reminder index, back to front.
pub fn reorder(layers: &[Layer]) -> Option<Option<usize>> {
    let panel = layers.iter().position(|l| *l == Layer::Panel)?;
    let owner = layers.iter().rposition(|l| *l == Layer::Owner);
    (layers[..panel].contains(&Layer::Other) || owner.is_some_and(|i| i > panel)).then_some(owner)
}

pub fn overlaps([l, t, r, b]: [i32; 4], [x, y, right, bottom]: [i32; 4]) -> bool {
    l.max(x) < r.min(right) && t.max(y) < b.min(bottom)
}

pub fn reminder(rect: [i32; 4], allowed: impl IntoIterator<Item = [f64; 4]>) -> bool {
    let [l, t, r, b] = rect.map(f64::from);
    allowed.into_iter().any(|[x, y, w, h]| {
        (r - l - w).abs() <= 2.
            && (b - t - h).abs() <= 2.
            && l.max(x) < r.min(x + w)
            && t.max(y) < b.min(y + h)
    })
}

#[derive(Default)]
pub struct Obstruction(u8);
impl Obstruction {
    pub fn observe(&mut self, layers: &[Layer]) -> bool {
        let blocked = layers
            .iter()
            .take_while(|l| **l != Layer::Panel)
            .any(|l| *l == Layer::Other);
        self.0 = if blocked { self.0.saturating_add(1) } else { 0 };
        self.persistent()
    }
    pub fn persistent(&self) -> bool {
        self.0 >= 3
    }
}

/// Only failed layout work backs off. Order and input checks keep their
/// own cadence, even when the previous state reported an obstruction.
#[derive(Default)]
pub struct LayoutRetry {
    monitors: Vec<[i32; 4]>,
    delay_ms: u64,
}

impl LayoutRetry {
    pub fn record(&mut self, monitors: Vec<[i32; 4]>, complete: bool) {
        self.delay_ms = if complete {
            0
        } else if self.monitors != monitors || self.delay_ms == 0 {
            250
        } else {
            (self.delay_ms * 2).min(2000)
        };
        self.monitors = monitors;
    }

    pub fn complete(&self) -> bool {
        self.delay_ms == 0
    }

    pub fn due(&self, monitors: &[[i32; 4]], elapsed_ms: u64, in_position: bool) -> bool {
        if monitors != self.monitors.as_slice() {
            return true;
        }
        if self.complete() {
            return !in_position;
        }
        elapsed_ms >= self.delay_ms
    }
}

#[derive(Debug, Copy, Clone, PartialEq)]
pub enum Activity {
    Move,
    Press,
}
use self::Activity::*;

#[derive(Default)]
pub struct Limiter([Option<u64>; 2]);
impl Limiter {
    pub fn accept(&mut self, kind: Activity, ms: u64) -> bool {
        let last = &mut self.0[kind as usize];
        if last.is_some_and(|t| ms.saturating_sub(t) < 1000) {
            return false;
        }
        *last = Some(ms);
        true
    }
}

#[derive(Clone, Copy)]
pub enum Event {
    Key(u8, bool),
    Button(usize, bool, i32, i32),
    Motion,
    Wheel,
}
use self::Event::*;

pub const BUTTONS: [usize; 5] = [1, 2, 4, 5, 6];
const SHIFT: u8 = 1;
const CTRL: u8 = 2;
const ALT: u8 = 4;
const META: u8 = 8;
pub fn modifier(vk: u8) -> u8 {
    match vk {
        160 | 161 | 16 => SHIFT,
        162 | 163 | 17 => CTRL,
        164 | 165 | 18 => ALT,
        91 | 92 => META,
        _ => 0,
    }
}

#[derive(Default)]
struct Device {
    // Left and right modifiers must be released independently.
    modifiers: [bool; 11],
    shortcuts: [u64; 4],
    buttons: [Option<bool>; 5],
}

impl Device {
    fn key(&mut self, vk: u8, down: bool, keys: &[(u8, u8)]) -> bool {
        if let Some(i) = MODIFIERS.iter().position(|&m| m == vk) {
            self.modifiers[i] = down;
            return false;
        }
        let slot = &mut self.shortcuts[vk as usize / 64];
        let bit = 1u64 << (vk % 64);
        if (173..=175).contains(&vk) {
            if down {
                *slot |= bit;
            } else {
                *slot &= !bit;
            }
            return true;
        }
        if !down {
            let paired = *slot & bit != 0;
            *slot &= !bit;
            return paired;
        }
        // Replaying a chord already sends its release. Wait for the
        // original source to let go before accepting another press.
        if *slot & bit != 0 {
            return false;
        }
        let flags = flags_for(self.modifiers);
        // Keep the owner's system lock shortcut available.
        if (vk == b'L' && flags == META) || keys.contains(&(vk, flags)) {
            *slot |= bit;
            return true;
        }
        false
    }
}

pub struct Rules {
    pub rects: Vec<[f64; 4]>,
    pub keys: Vec<(u8, u8)>,
    pub held: [bool; 256],
    sources: [Device; 2],
}
impl Default for Rules {
    fn default() -> Self {
        Self {
            rects: Vec::new(),
            keys: Vec::new(),
            held: [false; 256],
            sources: Default::default(),
        }
    }
}

impl Rules {
    pub fn snapshot(&mut self, mut system: [bool; 256], mut viewer: [bool; 256], swapped: bool) {
        for group in [[16, 160, 161], [17, 162, 163], [18, 164, 165]] {
            if group.iter().any(|&vk| viewer[vk]) {
                for vk in group {
                    viewer[vk] = true;
                }
            }
        }
        for (down, remote) in system.iter_mut().zip(viewer) {
            *down &= !remote;
        }
        self.held = system;
        // Async state uses physical buttons, hook messages use logical buttons.
        self.map_held_buttons(swapped);
        // A permitted press already has a release path on its original
        // device. Reclassifying it here would swallow a reminder drag.
        for source in &self.sources {
            for (i, &vk) in BUTTONS.iter().enumerate() {
                if source.buttons[i] == Some(true) {
                    self.held[vk] = false;
                }
            }
            for (vk, held) in self.held.iter_mut().enumerate() {
                if source.shortcuts[vk / 64] & (1u64 << (vk % 64)) != 0 {
                    *held = false;
                }
            }
        }
    }

    pub fn map_held_buttons(&mut self, swapped: bool) {
        if swapped {
            self.held.swap(1, 2);
        }
    }

    pub fn decide(
        &mut self,
        event: Event,
        injected: bool,
        extra: usize,
        tag: usize,
    ) -> (bool, Option<Activity>) {
        if injected && extra == tag && tag != 0 {
            return (true, None);
        }
        if !injected {
            let transition = match event {
                Key(vk, down) => Some((vk as usize, down)),
                Button(index, down, ..) => Some((BUTTONS[index], down)),
                Motion if BUTTONS.iter().any(|i| self.held[*i]) => return (false, None),
                _ => None,
            };
            if let Some((vk, down)) = transition {
                if self.held[vk] {
                    self.held[vk] = down;
                    return (!down, None);
                }
            }
        }
        let source = &mut self.sources[injected as usize];
        let allow = match event {
            Key(vk, down) => source.key(vk, down, &self.keys),
            Button(i, true, x, y) => {
                let (x, y) = (x as f64, y as f64);
                let pass = self
                    .rects
                    .iter()
                    .any(|&[l, t, w, h]| x >= l && x < l + w && y >= t && y < t + h);
                source.buttons[i] = Some(pass);
                pass
            }
            Button(i, false, ..) => source.buttons[i].take() == Some(true),
            Motion => {
                if source.buttons.iter().all(Option::is_none) {
                    return (true, Some(Move));
                }
                !source.buttons.contains(&Some(false))
            }
            Wheel => false,
        };
        (allow, Some(Press))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_capture_exclusion() {
        assert!(!supported(None));
        assert!(!supported(Some(19040)));
        assert!(supported(Some(19041)));
        assert!(supported(Some(22631)));
    }

    #[test]
    fn only_correct_inversions() {
        use super::Layer::*;
        assert_eq!(reorder(&[Owner, Panel, Other]), None);
        assert_eq!(reorder(&[Panel, Owner, Other]), Some(Some(1)));
        assert_eq!(reorder(&[Other, Panel]), Some(None));
        assert_eq!(reorder(&[Owner, Other, Panel]), Some(Some(0)));
        assert_eq!(reorder(&[Other, Owner, Panel]), Some(Some(1)));
        assert_eq!(reorder(&[Panel, Other]), None);
        assert_eq!(reorder(&[Other, Other, Panel]), Some(None));
        assert_eq!(reorder(&[Other, Owner, Owner, Panel]), Some(Some(2)));
        assert_eq!(reorder(&[Owner, Owner, Panel]), None);
    }

    #[test]
    fn reminder_needs_matching_size_and_overlap() {
        let bar = [-130, 0, 0, 34];
        let matches = |r| reminder(bar, [r]);
        assert!(matches([-16., 2., 128., 32.]));
        assert!(!matches([-16., 2., 127., 32.]));
        assert!(!matches([0., 2., 128., 32.]));
        assert!(!matches([-16., 2., 980., 660.]));
        assert!(!reminder(bar, []));
        assert!(!overlaps(bar, [-10, 1, -10, 2]));
        assert!(!overlaps(bar, [-10, 1, -8, 1]));
    }

    #[test]
    fn obstruction_requires_two_failed_rechecks() {
        use super::Layer::*;
        let mut blocked = Obstruction::default();
        assert!(!blocked.observe(&[Other, Owner, Panel]));
        assert!(!blocked.observe(&[Owner, Panel, Other]));
        assert!(!blocked.observe(&[Other, Panel]));
        assert!(!blocked.observe(&[Other, Panel]));
        assert!(blocked.observe(&[Other, Panel]));
        assert!(!blocked.observe(&[Panel, Other]));
    }

    #[test]
    fn redraws_back_off_only_for_the_same_failed_layout() {
        let main = [0, 0, 1920, 1080];
        let both = [main, [-1280, 0, 0, 720]];
        let mut retry = LayoutRetry::default();
        for delay in [250, 500, 1000, 2000, 2000] {
            retry.record(vec![main], false);
            assert!(!retry.due(&[main], delay - 1, false));
            assert!(retry.due(&[main], delay, false));
            assert!(retry.due(&both, 0, false));
        }
        retry.record(both.to_vec(), false);
        assert!(retry.due(&both, 250, false));
        retry.record(both.to_vec(), true);
        assert!(!retry.due(&both, 10000, true));
        assert!(retry.due(&both, 0, false));
        assert!(retry.due(&[main], 0, true));
    }

    #[test]
    fn independent_throttles() {
        let mut limit = Limiter::default();
        assert!(limit.accept(Move, 0));
        assert!(limit.accept(Press, 1));
        assert!(!limit.accept(Move, 999));
        assert!(!limit.accept(Press, 1000));
        assert!(limit.accept(Move, 1000));
        assert!(limit.accept(Press, 1001));
    }

    #[test]
    fn injection_needs_both_flags_and_tag() {
        let mut r = Rules::default();
        for e in [Key(65, true), Button(0, true, 0, 0), Wheel] {
            assert_eq!(r.decide(e, true, 42, 42), (true, None));
            assert_eq!(r.decide(e, false, 42, 42), (false, Some(Press)));
            assert_eq!(r.decide(e, true, 0, 42), (false, Some(Press)));
        }
    }

    #[test]
    fn drag_follows_its_own_down_across_updates() {
        let mut r = Rules::default();
        r.rects.push([-120., 0., 120., 44.]);
        assert_eq!(r.local(Motion), (true, Some(Move)));
        assert!(!r.local(Button(0, true, 0, 20)).0);
        assert!(!r.local(Motion).0);
        assert!(!r.local(Button(0, false, -40, 20)).0);
        assert!(r.local(Button(0, true, -40, 20)).0);
        r.rects.clear();
        assert!(!r.decide(Button(0, false, 0, 0), true, 0, 42).0);
        assert_eq!(r.local(Motion), (true, Some(Press)));
        assert!(r.local(Button(0, false, 200, 20)).0);
        assert!(!r.local(Wheel).0);
    }

    #[test]
    fn exact_local_modifiers_and_paired_releases() {
        let mut r = Rules::default();
        r.keys.push((190, CTRL | ALT | META));
        for k in [162, 164] {
            assert!(!r.local(Key(k, true)).0);
        }
        assert!(!r.local(Key(190, true)).0);
        assert!(!r.decide(Key(91, true), true, 0, 42).0);
        assert!(!r.local(Key(190, true)).0);
        r.local(Key(91, true));
        r.local(Key(160, true));
        assert!(!r.local(Key(190, true)).0);
        r.local(Key(160, false));
        assert!(r.local(Key(190, true)).0);
        r.local(Key(91, false));
        assert!(!r.decide(Key(190, false), true, 0, 42).0);
        assert!(r.local(Key(190, false)).0);
        assert!(!r.local(Key(190, false)).0);
        assert!(r.local(Key(175, true)).0);
        let mut owner = Rules::default();
        assert!(!owner.local(Key(91, true)).0);
        assert!(owner.local(Key(b'L', true)).0);
        assert!(owner.local(Key(b'L', false)).0);
    }

    #[test]
    fn refresh_keeps_allowed_presses_paired_and_recovers_missed_modifiers() {
        for swapped in [false, true] {
            let mut r = Rules::default();
            r.rects.push([0., 0., 120., 44.]);
            r.keys.push((65, 0));
            assert!(r.local(Button(0, true, 20, 20)).0);
            assert!(r.local(Key(65, true)).0);
            let mut system = [false; 256];
            system[if swapped { 2 } else { 1 }] = true;
            for key in [65, 162, 91] {
                system[key] = true;
            }
            r.snapshot(system, [false; 256], swapped);
            assert_eq!(r.local(Motion), (true, Some(Press)));
            assert_eq!(r.local(Button(0, false, 140, 20)), (true, Some(Press)));
            assert_eq!(r.local(Motion), (true, Some(Move)));
            assert_eq!(r.local(Key(65, false)), (true, Some(Press)));
            for key in [162, 91] {
                assert_eq!(r.local(Key(key, false)), (true, None));
            }
        }
    }

    #[test]
    fn refresh_keeps_injected_reminder_click_and_volume_release_separate() {
        let mut r = Rules::default();
        r.rects.push([0., 0., 120., 44.]);
        assert!(r.decide(Button(0, true, 20, 20), true, 0, 42).0);
        assert!(r.local(Key(173, true)).0);
        let mut system = [false; 256];
        system[1] = true;
        system[173] = true;
        r.snapshot(system, [false; 256], false);
        assert_eq!(r.local(Motion), (true, Some(Move)));
        assert_eq!(r.local(Key(173, false)), (true, Some(Press)));
        assert!(r.decide(Button(0, false, 150, 20), true, 0, 42).0);
    }

    #[test]
    fn viewer_drag_never_becomes_a_local_drag() {
        for swapped in [false, true] {
            let mut r = Rules::default();
            let mut system = [false; 256];
            let mut viewer = [false; 256];
            for vk in [1, 4, 5, 6, 65] {
                system[vk] = true;
                viewer[vk] = true;
            }
            r.snapshot(system, viewer, swapped);
            assert_eq!(r.local(Motion), (true, Some(Move)));
            assert!(!r.held[65]);
            system[2] = true;
            r.snapshot(system, viewer, swapped);
            assert!(r.held[if swapped { 1 } else { 2 }]);
            assert!(!r.held[if swapped { 2 } else { 1 }]);
        }
    }

    #[test]
    fn viewer_modifier_covers_both_sides_and_generic_vk() {
        for group in [[16, 160, 161], [17, 162, 163], [18, 164, 165]] {
            for key in group {
                let mut r = Rules::default();
                let mut system = [false; 256];
                let mut viewer = [false; 256];
                for vk in group {
                    system[vk] = true;
                }
                system[91] = true;
                viewer[key] = true;
                r.snapshot(system, viewer, false);
                assert!(group.iter().all(|&vk| !r.held[vk]));
                assert!(r.held[91]);
            }
        }
    }

    #[test]
    fn held_releases_belong_to_physical_devices() {
        let mut r = Rules::default();
        r.held[13] = true;
        r.held[1] = true;
        for up in [Key(13, false), Button(0, false, 0, 0)] {
            assert_eq!(r.decide(up, true, 0, 42), (false, Some(Press)));
        }
        assert_eq!(r.local(Key(13, true)), (false, None));
        assert_eq!(r.local(Motion), (false, None));
        assert_eq!(r.local(Key(13, false)), (true, None));
        assert_eq!(r.local(Button(0, false, 0, 0)), (true, None));
        assert_eq!(r.local(Key(13, false)), (false, Some(Press)));
    }

    impl Rules {
        fn local(&mut self, e: Event) -> (bool, Option<Activity>) {
            self.decide(e, false, 0, 42)
        }
    }
}

#[test]
fn retry_until_confirmed_or_expired() {
    for lock_at in [Some(3), Some(64), None] {
        let mut tick = 0;
        let mut locks = vec![];
        let mut off = vec![];
        let confirmed = retry_lock(
            || {
                let i = tick;
                tick += 1;
                (i, Some(i) == lock_at)
            },
            || locks.push(()),
            || off.push(()),
            || {},
        );
        assert_eq!(confirmed, lock_at.is_some());
        match lock_at {
            Some(3) => assert!(locks.len() == 1 && off.is_empty()),
            Some(_) => assert!(locks.len() == 2 && off.len() == 1),
            None => assert!(tick == 101 && locks.len() > 2 && off.len() > 1),
        }
    }
}

/// Elapsed time in tenths of a second. A successful request alone never
/// counts as a lock. After two attempts alternate display sleep and lock.
pub fn retry_lock(
    mut poll: impl FnMut() -> (u64, bool),
    mut lock: impl FnMut(),
    mut sleep_display: impl FnMut(),
    mut wait: impl FnMut(),
) -> bool {
    let mut next = 0;
    let mut attempt = 0;
    loop {
        let (tick, locked) = poll();
        if locked || tick >= 100 {
            return locked;
        }
        if tick >= next {
            if attempt >= 2 && attempt % 2 == 0 {
                sleep_display();
            } else {
                lock();
            }
            next = tick + if attempt < 2 { 30 } else { 5 };
            attempt += 1;
        }
        wait();
    }
}

#[test]
fn portrait_fills_landscape_after_orientation() {
    assert_eq!(fill_size(2000, 4000, 1, 1440, 900), Some((1440, 2880)));
    assert_eq!(fill_size(4000, 2000, 6, 1440, 900), Some((1440, 2880)));
    assert_eq!(fill_size(4000, 2000, 1, 1440, 900), Some((1800, 900)));
    assert_eq!(fill_size(0, 0, 1, 1440, 900), None);
}

pub fn fill_size(mut w: u32, mut h: u32, orientation: u16, tw: u32, th: u32) -> Option<(u32, u32)> {
    if (5..=8).contains(&orientation) {
        std::mem::swap(&mut w, &mut h);
    }
    if w == 0 || h == 0 {
        return None;
    }
    let scale = (tw as f64 / w as f64).max(th as f64 / h as f64);
    let x = ((w as f64 * scale).ceil() as u32).max(tw);
    let y = ((h as f64 * scale).ceil() as u32).max(th);
    (x <= i32::MAX as u32 && y <= i32::MAX as u32).then_some((x, y))
}
const MODIFIERS: [u8; 11] = [16, 17, 18, 91, 92, 160, 161, 162, 163, 164, 165];

fn flags_for(modifiers: [bool; 11]) -> u8 {
    MODIFIERS
        .iter()
        .zip(modifiers)
        .filter(|(_, down)| *down)
        .fold(0, |flags, (k, _)| flags | modifier(*k))
}

impl Rules {
    pub fn flags(&self, injected: bool) -> u8 {
        flags_for(self.sources[injected as usize].modifiers)
    }
}

#[test]
fn marker_survives_mouse_packet_width() {
    for seed in [0, u64::MAX, 1 << 40, 0x1234_5678_90ab_cdef] {
        let tag = packet_tag(seed);
        assert_ne!(tag, 0);
        assert_eq!(tag as i32 as usize, tag);
        assert_eq!(
            Rules::default().decide(Button(0, true, 0, 0), true, tag as u32 as usize, tag),
            (true, None)
        );
    }
}

/// Use the common range of pointer-sized extra info and 32-bit mouse
/// packets, independent of whether the receiver sign-extends the value.
pub fn packet_tag(random: u64) -> usize {
    (random as usize & i32::MAX as usize).max(1)
}

#[cfg(test)]
mod layout_tests {
    use super::*;
    const LEFT: [i32; 4] = [-1920, 0, 0, 1080];
    const MAIN: [i32; 4] = [0, 0, 1920, 1080];
    const SMALL: [i32; 4] = [0, 0, 1280, 720];
    #[test]
    fn stale_output_cannot_shrink_or_name_a_new_monitor() {
        let targets = [LEFT, MAIN];
        let plan = panel_plan(&[SMALL], &targets);
        assert_eq!(plan, [(None, LEFT), (Some(0), MAIN)]);
        assert!(covered_ids(&targets, &targets, [(1, SMALL)]).is_empty());
        assert_eq!(
            covered_ids(&targets, &targets, [(1, SMALL), (2, LEFT)]),
            [2]
        );
        assert_eq!(covered_ids(&targets, &[LEFT], [(1, MAIN), (2, LEFT)]), [2]);
        assert_eq!(
            covered_ids(&targets, &targets, [(3, MAIN), (2, LEFT)]),
            [2, 3]
        );
    }

    #[test]
    fn expand_before_shrinking_either_dimension() {
        let wide = [0, 0, 2560, 720];
        assert_eq!(
            panel_plan(&[MAIN], &[wide]),
            [(Some(0), [0, 0, 2560, 1080])]
        );
        assert_eq!(
            panel_plan(&[MAIN], &[SMALL, LEFT]),
            [(Some(0), MAIN), (None, LEFT)]
        );
    }

    #[test]
    fn unplug_first_output_preserves_remaining_window() {
        assert_eq!(panel_assignment(&[LEFT, MAIN], &[MAIN]), [Some(1)]);
    }
    #[test]
    fn insert_before_existing_output_reserves_original_first() {
        assert_eq!(panel_assignment(&[MAIN], &[LEFT, MAIN]), [None, Some(0)]);
    }
    #[test]
    fn swap_outputs_reuses_both_positions() {
        assert_eq!(
            panel_assignment(&[LEFT, MAIN], &[MAIN, LEFT]),
            [Some(1), Some(0)]
        );
    }
    #[test]
    fn resolution_change_keeps_the_opaque_window() {
        assert_eq!(
            panel_assignment(&[LEFT, MAIN], &[LEFT, SMALL]),
            [Some(0), Some(1)]
        );
    }
}

/// Size the first pass to contain both the old and the current bounds.
/// A second pass can shrink once every new destination is opaque.
pub fn panel_plan(old: &[[i32; 4]], monitors: &[[i32; 4]]) -> Vec<(Option<usize>, [i32; 4])> {
    panel_assignment(old, monitors)
        .into_iter()
        .zip(monitors)
        .map(|(slot, &target)| {
            let mut area = target;
            if let Some(i) = slot {
                area[2] = area[2].max(old[i][2]);
                area[3] = area[3].max(old[i][3]);
            }
            (slot, area)
        })
        .collect()
}

pub fn covered_ids(
    monitors: &[[i32; 4]],
    panels: &[[i32; 4]],
    outputs: impl IntoIterator<Item = (u32, [i32; 4])>,
) -> Vec<u32> {
    let mut ids: Vec<_> = outputs
        .into_iter()
        .filter_map(|(id, area)| (monitors.contains(&area) && panels.contains(&area)).then_some(id))
        .collect();
    ids.sort_unstable();
    ids
}

/// Match positions before considering size changes. DXGI output indices
/// can be reassigned even when a monitor hasn't moved a single pixel.
pub fn panel_assignment(old: &[[i32; 4]], new: &[[i32; 4]]) -> Vec<Option<usize>> {
    let mut used = vec![false; old.len()];
    let mut result = vec![None; new.len()];
    for fields in [4, 2] {
        for (target, slot) in new.iter().zip(result.iter_mut()) {
            if slot.is_some() {
                continue;
            }
            if let Some(i) = old
                .iter()
                .enumerate()
                .position(|(i, r)| !used[i] && r[..fields] == target[..fields])
            {
                used[i] = true;
                *slot = Some(i);
            }
        }
    }
    result
}

#[test]
fn displaced_panel_is_retained_but_not_reported() {
    let (visible, retiring) = partition_panels(
        [("fixed", true, true), ("moved", true, false)],
        PanelPhase::Report,
        |p| (p.1, p.2),
    );
    assert_eq!(visible.len(), 1);
    assert_eq!(retiring[0].0, "moved");
}
#[test]
fn lost_affinity_cannot_claim_a_replacement() {
    let (usable, retiring) = partition_panels(
        [("lost", false, true), ("moved", true, false)],
        PanelPhase::Assign,
        |p| (p.1, p.2),
    );
    assert_eq!(usable[0].0, "moved");
    assert_eq!(retiring[0].0, "lost");
}
#[test]
fn compare_all_monitor_positions_without_order() {
    let a = [-640, 0, 0, 480];
    let b = [0, 0, 800, 600];
    assert!(same_layout(vec![b, a], vec![a, b]));
    assert!(!same_layout(vec![b], vec![a, b]));
    assert!(!same_layout(vec![b, b], vec![a, b]));
    assert!(!same_layout(vec![b], vec![[0, 0, 1024, 768]]));
}

pub enum PanelPhase {
    Assign,
    Report,
}

/// The second group still owns its windows. Even a displaced window can
/// be protecting part of the desktop until the next layout succeeds.
pub fn partition_panels<T>(
    panels: impl IntoIterator<Item = T>,
    phase: PanelPhase,
    status: impl Fn(&T) -> (bool, bool),
) -> (Vec<T>, Vec<T>) {
    panels.into_iter().partition(|p| {
        let (excluded, opaque) = status(p);
        excluded && (matches!(phase, PanelPhase::Assign) || opaque)
    })
}

pub fn same_layout(mut monitors: Vec<[i32; 4]>, mut panels: Vec<[i32; 4]>) -> bool {
    monitors.sort_unstable();
    panels.sort_unstable();
    // Mirrored outputs can share one monitor rectangle.
    monitors.dedup();
    panels.dedup();
    monitors == panels
}

#[test]
fn mirrored_outputs_compare_by_distinct_rectangles() {
    let a = [0, 0, 640, 480];
    let b = [640, 0, 1280, 480];
    assert!(same_layout(vec![a], vec![a, a]));
    assert!(same_layout(vec![a, a], vec![a]));
    assert!(!same_layout(vec![a, a], vec![a, b]));
}

#[test]
fn allowed_shortcut_does_not_repeat_before_its_own_release() {
    let mut r = Rules::default();
    r.keys.push((190, CTRL));
    r.decide(Key(162, true), false, 0, 42);
    assert!(r.decide(Key(190, true), false, 0, 42).0);
    assert!(!r.decide(Key(190, true), false, 0, 42).0);
    assert!(!r.decide(Key(190, false), true, 0, 42).0);
    assert!(!r.decide(Key(190, true), false, 0, 42).0);
    assert!(r.decide(Key(190, false), false, 0, 42).0);
    assert!(r.decide(Key(190, true), false, 0, 42).0);
}

#[test]
fn swapped_physical_buttons_release_the_logical_button() {
    let mut r = Rules::default();
    r.held[1] = true;
    r.map_held_buttons(true);
    assert_eq!(r.decide(Button(1, false, 0, 0), false, 0, 42), (true, None));
    assert_eq!(
        r.decide(Button(0, false, 0, 0), false, 0, 42),
        (false, Some(Press))
    );
}
