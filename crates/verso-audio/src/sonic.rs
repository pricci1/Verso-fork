//! Sonic: speech faster or slower at the same pitch.

use anyhow::{Result, ensure};
use std::ffi::{c_int, c_void};
use std::ptr::NonNull;

unsafe extern "C" {
    fn sonicCreateStream(rate: c_int, channels: c_int) -> *mut c_void;
    fn sonicDestroyStream(stream: *mut c_void);
    fn sonicSetSpeed(stream: *mut c_void, speed: f32);
    fn sonicWriteShortToStream(stream: *mut c_void, samples: *const i16, frames: c_int) -> c_int;
    fn sonicReadShortFromStream(stream: *mut c_void, samples: *mut i16, frames: c_int) -> c_int;
    fn sonicFlushStream(stream: *mut c_void) -> c_int;
}

/// Read back this much at a time.
const FRAMES: usize = 2048;

pub struct Sonic {
    raw: NonNull<c_void>,
    channels: usize,
    out: Vec<i16>,
}

// SAFETY: a Sonic stream owns its buffers and has no thread affinity, and every
// use takes `&mut self`.
unsafe impl Send for Sonic {}

impl Sonic {
    pub fn new(rate: u32, channels: usize, speed: f64) -> Result<Self> {
        // SAFETY: plain values.
        let raw = NonNull::new(unsafe { sonicCreateStream(rate as c_int, channels as c_int) });
        ensure!(raw.is_some(), "couldn't change the speed: out of memory");
        let raw = raw.expect("checked above");
        // SAFETY: a live stream.
        unsafe { sonicSetSpeed(raw.as_ptr(), speed as f32) };
        Ok(Self { raw, channels, out: vec![0; FRAMES * channels] })
    }

    /// Takes interleaved samples in, and appends whatever is ready to `out`.
    pub fn write(&mut self, samples: &[i16], out: &mut Vec<i16>) -> Result<()> {
        let frames = (samples.len() / self.channels) as c_int;
        // SAFETY: `samples` holds `frames` for each of the stream's channels.
        let taken = unsafe { sonicWriteShortToStream(self.raw.as_ptr(), samples.as_ptr(), frames) };
        ensure!(taken != 0, "couldn't change the speed: out of memory");
        self.drain(out);
        Ok(())
    }

    /// Appends what is left; nothing more may be written.
    pub fn finish(mut self, out: &mut Vec<i16>) -> Result<()> {
        // SAFETY: a live stream.
        let flushed = unsafe { sonicFlushStream(self.raw.as_ptr()) };
        ensure!(flushed != 0, "couldn't change the speed: out of memory");
        self.drain(out);
        Ok(())
    }

    fn drain(&mut self, out: &mut Vec<i16>) {
        loop {
            // SAFETY: `self.out` holds `FRAMES` for each channel.
            let frames = unsafe { sonicReadShortFromStream(self.raw.as_ptr(), self.out.as_mut_ptr(), FRAMES as c_int) };
            if frames <= 0 {
                break;
            }
            out.extend_from_slice(&self.out[..frames as usize * self.channels]);
        }
    }
}

impl Drop for Sonic {
    fn drop(&mut self) {
        // SAFETY: created by `sonicCreateStream`, destroyed once.
        unsafe { sonicDestroyStream(self.raw.as_ptr()) };
    }
}
