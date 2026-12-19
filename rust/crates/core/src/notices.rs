use crate::{Events, Lease, WallClock, ids, spawn_scoped};
use farscreen_model::{Notice, NoticeLevel};
use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::time::Duration;

const INFO_LASTS: Duration = Duration::from_secs(8);
const MAX_NOTICES: usize = 6;

/// Messages for the user, shown at the top of the panel: at most 6, and `Info` goes after 8 s.
pub struct Notices {
    me: Weak<Self>,
    clock: Rc<dyn WallClock>,
    shown: RefCell<Vec<Shown>>,
    changed: Events<()>,
}

struct Shown {
    notice: Notice,
    /// Takes an `Info` away when its time is up.
    timer: Option<Lease>,
}

impl Notices {
    pub fn new(clock: Rc<dyn WallClock>) -> Rc<Self> {
        Rc::new_cyclic(|me| Self {
            me: me.clone(),
            clock,
            shown: RefCell::default(),
            changed: Events::new(),
        })
    }

    /// Shows a message and returns its id. One with the same text and receiver is renewed.
    pub fn add(
        &self,
        level: NoticeLevel,
        text: impl Into<String>,
        receiver_id: Option<&str>,
    ) -> String {
        let text = text.into();
        let at = self.clock.now_ms();
        let mut shown = self.shown.borrow_mut();
        let same =
            |s: &Shown| s.notice.text == text && s.notice.receiver_id.as_deref() == receiver_id;
        let id = if let Some(old) = shown.iter_mut().find(|s| same(s)) {
            old.notice.at = at;
            old.notice.level = level;
            old.timer = self.timer(level, &old.notice.id);
            old.notice.id.clone()
        } else {
            let id = ids::random_id(8);
            shown.push(Shown {
                timer: self.timer(level, &id),
                notice: Notice {
                    id: id.clone(),
                    level,
                    text,
                    receiver_id: receiver_id.map(str::to_owned),
                    at,
                },
            });
            if shown.len() > MAX_NOTICES {
                shown.remove(0);
            }
            id
        };
        drop(shown);
        self.changed.emit(());
        id
    }

    pub fn dismiss(&self, id: &str) {
        let mut shown = self.shown.borrow_mut();
        let before = shown.len();
        shown.retain(|s| s.notice.id != id);
        let removed = shown.len() != before;
        drop(shown);
        if removed {
            self.changed.emit(());
        }
    }

    pub fn list(&self) -> Vec<Notice> {
        let shown = self.shown.borrow();
        shown.iter().map(|s| s.notice.clone()).collect()
    }

    /// The list changed.
    pub fn events(&self) -> &Events<()> {
        &self.changed
    }

    fn timer(&self, level: NoticeLevel, id: &str) -> Option<Lease> {
        if level != NoticeLevel::Info {
            return None;
        }
        let (me, id) = (self.me.clone(), id.to_owned());
        Some(spawn_scoped("notice timer", async move {
            tokio::time::sleep(INFO_LASTS).await;
            if let Some(me) = me.upgrade() {
                me.dismiss(&id);
            }
            Ok(())
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{FakeClock, drain};

    fn texts(notices: &Notices) -> Vec<String> {
        notices.list().into_iter().map(|n| n.text).collect()
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn notices_deduplicate_and_cap() {
        let clock = FakeClock::new(1000);
        let board = Notices::new(clock.clone());
        let mut changes = board.events().subscribe();
        let a = board.add(NoticeLevel::Warning, "Same text", None);
        clock.set(2000);
        let b = board.add(NoticeLevel::Error, "Same text", None);
        assert_eq!(a, b);
        let list = board.list();
        assert_eq!(
            (list.len(), list[0].level, list[0].at),
            (1, NoticeLevel::Error, 2000)
        );
        // The same text about another receiver is another message.
        board.add(NoticeLevel::Error, "Same text", Some("cast:tv"));
        assert_eq!(board.list().len(), 2);
        for i in 0..10 {
            board.add(NoticeLevel::Warning, format!("n{i}"), None);
        }
        assert_eq!(texts(&board), ["n4", "n5", "n6", "n7", "n8", "n9"]);
        board.dismiss(&board.list()[0].id);
        assert_eq!(board.list().len(), 5);
        assert_eq!(drain(&mut changes).len(), 1);
        board.dismiss("unknown");
        assert_eq!(drain(&mut changes).len(), 0);
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn information_goes_by_itself_and_renewing_it_starts_over() {
        let board = Notices::new(FakeClock::new(0));
        board.add(NoticeLevel::Info, "Saved", None);
        board.add(NoticeLevel::Info, "Raised", None);
        board.add(NoticeLevel::Warning, "Stays", None);
        tokio::time::sleep(Duration::from_secs(5)).await;
        board.add(NoticeLevel::Info, "Saved", None);
        board.add(NoticeLevel::Warning, "Raised", None);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(texts(&board), ["Saved", "Raised", "Stays"]);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(texts(&board), ["Raised", "Stays"]);
    }
}
