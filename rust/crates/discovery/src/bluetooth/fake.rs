//! A Bluetooth source for tests: never touches the real radio.

use super::{BleEvent, BleSink, BluetoothSource, RadioSink};
use farscreen_core::Lease;
use farscreen_model::BluetoothState;
use std::cell::{Cell, RefCell};
use std::net::Ipv4Addr;
use std::rc::Rc;

/// Records what discovery asked for; the test says what is heard.
#[derive(Default)]
pub(crate) struct FakeBluetooth {
    radio: RefCell<Option<RadioSink>>,
    /// Every scan started, newest last.
    scans: RefCell<Vec<BleSink>>,
    /// Scans whose lease is alive.
    pub active: Rc<Cell<usize>>,
    /// Radio watches whose lease is alive.
    pub watching: Rc<Cell<usize>>,
}

impl FakeBluetooth {
    /// A source with the radio unknown and no scans.
    pub fn new() -> Rc<Self> {
        Rc::default()
    }

    /// Scans started so far.
    pub fn started(&self) -> usize {
        self.scans.borrow().len()
    }

    /// The radio changed. False when nobody watches it.
    pub fn set_radio(&self, state: BluetoothState) -> bool {
        let radio = self.radio.borrow();
        radio.as_ref().map(|sink| sink.send(state)).is_some()
    }

    /// The source lets go of the radio, as the Windows one does after finding none.
    pub fn release_radio(&self) {
        self.radio.borrow_mut().take();
    }

    /// An advert reaches the newest scan. False when nobody took it.
    pub fn hear(&self, address: [u8; 4]) -> bool {
        let address = Ipv4Addr::from(address);
        self.send(BleEvent::Target { address, rssi: -60 })
    }

    /// An event reaches the newest scan, even one that has ended. False when nobody took it.
    pub fn send(&self, event: BleEvent) -> bool {
        let scans = self.scans.borrow();
        scans.last().is_some_and(|sink| sink.send(event))
    }
}

fn counted(count: &Rc<Cell<usize>>) -> Lease {
    count.set(count.get() + 1);
    let count = count.clone();
    Lease::new(move || count.set(count.get() - 1))
}

impl BluetoothSource for FakeBluetooth {
    fn watch_radio(&self, sink: RadioSink) -> Lease {
        *self.radio.borrow_mut() = Some(sink);
        counted(&self.watching)
    }

    fn scan(&self, sink: BleSink) -> Lease {
        self.scans.borrow_mut().push(sink);
        counted(&self.active)
    }
}
