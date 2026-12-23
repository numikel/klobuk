//! `[serve] keep_awake`: while the loop has work, ask the system not to sleep.
//!
//! Windows only, through [`SetThreadExecutionState`] with `ES_SYSTEM_REQUIRED` and without
//! `ES_DISPLAY_REQUIRED`, so the screen may turn off. The state belongs to the calling thread and the
//! system drops it when that thread ends, a killed process included. On battery nothing is held: there
//! Modern Standby would end the request a few minutes after the sleep timeout anyway
//! ([`PowerSetRequest`]), and a computer left alone must not run empty.
//!
//! [`SetThreadExecutionState`]: https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-setthreadexecutionstate
//! [`PowerSetRequest`]: https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-powersetrequest

use std::marker::PhantomData;

use klobuk_core::RunState;

/// Whether a run is an agent at work. `waits` says that it waits for the owner. A run in `verifying`
/// is not: what works then is its gate run.
pub fn agent_at_work(state: RunState, waits: bool) -> bool {
    matches!(
        state,
        RunState::Starting | RunState::Working | RunState::Finishing
    ) && !waits
}

/// What the decision is made from.
#[derive(Debug, Clone, Copy)]
pub struct Load {
    /// `[serve] keep_awake`.
    pub enabled: bool,
    pub on_battery: bool,
    pub gate_running: bool,
    pub agents_at_work: usize,
}

/// Whether sleep is to be held off.
pub fn should_hold(load: &Load) -> bool {
    load.enabled && !load.on_battery && (load.gate_running || load.agents_at_work > 0)
}

/// The request of this thread: [`KeepAwake::set`] takes and releases it, dropping it releases it.
#[derive(Default)]
pub struct KeepAwake {
    held: bool,
    /// Not `Send`: another thread could not release what this one asked for.
    _thread: PhantomData<*const ()>,
}

impl KeepAwake {
    pub fn set(&mut self, hold: bool) {
        if hold != self.held {
            system::set_required(hold);
            self.held = hold;
        }
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        self.set(false);
    }
}

pub use system::on_battery;

#[cfg(windows)]
mod system {
    const ES_CONTINUOUS: u32 = 0x8000_0000;
    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;

    /// `SYSTEM_POWER_STATUS` of `winbase.h`.
    #[repr(C)]
    #[derive(Default)]
    struct PowerStatus {
        ac_line_status: u8,
        battery_flag: u8,
        battery_life_percent: u8,
        system_status_flag: u8,
        battery_life_time: u32,
        battery_full_life_time: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn SetThreadExecutionState(flags: u32) -> u32;
        fn GetSystemPowerStatus(status: *mut PowerStatus) -> i32;
    }

    pub(super) fn set_required(hold: bool) {
        let flags = if hold {
            ES_CONTINUOUS | ES_SYSTEM_REQUIRED
        } else {
            ES_CONTINUOUS
        };
        // SAFETY: takes a plain value; no pointer and no precondition.
        unsafe { SetThreadExecutionState(flags) };
    }

    /// Only a reported "offline" counts: an unknown line status is a desktop more often than not.
    pub fn on_battery() -> bool {
        let mut status = PowerStatus::default();
        // SAFETY: `status` is a live, writable value laid out as `SYSTEM_POWER_STATUS`.
        let read = unsafe { GetSystemPowerStatus(&mut status) };
        read != 0 && status.ac_line_status == 0
    }
}

/// Linux and macOS: the setting does nothing.
#[cfg(not(windows))]
mod system {
    pub(super) fn set_required(_hold: bool) {}

    pub fn on_battery() -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORKING: Load = Load {
        enabled: true,
        on_battery: false,
        gate_running: false,
        agents_at_work: 1,
    };

    #[test]
    fn an_agent_or_a_gate_holds_sleep_off() {
        assert!(should_hold(&WORKING));
        assert!(should_hold(&Load {
            gate_running: true,
            agents_at_work: 0,
            ..WORKING
        }));
    }

    #[test]
    fn sleep_is_released_without_work_when_off_and_on_battery() {
        let idle = Load {
            agents_at_work: 0,
            ..WORKING
        };
        assert!(!should_hold(&idle));
        for busy in [
            WORKING,
            Load {
                gate_running: true,
                ..WORKING
            },
        ] {
            assert!(!should_hold(&Load {
                enabled: false,
                ..busy
            }));
            assert!(!should_hold(&Load {
                on_battery: true,
                ..busy
            }));
        }
    }

    #[test]
    fn only_a_starting_working_or_finishing_run_that_does_not_wait_is_at_work() {
        for &state in RunState::ALL {
            let works = matches!(
                state,
                RunState::Starting | RunState::Working | RunState::Finishing
            );
            assert_eq!(agent_at_work(state, false), works, "{state}");
            assert!(!agent_at_work(state, true), "{state}");
        }
    }
}
