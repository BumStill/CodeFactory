// SPDX-License-Identifier: Apache-2.0
//! Narrow Swift bridge. The application owns storage and authorization.
#![cfg(target_os = "macos")]
const MAX: usize = 64 * 1024;
extern "C" {
    fn cf_device_cache(
        label: *const u8,
        label_len: usize,
        input: *const u8,
        count: usize,
        blob: *mut u8,
        blob_len: usize,
        blob_capacity: usize,
        output: *mut u8,
        capacity: usize,
        written: *mut usize,
    ) -> usize;
    fn cf_cache_binding(
        service: *const std::ffi::c_char,
        account: *const std::ffi::c_char,
        out: *mut u8,
    ) -> bool;
}

pub fn crypt(context: &[u8], input: &[u8], blob: &mut Vec<u8>) -> Option<Vec<u8>> {
    if input.is_empty() || input.len() > MAX {
        return None;
    }
    let original = blob.len();
    if original == 0 {
        blob.resize(4096, 0);
    }
    let mut output = vec![0u8; input.len() + 128];
    let mut written = 0usize;
    // All allocations outlive the synchronous call. Zero blob length means
    // seal, never pass an empty wrapped key to an open operation.
    let n = unsafe {
        cf_device_cache(
            context.as_ptr(),
            context.len(),
            input.as_ptr(),
            input.len(),
            blob.as_mut_ptr(),
            original,
            blob.len(),
            output.as_mut_ptr(),
            output.len(),
            &mut written,
        )
    };
    if n == 0 || n > blob.len() || written == 0 || written > output.len() || written > MAX {
        return None;
    }
    blob.truncate(n);
    output.truncate(written);
    Some(output)
}

/// Request only the system item binding. The caller must suppress legacy
/// Keychain interaction and serialize with other user credential access.
pub fn binding(service: &std::ffi::CStr, account: &std::ffi::CStr) -> Option<[u8; 32]> {
    let mut fingerprint = [0u8; 32];
    unsafe { cf_cache_binding(service.as_ptr(), account.as_ptr(), fingerprint.as_mut_ptr()) }
        .then_some(fingerprint)
}
