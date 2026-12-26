//! Makes Windows count clicks the way the viewer does.
//!
//! Windows has no click count in its events: a press is the second of a double click when it comes
//! soon enough after the one before it, close enough to it. A viewer that says which click in a row
//! a press is may disagree, because the network delayed it or because two taps nearby were meant as
//! two clicks. Presses without a count go out untouched.

#![allow(dead_code)]

use rd_protocol::MouseButton;
use std::time::{Duration, Instant};

/// Windows times events itself, a tick of its clock away from when they were sent.
const CLOCK_SLACK: Duration = Duration::from_millis(16);

/// Absolute positions are sent in steps that may round to the pixel beside.
const PIXEL_SLACK: i32 = 1;

/// What Windows takes for a double click, from the settings of the system.
#[derive(Debug, Clone, Copy)]
pub struct DoubleClickLimits {
    pub time: Duration,
    /// Size in pixels of the box around the first press that the second has to be in.
    pub width: i32,
    pub height: i32,
}

/// The columns of the display a press may land on, `right` excluded.
#[derive(Debug, Clone, Copy)]
pub struct Bounds {
    pub left: i32,
    pub right: i32,
}

#[derive(Debug, Clone, Copy)]
struct Press {
    button: MouseButton,
    x: i32,
    y: i32,
    at: Instant,
    /// Windows starts over after a double click, so its second press never begins another.
    may_be_first: bool,
}

/// How to send one press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PressPlan {
    /// Where to press instead, when it may not be where the viewer asked.
    pub x: Option<i32>,
    /// Send a whole click before it, for a double click Windows would not see otherwise.
    pub click_before: bool,
}

/// The last press sent, which Windows measures the next one against.
#[derive(Debug, Default)]
pub struct WinClicks {
    last: Option<Press>,
}

impl WinClicks {
    pub fn press(
        &mut self,
        button: MouseButton,
        clicks: Option<u8>,
        (x, y): (i32, i32),
        at: Instant,
        limits: DoubleClickLimits,
        bounds: Bounds,
    ) -> PressPlan {
        let last = self.last.filter(|last| last.button == button);
        let click_before = needs_click_before(last, clicks, (x, y), at, limits);
        let moved = x_apart_from(last, clicks, (x, y), at, limits, bounds);
        let x_sent = moved.unwrap_or(x);
        let second = click_before
            || last.is_some_and(|last| {
                last.may_be_first
                    && is_near(last, (x_sent, y), limits, 0)
                    && at.duration_since(last.at) <= limits.time
            });
        self.last = Some(Press {
            button,
            x: x_sent,
            y,
            at,
            may_be_first: !second,
        });
        PressPlan {
            x: moved,
            click_before,
        }
    }

    /// A whole double click went out as it is.
    pub fn double_click(&mut self, button: MouseButton, (x, y): (i32, i32), at: Instant) {
        self.last = Some(Press {
            button,
            x,
            y,
            at,
            may_be_first: false,
        });
    }
}

/// The second click of a row that Windows would take for a first one, mostly because it is late.
fn needs_click_before(
    last: Option<Press>,
    clicks: Option<u8>,
    point: (i32, i32),
    at: Instant,
    limits: DoubleClickLimits,
) -> bool {
    clicks == Some(2)
        && !last.is_some_and(|last| {
            last.may_be_first
                && is_near(last, point, limits, -PIXEL_SLACK)
                && at.duration_since(last.at) + CLOCK_SLACK <= limits.time
        })
}

/// Where to put a first click that Windows would take for the second of a double click: just outside
/// of the box around the press before it, on the side it is on already.
fn x_apart_from(
    last: Option<Press>,
    clicks: Option<u8>,
    point: (i32, i32),
    at: Instant,
    limits: DoubleClickLimits,
    bounds: Bounds,
) -> Option<i32> {
    let last = last.filter(|last| {
        clicks == Some(1)
            && is_near(*last, point, limits, PIXEL_SLACK)
            && at.duration_since(last.at) <= limits.time + CLOCK_SLACK
    })?;
    let step = limits.width / 2 + PIXEL_SLACK + 1;
    let (right, left) = (last.x + step, last.x - step);
    let to_right = if point.0 >= last.x {
        right < bounds.right
    } else {
        left < bounds.left
    };
    Some(if to_right { right } else { left })
}

fn is_near(last: Press, (x, y): (i32, i32), limits: DoubleClickLimits, slack: i32) -> bool {
    (x - last.x).abs() <= limits.width / 2 + slack
        && (y - last.y).abs() <= limits.height / 2 + slack
}

#[cfg(test)]
mod tests {
    use super::*;
    use MouseButton::{Left, Right};

    const LIMITS: DoubleClickLimits = DoubleClickLimits {
        time: Duration::from_millis(500),
        width: 4,
        height: 4,
    };
    const BOUNDS: Bounds = Bounds {
        left: 0,
        right: 1920,
    };
    const AS_ASKED: PressPlan = PressPlan {
        x: None,
        click_before: false,
    };

    /// What Windows makes of the presses it gets: `true` for the second of a double click.
    #[derive(Default)]
    struct FakeWindows {
        first: Option<(MouseButton, i32, i32, Instant)>,
    }

    impl FakeWindows {
        fn press(&mut self, button: MouseButton, x: i32, y: i32, at: Instant) -> bool {
            let double = self.first.is_some_and(|(b, fx, fy, then)| {
                b == button
                    && (x - fx).abs() <= LIMITS.width / 2
                    && (y - fy).abs() <= LIMITS.height / 2
                    && at.duration_since(then) <= LIMITS.time
            });
            self.first = (!double).then_some((button, x, y, at));
            double
        }
    }

    struct Viewer {
        clicks: WinClicks,
        windows: FakeWindows,
        now: Instant,
    }

    impl Viewer {
        fn new() -> Self {
            Self {
                clicks: WinClicks::default(),
                windows: FakeWindows::default(),
                now: Instant::now(),
            }
        }

        /// Presses `after_ms` after the press before, and tells how it went out and what Windows
        /// saw of it.
        fn press(
            &mut self,
            after_ms: u64,
            button: MouseButton,
            clicks: Option<u8>,
            (x, y): (i32, i32),
        ) -> (PressPlan, Vec<bool>) {
            self.now += Duration::from_millis(after_ms);
            let plan = self
                .clicks
                .press(button, clicks, (x, y), self.now, LIMITS, BOUNDS);
            let presses = if plan.click_before { 2 } else { 1 };
            let seen = (0..presses)
                .map(|_| {
                    self.windows
                        .press(button, plan.x.unwrap_or(x), y, self.now)
                })
                .collect();
            (plan, seen)
        }
    }

    #[test]
    fn a_second_click_in_time_is_left_to_windows() {
        let mut viewer = Viewer::new();
        viewer.press(0, Left, Some(1), (100, 100));
        assert_eq!(
            viewer.press(200, Left, Some(2), (101, 99)),
            (AS_ASKED, vec![true])
        );
        assert_eq!(viewer.press(200, Left, Some(3), (100, 100)).0, AS_ASKED);
    }

    #[test]
    fn a_second_click_that_comes_late_is_a_whole_double_click() {
        for (gap, point) in [(501, (100, 100)), (495, (100, 100)), (200, (103, 100)), (200, (140, 100))] {
            let mut viewer = Viewer::new();
            viewer.press(0, Left, Some(1), (100, 100));
            let (plan, seen) = viewer.press(gap, Left, Some(2), point);
            assert!(plan.click_before, "{gap} ms, {point:?}");
            assert_eq!(plan.x, None);
            assert_eq!(seen.iter().filter(|&&double| double).count(), 1);
        }

        // Nothing before it, or another button.
        assert_eq!(
            Viewer::new().press(0, Left, Some(2), (100, 100)).1,
            [false, true]
        );
        let mut viewer = Viewer::new();
        viewer.press(0, Right, Some(1), (100, 100));
        assert_eq!(
            viewer.press(100, Left, Some(2), (100, 100)).1,
            [false, true]
        );
    }

    #[test]
    fn a_first_click_soon_after_another_is_no_double_click() {
        for x in [98, 99, 100, 101, 102] {
            let mut viewer = Viewer::new();
            viewer.press(0, Left, Some(1), (100, 100));
            let (plan, seen) = viewer.press(150, Left, Some(1), (x, 100));
            assert_eq!(seen, [false], "at {x}");
            let moved = plan.x.expect("moved away");
            assert!((moved - x).abs() <= 6, "from {x} to {moved}");
            assert!(!plan.click_before);
        }
    }

    #[test]
    fn a_first_click_stays_on_the_display() {
        for x in [0, 1919] {
            let mut viewer = Viewer::new();
            viewer.press(0, Left, Some(1), (x, 100));
            let (plan, seen) = viewer.press(150, Left, Some(1), (x, 100));
            assert_eq!(seen, [false]);
            assert!((0..1920).contains(&plan.x.expect("moved away")));
        }
    }

    #[test]
    fn a_first_click_far_away_or_much_later_stays_where_it_is() {
        for (gap, button, point) in [
            (600, Left, (100, 100)),
            (100, Left, (110, 100)),
            (100, Left, (100, 110)),
            (100, Right, (100, 100)),
        ] {
            let mut viewer = Viewer::new();
            viewer.press(0, Left, Some(1), (100, 100));
            assert_eq!(
                viewer.press(gap, button, Some(1), point),
                (AS_ASKED, vec![false])
            );
        }
    }

    #[test]
    fn presses_without_a_count_go_out_as_they_are() {
        let mut viewer = Viewer::new();
        for (gap, double) in [(0, false), (100, true), (100, false), (900, false)] {
            assert_eq!(
                viewer.press(gap, Left, None, (100, 100)),
                (AS_ASKED, vec![double])
            );
        }
    }

    #[test]
    fn a_double_click_begins_no_other() {
        let mut viewer = Viewer::new();
        viewer
            .clicks
            .double_click(Left, (100, 100), viewer.now);
        assert!(viewer.press(100, Left, Some(2), (100, 100)).0.click_before);
    }
}
