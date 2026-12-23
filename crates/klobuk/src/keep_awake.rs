//! `[serve] keep_awake`: while the loop has work, ask the system not to sleep.
//!
//! Work is a gate run, or an agent: a worker or reviewer that takes turns, one that the loop sends on
//! when the 5-hour usage window resets, and a task that it starts then.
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

use klobuk_core::limits::{Pause, WindowKind};
use klobuk_core::RunState;

/// Whether the loop can go on with what `pause` holds back without the owner and within hours: the
/// 5-hour window resets by itself. Not for the weekly window (days), not for a pause that
/// `limits.after_reset = "wait"` leaves to the owner, and not without a pause.
pub fn goes_on_after_reset(pause: Option<Pause>) -> bool {
    pause.is_some_and(|p| p.window == WindowKind::FiveHour && !p.until_resumed)
}

/// Whether a run is an agent at work. `waits` says that it waits for the owner, `limit` the usage
/// window it stands at, `pause` what holds the loop. A run in `verifying` is not: what works then is its
/// gate run.
pub fn agent_at_work(state: RunState, waits: bool, limit: Option<WindowKind>, pause: Option<Pause>) -> bool {
    // what the loop does next for the run: send the continue message, or start its verification
    let goes_on = pause.is_none() || goes_on_after_reset(pause);
    match state {
        _ if waits => false,
        RunState::Starting | RunState::Working => {
            limit.is_none_or(|window| window == WindowKind::FiveHour && goes_on)
        }
        RunState::Finishing => goes_on,
        _ => false,
    }
}

/// What the decision is made from.
#[derive(Debug, Clone, Copy)]
pub struct Load {
    /// `[serve] keep_awake`.
    pub enabled: bool,
    pub on_battery: bool,
    pub gate_running: bool,
    pub agents_at_work: usize,
    /// A task waits to be started when a pause for the 5-hour window ends.
    pub ready_for_reset: bool,
}

/// Whether sleep is to be held off.
pub fn should_hold(load: &Load) -> bool {
    load.enabled && !load.on_battery && (load.gate_running || load.agents_at_work > 0 || load.ready_for_reset)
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

    /// Returns the state this thread had asked for before.
    pub(super) fn set_required(hold: bool) -> u32 {
        let flags = if hold {
            ES_CONTINUOUS | ES_SYSTEM_REQUIRED
        } else {
            ES_CONTINUOUS
        };
        // SAFETY: takes a plain value; no pointer and no precondition.
        unsafe { SetThreadExecutionState(flags) }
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
    pub(super) fn set_required(_hold: bool) -> u32 {
        0
    }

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
        ready_for_reset: false,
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

    fn pause(window: WindowKind, until_resumed: bool) -> Option<Pause> {
        Some(Pause {
            window,
            used_percentage: 100.0,
            resets_at: 0,
            until_resumed,
        })
    }

    #[test]
    fn only_a_starting_working_or_finishing_run_that_does_not_wait_is_at_work() {
        for &state in RunState::ALL {
            let works = matches!(
                state,
                RunState::Starting | RunState::Working | RunState::Finishing
            );
            assert_eq!(agent_at_work(state, false, None, None), works, "{state}");
            assert!(!agent_at_work(state, true, None, None), "{state}");
        }
    }

    #[test]
    fn a_reset_is_waited_for_only_when_the_five_hour_window_ends_by_itself() {
        assert!(goes_on_after_reset(pause(WindowKind::FiveHour, false)));
        for held in [
            pause(WindowKind::Weekly, false),
            pause(WindowKind::FiveHour, true),
            None,
        ] {
            assert!(!goes_on_after_reset(held), "{held:?}");
        }
    }

    #[test]
    fn a_stopped_or_finished_run_stays_at_work_only_if_the_loop_goes_on_soon() {
        let five = pause(WindowKind::FiveHour, false);
        let week = pause(WindowKind::Weekly, false);
        let held = pause(WindowKind::FiveHour, true);
        let stopped = |at, paused| agent_at_work(RunState::Working, false, Some(at), paused);
        assert!(stopped(WindowKind::FiveHour, five));
        assert!(stopped(WindowKind::FiveHour, None), "the reset has come");
        assert!(!stopped(WindowKind::FiveHour, held), "it waits for the owner");
        assert!(!stopped(WindowKind::Weekly, week));
        assert!(!stopped(WindowKind::Weekly, five));
        assert!(!stopped(WindowKind::FiveHour, week), "the week holds the loop");
        // an agent that still takes turns works, whatever holds the loop
        assert!(agent_at_work(RunState::Working, false, None, week));
        let finished = |paused| agent_at_work(RunState::Finishing, false, None, paused);
        assert!(finished(None) && finished(five));
        assert!(!finished(week) && !finished(held));
    }

    #[test]
    fn a_task_ready_for_the_reset_holds_sleep_off() {
        let ready = Load {
            agents_at_work: 0,
            ready_for_reset: true,
            ..WORKING
        };
        assert!(should_hold(&ready));
        assert!(!should_hold(&Load {
            on_battery: true,
            ..ready
        }));
    }

    /// The system answers with what the thread had asked for, so this sees the real call, whatever
    /// else holds the computer awake. Each probe asks again for what is expected to be in force.
    #[cfg(windows)]
    #[test]
    fn the_system_holds_what_was_asked_for_until_it_is_released_or_dropped() {
        const ASKED: u32 = 0x8000_0001; // ES_CONTINUOUS | ES_SYSTEM_REQUIRED, no display
        const RELEASED: u32 = 0x8000_0000;
        let mut awake = KeepAwake::default();
        awake.set(true);
        assert_eq!(system::set_required(true), ASKED);
        awake.set(false);
        assert_eq!(system::set_required(false), RELEASED);
        awake.set(true);
        drop(awake);
        assert_eq!(system::set_required(false), RELEASED);
    }
}
