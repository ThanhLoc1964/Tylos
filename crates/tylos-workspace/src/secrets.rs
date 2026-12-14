//! OS-native secret protection for API keys stored in `settings.toml`.
//!
//! - On Windows: encrypts secrets per-user via Win32 DPAPI (`CryptProtectData` / `CryptUnprotectData`),
//!   encoded as `dpapi:<lowercase-hex>`.
//! - On other platforms: prefixes with `plain:` (or reads legacy unprefixed secrets transparently).

use anyhow::{Result, bail};

const DPAPI_PREFIX: &str = "dpapi:";
const PLAIN_PREFIX: &str = "plain:";

/// Returns `true` if `stored` is already wrapped with an OS secret protection prefix.
pub fn is_protected_secret(stored: &str) -> bool {
    stored.starts_with(DPAPI_PREFIX)
}

/// Encrypts `plaintext` with the current OS user's credential protection mechanism.
pub fn protect_secret_string(plaintext: &str) -> Result<String> {
    if plaintext.is_empty() {
        return Ok(String::new());
    }
    if is_protected_secret(plaintext) {
        return Ok(plaintext.to_string());
    }

    #[cfg(windows)]
    {
        let encrypted = dpapi_protect(plaintext.as_bytes())?;
        Ok(format!("{DPAPI_PREFIX}{}", hex_encode(&encrypted)))
    }
    #[cfg(not(windows))]
    {
        Ok(format!("{PLAIN_PREFIX}{plaintext}"))
    }
}

/// Decrypts a protected secret string, transparently passing through legacy plain strings.
pub fn unprotect_secret_string(stored: &str) -> Result<String> {
    if stored.is_empty() {
        return Ok(String::new());
    }
    if let Some(plain) = stored.strip_prefix(PLAIN_PREFIX) {
        return Ok(plain.to_string());
    }
    if let Some(hex_body) = stored.strip_prefix(DPAPI_PREFIX) {
        #[cfg(windows)]
        {
            let bytes = hex_decode(hex_body)?;
            let plain_bytes = dpapi_unprotect(&bytes)?;
            let text = String::from_utf8(plain_bytes)
                .map_err(|e| anyhow::anyhow!("decrypted secret is not valid UTF-8: {e}"))?;
            return Ok(text);
        }
        #[cfg(not(windows))]
        {
            let _ = hex_body;
            bail!("DPAPI-encrypted secret cannot be decrypted on non-Windows host");
        }
    }
    // Legacy plaintext key stored before DPAPI protection was enabled.
    Ok(stored.to_string())
}

#[cfg(windows)]
fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(windows)]
fn hex_decode(s: &str) -> Result<Vec<u8>> {
    let trimmed = s.trim();
    if trimmed.len() % 2 != 0 {
        bail!("invalid hex length in protected secret");
    }
    let bytes = trimmed.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

#[cfg(windows)]
fn hex_nibble(b: u8) -> Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => bail!("invalid hex character in protected secret"),
    }
}

#[cfg(windows)]
mod win_dpapi {
    use anyhow::{Result, bail};
    use core::ffi::c_void;

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            p_data_in: *const DataBlob,
            sz_data_descr: *const u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *const c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;

        fn CryptUnprotectData(
            p_data_in: *const DataBlob,
            ppsz_data_descr: *mut *mut u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *const c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
    }

    pub fn dpapi_protect(plain: &[u8]) -> Result<Vec<u8>> {
        let input = DataBlob {
            cb_data: plain.len() as u32,
            pb_data: plain.as_ptr() as *mut u8,
        };
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: core::ptr::null_mut(),
        };
        let ok = unsafe {
            CryptProtectData(
                &input,
                core::ptr::null(),
                core::ptr::null(),
                core::ptr::null_mut(),
                core::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            bail!("Win32 CryptProtectData failed");
        }
        let slice = unsafe { core::slice::from_raw_parts(output.pb_data, output.cb_data as usize) };
        let res = slice.to_vec();
        unsafe {
            let _ = LocalFree(output.pb_data as *mut c_void);
        }
        Ok(res)
    }

    pub fn dpapi_unprotect(cipher: &[u8]) -> Result<Vec<u8>> {
        let input = DataBlob {
            cb_data: cipher.len() as u32,
            pb_data: cipher.as_ptr() as *mut u8,
        };
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: core::ptr::null_mut(),
        };
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                core::ptr::null_mut(),
                core::ptr::null(),
                core::ptr::null_mut(),
                core::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            bail!("Win32 CryptUnprotectData failed");
        }
        let slice = unsafe { core::slice::from_raw_parts(output.pb_data, output.cb_data as usize) };
        let res = slice.to_vec();
        unsafe {
            let _ = LocalFree(output.pb_data as *mut c_void);
        }
        Ok(res)
    }
}

#[cfg(windows)]
use win_dpapi::{dpapi_protect, dpapi_unprotect};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protects_and_unprotects_secrets_roundtrip() {
        let secret = "sk-tylos-test-secret-12345";
        let protected = protect_secret_string(secret).unwrap();
        #[cfg(windows)]
        {
            assert!(protected.starts_with("dpapi:"));
            assert!(!protected.contains(secret));
            assert!(is_protected_secret(&protected));
        }
        let recovered = unprotect_secret_string(&protected).unwrap();
        assert_eq!(recovered, secret);

        // Legacy plaintext passthrough
        assert_eq!(
            unprotect_secret_string("legacy-plain-key").unwrap(),
            "legacy-plain-key"
        );
        assert_eq!(protect_secret_string("").unwrap(), "");
    }
}
