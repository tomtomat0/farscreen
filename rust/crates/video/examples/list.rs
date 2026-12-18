//! Prints the graphics cards, the screens they drive and the H.264 encoders in trial order.

fn main() -> anyhow::Result<()> {
    for adapter in farscreen_video::adapters()? {
        println!(
            "{:?} {} screens {:x?}",
            adapter.id, adapter.name, adapter.monitors
        );
    }
    for encoder in farscreen_video::VideoEngine::encoders(None)? {
        println!("  {} on {:?}", encoder.name, encoder.adapter);
    }
    Ok(())
}
