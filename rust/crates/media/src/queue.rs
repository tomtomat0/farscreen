//! Play order of the queue: the user's order or a stable shuffled one, repeat modes, and where to
//! go on after the current item was removed. Pure bookkeeping over item ids.

use farscreen_model::RepeatMode;
use std::hash::{BuildHasher, Hasher, RandomState};

/// A number in `0..max`; `max` is at least 1.
pub type Random = Box<dyn FnMut(usize) -> usize>;

/// A random number without another crate: every `RandomState` has fresh keys.
fn system_random(max: usize) -> usize {
    let value = RandomState::new().build_hasher().finish();
    (value % max.max(1) as u64) as usize
}

/// The order in which the queue plays.
pub struct PlayOrder {
    /// Ids in the order the user arranged them.
    pub ids: Vec<String>,
    /// The item that is loaded.
    pub current: Option<String>,
    /// What happens at the end and after each item.
    pub repeat: RepeatMode,
    shuffled: Option<Vec<String>>,
    /// Set when the current item was removed: "next" goes on with this id, or `None` when the
    /// end was reached.
    resume: Option<Option<String>>,
    random: Random,
}

impl Default for PlayOrder {
    fn default() -> Self {
        Self::new(Box::new(system_random))
    }
}

impl PlayOrder {
    /// An empty order that shuffles with `random`.
    pub fn new(random: Random) -> Self {
        Self {
            ids: Vec::new(),
            current: None,
            repeat: RepeatMode::Off,
            shuffled: None,
            resume: None,
            random,
        }
    }

    /// Whether the order is shuffled.
    pub fn shuffle(&self) -> bool {
        self.shuffled.is_some()
    }

    /// Ids in play order.
    pub fn order(&self) -> &[String] {
        self.shuffled.as_deref().unwrap_or(&self.ids)
    }

    fn pick(&mut self, max: usize) -> usize {
        (self.random)(max.max(1)).min(max.saturating_sub(1))
    }

    /// Shuffles anew, starting with the current item, or goes back to the user's order.
    pub fn set_shuffle(&mut self, on: bool) {
        if on == self.shuffle() {
            return;
        }
        if !on {
            self.shuffled = None;
            return;
        }
        let mut rest: Vec<String> = self
            .ids
            .iter()
            .filter(|id| Some(*id) != self.current.as_ref())
            .cloned()
            .collect();
        for i in (1..rest.len()).rev() {
            let j = self.pick(i + 1);
            rest.swap(i, j);
        }
        let mut order = Vec::with_capacity(self.ids.len());
        if let Some(current) = self.current.clone().filter(|c| self.ids.contains(c)) {
            order.push(current);
        }
        order.extend(rest);
        self.shuffled = Some(order);
    }

    /// Appends items. In a shuffled order they land somewhere after the current one, so they
    /// still get their turn.
    pub fn add(&mut self, ids: &[String]) {
        self.ids.extend(ids.iter().cloned());
        let Some(mut shuffled) = self.shuffled.take() else {
            return;
        };
        let after = self
            .current
            .as_ref()
            .and_then(|c| shuffled.iter().position(|id| id == c))
            .map_or(0, |at| at + 1);
        for id in ids {
            let place = after + self.pick(shuffled.len() - after + 1);
            shuffled.insert(place.min(shuffled.len()), id.clone());
        }
        self.shuffled = Some(shuffled);
    }

    /// Removes an item. When it is the current one, "next" goes on with the one after it.
    pub fn remove(&mut self, id: &str) {
        let all = self.order();
        let following = all
            .iter()
            .position(|x| x == id)
            .and_then(|at| all.get(at + 1))
            .cloned();
        if self.current.as_deref() == Some(id) {
            self.resume = Some(following);
            self.current = None;
        } else if matches!(&self.resume, Some(Some(r)) if r == id) {
            self.resume = Some(following);
        }
        self.ids.retain(|x| x != id);
        if let Some(shuffled) = &mut self.shuffled {
            shuffled.retain(|x| x != id);
        }
    }

    /// Removes everything.
    pub fn clear(&mut self) {
        self.ids.clear();
        self.current = None;
        self.resume = None;
        if let Some(shuffled) = &mut self.shuffled {
            shuffled.clear();
        }
    }

    /// Moves an item in the user's order; positions outside mean the nearest end. Returns
    /// whether anything changed.
    pub fn move_to(&mut self, id: &str, to: i64) -> bool {
        let Some(from) = self.ids.iter().position(|x| x == id) else {
            return false;
        };
        let last = self.ids.len() - 1;
        let to = usize::try_from(to.max(0)).unwrap_or(usize::MAX).min(last);
        if to == from {
            return false;
        }
        let item = self.ids.remove(from);
        self.ids.insert(to, item);
        true
    }

    /// Sets the item that is loaded.
    pub fn set_current(&mut self, id: Option<String>) {
        if id.is_some() {
            self.resume = None;
        }
        self.current = id;
    }

    /// The next item with repeat and shuffle; `playable` leaves out items that cannot play.
    /// `manual`: the user asked, so "repeat one" goes on to the next.
    pub fn next(&self, manual: bool, playable: impl Fn(&str) -> bool) -> Option<String> {
        let all = self.order();
        let first = all.iter().find(|id| playable(id))?;
        let wrap = || (self.repeat != RepeatMode::Off).then(|| first.clone());
        let after = |at: usize| {
            let rest = all.get(at..).unwrap_or_default();
            rest.iter().find(|id| playable(id)).cloned()
        };
        let Some(current) = &self.current else {
            return match &self.resume {
                None => Some(first.clone()),
                Some(None) => wrap(),
                Some(Some(anchor)) => {
                    let at = all.iter().position(|x| x == anchor).unwrap_or(0);
                    after(at).or_else(wrap)
                }
            };
        };
        let at = all.iter().position(|x| x == current);
        if self.repeat == RepeatMode::One && !manual && playable(current) && at.is_some() {
            return Some(current.clone());
        }
        match at {
            None => Some(first.clone()),
            Some(at) => after(at + 1).or_else(wrap),
        }
    }

    /// The item before the current one, with repeat and shuffle.
    pub fn previous(&self, playable: impl Fn(&str) -> bool) -> Option<String> {
        let all = self.order();
        let last = all.iter().rev().find(|id| playable(id))?;
        let wrap = || (self.repeat != RepeatMode::Off).then(|| last.clone());
        let at = match (&self.current, &self.resume) {
            (Some(current), _) => all.iter().position(|x| x == current)?,
            (None, Some(None)) => all.len(),
            (None, Some(Some(anchor))) => all.iter().position(|x| x == anchor)?,
            (None, None) => return None,
        };
        let before = all.get(..at).unwrap_or_default();
        before
            .iter()
            .rev()
            .find(|id| playable(id))
            .cloned()
            .or_else(wrap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    fn all(_: &str) -> bool {
        true
    }

    fn set(o: &mut PlayOrder, id: &str) {
        o.set_current(Some(id.to_owned()));
    }

    #[test]
    fn repeat_modes_ends_of_the_queue_manual_skip_in_repeat_one() {
        let mut o = PlayOrder::default();
        o.add(&ids(&["a", "b", "c"]));
        assert_eq!(o.next(false, all).as_deref(), Some("a"));
        set(&mut o, "a");
        assert_eq!(o.next(false, all).as_deref(), Some("b"));
        assert_eq!(o.previous(all), None);
        set(&mut o, "c");
        assert_eq!(o.next(false, all), None);
        o.repeat = RepeatMode::All;
        assert_eq!(o.next(false, all).as_deref(), Some("a"));
        assert_eq!(o.previous(all).as_deref(), Some("b"));
        set(&mut o, "a");
        assert_eq!(o.previous(all).as_deref(), Some("c"));
        o.repeat = RepeatMode::One;
        assert_eq!(o.next(false, all).as_deref(), Some("a"));
        assert_eq!(o.next(true, all).as_deref(), Some("b"));
        set(&mut o, "c");
        assert_eq!(o.next(true, all).as_deref(), Some("a"));
        o.repeat = RepeatMode::Off;
        // Items that cannot play are skipped.
        set(&mut o, "a");
        assert_eq!(o.next(false, |id| id != "b").as_deref(), Some("c"));
    }

    #[test]
    fn removing_the_current_item_continues_after_it_and_move() {
        let mut o = PlayOrder::default();
        o.add(&ids(&["a", "b", "c", "d"]));
        set(&mut o, "b");
        o.remove("b");
        assert_eq!(o.current, None);
        assert_eq!(o.next(true, all).as_deref(), Some("c"));
        assert_eq!(o.previous(all).as_deref(), Some("a"));
        o.remove("c"); // the item "next" would have gone on with
        assert_eq!(o.next(true, all).as_deref(), Some("d"));
        set(&mut o, "d");
        o.remove("d");
        assert_eq!(o.next(true, all), None);
        assert_eq!(o.previous(all).as_deref(), Some("a"));
        o.repeat = RepeatMode::All;
        assert_eq!(o.next(true, all).as_deref(), Some("a"));
        o.add(&ids(&["x", "y"]));
        assert!(o.move_to("y", 0));
        assert_eq!(o.ids, ids(&["y", "a", "x"]));
        assert!(o.move_to("y", 99));
        assert_eq!(o.ids, ids(&["a", "x", "y"]));
        assert!(!o.move_to("nope", 1));
        assert!(!o.move_to("a", -5));
        o.clear();
        assert_eq!(o.next(true, all), None);
    }

    #[test]
    fn shuffle_is_stable_starts_with_the_current_item_and_places_new_items_later() {
        let mut seed = 7usize;
        let mut o = PlayOrder::new(Box::new(move |max| {
            seed = (seed * 31 + 11) % 1009;
            seed % max
        }));
        let list: Vec<String> = (0..12).map(|i| format!("i{i}")).collect();
        o.add(&list);
        set(&mut o, "i5");
        o.set_shuffle(true);
        let order = o.order().to_vec();
        assert_eq!(order[0], "i5");
        let mut sorted = order.clone();
        sorted.sort();
        let mut expected = list.clone();
        expected.sort();
        assert_eq!(sorted, expected);
        assert_ne!(order, list);
        // Walk the whole order: every item once, then the end.
        let mut seen = vec!["i5".to_owned()];
        while let Some(id) = o.next(false, all) {
            seen.push(id.clone());
            o.set_current(Some(id));
        }
        assert_eq!(seen, order);
        o.repeat = RepeatMode::All;
        assert_eq!(o.next(false, all).as_ref(), Some(&order[0])); // the same order again
        o.set_current(Some(order[3].clone()));
        o.add(&ids(&["new"]));
        let place = o.order().iter().position(|x| x == "new");
        assert!(place.is_some_and(|p| p > 3));
        o.set_shuffle(false);
        let mut all_ids = list;
        all_ids.push("new".into());
        assert_eq!(o.order(), all_ids.as_slice());
    }
}
