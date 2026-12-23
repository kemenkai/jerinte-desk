//! Tells a controller that moves the mouse by distances where the pointer is and whether it shows.
//!
//! Such a controller cannot know either: a game hides the pointer while the mouse turns the view and
//! shows it again in a menu. It asks for the reports with `MouseEvent.report_cursor`; one that does
//! not ask would draw a second pointer over the game, so it gets none.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

lazy_static::lazy_static! {
    static ref CONNS: Mutex<HashSet<i32>> = Default::default();
}

pub fn set_wanted(conn: i32, wanted: bool) {
    let mut conns = CONNS.lock().unwrap();
    if wanted {
        conns.insert(conn);
    } else {
        conns.remove(&conn);
    }
}

pub fn wanted_by() -> HashSet<i32> {
    CONNS.lock().unwrap().clone()
}

/// Where the pointer shows, `None` while it is hidden: where a hidden one is means nothing.
pub type Shown = Option<(i32, i32)>;

/// What each connection was told last.
#[derive(Default)]
pub struct Reports(HashMap<i32, Shown>);

impl Reports {
    /// The connections of `wanted` to tell about `now`. One that stopped asking is forgotten, so it
    /// is told anew when it asks again.
    pub fn due(&mut self, wanted: &HashSet<i32>, now: Shown) -> Vec<i32> {
        self.0.retain(|conn, _| wanted.contains(conn));
        wanted
            .iter()
            .copied()
            .filter(|conn| self.0.insert(*conn, now) != Some(now))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(conns: &[i32]) -> HashSet<i32> {
        conns.iter().copied().collect()
    }

    #[test]
    fn a_connection_is_told_at_first_and_then_of_changes_only() {
        let mut r = Reports::default();
        assert_eq!(r.due(&set(&[1]), None), vec![1]);
        assert!(r.due(&set(&[1]), None).is_empty());
        assert_eq!(r.due(&set(&[1]), Some((5, 6))), vec![1]);
        assert!(r.due(&set(&[1]), Some((5, 6))).is_empty());
        assert_eq!(r.due(&set(&[1]), Some((5, 7))), vec![1]);
        assert_eq!(r.due(&set(&[1]), None), vec![1]);
    }

    #[test]
    fn a_second_connection_does_not_repeat_the_report_to_the_first() {
        let mut r = Reports::default();
        r.due(&set(&[1]), Some((5, 6)));
        assert_eq!(r.due(&set(&[1, 2]), Some((5, 6))), vec![2]);
    }

    #[test]
    fn a_connection_that_asks_again_is_told_again() {
        let mut r = Reports::default();
        r.due(&set(&[1]), None);
        assert!(r.due(&set(&[]), None).is_empty());
        assert_eq!(r.due(&set(&[1]), None), vec![1]);
    }

    #[test]
    fn asking_and_leaving() {
        set_wanted(-71, true);
        assert!(wanted_by().contains(&-71));
        set_wanted(-71, false);
        assert!(!wanted_by().contains(&-71));
    }
}
