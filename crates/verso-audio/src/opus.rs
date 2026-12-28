//! libopus's decoder, as much of it as a mono or stereo MP4 track needs.

use anyhow::{Result, ensure};
use std::ffi::{c_int, c_void};
use std::ptr::NonNull;

unsafe extern "C" {
    fn opus_decoder_create(rate: i32, channels: c_int, error: *mut c_int) -> *mut c_void;
    fn opus_decode(decoder: *mut c_void, data: *const u8, len: i32, pcm: *mut i16, frames: c_int, fec: c_int) -> c_int;
    fn opus_decoder_ctl(decoder: *mut c_void, request: c_int, ...) -> c_int;
    fn opus_decoder_destroy(decoder: *mut c_void);
}

const RESET_STATE: c_int = 4028;
const SET_GAIN: c_int = 4034;

/// What Opus decodes at.
pub const RATE: u32 = 48_000;
/// 120 ms, the longest packet.
const MAX_FRAMES: usize = 5760;

/// The fields of an `OpusHead` built from an MP4's `dOps`, which keeps them
/// big-endian.
pub struct Head {
    pub channels: usize,
    /// Frames to drop from the start.
    pub pre_skip: u64,
    /// In 1/256 dB.
    gain: i16,
}

impl Head {
    pub fn parse(head: &[u8]) -> Result<Self> {
        ensure!(head.len() >= 19, "the Opus header is cut short");
        let channels = usize::from(head[9]);
        ensure!(head[18] == 0 && (1..=2).contains(&channels), "only mono and stereo Opus is supported");
        Ok(Self {
            channels,
            pre_skip: u64::from(u16::from_be_bytes([head[10], head[11]])),
            gain: i16::from_be_bytes([head[16], head[17]]),
        })
    }
}

pub struct Decoder {
    raw: NonNull<c_void>,
    channels: usize,
    frame: Vec<i16>,
}

// SAFETY: a libopus decoder is one block of memory with no thread affinity, and
// every use takes `&mut self`.
unsafe impl Send for Decoder {}
// SAFETY: nothing is reachable through `&self`.
unsafe impl Sync for Decoder {}

impl Decoder {
    pub fn new(head: &Head) -> Result<Self> {
        let mut error = 0;
        // SAFETY: valid rate and channel count, and `error` is writable.
        let raw = unsafe { opus_decoder_create(RATE as i32, head.channels as c_int, &mut error) };
        let raw = NonNull::new(raw).filter(|_| error == 0);
        ensure!(raw.is_some(), "couldn't create an Opus decoder ({error})");
        let decoder = Self {
            raw: raw.expect("checked above"),
            channels: head.channels,
            frame: vec![0; MAX_FRAMES * head.channels],
        };
        // SAFETY: a live decoder, and SET_GAIN takes one int.
        let result = unsafe { opus_decoder_ctl(decoder.raw.as_ptr(), SET_GAIN, c_int::from(head.gain)) };
        ensure!(result == 0, "couldn't set the Opus gain ({result})");
        Ok(decoder)
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// One packet's interleaved samples; None if it is corrupt.
    pub fn decode(&mut self, packet: &[u8]) -> Option<&[i16]> {
        // An empty packet would ask libopus to conceal a loss instead.
        let len = i32::try_from(packet.len()).ok().filter(|&len| len > 0)?;
        // SAFETY: `packet` is `len` bytes, and `frame` holds `MAX_FRAMES` for
        // each of the decoder's channels.
        let frames = unsafe {
            opus_decode(self.raw.as_ptr(), packet.as_ptr(), len, self.frame.as_mut_ptr(), MAX_FRAMES as c_int, 0)
        };
        let frames = usize::try_from(frames).ok()?;
        Some(&self.frame[..frames * self.channels])
    }

    /// Forgets what came before, for a seek.
    pub fn reset(&mut self) {
        // SAFETY: a live decoder, and RESET_STATE takes no argument.
        unsafe { opus_decoder_ctl(self.raw.as_ptr(), RESET_STATE) };
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: created by `opus_decoder_create`, destroyed once.
        unsafe { opus_decoder_destroy(self.raw.as_ptr()) };
    }
}
