// Attribution: the in-process ADI support (adi.rs, hooks.rs and loader.rs)
// follows the design of Provision by Dadoum
// (https://github.com/Dadoum/Provision): the obfuscated export names of
// Apple's ADI library, the set of host functions the library is given, the
// stubs that abort on any other symbol, and leaving `.init_array` unrun.
// Provision is licensed under the GNU Library General Public License,
// version 2. To the extent this code is derived from it, section 3 of that
// license allows it to be distributed under the GNU General Public License,
// version 3 or later, like the rest of this project.

//! The machine-provisioning entry points `libstoreservicescore.so` exports.
//!
//! Apple obfuscates the names, but the obfuscation is stable across releases,
//! so `kq56gsgHG6` is `ADILoadLibraryWithPath`, `qi864985u0` is
//! `ADIOTPRequest`, and so on. The signatures are the ones `libCoreADI` has
//! carried since iOS 8. Every buffer the library returns belongs to it and
//! goes back through `ADIDispose`, which [`Adi::take`] does.

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr::null_mut;

use super::loader;
use super::DeviceInfo;
use crate::{paths, Error, Result};

/// "Not provisioned": the state that triggers a provisioning handshake.
const NOT_PROVISIONED: c_int = -45061;

type LoadLibrary = unsafe extern "C" fn(*const c_char) -> c_int;
type SetAndroidId = unsafe extern "C" fn(*const c_char, u32) -> c_int;
type SetProvisioningPath = unsafe extern "C" fn(*const c_char) -> c_int;
type StartProvisioning =
    unsafe extern "C" fn(u64, *const u8, u32, *mut *mut u8, *mut u32, *mut u32) -> c_int;
type EndProvisioning = unsafe extern "C" fn(u32, *mut u8, u32, *mut u8, u32) -> c_int;
type DestroyProvisioning = unsafe extern "C" fn(u32) -> c_int;
type LoginCode = unsafe extern "C" fn(u64) -> c_int;
type Dispose = unsafe extern "C" fn(*mut c_void) -> c_int;
type OtpRequest =
    unsafe extern "C" fn(u64, *mut *mut u8, *mut u32, *mut *mut u8, *mut u32) -> c_int;

/// Apple's attestation library, mapped into this process and initialised.
pub struct Adi {
    load_library: LoadLibrary,
    set_android_id: SetAndroidId,
    set_provisioning_path: SetProvisioningPath,
    start_provisioning: StartProvisioning,
    end_provisioning: EndProvisioning,
    destroy_provisioning: DestroyProvisioning,
    login_code: LoginCode,
    dispose: Dispose,
    otp_request: OtpRequest,
}

// SAFETY: the provider keeps every call behind one mutex, so the library's
// global state is only ever touched by one thread at a time.
unsafe impl Send for Adi {}
unsafe impl Sync for Adi {}

impl Adi {
    /// Map the natives in `library_dir`, tell the library where they are, and
    /// give it this machine's identifiers.
    pub fn open(library_dir: &Path, device: &DeviceInfo) -> Result<Self> {
        let path = library_dir.join("libstoreservicescore.so");
        let library = loader::load(&path)
            .map_err(|e| Error::msg(format!("cannot load the Apple attestation library: {e}")))?;
        // SAFETY: the registry keeps the library mapped for the process.
        let symbol = |name: &CStr| unsafe { (*library).symbol(name) };
        let adi = Self {
            load_library: function(symbol(c"kq56gsgHG6")?)?,
            set_android_id: function(symbol(c"Sph98paBcz")?)?,
            set_provisioning_path: function(symbol(c"nf92ngaK92")?)?,
            start_provisioning: function(symbol(c"rsegvyrt87")?)?,
            end_provisioning: function(symbol(c"uv5t6nhkui")?)?,
            destroy_provisioning: function(symbol(c"fy34trz2st")?)?,
            login_code: function(symbol(c"aslgmuibau")?)?,
            dispose: function(symbol(c"jk24uiwqrg")?)?,
            otp_request: function(symbol(c"qi864985u0")?)?,
        };
        // The library opens `libCoreADI.so` from this directory through its
        // own `dlopen`, which our loader answers. An absolute path keeps that
        // working whatever the process's working directory is.
        check(unsafe { (adi.load_library)(cstring(library_dir)?.as_ptr()) })?;
        adi.set_identifier(&super::adi_identifier(&device.device_id)?)?;
        adi.set_provisioning_path(&paths::anisette_dir()?)?;
        Ok(adi)
    }

    /// `ADISetAndroidID`: the machine identifier provisioning is bound to —
    /// for us, the 16 bytes of the device UUID.
    fn set_identifier(&self, identifier: &[u8]) -> Result<()> {
        check(unsafe {
            (self.set_android_id)(
                identifier.as_ptr().cast::<c_char>(),
                identifier.len() as u32,
            )
        })
    }

    /// `ADISetProvisioningPath`: where the library keeps its key material.
    fn set_provisioning_path(&self, path: &Path) -> Result<()> {
        paths::ensure_dir(path)?;
        check(unsafe { (self.set_provisioning_path)(cstring(path)?.as_ptr()) })
    }

    /// `ADIGetLoginCode`: whether this machine has provisioning on file.
    pub fn is_provisioned(&self, ds_id: u64) -> Result<bool> {
        match unsafe { (self.login_code)(ds_id) } {
            0 => Ok(true),
            NOT_PROVISIONED => Ok(false),
            code => Err(adi_error(code)),
        }
    }

    /// `ADIProvisioningStart`: `spim` in, the `cpim` and a session out.
    pub fn start_provisioning(&self, ds_id: u64, spim: &[u8]) -> Result<(Vec<u8>, u32)> {
        let (mut cpim, mut len, mut session) = (null_mut(), 0u32, 0u32);
        check(unsafe {
            (self.start_provisioning)(
                ds_id,
                spim.as_ptr(),
                spim.len() as u32,
                &mut cpim,
                &mut len,
                &mut session,
            )
        })?;
        Ok((self.take(cpim, len), session))
    }

    /// `ADIProvisioningEnd`: the handshake's last word; stores the key material.
    pub fn end_provisioning(&self, session: u32, ptm: &[u8], tk: &[u8]) -> Result<()> {
        check(unsafe {
            (self.end_provisioning)(
                session,
                buffer(ptm),
                ptm.len() as u32,
                buffer(tk),
                tk.len() as u32,
            )
        })
    }

    /// `ADIProvisioningDestroy`: drop a session the handshake abandoned.
    pub fn destroy_provisioning(&self, session: u32) {
        let _ = unsafe { (self.destroy_provisioning)(session) };
    }

    /// `ADIOTPRequest`: the password and the machine identifier, in that order.
    pub fn request_otp(&self, ds_id: u64) -> Result<(Vec<u8>, Vec<u8>)> {
        let (mut mid, mut mid_len, mut otp, mut otp_len) = (null_mut(), 0u32, null_mut(), 0u32);
        check(unsafe {
            (self.otp_request)(ds_id, &mut mid, &mut mid_len, &mut otp, &mut otp_len)
        })?;
        Ok((self.take(otp, otp_len), self.take(mid, mid_len)))
    }

    /// Copy a buffer the library allocated, then hand it back to be freed.
    fn take(&self, pointer: *mut u8, len: u32) -> Vec<u8> {
        if pointer.is_null() {
            return Vec::new();
        }
        // SAFETY: the library promises `len` readable bytes at `pointer`, and
        // the buffer stays alive until `ADIDispose` releases it.
        let bytes = unsafe { std::slice::from_raw_parts(pointer, len as usize) }.to_vec();
        let _ = unsafe { (self.dispose)(pointer.cast()) };
        bytes
    }
}

/// Read a typed function pointer out of the library's symbol table.
fn function<T: Copy>(address: *mut c_void) -> Result<T> {
    if address.is_null() {
        return Err(Error::msg(
            "the attestation library does not provide a needed symbol",
        ));
    }
    // SAFETY: `T` is a pointer-sized function-pointer type, and `address` is
    // the symbol's address in the mapped image.
    Ok(unsafe { std::mem::transmute_copy(&address) })
}

fn buffer(bytes: &[u8]) -> *mut u8 {
    if bytes.is_empty() {
        null_mut()
    } else {
        bytes.as_ptr() as *mut u8
    }
}

fn cstring(path: &Path) -> Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| Error::msg(format!("{} is not a usable path", path.display())))
}

fn check(code: c_int) -> Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(adi_error(code))
    }
}

/// The library's error table, worded as the reference tool words it.
fn adi_error(code: c_int) -> Error {
    let text = match code {
        -45001 => "invalid parameters: set the identifier and provisioning path first",
        -45002 => "invalid parameters",
        -45003 => "invalid trust key",
        -45006 => "ptm and tk do not match the cpim that was sent",
        -45018 => "invalid input data header",
        -45019 => "the library does not know the requested function",
        -45020 => "invalid input data",
        -45025 => "unknown session",
        -45026 => "empty session",
        -45031 => "invalid data header",
        -45032 => "data too short",
        -45033 => "invalid data body",
        -45034 => "unknown ADI call flags",
        -45036 => "time error",
        -45046 => "empty hardware ids",
        -45054 => "filesystem error",
        -45061 => "not provisioned",
        -45062 => "cannot erase provisioning: not provisioned",
        -45063 => "a provisioning first step is already pending",
        -45066 => "session already consumed",
        -45075 => "library loading failed",
        _ => "unknown ADI error",
    };
    Error::msg(format!("the ADI library returned {code}: {text}"))
}
