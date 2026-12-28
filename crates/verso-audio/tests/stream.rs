//! The engine over small narration files (`scripts/gen-audio-fixtures.py`):
//! each holds a burst at each of `MARKS` seconds over a 220 Hz tone, so where
//! a burst comes out says whether the timeline is right.

use std::path::{Path, PathBuf};
use verso_audio::Stream;

const MARKS: [f64; 3] = [0.5, 1.3, 2.45];
/// What an MP3 without a LAME header leaves in front: the encoder's and
/// decoder's delay, in seconds.
const MP3_DELAY: f64 = 1105.0 / 44100.0;
/// AAC's lead-in, which stays in a file with no edit list to cut it.
const AAC_LEAD_IN: f64 = 1024.0 / 24000.0;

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
    let uncut = MARKS.map(|t| t + AAC_LEAD_IN);
    let cases = [
        // The encoder's lead-in is dropped and the track ends with the sound.
        ("opus.mp4", 1, 48_000, 3.0, MARKS),
        ("aac.m4a", 2, 24_000, 3.0, MARKS),
        ("lame.mp3", 2, 44_100, 3.0, MARKS),
        // Measured, not guessed from the bit rate.
        ("headerless.mp3", 1, 44_100, 3.03, headerless),
        ("fragmented.mp4", 1, 48_000, 3.0, MARKS),
        // Fragments after a header that speaks for the first alone, and other
        // tracks that end early.
        ("dash.mp4", 2, 24_000, 3.0 + AAC_LEAD_IN, uncut),
        ("two-tracks.mp4", 2, 24_000, 3.0 + AAC_LEAD_IN, uncut),
        ("chapters.m4b", 2, 24_000, 3.0, MARKS),
        ("one-fragment.mp4", 2, 24_000, 3.0 + AAC_LEAD_IN, uncut),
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
    let names = ["opus.mp4", "aac.m4a", "lame.mp3", "headerless.mp3", "fragmented.mp4", "delayed.m4a", "gap.mp4"];
    for name in names.into_iter().chain(["dash.mp4", "two-tracks.mp4", "chapters.m4b", "one-fragment.mp4"]) {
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

        // A seek part way drops what was held back for the speed.
        stream.seek(0.0).unwrap();
        stream.read(&mut Vec::new()).unwrap();
        stream.seek(1.0).unwrap();
        let mut fresh = open("aac.m4a");
        fresh.set_speed(speed);
        fresh.seek(1.0).unwrap();
        assert!(rest(&mut stream) == rest(&mut fresh), "{speed}x: a seek kept old audio");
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

/// A copy of a fixture with `change` made to its bytes.
fn patched(name: &str, change: impl FnOnce(&mut Vec<u8>)) -> (tempfile::TempDir, PathBuf) {
    let mut bytes = std::fs::read(fixture(name)).unwrap();
    change(&mut bytes);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(name);
    std::fs::write(&path, bytes).unwrap();
    (dir, path)
}

fn find(bytes: &[u8], name: &[u8; 4]) -> usize {
    bytes.windows(4).position(|w| w == name).unwrap()
}

fn word(bytes: &[u8], at: usize) -> usize {
    u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize
}

/// Where the `n`th packet of a one-track file is, from its table of sizes.
fn packet(bytes: &[u8], n: usize) -> std::ops::Range<usize> {
    let table = find(bytes, b"stsz");
    let size = |i| match word(bytes, table + 8) {
        0 => word(bytes, table + 16 + 4 * i),
        same => same,
    };
    let at = find(bytes, b"mdat") + 4 + (0..n).map(size).sum::<usize>();
    at..at + size(n)
}

#[test]
fn a_damaged_packet_is_silence_not_the_end() {
    // Opus: no frames at all. AAC: elements the decoder calls unsupported.
    for (name, n, garbage) in [("opus.mp4", 50, [0x03, 0x00]), ("aac.m4a", 24, [0xa0, 0xa0])] {
        let (_dir, path) = patched(name, |bytes| {
            let at = packet(bytes, n);
            bytes[at].iter_mut().zip(garbage.iter().cycle()).for_each(|(b, g)| *b = *g);
        });
        let mut stream = Stream::open(&path).unwrap();
        let (channels, rate) = (stream.channels(), stream.rate());
        let pcm = rest(&mut stream);
        assert_eq!(pcm.len(), rest(&mut open(name)).len(), "{name}");
        let found: Vec<f64> = bursts(&pcm, channels, rate).iter().map(|&f| f as f64 / f64::from(rate)).collect();
        assert_near(&found, &MARKS, 0.002);
    }
}

#[test]
fn the_opus_header_gain_is_applied() {
    // -6 dB, in 1/256 dB, big-endian as `dOps` keeps it.
    let (_dir, path) = patched("opus.mp4", |bytes| {
        let at = find(bytes, b"dOps") + 4 + 8;
        bytes[at..at + 2].copy_from_slice(&(-6i16 * 256).to_be_bytes());
    });
    let loudness = |pcm: &[i16]| pcm.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>().sqrt();
    let quieter = loudness(&rest(&mut Stream::open(&path).unwrap())) / loudness(&rest(&mut open("opus.mp4")));
    assert!((quieter - 0.501).abs() < 0.01, "{quieter}");
}

#[test]
fn an_edit_list_of_two_parts_plays_both() {
    // The empty edit and the media edit become two that follow on: one second
    // from the end of the lead-in, then two more.
    let (_dir, path) = patched("delayed.m4a", |bytes| {
        let list = find(bytes, b"elst") + 4;
        assert_eq!(word(bytes, list + 4), 2);
        for (i, (duration, start)) in [(1000u32, 1024u32), (2000, 25_024)].into_iter().enumerate() {
            let at = list + 8 + 12 * i;
            bytes[at..at + 4].copy_from_slice(&duration.to_be_bytes());
            bytes[at + 4..at + 8].copy_from_slice(&start.to_be_bytes());
        }
    });
    let mut stream = Stream::open(&path).unwrap();
    assert!((stream.duration() - 3.0).abs() < 0.05, "{}", stream.duration());
    let found: Vec<f64> = bursts(&rest(&mut stream), 2, 24_000).iter().map(|&f| f as f64 / 24_000.0).collect();
    assert_near(&found, &MARKS, 0.002);
}

#[test]
fn an_mp3_with_a_large_cover_opens() {
    let mut file = id3v2(&vec![0; 4 << 20]);
    file.extend(std::fs::read(fixture("headerless.mp3")).unwrap());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cover.mp3");
    std::fs::write(&path, file).unwrap();

    let mut stream = Stream::open(&path).unwrap_or_else(|e| panic!("{e:#}"));
    assert_eq!(rest(&mut stream), rest(&mut open("headerless.mp3")));
}

#[test]
fn a_track_the_decoders_do_not_know_is_passed_over() {
    let (_dir, path) = patched("two-audio.m4a", |bytes| {
        // The sample description of the first track: what its samples are.
        let entry = find(bytes, b"stsd") + 16;
        assert_eq!(&bytes[entry..entry + 4], b"mp4a");
        bytes[entry..entry + 4].copy_from_slice(b"dtsx");
    });
    let mut stream = Stream::open(&path).unwrap_or_else(|e| panic!("{e:#}"));
    assert_eq!((stream.channels(), stream.duration()), (2, 3.0));
    let found: Vec<f64> = bursts(&rest(&mut stream), 2, 24_000).iter().map(|&f| f as f64 / 24_000.0).collect();
    assert_near(&found, &MARKS, 0.002);
}

/// An ID3v2.3 tag holding `picture`.
fn id3v2(picture: &[u8]) -> Vec<u8> {
    let frame = [&b"\0image/png\0\x03\0"[..], picture].concat();
    let size = frame.len() + 10;
    let mut tag = b"ID3\x03\0\0".to_vec();
    tag.extend((0..4).rev().map(|i| (size >> (7 * i)) as u8 & 0x7f));
    tag.extend_from_slice(b"APIC");
    tag.extend_from_slice(&(frame.len() as u32).to_be_bytes());
    tag.extend_from_slice(&[0, 0]);
    tag.extend(frame);
    tag
}

/// An APEv2 tag holding `picture`, with or without the header in front.
fn apev2(picture: &[u8], header: bool) -> Vec<u8> {
    let value = [&b"cover.png\0"[..], picture].concat();
    let mut item = (value.len() as u32).to_le_bytes().to_vec();
    item.extend_from_slice(&2u32.to_le_bytes());
    item.extend_from_slice(b"Cover Art (Front)\0");
    item.extend(value);
    let size = item.len() as u32 + 32;
    let end = |flags: u32| {
        let words = [2000, size, 1, flags].map(u32::to_le_bytes).concat();
        [&b"APETAGEX"[..], &words, &[0; 8]].concat()
    };
    match header {
        true => [end(0xa000_0000), item, end(0x8000_0000)].concat(),
        false => [item, end(0)].concat(),
    }
}

#[test]
fn a_picture_in_a_tag_is_not_audio() {
    // For a picture, the file itself: bytes that are surely frames.
    let audio = std::fs::read(fixture("lame.mp3")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let decode = |parts: &[&[u8]]| {
        let path = dir.path().join("tagged.mp3");
        std::fs::write(&path, parts.concat()).unwrap();
        let mut stream = Stream::open(&path).unwrap();
        (stream.duration(), rest(&mut stream))
    };
    let alone = decode(&[&audio]);
    assert!(decode(&[&audio, &apev2(&audio, true)]) == alone, "APEv2 after the audio");
    assert!(decode(&[&audio, &apev2(&audio, false)]) == alone, "APEv2 with a footer alone");
    let joined = decode(&[&audio, &audio]);
    assert!(decode(&[&audio, &id3v2(&audio), &audio]) == joined, "ID3v2 where two join");
}

#[test]
fn joined_mp3s_play_to_the_last() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("joined.mp3");
    std::fs::write(&path, std::fs::read(fixture("lame.mp3")).unwrap().repeat(2)).unwrap();
    let mut stream = Stream::open(&path).unwrap();
    let whole = rest(&mut stream);
    // The second part keeps its encoder's delay, after the first's padding.
    assert!((6.0..6.1).contains(&stream.duration()), "{}", stream.duration());
    let found: Vec<f64> = bursts(&whole, 2, 44_100).iter().map(|&f| f as f64 / 44_100.0).collect();
    let wanted: Vec<f64> = MARKS.iter().copied().chain(MARKS.iter().map(|t| t + 3.03)).collect();
    assert_near(&found, &wanted, 0.04);
    // Past what the first header speaks for.
    stream.seek(5.0).unwrap();
    let from = &whole[(5.0 * 44_100.0) as usize * 2..];
    let found = rest(&mut stream);
    assert_eq!(found.len(), from.len());
    let worst = found.iter().zip(from).map(|(&a, &b)| (i32::from(a) - i32::from(b)).abs()).max();
    assert!(worst.unwrap() < 700, "off by {worst:?}");
}
