//! Listens over Bluetooth LE with the real Windows source and prints the AirPlay targets heard.
//! Passive: it sends nothing over the air and probes no address.
//!
//!     cargo run -p farscreen-discovery --example ble_targets -- 20

#[cfg(windows)]
fn main() {
    use farscreen_discovery::bluetooth::WindowsBluetooth;
    use farscreen_discovery::{BleEvent, BleSink, BluetoothSource, RadioSink};
    use std::collections::BTreeMap;
    use std::time::Duration;
    use tokio::time::{Instant, timeout_at};

    let seconds: u64 = (std::env::args().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
    else {
        eprintln!("no runtime");
        return;
    };
    runtime.block_on(async move {
        let source = WindowsBluetooth;
        let (radio_sink, mut radio) = RadioSink::channel();
        let _radio = source.watch_radio(radio_sink);
        let read = tokio::time::timeout(Duration::from_secs(5), radio.changed()).await;
        let state = read.ok().and_then(|_| *radio.borrow());
        println!(
            "Bluetooth radio: {}",
            state.map_or("unknown", |s| s.as_str())
        );

        let (sink, mut events) = BleSink::channel(256);
        let scan = source.scan(sink);
        let end = Instant::now() + Duration::from_secs(seconds);
        // Address and strongest signal in dBm.
        let mut heard: BTreeMap<std::net::Ipv4Addr, (i16, u32)> = BTreeMap::new();
        let mut unavailable = false;
        while let Ok(Some(event)) = timeout_at(end, events.recv()).await {
            match event {
                BleEvent::Target { address, rssi } => {
                    let entry = heard.entry(address).or_insert((i16::MIN, 0));
                    entry.0 = entry.0.max(rssi);
                    entry.1 += 1;
                }
                BleEvent::Unavailable => {
                    unavailable = true;
                    break;
                }
            }
        }
        drop(scan);
        if unavailable {
            println!("The scan could not run: Bluetooth is off, missing or busy.");
        }
        println!(
            "Listened {seconds} s; AirPlay targets heard: {}",
            heard.len()
        );
        let mut rows: Vec<_> = heard.into_iter().collect();
        rows.sort_by_key(|(_, (rssi, _))| std::cmp::Reverse(*rssi));
        for (address, (rssi, times)) in rows {
            println!("  {address:<16} strongest {rssi} dBm, heard {times}x");
        }
    });
}

#[cfg(not(windows))]
fn main() {
    println!("Bluetooth discovery is implemented for Windows only.");
}
