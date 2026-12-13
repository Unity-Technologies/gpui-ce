//! Maps a platform's touch ids onto GPUI's never-reused [`TouchId`]s.

use crate::{Pixels, Point, TouchEvent, TouchId, TouchPhase};
use smallvec::SmallVec;

/// The fingers on a touchscreen.
///
/// Platforms give each touch an id they may reuse, and some of their up and
/// cancel events carry no position or window. Each touch keeps the window it
/// began in and where it last was. GPUI's [`TouchId`]s are not reused.
pub struct TouchTracker<Window, Key = u64> {
    active: Vec<ActiveTouch<Window, Key>>,
    next_id: u64,
}

struct ActiveTouch<Window, Key> {
    key: Key,
    id: TouchId,
    window: Window,
    position: Point<Pixels>,
}

impl<Window, Key> Default for TouchTracker<Window, Key> {
    fn default() -> Self {
        Self {
            active: Vec::new(),
            next_id: 0,
        }
    }
}

impl<Window: Clone, Key: Copy + PartialEq> TouchTracker<Window, Key> {
    /// A touch went down. Returns a cancel for any touch still holding `key`,
    /// then the start of the new one.
    pub fn down(
        &mut self,
        key: Key,
        window: Window,
        position: Point<Pixels>,
    ) -> SmallVec<[(Window, TouchEvent); 2]> {
        // A platform that lost a touch's up and gives its id out again
        // would otherwise leave GPUI waiting for that touch to end.
        let mut events: SmallVec<[(Window, TouchEvent); 2]> = self
            .remove(key, TouchPhase::Cancelled)
            .into_iter()
            .collect();
        self.next_id += 1;
        let id = TouchId(self.next_id);
        self.active.push(ActiveTouch {
            key,
            id,
            window: window.clone(),
            position,
        });
        events.push((window, touch_event(id, TouchPhase::Started, position)));
        events
    }

    /// A touch moved. `None` when `key` is not down.
    pub fn motion(&mut self, key: Key, position: Point<Pixels>) -> Option<(Window, TouchEvent)> {
        let touch = self.active.iter_mut().find(|touch| touch.key == key)?;
        touch.position = position;
        Some((
            touch.window.clone(),
            touch_event(touch.id, TouchPhase::Moved, position),
        ))
    }

    /// A touch lifted. It ends where it last was.
    pub fn up(&mut self, key: Key) -> Option<(Window, TouchEvent)> {
        self.remove(key, TouchPhase::Ended)
    }

    /// One touch was taken by the system.
    pub fn cancel_one(&mut self, key: Key) -> Option<(Window, TouchEvent)> {
        self.remove(key, TouchPhase::Cancelled)
    }

    /// The system took every touch, such as for a gesture of its own.
    pub fn cancel_all(&mut self) -> Vec<(Window, TouchEvent)> {
        self.active
            .drain(..)
            .map(|touch| {
                (
                    touch.window,
                    touch_event(touch.id, TouchPhase::Cancelled, touch.position),
                )
            })
            .collect()
    }

    /// Drops the touches of a window that closed.
    pub fn forget_window(&mut self, mut closed: impl FnMut(&Window) -> bool) {
        self.active.retain(|touch| !closed(&touch.window));
    }

    fn remove(&mut self, key: Key, phase: TouchPhase) -> Option<(Window, TouchEvent)> {
        let index = self.active.iter().position(|touch| touch.key == key)?;
        let touch = self.active.remove(index);
        Some((touch.window, touch_event(touch.id, phase, touch.position)))
    }
}

fn touch_event(id: TouchId, phase: TouchPhase, position: Point<Pixels>) -> TouchEvent {
    TouchEvent {
        id,
        phase,
        position,
        predicted_position: None,
        force: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{point, px};

    type Steps = Vec<(&'static str, u64, TouchPhase, Point<Pixels>)>;

    fn steps(events: impl IntoIterator<Item = (&'static str, TouchEvent)>) -> Steps {
        events
            .into_iter()
            .map(|(window, event)| (window, event.id.0, event.phase, event.position))
            .collect()
    }

    #[test]
    fn a_touch_stays_with_its_window_and_ends_where_it_last_was() {
        let mut touches = TouchTracker::<&'static str>::default();
        let start = point(px(10.), px(20.));
        let moved = point(px(30.), px(25.));
        assert_eq!(
            steps(touches.down(0, "A", start)),
            [("A", 1, TouchPhase::Started, start)]
        );
        assert_eq!(
            steps(touches.motion(0, moved)),
            [("A", 1, TouchPhase::Moved, moved)]
        );
        assert_eq!(steps(touches.up(0)), [("A", 1, TouchPhase::Ended, moved)]);
        assert!(touches.motion(0, start).is_none());
        assert!(touches.up(0).is_none());
    }

    #[test]
    fn a_reused_key_gets_a_new_id() {
        let mut touches = TouchTracker::<&'static str>::default();
        let p = point(px(1.), px(2.));
        touches.down(0, "A", p);
        touches.up(0);
        assert_eq!(
            steps(touches.down(0, "B", p)),
            [("B", 2, TouchPhase::Started, p)]
        );
    }

    #[test]
    fn a_key_that_returns_without_an_up_cancels_the_old_touch() {
        let mut touches = TouchTracker::<&'static str>::default();
        let first = point(px(1.), px(2.));
        let second = point(px(3.), px(4.));
        touches.down(5, "A", first);
        assert_eq!(
            steps(touches.down(5, "A", second)),
            [
                ("A", 1, TouchPhase::Cancelled, first),
                ("A", 2, TouchPhase::Started, second),
            ]
        );
    }

    #[test]
    fn two_fingers_keep_separate_ids_and_cancel_independently() {
        let mut touches = TouchTracker::<&'static str>::default();
        let a = point(px(1.), px(2.));
        let b = point(px(3.), px(4.));
        touches.down(0, "A", a);
        touches.down(1, "B", b);
        assert_eq!(
            steps(touches.cancel_one(1)),
            [("B", 2, TouchPhase::Cancelled, b)]
        );
        assert_eq!(steps(touches.up(0)), [("A", 1, TouchPhase::Ended, a)]);
    }

    #[test]
    fn cancel_all_ends_every_touch_and_forget_window_drops_them() {
        let mut touches = TouchTracker::<&'static str>::default();
        let a = point(px(1.), px(2.));
        let b = point(px(3.), px(4.));
        touches.down(0, "A", a);
        touches.down(1, "B", b);
        assert_eq!(
            steps(touches.cancel_all()),
            [
                ("A", 1, TouchPhase::Cancelled, a),
                ("B", 2, TouchPhase::Cancelled, b),
            ]
        );
        assert!(touches.up(0).is_none());
        assert!(touches.cancel_all().is_empty());

        touches.down(0, "A", a);
        touches.down(1, "B", b);
        touches.forget_window(|window| *window == "A");
        assert!(touches.motion(0, b).is_none());
        assert_eq!(steps(touches.cancel_all()).len(), 1);
    }
}
