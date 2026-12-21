//! The Bluetooth source of Windows: a passive advertisement watcher and the radio's state.
//!
//! WinRT calls run on threads of their own, so the core thread never waits for the Bluetooth
//! stack. Their callbacks run on system threads and hand over through the sinks, which never
//! block.

use super::{APPLE_COMPANY_ID, BleEvent, BleSink, BluetoothSource, RadioSink};
use farscreen_core::Lease;
use farscreen_model::BluetoothState;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;
use windows::Devices::Bluetooth::Advertisement::{
    BluetoothLEAdvertisementReceivedEventArgs, BluetoothLEAdvertisementWatcher,
    BluetoothLEAdvertisementWatcherStatus, BluetoothLEAdvertisementWatcherStoppedEventArgs,
    BluetoothLEScanningMode,
};
use windows::Devices::Bluetooth::BluetoothError;
use windows::Devices::Radios::{Radio, RadioKind, RadioState};
use windows::Foundation::TypedEventHandler;
use windows::Storage::Streams::DataReader;
use windows::core::{IInspectable, Ref};

/// WinRT needs little stack on these threads.
const STACK: usize = 256 * 1024;
/// How often a scan checks that the watcher still runs.
const CHECK_EVERY: Duration = Duration::from_millis(500);
/// Manufacturer data is at most a few hundred bytes; anything longer is not an AirPlay target.
const MAX_DATA: usize = 255;

/// Bluetooth LE through WinRT. Holds nothing: a watcher exists only while a scan runs.
#[derive(Debug, Clone, Copy, Default)]
pub struct WindowsBluetooth;

/// Runs `work` on a thread of its own until the returned lease is dropped. `None`: no thread.
fn on_thread(name: &str, work: impl FnOnce(Receiver<()>) + Send + 'static) -> Option<Lease> {
    let (stop, stopped) = channel::<()>();
    let spawned = std::thread::Builder::new()
        .name(name.to_owned())
        .stack_size(STACK)
        .spawn(move || work(stopped));
    match spawned {
        // Dropping the sender wakes the thread, which then cleans up and ends.
        Ok(_) => Some(Lease::new(move || drop(stop))),
        Err(error) => {
            tracing::debug!("bluetooth: no thread for {name}: {error}");
            None
        }
    }
}

impl BluetoothSource for WindowsBluetooth {
    fn watch_radio(&self, sink: RadioSink) -> Lease {
        let fallback = sink.clone();
        let lease = on_thread("farscreen-radio", move |stopped| {
            if let Err(error) = watch_radio(&sink, &stopped) {
                tracing::debug!("bluetooth: cannot read the radio: {error}");
                sink.send(BluetoothState::On);
            }
        });
        lease.unwrap_or_else(|| {
            fallback.send(BluetoothState::On);
            Lease::none()
        })
    }

    fn scan(&self, sink: BleSink) -> Lease {
        let fallback = sink.clone();
        let lease = on_thread("farscreen-bluetooth", move |stopped| {
            if listen(&sink, &stopped).is_err() {
                sink.send(BleEvent::Unavailable);
            }
        });
        lease.unwrap_or_else(|| {
            fallback.send(BleEvent::Unavailable);
            Lease::none()
        })
    }
}

/// Off and disabled (by a switch or the firmware) both mean nothing can be heard. A state that
/// cannot be read counts as on: scanning finds out.
fn state_of(radio: &Radio) -> BluetoothState {
    match radio.State() {
        Ok(RadioState::Off | RadioState::Disabled) => BluetoothState::Off,
        _ => BluetoothState::On,
    }
}

/// Reads the state and listens for changes until `stopped`. Only reads: never asks for access
/// and never sets the state.
fn watch_radio(sink: &RadioSink, stopped: &Receiver<()>) -> windows::core::Result<()> {
    let radios = Radio::GetRadiosAsync()?.join()?;
    let mut bluetooth = None;
    for index in 0..radios.Size()? {
        let radio = radios.GetAt(index)?;
        if radio.Kind()? == RadioKind::Bluetooth {
            bluetooth = Some(radio);
            break;
        }
    }
    let Some(radio) = bluetooth else {
        sink.send(BluetoothState::None);
        return Ok(());
    };
    let changes = sink.clone();
    let handler = TypedEventHandler::<Radio, IInspectable>::new(move |radio, _| {
        if let Ok(radio) = radio.ok() {
            changes.send(state_of(radio));
        }
        Ok(())
    });
    let token = radio.StateChanged(&handler)?;
    // Read outside the channel's lock, so the core thread never waits for WinRT. A change
    // reported between this read and its sending is newer and wins.
    sink.send_initial(state_of(&radio));
    // Parked until the lease is dropped.
    let _ = stopped.recv();
    radio.RemoveStateChanged(token)
}

/// Passes on the AirPlay targets of one advert. Runs on a system thread, so it only filters and
/// hands over: nothing else is kept, counted or logged.
fn received(
    sink: &BleSink,
    args: Ref<'_, BluetoothLEAdvertisementReceivedEventArgs>,
) -> windows::core::Result<()> {
    let args = args.ok()?;
    let list = args.Advertisement()?.ManufacturerData()?;
    for index in 0..list.Size()? {
        let item = list.GetAt(index)?;
        if item.CompanyId()? != APPLE_COMPANY_ID {
            continue;
        }
        let reader = DataReader::FromBuffer(&item.Data()?)?;
        let length = (reader.UnconsumedBufferLength()? as usize).min(MAX_DATA);
        let mut data = [0u8; MAX_DATA];
        reader.ReadBytes(&mut data[..length])?;
        let rssi = args.RawSignalStrengthInDBm()?;
        sink.manufacturer_data(APPLE_COMPANY_ID, &data[..length], rssi);
    }
    Ok(())
}

/// A passive scan until `stopped`. The watcher is made here and dropped at the end.
fn listen(sink: &BleSink, stopped: &Receiver<()>) -> windows::core::Result<()> {
    let watcher = BluetoothLEAdvertisementWatcher::new()?;
    // Passive: the radio only listens and never sends scan requests.
    watcher.SetScanningMode(BluetoothLEScanningMode::Passive)?;
    let heard = sink.clone();
    let on_advert = TypedEventHandler::<
        BluetoothLEAdvertisementWatcher,
        BluetoothLEAdvertisementReceivedEventArgs,
    >::new(move |_, args| {
        // A broken advert is skipped; the watcher goes on.
        let _ = received(&heard, args);
        Ok(())
    });
    let ended = sink.clone();
    let on_stop = TypedEventHandler::<
        BluetoothLEAdvertisementWatcher,
        BluetoothLEAdvertisementWatcherStoppedEventArgs,
    >::new(move |_, args| {
        // Stopped by Windows: radio off, missing or taken. Our own stop reports success.
        let error = args.ok().and_then(|args| args.Error());
        if error.is_ok_and(|e| e != BluetoothError::Success) {
            ended.send(BleEvent::Unavailable);
        }
        Ok(())
    });
    let received_token = watcher.Received(&on_advert)?;
    let stopped_token = watcher.Stopped(&on_stop)?;
    let mut running = watcher.Start().is_ok();
    while running {
        match stopped.recv_timeout(CHECK_EVERY) {
            Err(RecvTimeoutError::Timeout) => {}
            // The lease was dropped.
            _ => break,
        }
        // With Bluetooth off, Start succeeds but the status turns into an error.
        let status = watcher.Status();
        running = status.is_ok_and(|s| {
            s == BluetoothLEAdvertisementWatcherStatus::Started
                || s == BluetoothLEAdvertisementWatcherStatus::Created
        });
    }
    let _ = watcher.RemoveReceived(received_token);
    let _ = watcher.Stop();
    let _ = watcher.RemoveStopped(stopped_token);
    if !running {
        sink.send(BleEvent::Unavailable);
    }
    Ok(())
}
