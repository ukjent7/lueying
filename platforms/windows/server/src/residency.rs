//! Per-process working-set residency for the standalone server. The limit is
//! physical memory, not commit: model and UI allocations stay committed, while
//! quiet time lets Windows retire their idle pages. The active ceiling leaves
//! enough slack for startup and typing without making input pay page-in cost
//! for enforcing the smaller idle residency target.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::System::Memory::{
    GetProcessWorkingSetSizeEx, QUOTA_LIMITS_HARDWS_MAX_DISABLE, QUOTA_LIMITS_HARDWS_MAX_ENABLE,
    SetProcessWorkingSetSizeEx,
};
use windows::Win32::System::Threading::GetCurrentProcess;

const MIB: usize = 1 << 20;
const ACTIVE: usize = 192 * MIB;
const IDLE: usize = 124 * MIB;
const QUIET: Duration = Duration::from_secs(6);

enum Phase {
    Active(Instant),
    Idle,
    Disabled,
}

struct Original {
    max: usize,
    hard: bool,
}

pub(crate) struct Budget {
    min: usize,
    awake: usize,
    idle: usize,
    original: Original,
    phase: Mutex<Phase>,
    changed: Condvar,
}

impl Budget {
    pub(crate) fn start() -> Option<Arc<Self>> {
        let (mut min, mut max, mut flags) = (0, 0, 0);
        if !unsafe {
            GetProcessWorkingSetSizeEx(GetCurrentProcess(), &mut min, &mut max, &mut flags)
        }
        .as_bool()
        {
            return None;
        }
        let hard = flags & QUOTA_LIMITS_HARDWS_MAX_ENABLE.0 != 0;
        let awake = if hard { ACTIVE.min(max) } else { ACTIVE };
        // Never loosen an existing hard cap or reduce an administrator's minimum.
        let idle = IDLE.min(awake);
        if awake == idle || min > idle || !Self::set(min, awake) {
            return None;
        }
        let this = Arc::new(Self {
            min,
            awake,
            idle,
            original: Original { max, hard },
            phase: Mutex::new(Phase::Active(Instant::now() + QUIET)),
            changed: Condvar::new(),
        });
        let worker = Arc::clone(&this);
        if let Err(error) = std::thread::Builder::new()
            .name("lueying-memory".into())
            .spawn(move || worker.run())
        {
            eprintln!("working-set idle policy unavailable: {error}");
            this.restore_if_ours(this.awake);
            return None;
        }
        Some(this)
    }

    fn set(min: usize, max: usize) -> bool {
        match unsafe {
            SetProcessWorkingSetSizeEx(
                GetCurrentProcess(),
                min,
                max,
                QUOTA_LIMITS_HARDWS_MAX_ENABLE,
            )
        } {
            Ok(()) => true,
            Err(error) => {
                eprintln!("working-set budget unavailable: {error}");
                false
            }
        }
    }

    fn restore_if_ours(&self, expected: usize) {
        let (mut current_min, mut current_max, mut flags) = (0, 0, 0);
        if !unsafe {
            GetProcessWorkingSetSizeEx(
                GetCurrentProcess(),
                &mut current_min,
                &mut current_max,
                &mut flags,
            )
        }
        .as_bool()
            || current_max != expected
            || flags & QUOTA_LIMITS_HARDWS_MAX_ENABLE.0 == 0
            || current_min > self.original.max
        {
            return;
        }
        let restore_flags = if self.original.hard {
            QUOTA_LIMITS_HARDWS_MAX_ENABLE
        } else {
            QUOTA_LIMITS_HARDWS_MAX_DISABLE
        };
        if let Err(error) = unsafe {
            SetProcessWorkingSetSizeEx(
                GetCurrentProcess(),
                current_min,
                self.original.max,
                restore_flags,
            )
        } {
            eprintln!("working-set budget restore unavailable: {error}");
        }
    }

    pub(crate) fn input(&self) {
        let mut phase = self.phase.lock().unwrap_or_else(|p| p.into_inner());
        match *phase {
            Phase::Disabled => return,
            Phase::Idle => {
                if !Self::set(self.min, self.awake) {
                    self.restore_if_ours(self.idle);
                    *phase = Phase::Disabled;
                    self.changed.notify_one();
                    return;
                }
                self.changed.notify_one();
            }
            Phase::Active(_) => {}
        }
        *phase = Phase::Active(Instant::now() + QUIET);
    }

    fn run(&self) {
        let mut phase = self.phase.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            match *phase {
                Phase::Active(due) => {
                    let wait = due.saturating_duration_since(Instant::now());
                    if wait.is_zero() {
                        *phase = if Self::set(self.min, self.idle) {
                            Phase::Idle
                        } else {
                            self.restore_if_ours(self.awake);
                            Phase::Disabled
                        };
                    } else {
                        phase = self
                            .changed
                            .wait_timeout(phase, wait)
                            .unwrap_or_else(|p| p.into_inner())
                            .0;
                    }
                }
                Phase::Idle => {
                    phase = self.changed.wait(phase).unwrap_or_else(|p| p.into_inner());
                }
                Phase::Disabled => return,
            }
        }
    }
}
