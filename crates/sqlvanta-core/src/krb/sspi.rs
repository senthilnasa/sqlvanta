//! SSPI with the logged-on user's credentials.

use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{SEC_E_OK, SEC_I_CONTINUE_NEEDED};
use windows_sys::Win32::Security::Authentication::Identity::{
    AcquireCredentialsHandleW, DeleteSecurityContext, FreeCredentialsHandle, InitializeSecurityContextW, SecBuffer, SecBufferDesc,
    ISC_REQ_MUTUAL_AUTH, SECBUFFER_TOKEN, SECBUFFER_VERSION, SECPKG_CRED_OUTBOUND, SECURITY_NATIVE_DREP,
};
use windows_sys::Win32::Security::Credentials::SecHandle;

use super::Step;
use crate::{Error, Result};

pub struct Context {
    credentials: SecHandle,
    context: Option<SecHandle>,
    target: Vec<u16>,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn error(what: &str, status: i32) -> Error {
    let code = status as u32;
    let hint = match code {
        0x8009_0303 => " (the server's name is not known to the domain)",
        0x8009_030E => " (this account has no domain credentials)",
        0x8009_0311 => " (no domain controller can be reached)",
        _ => "",
    };
    Error::Config(format!("Kerberos: {what} failed with SSPI error {code:#010x}{hint}"))
}

impl Context {
    /// For the service `service` on `host`.
    pub fn new(service: &str, host: &str) -> Result<Self> {
        let package = wide("Negotiate");
        let mut credentials = SecHandle { dwLower: 0, dwUpper: 0 };
        let mut expiry = 0i64;
        // SAFETY: the strings are zero terminated and the out pointers valid.
        let status = unsafe {
            AcquireCredentialsHandleW(
                null(),
                package.as_ptr(),
                SECPKG_CRED_OUTBOUND,
                null(),
                null(),
                None,
                null(),
                &mut credentials,
                &mut expiry,
            )
        };
        if status != SEC_E_OK {
            return Err(error("getting the credentials", status));
        }
        Ok(Self { credentials, context: None, target: wide(&format!("{service}/{host}")) })
    }

    pub fn step(&mut self, input: Option<&[u8]>) -> Result<Step> {
        let mut out = vec![0u8; 64 * 1024];
        let mut out_buffer = SecBuffer { cbBuffer: out.len() as u32, BufferType: SECBUFFER_TOKEN, pvBuffer: out.as_mut_ptr().cast() };
        let mut out_desc = SecBufferDesc { ulVersion: SECBUFFER_VERSION, cBuffers: 1, pBuffers: &mut out_buffer };
        let input = input.map(<[u8]>::to_vec);
        let mut input = input.unwrap_or_default();
        let mut in_buffer = SecBuffer { cbBuffer: input.len() as u32, BufferType: SECBUFFER_TOKEN, pvBuffer: input.as_mut_ptr().cast() };
        let in_desc = SecBufferDesc { ulVersion: SECBUFFER_VERSION, cBuffers: 1, pBuffers: &mut in_buffer };
        let mut new = SecHandle { dwLower: 0, dwUpper: 0 };
        let (mut attributes, mut expiry) = (0u32, 0i64);
        let first = self.context.is_none();
        // Mutable: the call writes the context back through this pointer.
        let old = self.context.as_mut().map_or(null_mut(), |c| c as *mut SecHandle);
        // SAFETY: every buffer outlives the call and has the length it says.
        let status = unsafe {
            InitializeSecurityContextW(
                &self.credentials,
                old,
                self.target.as_ptr(),
                ISC_REQ_MUTUAL_AUTH,
                0,
                SECURITY_NATIVE_DREP,
                if first { null() } else { &in_desc },
                0,
                if first { &mut new } else { old },
                &mut out_desc,
                &mut attributes,
                &mut expiry,
            )
        };
        if status != SEC_E_OK && status != SEC_I_CONTINUE_NEEDED {
            return Err(error("the sign-in", status));
        }
        if first {
            self.context = Some(new);
        }
        out.truncate(out_buffer.cbBuffer as usize);
        Ok(Step { token: out, complete: status == SEC_E_OK })
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: the handles came from SSPI and are released once.
        unsafe {
            if let Some(c) = &self.context {
                DeleteSecurityContext(c);
            }
            FreeCredentialsHandle(&self.credentials);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first message offers mechanisms; no server is needed for it.
    #[test]
    fn first_token() {
        let step = Context::new("postgres", "localhost").unwrap().step(None).unwrap();
        assert!(!step.token.is_empty() && !step.complete);
    }
}
