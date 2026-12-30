//! Starting bwrap without Fuigo's environment in bwrap's own start block.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{Seek, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::process::Command;

pub(super) const ARG_LIMIT: usize = 9000;

/// Replace this process with the bwrap `plan`; returns only when that failed. bwrap stays as the parent of the
/// sandboxed Fuigo, so it gets the environment through a file descriptor (`--args`) that it closes after reading.
pub fn exec_bwrap(plan: Command) -> std::io::Error {
    prepare_bwrap(plan).exec()
}

/// Attach any further inherited descriptors to the final command, after the bwrap capability probe.
pub fn prepare_bwrap(plan: Command) -> Command {
    env_through_fd(&plan).unwrap_or(plan)
}

/// `plan` with its whole environment as `--setenv` arguments in an anonymous memory file. `None`, so the environment
/// goes along as before, when bwrap is too old for `--args` or would not take it.
fn env_through_fd(plan: &Command) -> Option<Command> {
    let help = Command::new(plan.get_program())
        .arg("--help")
        .output()
        .ok()?;
    let known = |text: &[u8]| String::from_utf8_lossy(text).contains("--args FD");
    if !known(&help.stdout) && !known(&help.stderr) {
        return None;
    }
    let mut env: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
    for (name, value) in plan.get_envs() {
        match value {
            Some(value) => env.insert(name.to_owned(), value.to_owned()),
            None => env.remove(name),
        };
    }
    // bwrap counts the plan's own arguments too and refuses a variable name that contains `=`.
    if 3 * env.len() + plan.get_args().len() + 2 >= ARG_LIMIT
        || env.keys().any(|name| name.as_bytes().contains(&b'='))
    {
        return None;
    }
    // SAFETY: a valid C string and flag; the new descriptor is owned by `file` alone.
    let mut file = unsafe {
        let fd = libc::memfd_create(c"fuigo-env".as_ptr(), libc::MFD_CLOEXEC);
        if fd < 0 {
            return None;
        }
        std::fs::File::from_raw_fd(fd)
    };
    let mut cmd = Command::new(plan.get_program());
    cmd.arg("--args")
        .arg(file.as_raw_fd().to_string())
        .args(plan.get_args())
        .env_clear();
    for (name, value) in &env {
        for part in [b"--setenv".as_slice(), name.as_bytes(), value.as_bytes()] {
            file.write_all(part)
                .and_then(|()| file.write_all(b"\0"))
                .ok()?;
        }
        // bwrap's own loader may need its variables.
        if name.as_bytes().starts_with(b"LD_")
            || fuigo_secrets::child_env::READABLE_START_ENV
                .iter()
                .any(|kept| name == kept)
        {
            cmd.env(name, value);
        }
    }
    file.rewind().ok()?;
    // SAFETY: the closure makes one async-signal-safe call on a descriptor it owns.
    unsafe {
        cmd.pre_exec(
            move || match libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            },
        )
    };
    Some(cmd)
}
