//! Lists the screens and windows that can be captured, or makes a thumbnail of one.
//!
//! sources                    one line each: id, size of screens, name
//! sources ID OUT.jpg [N]     a thumbnail, made N times to see how long it takes

use std::time::Instant;

use anyhow::Context;
use farscreen_video::VideoEngine;
use farscreen_video::sources::{resolve, sources};

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let Some(id) = args.next() else {
        let start = Instant::now();
        let all = sources();
        let took = start.elapsed();
        for source in &all {
            let details = source.display.as_ref().map(|display| {
                let mark = |is: bool, text: &'static str| if is { text } else { "" };
                format!(
                    "{}x{}{}{} ",
                    display.width,
                    display.height,
                    mark(display.primary, ", primary"),
                    mark(display.is_virtual, ", virtual"),
                )
            });
            println!(
                "{} {}{}",
                source.id,
                details.unwrap_or_default(),
                source.name
            );
        }
        println!("{} in {took:?}", all.len());
        return Ok(());
    };
    let out = args.next().context("where should the picture go?")?;
    let count: u32 = args.next().map_or(Ok(1), |count| count.parse())?;
    let engine = VideoEngine::new();
    for _ in 0..count {
        let target = resolve(&id).context("there is no such source")?;
        let start = Instant::now();
        let picture = engine.thumbnail(target)?;
        let took = start.elapsed();
        match picture {
            Some(picture) => {
                println!("{} bytes in {took:?}", picture.len());
                std::fs::write(&out, picture)?;
            }
            None => println!("no picture, after {took:?}"),
        }
    }
    Ok(())
}
