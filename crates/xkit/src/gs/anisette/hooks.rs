// Attribution: the in-process ADI support (adi.rs, hooks.rs and loader.rs)
// follows the design of Provision by Dadoum
// (https://github.com/Dadoum/Provision): the obfuscated export names of
// Apple's ADI library, the set of host functions the library is given, the
// stubs that abort on any other symbol, and leaving `.init_array` unrun.
// Provision is licensed under the GNU Library General Public License,
// version 2. To the extent this code is derived from it, section 3 of that
// license allows it to be distributed under the GNU General Public License,
// version 3 or later, like the rest of this project.

//! The entry points Apple's Android natives are allowed to call.
//!
//! `libCoreADI.so` was built against the Android NDK, so its calls cannot be
//! resolved by the dynamic linker: the loader answers every symbol from this
//! table (see [`super::loader`]). Anything absent lands on a stub that reports
//! the name and aborts, which keeps an unexpected code path from quietly
//! corrupting state. The set mirrors the reference loader's 29 hooks.

use std::ffi::{c_char, c_int, c_void, CStr};

/// The host implementation of `name`, if the library may call it.
pub(super) fn lookup(name: &CStr) -> Option<*const c_void> {
    let table: &[(&CStr, *const c_void)] = &[
        (c"open", open as *const c_void),
        (c"close", close as *const c_void),
        (c"read", read as *const c_void),
        (c"write", write as *const c_void),
        (c"mkdir", mkdir as *const c_void),
        (c"chmod", chmod as *const c_void),
        (c"umask", umask as *const c_void),
        (c"ftruncate", ftruncate as *const c_void),
        (c"lstat", lstat as *const c_void),
        (c"fstat", fstat as *const c_void),
        (c"gettimeofday", gettimeofday as *const c_void),
        (c"malloc", malloc as *const c_void),
        (c"free", free as *const c_void),
        (c"strncpy", strncpy as *const c_void),
        // Android spells glibc's `__errno_location` just `__errno`.
        (c"__errno", errno as *const c_void),
        (
            c"__system_property_get",
            system_property_get as *const c_void,
        ),
        (c"arc4random", arc4random as *const c_void),
        // The library's rwlocks and mutexes guard a single-threaded world
        // here: nothing else calls into it, so locking answers "success".
        (c"pthread_once", noop as *const c_void),
        (c"pthread_create", noop as *const c_void),
        (c"pthread_mutex_lock", noop as *const c_void),
        (c"pthread_mutex_unlock", noop as *const c_void),
        (c"pthread_rwlock_init", noop as *const c_void),
        (c"pthread_rwlock_rdlock", noop as *const c_void),
        (c"pthread_rwlock_wrlock", noop as *const c_void),
        (c"pthread_rwlock_unlock", noop as *const c_void),
        (c"pthread_rwlock_destroy", noop as *const c_void),
    ];
    table.iter().find(|(n, _)| *n == name).map(|(_, ptr)| *ptr)
}

unsafe extern "C" fn open(path: *const c_char, flags: c_int, mode: libc::mode_t) -> c_int {
    // SAFETY: the loaded code passes a NUL-terminated path. `mode` only means
    // something with O_CREAT; passing it for other flags is harmless.
    unsafe { libc::open(path, flags, mode as c_int) }
}

unsafe extern "C" fn close(fd: c_int) -> c_int {
    unsafe { libc::close(fd) }
}

unsafe extern "C" fn read(fd: c_int, buffer: *mut c_void, count: usize) -> isize {
    unsafe { libc::read(fd, buffer, count) }
}

unsafe extern "C" fn write(fd: c_int, buffer: *const c_void, count: usize) -> isize {
    unsafe { libc::write(fd, buffer, count) }
}

unsafe extern "C" fn mkdir(path: *const c_char, mode: libc::mode_t) -> c_int {
    unsafe { libc::mkdir(path, mode) }
}

unsafe extern "C" fn chmod(path: *const c_char, mode: libc::mode_t) -> c_int {
    unsafe { libc::chmod(path, mode) }
}

unsafe extern "C" fn umask(mode: libc::mode_t) -> libc::mode_t {
    unsafe { libc::umask(mode) }
}

unsafe extern "C" fn ftruncate(fd: c_int, length: libc::off_t) -> c_int {
    unsafe { libc::ftruncate(fd, length) }
}

/// `stat` answers with the host layout, as the reference loader does: the
/// library only uses these calls to check that its provisioning directory
/// exists and is writable.
unsafe extern "C" fn lstat(path: *const c_char, buffer: *mut libc::stat) -> c_int {
    unsafe { libc::lstat(path, buffer) }
}

unsafe extern "C" fn fstat(fd: c_int, buffer: *mut libc::stat) -> c_int {
    unsafe { libc::fstat(fd, buffer) }
}

unsafe extern "C" fn gettimeofday(tv: *mut libc::timeval, tz: *mut c_void) -> c_int {
    unsafe { libc::gettimeofday(tv, tz.cast()) }
}

unsafe extern "C" fn malloc(size: usize) -> *mut c_void {
    unsafe { libc::malloc(size) }
}

unsafe extern "C" fn free(ptr: *mut c_void) {
    unsafe { libc::free(ptr) }
}

unsafe extern "C" fn strncpy(
    destination: *mut c_char,
    source: *const c_char,
    count: usize,
) -> *mut c_char {
    unsafe { libc::strncpy(destination, source, count) }
}

unsafe extern "C" fn errno() -> *mut c_int {
    unsafe { libc::__errno_location() }
}

/// Android's property lookup. The library asks for the serial number; the
/// reference loader answers with a fixed placeholder and so do we.
unsafe extern "C" fn system_property_get(_name: *const c_char, value: *mut c_char) -> c_int {
    const SERIAL: &[u8] = b"no s/n number";
    // SAFETY: the caller promises the 92-byte buffer Android defines.
    unsafe { std::ptr::copy_nonoverlapping(SERIAL.as_ptr().cast(), value, SERIAL.len()) };
    SERIAL.len() as c_int
}

unsafe extern "C" fn arc4random() -> u32 {
    let mut bytes = [0u8; 4];
    rand::fill(&mut bytes);
    u32::from_ne_bytes(bytes)
}

unsafe extern "C" fn noop() -> c_int {
    0
}
