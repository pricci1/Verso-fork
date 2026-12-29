//! What Verso and its decoder process say to each other: arguments to start it,
//! commands down its stdin, and a report a line up its stdout. Each command
//! carries a number and each report the last one acted on, so Verso can tell
//! a report from before a seek.

use anyhow::{Context, Result};
use std::ffi::OsString;
use std::path::PathBuf;

/// The first argument of the decoder process.
pub const ARG: &str = "--narrate";

/// What the process is started with.
#[derive(Clone, Debug, PartialEq)]
pub struct Start {
    /// The program that plays PCM from its stdin.
    pub helper: PathBuf,
    pub file: PathBuf,
    /// Seconds into the track.
    pub position: f64,
    pub speed: f64,
    pub paused: bool,
}

impl Start {
    /// The arguments after `ARG`.
    pub fn to_args(&self) -> [OsString; 5] {
        [
            self.helper.clone().into(),
            self.file.clone().into(),
            self.position.to_string().into(),
            self.speed.to_string().into(),
            if self.paused { "paused" } else { "playing" }.into(),
        ]
    }

    pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Self> {
        let mut args = args.into_iter();
        let mut next = || args.next().context("an argument is missing");
        let number =
            |text: OsString| -> Result<f64> { text.to_str().and_then(|t| t.parse().ok()).context("not a number") };
        Ok(Self {
            helper: next()?.into(),
            file: next()?.into(),
            position: number(next()?)?,
            speed: number(next()?)?,
            paused: next()? == "paused",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Command {
    Pause,
    Play,
    /// To this many seconds into the track.
    Seek(f64),
    Speed(f64),
    Quit,
}

impl Command {
    /// The line that sends it as command `seq`.
    pub fn line(self, seq: u64) -> String {
        match self {
            Self::Pause => format!("{seq} pause\n"),
            Self::Play => format!("{seq} play\n"),
            Self::Seek(to) => format!("{seq} seek {to}\n"),
            Self::Speed(speed) => format!("{seq} speed {speed}\n"),
            Self::Quit => format!("{seq} quit\n"),
        }
    }

    pub fn parse(line: &str) -> Option<(u64, Self)> {
        let mut words = line.split_whitespace();
        let seq = words.next()?.parse().ok()?;
        let name = words.next()?;
        let mut number = || words.next()?.parse::<f64>().ok().filter(|n| n.is_finite());
        let command = match name {
            "pause" => Self::Pause,
            "play" => Self::Play,
            "seek" => Self::Seek(number()?),
            "speed" => Self::Speed(number()?),
            "quit" => Self::Quit,
            _ => return None,
        };
        Some((seq, command))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Phase {
    /// Opening the file, or waiting for the output to start.
    #[default]
    Loading,
    Playing,
    Paused,
    /// The track has been heard to its end.
    Ended,
    /// The output gave up; `play` starts another.
    Stalled,
    /// The file can't be played.
    BadFile,
    /// The output can't be started.
    NoOutput,
}

const PHASES: [(Phase, &str); 7] = [
    (Phase::Loading, "loading"),
    (Phase::Playing, "playing"),
    (Phase::Paused, "paused"),
    (Phase::Ended, "ended"),
    (Phase::Stalled, "stalled"),
    (Phase::BadFile, "bad-file"),
    (Phase::NoOutput, "no-output"),
];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    /// The last command acted on.
    pub seq: u64,
    pub phase: Phase,
    /// Seconds into the track that have been heard, as near as can be told.
    pub position: f64,
    /// The track's length; 0 before the file is open.
    pub duration: f64,
    /// Why, for `Stalled`, `BadFile` and `NoOutput`.
    pub detail: String,
}

impl Report {
    pub fn line(&self) -> String {
        let phase = PHASES.iter().find(|(phase, _)| *phase == self.phase).map_or("loading", |(_, name)| name);
        let detail = self.detail.replace(['\n', '\r'], " ");
        format!("{} {phase} {:.3} {:.3} {detail}\n", self.seq, self.position, self.duration)
    }

    pub fn parse(line: &str) -> Option<Self> {
        let mut words = line.trim_end().splitn(5, ' ');
        let seq = words.next()?.parse().ok()?;
        let name = words.next()?;
        let phase = PHASES.iter().find(|(_, found)| *found == name)?.0;
        let position = words.next()?.parse().ok()?;
        let duration = words.next()?.parse().ok()?;
        Some(Self { seq, phase, position, duration, detail: words.next().unwrap_or_default().to_string() })
    }
}
