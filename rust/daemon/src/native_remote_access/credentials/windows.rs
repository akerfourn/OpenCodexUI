use std::io;
use std::ptr::{null, null_mut};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};

/// Protects the raw credential using the currently logged-in Windows user's profile.
pub fn protect(token: &str) -> io::Result<String> {
    let input = blob(token.as_bytes());
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };
    let ok = unsafe {
        CryptProtectData(
            &input,
            null(),
            null(),
            null_mut(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    Ok(STANDARD.encode(result(ok, output)?))
}

/// Restores the credential without showing any operating system prompts.
pub fn unprotect(encoded: &str) -> io::Result<String> {
    if encoded.len() > 4096 {
        return Err(io::Error::other("Invalid saved relay credential."));
    }
    let encrypted = STANDARD
        .decode(encoded)
        .map_err(|_| io::Error::other("Invalid saved relay credential."))?;
    let input = blob(&encrypted);
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };
    let ok = unsafe {
        CryptUnprotectData(
            &input,
            null_mut(),
            null(),
            null_mut(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    String::from_utf8(result(ok, output)?)
        .map_err(|_| io::Error::other("Invalid saved relay credential."))
}

/// Borrows the bytes for the duration of a non-interactive DPAPI call.
fn blob(bytes: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: bytes.len().try_into().expect("bounded credential"),
        pbData: bytes.as_ptr().cast_mut(),
    }
}

/// Copies and frees the DPAPI output allocated by Windows.
fn result(ok: i32, output: CRYPT_INTEGER_BLOB) -> io::Result<Vec<u8>> {
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // Both DPAPI calls allocate the output on success.
    let bytes = unsafe {
        let mut bytes = Vec::new();
        if !output.pbData.is_null() {
            bytes.extend_from_slice(std::slice::from_raw_parts(
                output.pbData,
                output.cbData as usize,
            ));
            LocalFree(output.pbData.cast());
        }
        bytes
    };
    Ok(bytes)
}
