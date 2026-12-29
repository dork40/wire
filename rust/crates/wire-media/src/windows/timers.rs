//! Windows wakes programs up only every 15.6 ms unless they ask for more, and slows down those without a visible window:
//! exactly what wire is while a game is shared. Packets have to be sent every millisecond.
#![allow(unsafe_code)]
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::Threading::{
    GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling,
    SetProcessInformation,
};

/// Exact timers for as long as this exists. Costs power, so only during a share or a call.
pub struct ExactTimers(());

impl ExactTimers {
    pub fn new() -> ExactTimers {
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            // Both off.
            StateMask: 0,
        };
        let size = size_of_val(&state) as u32;
        // SAFETY: the pointer is to a local of the size given. Older versions of Windows refuse, and do neither.
        unsafe {
            let _ = SetProcessInformation(GetCurrentProcess(), ProcessPowerThrottling, (&raw const state).cast(), size);
            timeBeginPeriod(1);
        }
        ExactTimers(())
    }
}

impl Default for ExactTimers {
    fn default() -> ExactTimers {
        ExactTimers::new()
    }
}

impl Drop for ExactTimers {
    fn drop(&mut self) {
        // SAFETY: matches the call in `new`; Windows counts them.
        unsafe { timeEndPeriod(1) };
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn waiting_a_millisecond_does_not_take_fifteen() {
        let measure = async || {
            let start = Instant::now();
            for _ in 0..50 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            start.elapsed() / 50
        };
        let before = measure().await;
        let _timers = super::ExactTimers::new();
        let after = measure().await;
        println!("1 ms takes {before:?}, with exact timers {after:?}");
        // GitHub Actions Windows runners can be slow; 8 ms is still well under the default 15.6 ms.
        assert!(after < Duration::from_millis(8), "{after:?}");
    }
}
