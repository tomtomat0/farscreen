use futures_util::Stream;
use std::any::type_name;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fmt;
use std::future::poll_fn;
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::task::{Context, Poll, Waker};

/// Far above what a working listener ever leaves waiting. Reaching it means that it is stuck.
const QUEUE_LIMIT: usize = 1024;

/// Says how a queue may shed an event, so that a slow listener never costs much memory.
///
/// The queue asks the type it holds. So a mailbox message that wraps an event should pass
/// `replaces` and `comes_after` on to it, or every position and every statistic waits by itself.
pub trait Event: 'static {
    /// `older` still waits and is pointless once this one is known. For events that tell the
    /// newest value of something (statistics, positions). Every other event is delivered.
    fn replaces(&self, _older: &Self) -> bool {
        false
    }

    /// `older` still waits and must be read before this one, so nothing in front of it is
    /// replaced. For events that tell steps and values at once, like "playing at 5 s": values of
    /// the same step shrink to the newest, but the steps keep their order and none is left out.
    fn comes_after(&self, _older: &Self) -> bool {
        false
    }

    /// Nothing follows this event. It is never dropped, and the stream ends after it.
    fn is_last(&self) -> bool {
        false
    }
}

/// "Something changed, read it again."
impl Event for () {
    fn replaces(&self, _older: &Self) -> bool {
        true
    }
}

impl<A: 'static, B: 'static> Event for (A, B) {}

/// Where a forwarded stream goes.
struct Target<E> {
    /// False when the mailbox takes nothing any more.
    put: Box<dyn Fn(Option<E>) -> bool>,
    is_closed: Box<dyn Fn() -> bool>,
}

struct Queue<E> {
    state: RefCell<State<E>>,
    senders: Cell<usize>,
}

struct State<E> {
    waiting: VecDeque<E>,
    waker: Option<Waker>,
    /// Set by `forward`: events go there and not into `waiting`.
    target: Option<Rc<Target<E>>>,
    /// Nothing will be added any more.
    ended: bool,
    /// The end needs no mark of its own, because the last event was one.
    ended_by_event: bool,
    listener_gone: bool,
    lost: u64,
}

impl<E: Event> Queue<E> {
    fn new() -> Rc<Self> {
        Rc::new(Self {
            state: RefCell::new(State {
                waiting: VecDeque::new(),
                waker: None,
                target: None,
                ended: false,
                ended_by_event: false,
                listener_gone: false,
                lost: 0,
            }),
            senders: Cell::new(1),
        })
    }

    fn push(&self, event: E) -> bool {
        let last = event.is_last();
        let mut state = self.state.borrow_mut();
        if state.ended || state.listener_gone {
            return false;
        }
        state.ended = last;
        state.ended_by_event = last;
        if let Some(target) = state.target.clone() {
            if last {
                state.target = None;
            }
            drop(state);
            let read = (target.put)(Some(event));
            if !read {
                self.listener_gone();
            }
            return read;
        }
        // Events are dropped after the borrow ends: they may own objects that send events.
        let mut shed = None;
        let newest_first = state.waiting.iter().enumerate().rev();
        let replaced = newest_first
            .take_while(|(_, old)| event.replaces(old) || !event.comes_after(old))
            .find(|(_, old)| event.replaces(old))
            .map(|(at, _)| at);
        if let Some(at) = replaced {
            shed = state.waiting.remove(at);
        } else if state.waiting.len() >= QUEUE_LIMIT {
            shed = state.waiting.pop_front();
            state.lost += 1;
            if state.lost.is_power_of_two() {
                tracing::error!(
                    "a listener of {} does not keep up, {} events lost",
                    type_name::<E>(),
                    state.lost
                );
            }
        }
        state.waiting.push_back(event);
        let waker = state.waker.take();
        drop(state);
        drop(shed);
        if let Some(waker) = waker {
            waker.wake();
        }
        true
    }

    fn end(&self) {
        let mut state = self.state.borrow_mut();
        if state.ended {
            return;
        }
        state.ended = true;
        let (target, waker) = (state.target.take(), state.waker.take());
        drop(state);
        if let Some(target) = target {
            (target.put)(None);
        }
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn is_closed(&self) -> bool {
        let state = self.state.borrow();
        if state.ended || state.listener_gone {
            return true;
        }
        let target = state.target.clone();
        drop(state);
        target.is_some_and(|target| (target.is_closed)())
    }

    fn pop(&self) -> Option<E> {
        self.state.borrow_mut().waiting.pop_front()
    }

    fn listener_gone(&self) {
        let mut state = self.state.borrow_mut();
        state.listener_gone = true;
        let dropped = (state.target.take(), std::mem::take(&mut state.waiting));
        drop(state);
        drop(dropped);
    }
}

/// Queue with one listener. The sender can be cloned, so this is also the mailbox of a task that
/// owns something: several sources put their events into it and keep one order.
pub fn events<E: Event>() -> (EventSender<E>, EventStream<E>) {
    let queue = Queue::new();
    (EventSender(queue.clone()), EventStream(queue))
}

/// Puts events into the queue of one [`EventStream`]. Runs no foreign code.
pub struct EventSender<E: Event>(Rc<Queue<E>>);

impl<E: Event> EventSender<E> {
    /// False when nobody will read it: the listener is gone, or the last event was sent. With
    /// [`EventStream::forward`] the mailbox behind it counts.
    pub fn send(&self, event: E) -> bool {
        self.0.push(event)
    }

    /// Whether [`send`](Self::send) would return false.
    pub fn is_closed(&self) -> bool {
        self.0.is_closed()
    }
}

impl<E: Event> Clone for EventSender<E> {
    fn clone(&self) -> Self {
        self.0.senders.set(self.0.senders.get() + 1);
        Self(self.0.clone())
    }
}

impl<E: Event> Drop for EventSender<E> {
    fn drop(&mut self) {
        let left = self.0.senders.get() - 1;
        self.0.senders.set(left);
        if left == 0 {
            self.0.end();
        }
    }
}

/// The listener's end. Ends after the last event, or when every sender is gone.
pub struct EventStream<E: Event>(Rc<Queue<E>>);

impl<E: Event> EventStream<E> {
    /// Waits for the next event. Nothing is lost when the returned future is dropped.
    pub async fn recv(&mut self) -> Option<E> {
        poll_fn(|cx| self.poll_recv(cx)).await
    }

    /// An event that is already there.
    pub fn try_recv(&mut self) -> Option<E> {
        self.0.pop()
    }

    fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<E>> {
        let mut state = self.0.state.borrow_mut();
        if let Some(event) = state.waiting.pop_front() {
            return Poll::Ready(Some(event));
        }
        if state.ended {
            return Poll::Ready(None);
        }
        state.waker = Some(cx.waker().clone());
        Poll::Pending
    }

    /// Passes every event on into the mailbox `to`, those already waiting first. `wrap` gets
    /// `None` once when the source went away without a last event; it must only build a value.
    pub fn forward<M: Event>(
        self,
        to: &EventSender<M>,
        wrap: impl Fn(Option<E>) -> M + 'static,
    ) -> Lease {
        self.forward_some(to, move |event| Some(wrap(event)))
    }

    fn forward_some<M: Event>(
        self,
        to: &EventSender<M>,
        wrap: impl Fn(Option<E>) -> Option<M> + 'static,
    ) -> Lease {
        let mailbox = to.0.clone();
        let to = to.clone();
        let target = Rc::new(Target {
            put: Box::new(move |event| wrap(event).is_none_or(|message| to.send(message))),
            is_closed: Box::new(move || mailbox.is_closed()),
        });
        while let Some(event) = self.0.pop() {
            (target.put)(Some(event));
        }
        let mut state = self.0.state.borrow_mut();
        let (ended, marked) = (state.ended, state.ended_by_event);
        if !ended {
            state.target = Some(target.clone());
        }
        drop(state);
        if ended && !marked {
            (target.put)(None);
        }
        Lease::new(move || drop(self))
    }
}

impl<E: Event> Stream for EventStream<E> {
    type Item = E;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<E>> {
        self.get_mut().poll_recv(cx)
    }
}

impl<E: Event> Drop for EventStream<E> {
    fn drop(&mut self) {
        self.0.listener_gone();
    }
}

impl<E: Event> fmt::Debug for EventStream<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "EventStream<{}>", type_name::<E>())
    }
}

/// Events of a service for any number of listeners, each with its own queue. Listeners run later,
/// in their own tasks. Change the state first, then emit, so that a listener can read it.
pub struct Events<E: Event + Clone>(RefCell<Vec<Weak<Queue<E>>>>);

impl<E: Event + Clone> Events<E> {
    pub fn new() -> Self {
        Self(RefCell::default())
    }

    /// Only adds to queues. Calls nobody.
    pub fn emit(&self, event: E) {
        for queue in self.listeners() {
            queue.push(event.clone());
        }
    }

    pub fn subscribe(&self) -> EventStream<E> {
        let queue = Queue::new();
        let mut all = self.0.borrow_mut();
        // A service that rarely emits would otherwise collect those that are gone.
        all.retain(|listener| listener.strong_count() > 0);
        all.push(Rc::downgrade(&queue));
        EventStream(queue)
    }

    /// [`EventStream::forward`] for a service, which outlives its listeners.
    pub fn forward<M: Event>(&self, to: &EventSender<M>, wrap: impl Fn(E) -> M + 'static) -> Lease {
        self.subscribe()
            .forward_some(to, move |event| event.map(&wrap))
    }

    fn listeners(&self) -> Vec<Rc<Queue<E>>> {
        let mut all = self.0.borrow_mut();
        let mut listeners = Vec::with_capacity(all.len());
        all.retain(|queue| queue.upgrade().map(|q| listeners.push(q)).is_some());
        listeners
    }
}

impl<E: Event + Clone> Default for Events<E> {
    fn default() -> Self {
        Self::new()
    }
}

impl<E: Event + Clone> Drop for Events<E> {
    fn drop(&mut self) {
        for queue in self.listeners() {
            queue.end();
        }
    }
}

/// Undoes something when dropped: a subscription, a published file, a power request.
#[must_use = "dropping it undoes what it stands for"]
#[derive(Default)]
pub struct Lease(Option<Box<dyn FnOnce()>>);

impl Lease {
    pub fn new(undo: impl FnOnce() + 'static) -> Self {
        Self(Some(Box::new(undo)))
    }

    /// Stands for nothing.
    pub fn none() -> Self {
        Self(None)
    }

    /// One lease for both. This one is undone first.
    pub fn and(self, other: Self) -> Self {
        Self::new(move || {
            drop(self);
            drop(other);
        })
    }

    /// Never undone: whatever the lease holds stays alive until the process ends, so a forwarding
    /// goes on and both parts of [`and`](Self::and) stay in force. For wiring that is done once,
    /// because the memory is never given back.
    pub fn keep(mut self) {
        std::mem::forget(self.0.take());
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(undo) = self.0.take() {
            undo();
        }
    }
}

impl fmt::Debug for Lease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Lease")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::drain;
    use futures_util::{FutureExt, StreamExt};

    #[derive(Debug, Clone, PartialEq)]
    enum Move {
        Step(u32),
        Position(u32),
        End,
    }

    impl Event for Move {
        fn replaces(&self, older: &Self) -> bool {
            matches!((self, older), (Self::Position(_), Self::Position(_)))
        }

        fn is_last(&self) -> bool {
            *self == Self::End
        }
    }

    /// "emitter delivers, unsubscribes and isolates listener errors". A listener that panics can
    /// only take its own task down, because `emit` calls nobody.
    #[tokio::test(flavor = "local")]
    async fn events_reach_every_listener_until_it_is_dropped() {
        let events = Events::new();
        let (mut a, b) = (events.subscribe(), events.subscribe());
        let broken = tokio::task::spawn_local(async move {
            let mut b = b;
            b.recv().await;
            panic!("boom");
        });
        events.emit((1, ()));
        assert_eq!(a.recv().await, Some((1, ())));
        assert!(broken.await.is_err());
        events.emit((2, ()));
        assert_eq!(events.listeners().len(), 1);
        assert_eq!(a.try_recv(), Some((2, ())));
        drop(events);
        assert_eq!(a.recv().await, None);
    }

    #[test]
    fn newer_values_replace_waiting_ones_and_the_rest_keeps_its_order() {
        let (send, mut stream) = events();
        for event in [
            Move::Position(1),
            Move::Step(1),
            Move::Position(2),
            Move::Step(2),
        ] {
            assert!(send.send(event));
        }
        assert_eq!(
            drain(&mut stream),
            [Move::Step(1), Move::Position(2), Move::Step(2)]
        );
    }

    #[tokio::test(flavor = "local")]
    async fn the_last_event_survives_a_full_queue_and_ends_the_stream() {
        let (send, mut stream) = events();
        for n in 0..5000 {
            send.send(Move::Step(n));
        }
        assert!(send.send(Move::End));
        assert!(send.is_closed());
        assert!(!send.send(Move::Step(0)));
        let all: Vec<_> = stream.by_ref().collect().await;
        assert_eq!(all.len(), QUEUE_LIMIT);
        assert_eq!(all[all.len() - 2..], [Move::Step(4999), Move::End]);
        assert_eq!(stream.recv().await, None);
    }

    #[tokio::test(flavor = "local")]
    async fn a_waiting_listener_wakes_and_a_dropped_wait_loses_nothing() {
        let (send, mut stream) = events();
        assert!(stream.recv().now_or_never().is_none());
        tokio::task::spawn_local(async move { send.send(Move::Step(7)) });
        assert_eq!(stream.recv().await, Some(Move::Step(7)));
        assert_eq!(stream.recv().await, None);
    }

    #[test]
    fn a_mailbox_keeps_the_order_of_several_sources() {
        #[derive(Debug, PartialEq)]
        enum Message {
            A(Option<Move>),
            B(u8),
        }
        impl Event for Message {}

        let (mailbox, mut inbox) = events();
        let (a, stream) = events();
        a.send(Move::Step(1));
        let a_lease = stream.forward(&mailbox, Message::A);
        let b = Events::new();
        let b_lease = b.forward(&mailbox, |(n, ())| Message::B(n));
        b.emit((1, ()));
        a.send(Move::Step(2));
        b.emit((2, ()));
        drop(b_lease);
        b.emit((3, ()));
        drop(a);
        assert_eq!(
            drain(&mut inbox),
            [
                Message::A(Some(Move::Step(1))),
                Message::B(1),
                Message::A(Some(Move::Step(2))),
                Message::B(2),
                Message::A(None),
            ]
        );
        drop(a_lease);

        // A last event is its own mark, whether it came before or after `forward`.
        for early in [true, false] {
            let (a, stream) = events();
            if early {
                a.send(Move::End);
            }
            let _lease = stream.forward(&mailbox, Message::A);
            a.send(Move::End);
            drop(a);
            assert_eq!(drain(&mut inbox), [Message::A(Some(Move::End))]);
        }
    }

    #[test]
    fn an_event_that_owns_a_sender_can_be_shed() {
        struct Owner(#[expect(dead_code)] Option<EventSender<Owner>>);
        impl Event for Owner {
            fn replaces(&self, _older: &Self) -> bool {
                true
            }
        }
        let (send, mut stream) = events();
        send.send(Owner(Some(send.clone())));
        send.send(Owner(None));
        assert_eq!(drain(&mut stream).len(), 1);
    }

    #[test]
    fn a_kept_forwarding_goes_on() {
        let (mailbox, mut inbox) = events();
        let (a, stream) = events();
        stream.forward(&mailbox, |event| (event, ())).keep();
        let b = Events::new();
        b.forward(&mailbox, |event| (Some(event), ())).keep();
        a.send(Move::Step(1));
        b.emit(Move::Step(2));
        assert_eq!(
            drain(&mut inbox),
            [(Some(Move::Step(1)), ()), (Some(Move::Step(2)), ())]
        );
    }

    #[test]
    fn a_source_learns_that_the_mailbox_behind_it_is_gone() {
        let (mailbox, inbox) = events();
        let (between, stream) = events();
        let _second = stream.forward(&mailbox, |event| (event, ()));
        let (a, stream) = events();
        let _first = stream.forward(&between, |event| (event, ()));
        assert!(!a.is_closed());
        assert!(a.send(Move::Step(1)));
        drop(inbox);
        assert!(a.is_closed() && between.is_closed());
        assert!(!a.send(Move::Step(2)));
        assert!(a.is_closed());
    }

    #[test]
    fn values_are_not_replaced_across_a_step() {
        #[derive(Debug, Clone, PartialEq)]
        enum Report {
            At(char, u32),
            Other,
        }
        use Report::{At, Other};
        impl Event for Report {
            fn replaces(&self, older: &Self) -> bool {
                matches!((self, older), (At(a, _), At(b, _)) if a == b)
            }
            fn comes_after(&self, older: &Self) -> bool {
                matches!((self, older), (At(..), At(..)))
            }
        }
        let (send, mut stream) = events();
        for event in [At('a', 1), Other, At('a', 2), At('b', 3), Other, At('a', 4)] {
            send.send(event);
        }
        assert_eq!(
            drain(&mut stream),
            [Other, At('a', 2), At('b', 3), Other, At('a', 4)]
        );
    }

    #[test]
    fn listeners_that_are_gone_are_forgotten() {
        let events = Events::<Move>::new();
        for _ in 0..1000 {
            drop(events.subscribe());
        }
        assert!(events.0.borrow().len() <= 1);
    }

    #[test]
    fn a_shed_event_may_send_on_the_same_queue() {
        struct Loud(Option<EventSender<Loud>>, u32);
        impl Event for Loud {
            fn replaces(&self, _older: &Self) -> bool {
                self.1 == 2
            }
        }
        impl Drop for Loud {
            fn drop(&mut self) {
                if let Some(send) = self.0.take() {
                    send.send(Loud(None, 3));
                }
            }
        }
        let (send, mut stream) = events();
        send.send(Loud(Some(send.clone()), 1));
        send.send(Loud(None, 2));
        let left: Vec<_> = drain(&mut stream).iter().map(|event| event.1).collect();
        assert_eq!(left, [2, 3]);
    }

    #[test]
    fn a_lease_is_undone_once() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let note = |n: u8| {
            let log = log.clone();
            Lease::new(move || log.borrow_mut().push(n))
        };
        drop(note(1).and(note(2)));
        note(3).keep();
        note(4).and(note(5)).keep();
        drop(Lease::none());
        assert_eq!(*log.borrow(), [1, 2]);
    }
}
