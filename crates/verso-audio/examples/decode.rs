//! Writes a narration file's PCM to stdout, for comparing with another decoder
//! and for timing and listening on a device:
//!
//! `decode FILE [START_SECONDS [SPEED]] > out.pcm`

use anyhow::{Context, Result};
use std::io::Write;
use std::path::PathBuf;
use std::time::Instant;
use verso_audio::Stream;

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let path = PathBuf::from(args.next().context("usage: decode FILE [START_SECONDS [SPEED]]")?);
    let mut number =
        |name| -> Result<Option<f64>> { args.next().map(|a| a.to_string_lossy().parse().context(name)).transpose() };
    let (start, speed) = (number("start")?, number("speed")?);
    let started = Instant::now();
    let mut stream = Stream::open(&path)?;
    let opened = started.elapsed();
    stream.seek(start.unwrap_or(0.0))?;
    stream.set_speed(speed.unwrap_or(1.0));
    let mut out = std::io::stdout().lock();
    let (mut pcm, mut bytes, mut frames) = (Vec::new(), Vec::new(), 0);
    while stream.read(&mut pcm)? {
        frames += pcm.len() / stream.channels();
        bytes.clear();
        bytes.extend(pcm.iter().flat_map(|s| s.to_le_bytes()));
        out.write_all(&bytes)?;
    }
    eprintln!(
        "rate={} channels={} duration={:.6} frames={frames} end={:.6} opened={:.3}s took={:.3}s",
        stream.rate(),
        stream.channels(),
        stream.duration(),
        stream.position_at(frames as u64),
        opened.as_secs_f64(),
        started.elapsed().as_secs_f64()
    );
    Ok(())
}
