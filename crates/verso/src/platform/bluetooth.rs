//! On-demand Bluetooth control. Amazon's `btfd` owns pairing and reconnects
//! remembered devices by itself after enabling; Verso only reads and changes
//! whether the radio is on.

use anyhow::Result;

/// Whether Bluetooth is on. None on a device without it, or when it can't be
/// read. One `lipc` call on the Kindle, so call it off the UI thread.
pub fn enabled() -> Option<bool> {
    imp::enabled()
}

/// Whether Bluetooth is on and not on its way off: it still reads as on while
/// the firmware has a switch off queued.
#[cfg(feature = "kindle")]
pub fn staying_on() -> bool {
    imp::staying_on()
}

/// Turns Bluetooth back on after an airplane-mode switch took it down;
/// `asked` is called once the switch on was sent.
#[cfg(feature = "kindle")]
pub fn bring_back(asked: &dyn Fn()) -> Result<()> {
    imp::bring_back(asked)
}

/// Who claims Bluetooth, as `btfd`'s `currentBTOperatingMode`: 0 nobody, 1 the
/// screen reader, 2 Kindle Settings or an audio app, 3 both. Only in 2 does it
/// disconnect headphones 20 minutes after they connected.
#[cfg(feature = "kindle")]
pub fn operating_mode() -> Option<u32> {
    imp::operating_mode()
}

/// Whether Kindle Settings claims the radio, so that giving up another claim
/// leaves it on.
#[cfg(feature = "kindle")]
pub fn settings_claim() -> bool {
    imp::settings_claim()
}

/// Adds or gives up the claim `btfd` counts as its screen reader's
/// (`BTenable` source 1). Does nothing for one to add while the radio is off or
/// on its way off, as that would turn it on. Giving up the only claim turns
/// the radio off, so see `settings_claim` first (docs/kindle-notes.md,
/// "Headphone idle timer").
#[cfg(feature = "kindle")]
pub fn screen_reader_claim(add: bool) -> Result<()> {
    imp::screen_reader_claim(add)
}

/// Turns Bluetooth on or off and waits until the device reports it, which
/// can take tens of seconds.
pub fn set_enabled(on: bool) -> Result<()> {
    imp::set_enabled(on)
}

#[cfg(feature = "kindle")]
mod imp {
    use anyhow::{Context, Result, ensure};
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    const SERVICE: &str = "com.lab126.btfd";
    /// `btfd` queues switches: one sent right after turning on waits for its
    /// reconnect attempt, about 20 s with nothing paired (measured).
    const SETTLE_TIMEOUT: Duration = Duration::from_secs(30);

    /// How long to wait before reading `BTstate` again (a `lipc-get-prop`
    /// fork), `waited` into a wait: quick at first, where airplane mode takes
    /// Bluetooth down (about a second), slower through `btfd`'s long switches.
    fn settle_poll(waited: Duration) -> Duration {
        Duration::from_millis(match waited.as_secs() {
            0..2 => 250,
            2..10 => 500,
            _ => 1000,
        })
    }

    /// A switch off is waiting for `btfd`.
    static TURNING_OFF: AtomicBool = AtomicBool::new(false);

    pub fn staying_on() -> bool {
        !TURNING_OFF.load(Ordering::Relaxed) && enabled() == Some(true)
    }

    pub fn enabled() -> Option<bool> {
        let output = Command::new("lipc-get-prop").args(["-i", SERVICE, "BTstate"]).output().ok()?;
        if !output.status.success() {
            return None;
        }
        // 0 is off; 1 is on (measured). Anything higher counts as on.
        let state: u32 = std::str::from_utf8(output.stdout.trim_ascii()).ok()?.parse().ok()?;
        Some(state != 0)
    }

    pub fn bring_back(asked: &dyn Fn()) -> Result<()> {
        // Airplane mode takes Bluetooth down about a second after the switch
        // (measured). Until then it reads as on, and a switch on sent that
        // early is lost: Bluetooth ends up off. So wait for it to read off;
        // if it never does, ask anyway.
        let start = Instant::now();
        while enabled() == Some(true) && start.elapsed() < SETTLE_TIMEOUT {
            std::thread::sleep(settle_poll(start.elapsed()));
        }
        TURNING_OFF.store(false, Ordering::Relaxed);
        switch(true, asked)
    }

    /// Where `btfd` notes who claims the radio. Only read.
    const SOURCES: &str = "/var/local/system/bt_source_state.conf";

    pub fn operating_mode() -> Option<u32> {
        let output = Command::new("lipc-get-prop").args(["-i", SERVICE, "currentBTOperatingMode"]).output().ok()?;
        let mode = std::str::from_utf8(output.stdout.trim_ascii()).ok()?.parse().ok()?;
        output.status.success().then_some(mode)
    }

    pub fn settings_claim() -> bool {
        std::fs::read_to_string(SOURCES)
            .is_ok_and(|sources| sources.lines().any(|line| line.trim() == "MAJOR_SOURCE_SETTINGS=1"))
    }

    pub fn screen_reader_claim(add: bool) -> Result<()> {
        if add && !staying_on() {
            return Ok(());
        }
        let keeps = if add { "asking it to keep the headphones" } else { "letting their 20-minute timer run again" };
        log::info!("bluetooth: {keeps}");
        send(add)
    }

    pub fn set_enabled(on: bool) -> Result<()> {
        TURNING_OFF.store(!on, Ordering::Relaxed);
        let result = switch(on, &|| {});
        TURNING_OFF.store(false, Ordering::Relaxed);
        result
    }

    /// `asked`: called once `btfd` took the switch, before it's done.
    fn switch(on: bool, asked: &dyn Fn()) -> Result<()> {
        send(on)?;
        asked();
        let start = Instant::now();
        while enabled() != Some(on) {
            ensure!(start.elapsed() < SETTLE_TIMEOUT, "Bluetooth didn't switch within {SETTLE_TIMEOUT:?}");
            std::thread::sleep(settle_poll(start.elapsed()));
        }
        Ok(())
    }

    fn send(on: bool) -> Result<()> {
        let value = if on { "1:1" } else { "0:1" };
        let output =
            Command::new("lipc-set-prop").args([SERVICE, "BTenable", value]).output().context("switching Bluetooth")?;
        ensure!(output.status.success(), "couldn't set {SERVICE} BTenable");
        Ok(())
    }
}

/// The simulated device has Bluetooth, off until switched.
#[cfg(not(feature = "kindle"))]
mod imp {
    use anyhow::Result;
    use std::sync::atomic::{AtomicBool, Ordering};

    static ENABLED: AtomicBool = AtomicBool::new(false);

    pub fn enabled() -> Option<bool> {
        Some(ENABLED.load(Ordering::Relaxed))
    }

    pub fn set_enabled(on: bool) -> Result<()> {
        ENABLED.store(on, Ordering::Relaxed);
        Ok(())
    }
}
