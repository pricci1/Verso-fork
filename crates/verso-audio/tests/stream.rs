//! The engine over small narration files (`scripts/gen-audio-fixtures.py`):
//! each holds a burst at each of `MARKS` seconds over a 220 Hz tone, so where
//! a burst comes out says whether the timeline is right.

use std::path::{Path, PathBuf};
use verso_audio::Stream;

const MARKS: [f64; 3] = [0.5, 1.3, 2.45];
/// What an MP3 without a LAME header leaves in front: the encoder's and
/// decoder's delay, in seconds.
const MP3_DELAY: f64 = 1105.0 / 44100.0;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

fn open(name: &str) -> Stream {
    Stream::open(&fixture(name)).unwrap_or_else(|e| panic!("{name}: {e:#}"))
}

/// Everything from here on.
fn rest(stream: &mut Stream) -> Vec<i16> {
    let (mut all, mut pcm) = (Vec::new(), Vec::new());
    while stream.read(&mut pcm).unwrap() {
        all.extend_from_slice(&pcm);
    }
    all
}

/// The output frames where a burst starts, on the first channel.
fn bursts(pcm: &[i16], channels: usize, rate: u32) -> Vec<u64> {
    let (mut found, mut quiet) = (Vec::new(), rate);
    for (frame, samples) in pcm.chunks(channels).enumerate() {
        // Louder than the tone ever is.
        if samples[0].unsigned_abs() > 14_000 {
            if quiet > rate / 10 {
                found.push(frame as u64);
            }
            quiet = 0;
        } else {
            quiet += 1;
        }
    }
    found
}

#[track_caller]
fn assert_near(found: &[f64], wanted: &[f64], within: f64) {
    let close = found.len() == wanted.len() && found.iter().zip(wanted).all(|(f, w)| (f - w).abs() <= within);
    assert!(close, "got {found:?}, wanted {wanted:?} within {within}");
}

#[test]
fn each_file_plays_on_its_own_timeline() {
    let delayed = MARKS.map(|t| t + 0.25);
    let headerless = MARKS.map(|t| t + MP3_DELAY);
    let cases = [
        // The encoder's lead-in is dropped and the track ends with the sound.
        ("opus.mp4", 1, 48_000, 3.0, MARKS),
        ("aac.m4a", 2, 24_000, 3.0, MARKS),
        ("lame.mp3", 2, 44_100, 3.0, MARKS),
        // Measured, not guessed from the bit rate.
        ("headerless.mp3", 1, 44_100, 3.03, headerless),
        ("fragmented.mp4", 1, 48_000, 3.0, MARKS),
        // Silence before the audio, inside it, and audio sent twice.
        ("delayed.m4a", 2, 24_000, 3.25, delayed),
        ("gap.mp4", 1, 48_000, 3.5, [0.5, 1.8, 2.95]),
        ("overlap.mp4", 1, 48_000, 2.9, [0.5, 1.2, 2.35]),
    ];
    for (name, channels, rate, duration, marks) in cases {
        let mut stream = open(name);
        assert_eq!((stream.channels(), stream.rate()), (channels, rate), "{name}");
        assert!((stream.duration() - duration).abs() < 0.001, "{name}: {}", stream.duration());
        let pcm = rest(&mut stream);
        let frames = (pcm.len() / channels) as u64;
        assert_eq!(frames, (stream.duration() * f64::from(rate)).round() as u64, "{name}");
        assert_eq!(stream.position_at(frames), stream.duration(), "{name}");
        let found: Vec<f64> = bursts(&pcm, channels, rate).iter().map(|&f| f as f64 / f64::from(rate)).collect();
        eprintln!("{name}");
        assert_near(&found, &marks, 0.002);
    }
}

#[test]
fn a_seek_lands_on_the_same_audio() {
    for name in ["opus.mp4", "aac.m4a", "lame.mp3", "headerless.mp3", "fragmented.mp4", "delayed.m4a", "gap.mp4"] {
        let mut stream = open(name);
        let (channels, rate) = (stream.channels(), f64::from(stream.rate()));
        let whole = rest(&mut stream);
        // Backwards too, and into the gap.
        for target in [2.2, 0.0, 0.51, 1.2, 1.3, 2.999] {
            stream.seek(target).unwrap();
            assert!((stream.position_at(0) - target).abs() < 1.0 / rate, "{name} at {target}");
            let from = &whole[(target * rate).round() as usize * channels..];
            let found = rest(&mut stream);
            assert_eq!(found.len(), from.len(), "{name} at {target}");
            // Opus and the MP3 bit reservoir converge; they aren't bit exact.
            let worst = found.iter().zip(from).map(|(&a, &b)| (i32::from(a) - i32::from(b)).abs()).max();
            assert!(worst.unwrap_or(0) < 700, "{name} at {target}: off by {worst:?}");
        }
        stream.seek(100.0).unwrap();
        assert_eq!(stream.position_at(0), stream.duration(), "{name}");
        assert!(!stream.read(&mut Vec::new()).unwrap(), "{name}");
    }
}

/// Zero crossings per second of the right channel, where the tone is.
fn crossings(pcm: &[i16], rate: u32) -> f64 {
    let right: Vec<i16> = pcm.iter().skip(1).step_by(2).copied().collect();
    let count = right.windows(2).filter(|w| (w[0] < 0) != (w[1] < 0)).count();
    count as f64 * f64::from(rate) / right.len() as f64
}

#[test]
fn speed_keeps_the_pitch_and_maps_output_back() {
    for speed in [0.5, 1.5, 3.0] {
        let mut stream = open("aac.m4a");
        stream.set_speed(speed);
        let pcm = rest(&mut stream);
        let frames = (pcm.len() / 2) as u64;
        assert!((frames as f64 / 24_000.0 - 3.0 / speed).abs() < 0.05, "{speed}x: {frames} frames");
        // 220 Hz crosses zero 440 times a second; resampled, it would follow the speed.
        let pitch = crossings(&pcm, 24_000);
        assert!((pitch - 440.0).abs() < 15.0, "{speed}x: {pitch} crossings a second");
        let found: Vec<f64> = bursts(&pcm, 2, 24_000).iter().map(|&f| stream.position_at(f)).collect();
        eprintln!("{speed}x");
        assert_near(&found, &MARKS, 0.03);
        assert_eq!(stream.position_at(frames), 3.0, "{speed}x");
    }
}

#[test]
fn a_speed_change_keeps_the_place() {
    let mut stream = open("aac.m4a");
    let (mut all, mut pcm) = (Vec::new(), Vec::new());
    for (until, speed) in [(1.0, 1.0), (1.4, 2.0), (2.0, 0.5), (f64::MAX, 1.0)] {
        stream.set_speed(speed);
        while stream.position_at((all.len() / 2) as u64) < until && stream.read(&mut pcm).unwrap() {
            all.extend_from_slice(&pcm);
        }
    }
    let found: Vec<f64> = bursts(&all, 2, 24_000).iter().map(|&f| stream.position_at(f)).collect();
    assert_near(&found, &MARKS, 0.03);
    assert_eq!(stream.position_at((all.len() / 2) as u64), 3.0);

    // Changed at every read, nothing Sonic holds is lost.
    let mut stream = open("aac.m4a");
    let mut frames = 0;
    for speed in [1.5, 1.6].into_iter().cycle() {
        stream.set_speed(speed);
        if !stream.read(&mut pcm).unwrap() {
            break;
        }
        frames += pcm.len() / 2;
    }
    let seconds = frames as f64 / 24_000.0;
    assert!((3.0 / 1.6 - 0.03..3.0 / 1.5 + 0.03).contains(&seconds), "{seconds} s out");
}

#[test]
fn positions_hold_over_a_long_file_at_speed() {
    // Ten minutes: the headerless MP3's frames, over and over.
    let one = std::fs::read(fixture("headerless.mp3")).unwrap();
    let mut single = open("headerless.mp3");
    let period = single.duration();
    let pcm = rest(&mut single);
    let marks: Vec<f64> = bursts(&pcm, 1, 44_100).iter().map(|&f| f as f64 / 44_100.0).collect();
    let dir = tempfile::tempdir().unwrap();
    let long = dir.path().join("long.mp3");
    std::fs::write(&long, one.repeat(200)).unwrap();

    let mut stream = Stream::open(&long).unwrap();
    stream.set_speed(3.0);
    let (mut pcm, mut output, mut quiet, mut worst, mut count) = (Vec::new(), 0, 44_100, 0.0f64, 0);
    while stream.read(&mut pcm).unwrap() {
        for &sample in &pcm {
            if sample.unsigned_abs() <= 14_000 {
                quiet += 1;
            } else {
                if quiet > 4_410 {
                    // Asked while still playing, as narration does.
                    let at = stream.position_at(output);
                    let off = marks.iter().map(|m| at - (m + ((at - m) / period).round() * period));
                    let off = off.min_by(|a, b| a.abs().total_cmp(&b.abs())).unwrap();
                    worst = if off.abs() > worst.abs() { off } else { worst };
                    count += 1;
                }
                quiet = 0;
            }
            output += 1;
        }
    }
    assert!(count > 550, "{count} bursts");
    assert!(worst.abs() < 0.05, "a position was {worst:+.3} s out");
}

#[test]
fn he_aac_plays_its_core() {
    let plain = std::fs::read(fixture("aac.m4a")).unwrap();
    let whole = rest(&mut open("aac.m4a"));
    // ffmpeg describes the track as AAC-LC followed by an extension saying
    // there is no SBR. The same five bytes can declare it, behind or in front.
    let lc = [0x13, 0x10, 0x56, 0xe5, 0x00];
    let at = plain.windows(5).position(|w| w == lc).expect("the decoder description");
    let dir = tempfile::tempdir().unwrap();
    for declared in [[0x13, 0x10, 0x56, 0xe5, 0x98], [0x2b, 0x11, 0x88, 0x00, 0x00]] {
        let mut file = plain.clone();
        file[at..at + 5].copy_from_slice(&declared);
        let path = dir.path().join("he.m4a");
        std::fs::write(&path, file).unwrap();
        let mut stream = Stream::open(&path).unwrap_or_else(|e| panic!("{declared:02x?}: {e:#}"));
        assert_eq!((stream.channels(), stream.rate()), (2, 24_000), "{declared:02x?}");
        assert_eq!(rest(&mut stream), whole, "{declared:02x?}");
    }
}
