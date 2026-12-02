//! UTC for scheduling, plus a sleep-inclusive OS clock for detecting wall-clock changes.
use std::io;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug)]
pub(crate) struct Sample {
    pub wall_ms: i64,
    pub continuous_ms: i64,
    pub boot_id: String,
}

pub(crate) fn sample() -> io::Result<Sample> {
    let wall_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|value| i64::try_from(value.as_millis()).ok())
        .ok_or_else(|| io::Error::other("UTC clock unavailable"))?;
    let (continuous_ms, boot_id) = continuous()?;
    Ok(Sample {
        wall_ms,
        continuous_ms,
        boot_id,
    })
}

#[cfg(target_os = "macos")]
fn continuous() -> io::Result<(i64, String)> {
    #[repr(C)]
    struct Timebase {
        numerator: u32,
        denominator: u32,
    }
    unsafe extern "C" {
        fn mach_continuous_time() -> u64;
        fn mach_timebase_info(info: *mut Timebase) -> i32;
        fn sysctlbyname(
            name: *const std::ffi::c_char,
            old: *mut std::ffi::c_void,
            length: *mut usize,
            new: *mut std::ffi::c_void,
            new_length: usize,
        ) -> i32;
    }
    let mut timebase = Timebase {
        numerator: 0,
        denominator: 0,
    };
    let mut boot = [0_u8; 128];
    let mut length = boot.len();
    // Both output buffers remain live and writable for these synchronous system calls.
    let ticks = unsafe {
        if mach_timebase_info(&mut timebase) != 0 || timebase.denominator == 0 {
            return Err(io::Error::other("mach timebase unavailable"));
        }
        if sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            boot.as_mut_ptr().cast(),
            &mut length,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return Err(io::Error::last_os_error());
        }
        mach_continuous_time()
    };
    let boot = boot
        .get(..length)
        .ok_or_else(|| io::Error::other("invalid boot identity length"))?;
    let boot = std::str::from_utf8(boot)
        .map_err(io::Error::other)?
        .trim_end_matches('\0');
    if boot.is_empty() {
        return Err(io::Error::other("boot identity unavailable"));
    }
    let milliseconds = u128::from(ticks) * u128::from(timebase.numerator)
        / u128::from(timebase.denominator)
        / 1_000_000;
    Ok((
        i64::try_from(milliseconds).map_err(io::Error::other)?,
        boot.to_owned(),
    ))
}

#[cfg(not(target_os = "macos"))]
fn continuous() -> io::Result<(i64, String)> {
    Err(io::Error::other(
        "sleep-inclusive clock supported only on the macOS deployment target",
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    #[cfg(target_os = "macos")]
    fn target_clock_has_stable_boot_identity_and_advances() {
        let before = super::sample().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let after = super::sample().unwrap();
        assert_eq!(before.boot_id, after.boot_id);
        assert!(after.continuous_ms >= before.continuous_ms + 4);
    }
}
