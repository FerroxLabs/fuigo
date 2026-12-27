//! Backstops for short-lived, single-request children.

use std::time::Duration;

pub const CHILD_WATCHDOG_SLACK: Duration = Duration::from_secs(3);
pub const CHILD_WATCHDOG_EXIT_CODE: i32 = 2;

pub fn child_watchdog_deadline(budget: Duration) -> Duration {
    budget + CHILD_WATCHDOG_SLACK
}

pub fn start_watchdog(name: &str, budget: Duration) -> std::io::Result<()> {
    let deadline = child_watchdog_deadline(budget);
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            std::thread::sleep(deadline);
            std::process::exit(CHILD_WATCHDOG_EXIT_CODE);
        })?;
    Ok(())
}

// Keep the allocator's initial virtual reservations independent of host core count.
#[cfg(target_os = "linux")]
pub fn single_arena(cmd: &mut std::process::Command) {
    cmd.env("_RJEM_MALLOC_CONF", "narenas:1")
        .env("MALLOC_CONF", "narenas:1");
}

#[cfg(target_os = "linux")]
pub fn cap_child_address_space(bytes: u64) -> std::io::Result<()> {
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: both calls borrow only the local limit structure.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_AS, &mut lim) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let cap = bytes.min(lim.rlim_max);
        if lim.rlim_cur > cap {
            lim.rlim_cur = cap;
            if libc::setrlimit(libc::RLIMIT_AS, &lim) != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn install_parent_death_signal() {
    // SAFETY: this sets the calling process's parent-death signal without accessing memory.
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong);
    }
}
