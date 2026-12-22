//! GSSAPI, loaded from the system when first used so that nothing has to be
//! installed for any other sign-in method.

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::OnceLock;

use libloading::Library;

use super::Step;
use crate::{Error, Result};

#[repr(C)]
struct Buffer {
    length: usize,
    value: *mut c_void,
}

impl Buffer {
    fn empty() -> Self {
        Self { length: 0, value: null_mut() }
    }

    /// Borrow `data` for a call that only reads it.
    fn of(data: &[u8]) -> Self {
        Self { length: data.len(), value: data.as_ptr().cast_mut().cast() }
    }
}

// Apple's headers pack this structure on Intel.
#[cfg_attr(all(target_os = "macos", target_arch = "x86_64"), repr(C, packed(2)))]
#[cfg_attr(not(all(target_os = "macos", target_arch = "x86_64")), repr(C))]
struct Oid {
    length: u32,
    elements: *const u8,
}

/// GSS_C_NT_HOSTBASED_SERVICE, 1.2.840.113554.1.2.1.4.
const HOSTBASED: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x12, 0x01, 0x02, 0x01, 0x04];
const MUTUAL_FLAG: u32 = 2;
const CONTINUE_NEEDED: u32 = 1;
const ERROR_MASK: u32 = 0xffff_0000;

type Handle = *mut c_void;

struct Api {
    import_name: unsafe extern "C" fn(*mut u32, *const Buffer, *const Oid, *mut Handle) -> u32,
    init_sec_context: unsafe extern "C" fn(
        *mut u32,
        Handle,
        *mut Handle,
        Handle,
        *const Oid,
        u32,
        u32,
        *const c_void,
        *const Buffer,
        *mut *const Oid,
        *mut Buffer,
        *mut u32,
        *mut u32,
    ) -> u32,
    display_status: unsafe extern "C" fn(*mut u32, u32, i32, *const Oid, *mut u32, *mut Buffer) -> u32,
    release_buffer: unsafe extern "C" fn(*mut u32, *mut Buffer) -> u32,
    release_name: unsafe extern "C" fn(*mut u32, *mut Handle) -> u32,
    delete_sec_context: unsafe extern "C" fn(*mut u32, *mut Handle, *mut Buffer) -> u32,
    _library: Library,
}

const LIBRARIES: &[&str] =
    if cfg!(target_os = "macos") { &["/System/Library/Frameworks/GSS.framework/GSS"] } else { &["libgssapi_krb5.so.2", "libgssapi.so.3"] };

fn load() -> std::result::Result<Api, String> {
    // SAFETY: loading the system's GSSAPI library runs only its initialisers.
    let library = LIBRARIES.iter().find_map(|name| unsafe { Library::new(name) }.ok());
    let library = library.ok_or_else(|| format!("no GSSAPI library was found ({})", LIBRARIES.join(", ")))?;
    macro_rules! symbol {
        ($name:literal) => {
            // SAFETY: the types are those of RFC 2744.
            *unsafe { library.get($name) }.map_err(|e| e.to_string())?
        };
    }
    Ok(Api {
        import_name: symbol!(b"gss_import_name\0"),
        init_sec_context: symbol!(b"gss_init_sec_context\0"),
        display_status: symbol!(b"gss_display_status\0"),
        release_buffer: symbol!(b"gss_release_buffer\0"),
        release_name: symbol!(b"gss_release_name\0"),
        delete_sec_context: symbol!(b"gss_delete_sec_context\0"),
        _library: library,
    })
}

fn api() -> Result<&'static Api> {
    static API: OnceLock<std::result::Result<Api, String>> = OnceLock::new();
    API.get_or_init(load).as_ref().map_err(|e| Error::Config(format!("Kerberos is not available: {e}")))
}

impl Api {
    /// The library's words for an error.
    fn message(&self, major: u32, minor: u32) -> String {
        let mut parts = Vec::new();
        // The minor code (the mechanism's) says what actually went wrong.
        for (code, kind) in [(major, 1), (minor, 2)] {
            let (mut status, mut next, mut text) = (0, 0, Buffer::empty());
            // SAFETY: `text` is filled by the library and released below.
            unsafe {
                if (self.display_status)(&mut status, code, kind, null(), &mut next, &mut text) == 0 && !text.value.is_null() {
                    let bytes = std::slice::from_raw_parts(text.value.cast::<u8>(), text.length);
                    parts.push(String::from_utf8_lossy(bytes).into_owned());
                    (self.release_buffer)(&mut status, &mut text);
                }
            }
        }
        parts.join(": ")
    }
}

pub struct Context {
    api: &'static Api,
    target: Handle,
    context: Handle,
}

// SAFETY: the handles are used by one owner at a time.
unsafe impl Send for Context {}

impl Context {
    /// For the service `service` on `host`.
    pub fn new(service: &str, host: &str) -> Result<Self> {
        let api = api()?;
        let name = format!("{service}@{host}");
        let buffer = Buffer::of(name.as_bytes());
        let oid = Oid { length: HOSTBASED.len() as u32, elements: HOSTBASED.as_ptr() };
        let (mut minor, mut target) = (0, null_mut());
        // SAFETY: the buffers live across the call.
        let major = unsafe { (api.import_name)(&mut minor, &buffer, &oid, &mut target) };
        if major & ERROR_MASK != 0 {
            return Err(Error::Config(format!("Kerberos: {}", api.message(major, minor))));
        }
        Ok(Self { api, target, context: null_mut() })
    }

    pub fn step(&mut self, input: Option<&[u8]>) -> Result<Step> {
        let input = input.map(Buffer::of);
        let mut output = Buffer::empty();
        let mut minor = 0;
        // SAFETY: default credentials, no channel bindings; all pointers are
        // valid for the call and `output` is released below.
        let major = unsafe {
            (self.api.init_sec_context)(
                &mut minor,
                null_mut(),
                &mut self.context,
                self.target,
                null(),
                MUTUAL_FLAG,
                0,
                null(),
                input.as_ref().map_or(null(), |b| b as *const Buffer),
                null_mut(),
                &mut output,
                null_mut(),
                null_mut(),
            )
        };
        let token = if output.value.is_null() {
            Vec::new()
        } else {
            // SAFETY: the library returned `length` bytes at `value`.
            let token = unsafe { std::slice::from_raw_parts(output.value.cast::<u8>(), output.length) }.to_vec();
            let mut ignored = 0;
            // SAFETY: the buffer came from the library.
            unsafe { (self.api.release_buffer)(&mut ignored, &mut output) };
            token
        };
        if major & ERROR_MASK != 0 {
            return Err(Error::Config(format!("Kerberos: {} (is there a ticket? see klist)", self.api.message(major, minor))));
        }
        Ok(Step { token, complete: major & CONTINUE_NEEDED == 0 })
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        let mut minor = 0;
        // SAFETY: handles of this library, released once.
        unsafe {
            if !self.context.is_null() {
                (self.api.delete_sec_context)(&mut minor, &mut self.context, null_mut());
            }
            (self.api.release_name)(&mut minor, &mut self.target);
        }
    }
}
