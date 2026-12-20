//! Hardens the process environment at start, best effort: where the start block cannot be established, or memory runs
//! out, everything stays as it was. Known limit: code that kept a pointer into the start block from before `main` (the
//! loader of a dynamic musl build its `LD_LIBRARY_PATH`, a preloaded library a `getenv` result) reads `*` there.

use std::ffi::c_char;

use fuigo_secrets::child_env::READABLE_START_ENV;

/// # Safety
/// Call first in `main`, while no other thread uses the environment.
pub unsafe fn harden() {
    let Some((start, end)) = start_block() else {
        return;
    };
    // SAFETY: single-threaded per the caller; the block is this process's own writable stack, and `environ` no longer
    // points into it once `relocate` has succeeded.
    unsafe {
        if relocate(environ()).is_some() {
            overwrite_values(std::slice::from_raw_parts_mut(
                start as *mut u8,
                end - start,
            ));
        }
    }
}

/// Where libc keeps its `environ` pointer.
fn environ() -> *mut *mut *mut c_char {
    #[cfg(target_os = "macos")]
    // SAFETY: no preconditions.
    return unsafe { libc::_NSGetEnviron() };
    #[cfg(not(target_os = "macos"))]
    {
        unsafe extern "C" {
            static mut environ: *mut *mut c_char;
        }
        &raw mut environ
    }
}

/// Point `environ` at a copy of itself (same entries, order and duplicates) in libc memory. Nothing is freed.
///
/// # Safety
/// `environ` points to a NULL-terminated array of C strings that no other thread uses.
unsafe fn relocate(environ: *mut *mut *mut c_char) -> Option<()> {
    // SAFETY: the array is read up to its NULL; the new one has room for every entry and is zeroed, so it ends in NULL.
    unsafe {
        let mut old = *environ;
        let mut len = 0;
        while !old.is_null() && !(*old.add(len)).is_null() {
            len += 1;
        }
        let new: *mut *mut c_char = libc::calloc(len + 1, size_of::<*mut c_char>()).cast();
        if new.is_null() {
            return None;
        }
        for i in 0..len {
            let entry = libc::strdup(*old);
            if entry.is_null() {
                return None;
            }
            new.add(i).write(entry);
            old = old.add(1);
        }
        environ.write(new);
    }
    Some(())
}

fn overwrite_values(block: &mut [u8]) {
    for entry in block.split_mut(|b| *b == 0) {
        let mut parts = entry.splitn_mut(2, |b| *b == b'=');
        if let (Some(name), Some(value)) = (parts.next(), parts.next())
            && !READABLE_START_ENV
                .iter()
                .any(|kept| kept.as_bytes() == name)
        {
            // Not NUL: `ps` would stop at the first empty string.
            value.fill(b'*');
        }
    }
}

/// The addresses of the environment strings the kernel gave this process, established without `environ`.
#[cfg(target_os = "linux")]
fn start_block() -> Option<(usize, usize)> {
    let stat = std::fs::read("/proc/self/stat").ok()?;
    let fields = String::from_utf8_lossy(stat.rsplit(|b| *b == b')').next()?).into_owned();
    // proc(5) counts from 1 and the first field here is number 3: startstack is 28, env_start 50, env_end 51.
    let field = |n: usize| fields.split_whitespace().nth(n - 3)?.parse().ok();
    let (stack, start, end): (usize, usize, usize) = (field(28)?, field(50)?, field(51)?);
    (0 < stack && stack < start && start < end).then_some((start, end))
}

/// As on Linux: the strings after the last argument. Only when the kernel's layout is untouched: argv, NULL, envp and
/// NULL in the main thread's stack, and above them every argument and variable end to end in the same order.
#[cfg(target_os = "macos")]
fn start_block() -> Option<(usize, usize)> {
    // SAFETY: plain getters; `harden` runs on the main thread.
    let (argc, argv, top, size) = unsafe {
        let thread = libc::pthread_self();
        (
            usize::try_from(*libc::_NSGetArgc()).ok()?,
            *libc::_NSGetArgv() as usize,
            libc::pthread_get_stackaddr_np(thread) as usize,
            libc::pthread_get_stacksize_np(thread),
        )
    };
    let low = top.checked_sub(size)?;
    let slot = |index: usize| {
        let at = argv.checked_add(index.checked_mul(size_of::<usize>())?)?;
        let inside = at >= low && at.checked_add(size_of::<usize>())? <= top;
        // SAFETY: an aligned address with a whole pointer inside the stack.
        (inside && at.is_multiple_of(align_of::<usize>())).then(|| unsafe { *(at as *const usize) })
    };
    let after = |string: usize| {
        if string < low || string >= top {
            return None;
        }
        // SAFETY: from inside the stack up to its top, never beyond.
        let rest = unsafe { std::slice::from_raw_parts(string as *const u8, top - string) };
        Some(string + rest.iter().position(|b| *b == 0)? + 1)
    };
    let mut next = slot(0)?;
    for index in 0..argc {
        if slot(index)? != next {
            return None;
        }
        next = after(next)?;
    }
    if slot(argc)? != 0 {
        return None;
    }
    let start = next;
    let mut index = argc + 1;
    while slot(index)? != 0 {
        if slot(index)? != next {
            return None;
        }
        next = after(next)?;
        index += 1;
    }
    (start < next).then_some((start, next))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;

    #[test]
    fn relocating_keeps_order_duplicates_and_odd_entries_and_touches_no_original() {
        let original = [
            c"DUP=first",
            c"no equals sign",
            c"EMPTY=",
            c"DUP=last",
            c"A=b=c",
        ];
        let mut slots: Vec<*mut c_char> = original.iter().map(|s| s.as_ptr().cast_mut()).collect();
        slots.push(std::ptr::null_mut());
        let mut environ = slots.as_mut_ptr();
        // SAFETY: a NULL-terminated array of C strings, used by this test only.
        unsafe { relocate(&raw mut environ) }.unwrap();
        assert_ne!(environ, slots.as_mut_ptr());
        for (i, entry) in original.iter().enumerate() {
            // SAFETY: the new array has the same length.
            let copy = unsafe { *environ.add(i) };
            assert_ne!(copy.cast_const(), entry.as_ptr());
            // SAFETY: `relocate` wrote a C string here.
            assert_eq!(unsafe { CStr::from_ptr(copy) }, *entry);
        }
        // SAFETY: as above.
        assert!(unsafe { *environ.add(original.len()) }.is_null());
    }

    #[test]
    fn every_value_but_the_readable_ones_is_overwritten() {
        let mut block = *b"CORP_AUTH=a=b\0EMPTY=\0HOME=/h=1\0plain\0FUIGO_HOME_2=x\0GROK_HOME=/g\0";
        overwrite_values(&mut block);
        assert_eq!(
            block.as_slice(),
            b"CORP_AUTH=***\0EMPTY=\0HOME=/h=1\0plain\0FUIGO_HOME_2=*\0GROK_HOME=/g\0"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_start_block_is_what_the_kernel_shows() {
        let (start, end) = start_block().expect("bounds");
        // SAFETY: the kernel's own bounds of this process's start environment; nothing writes to it in this test binary.
        let block = unsafe { std::slice::from_raw_parts(start as *const u8, end - start) };
        assert_eq!(block, std::fs::read("/proc/self/environ").unwrap());
    }
}
