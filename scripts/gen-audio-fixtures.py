#!/usr/bin/env python3
"""Writes the narration files crates/verso-audio's tests read. Needs ffmpeg with
libopus and libmp3lame.

Every file holds the same three seconds: a 40 ms burst of 1 kHz at each of
MARKS on the left, over a steady 220 Hz tone on the right (mono files mix the
two). The tests know where the bursts are from here, not from a decoder.
"""

import pathlib
import subprocess
import tempfile

OUT = pathlib.Path(__file__).resolve().parent.parent / "crates/verso-audio/tests/fixtures"
MARKS = [0.5, 1.3, 2.45]

BURSTS = "0.7*sin(2*PI*1000*t)*(" + "+".join(f"between(t,{t},{t + 0.04})" for t in MARKS) + ")"
TONE = "0.2*sin(2*PI*220*t)"


def ffmpeg(*args):
    subprocess.run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-fflags", "+bitexact", *args], check=True)


def signal(channels, rate):
    expression = f"{BURSTS}|{TONE}" if channels == 2 else f"{BURSTS}+{TONE}"
    return ["-f", "lavfi", "-i", f"aevalsrc='{expression}':s={rate}:d=3"]


def chaptered(out, aac):
    """With a chapter track, which ends at one second."""
    with tempfile.NamedTemporaryFile("w", suffix=".txt") as chapters:
        chapters.write(";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=1000\ntitle=One\n")
        chapters.flush()
        ffmpeg(*signal(2, 24000), "-i", chapters.name, "-map_chapters", "1", *aac, "-f", "ipod", str(out))


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    opus = ["-c:a", "libopus", "-b:a", "48k", "-f", "mp4"]
    aac = ["-c:a", "aac", "-b:a", "64k", "-aac_pns", "0"]
    mp3 = ["-c:a", "libmp3lame"]

    ffmpeg(*signal(1, 48000), *opus, str(OUT / "opus.mp4"))
    ffmpeg(*signal(2, 24000), *aac, str(OUT / "aac.m4a"))
    ffmpeg(*signal(2, 44100), *mp3, "-b:a", "96k", str(OUT / "lame.mp3"))
    # No header giving the length, at a variable bit rate: a guess from the
    # first frame falls short.
    ffmpeg(*signal(1, 44100), *mp3, "-q:a", "6", "-write_xing", "0", "-id3v2_version", "0", str(OUT / "headerless.mp3"))
    # No length in the header at all.
    ffmpeg(*signal(1, 48000), *opus, "-movflags", "frag_keyframe+empty_moov", str(OUT / "fragmented.mp4"))
    # Starts a quarter second late, by an empty edit.
    ffmpeg("-itsoffset", "0.25", *signal(2, 24000), *aac, str(OUT / "delayed.m4a"))
    chaptered(OUT / "chapters.m4b", aac)
    # A video track of one second ahead of the audio, in fragments after a
    # header that lists the first one's samples, as dash also leaves them.
    video = ["-f", "lavfi", "-i", "color=s=16x16:r=2:d=1"]
    fragments = ["-frag_duration", "500000", "-movflags"]
    ffmpeg(*video, *signal(2, 24000), "-map", "0:v", "-map", "1:a", "-c:v", "mpeg4", "-g", "1", *aac,
           *fragments, "frag_keyframe", str(OUT / "two-tracks.mp4"))
    ffmpeg(*signal(2, 24000), *aac, *fragments, "dash", str(OUT / "dash.mp4"))
    # All the samples in one fragment.
    ffmpeg(*signal(2, 24000), *aac, "-movflags", "empty_moov", str(OUT / "one-fragment.mp4"))
    # A second of tone as a first audio track, ahead of the usual one.
    other = ["-f", "lavfi", "-i", "sine=f=500:r=24000:d=1"]
    ffmpeg(*other, *signal(2, 24000), "-map", "0", "-map", "1", *aac, str(OUT / "two-audio.m4a"))
    # The packets from one second on (the 50th, 20 ms each) moved later by half
    # a second, or earlier by a tenth.
    for name, shift in [("gap.mp4", 24000), ("overlap.mp4", -4800)]:
        moved = f"setts=pts=PTS+gte(N\\,50)*({shift}):dts=DTS+gte(N\\,50)*({shift})"
        ffmpeg("-i", str(OUT / "opus.mp4"), "-c", "copy", "-bsf:a", moved, "-f", "mp4", str(OUT / name))


if __name__ == "__main__":
    main()
