//! Legacy macOS generic passwords. Serialize all queries with interactive access.
use std::ffi::c_void;
use std::ptr::null;

type Ref = *const c_void;
#[link(name = "Security", kind = "framework")]
extern "C" {
    static kSecClass: Ref;
    static kSecClassGenericPassword: Ref;
    static kSecAttrService: Ref;
    static kSecAttrAccount: Ref;
    static kSecReturnData: Ref;
    static kSecMatchSearchList: Ref;
    fn SecKeychainCopyDomainDefault(domain: i32, out: *mut Ref) -> i32;
    static kSecUseAuthenticationUI: Ref;
    static kSecUseAuthenticationUIFail: Ref;
    fn SecItemCopyMatching(query: Ref, result: *mut Ref) -> i32;
}
#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFBooleanTrue: Ref;
    fn CFArrayCreate(alloc: Ref, values: *const Ref, count: isize, callbacks: Ref) -> Ref;
    fn CFStringCreateWithBytes(
        alloc: Ref,
        bytes: *const u8,
        len: isize,
        encoding: u32,
        external: u8,
    ) -> Ref;
    fn CFDictionaryCreate(
        alloc: Ref,
        keys: *const Ref,
        values: *const Ref,
        count: isize,
        key_callbacks: Ref,
        value_callbacks: Ref,
    ) -> Ref;
    fn CFRelease(value: Ref);
    fn CFGetTypeID(value: Ref) -> usize;
    fn CFDataGetTypeID() -> usize;
    fn CFDataGetLength(data: Ref) -> isize;
    fn CFDataGetBytePtr(data: Ref) -> *const u8;
}
struct Owned(Ref);
impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) }
        }
    }
}
fn string(s: &str) -> Result<Owned, ()> {
    let value =
        unsafe { CFStringCreateWithBytes(null(), s.as_ptr(), s.len() as isize, 0x08000100, 0) };
    if value.is_null() {
        Err(())
    } else {
        Ok(Owned(value))
    }
}

// SecItem's UI flag alone does not prevent a legacy login-keychain ACL
// dialog on macOS. Scope the older API to the same synchronous operation.
// The caller holds the shared lock used by every interactive secret accessor.
#[link(name = "Security", kind = "framework")]
extern "C" {
    fn SecKeychainGetUserInteractionAllowed(current: *mut u8) -> i32;
    fn SecKeychainSetUserInteractionAllowed(allowed: u8) -> i32;
}

fn interaction() -> Result<bool, ()> {
    let mut allowed = 0;
    match unsafe { SecKeychainGetUserInteractionAllowed(&mut allowed) } {
        0 => Ok(allowed != 0),
        _ => Err(()),
    }
}

struct RestoreInteraction(bool);

impl RestoreInteraction {
    fn restore(&mut self) -> Result<(), ()> {
        if self.0 {
            if unsafe { SecKeychainSetUserInteractionAllowed(1) } != 0 || !interaction()? {
                return Err(());
            }
            self.0 = false;
        }
        Ok(())
    }
}

impl Drop for RestoreInteraction {
    fn drop(&mut self) {
        // Also restore on early return or panic. Never enable an existing
        // noninteractive context.
        let _ = self.restore();
    }
}

pub(super) fn read(service: &str, account: &str) -> Result<Option<String>, ()> {
    without_ui(|| read_scoped(service, account))
}

pub(super) fn without_ui<T>(operation: impl FnOnce() -> Result<T, ()>) -> Result<T, ()> {
    let original = interaction()?;
    if original && unsafe { SecKeychainSetUserInteractionAllowed(0) } != 0 {
        return Err(());
    }
    let mut restore = RestoreInteraction(original);
    if interaction()? {
        return Err(());
    }
    let result = operation();
    restore.restore()?;
    result
}

fn read_scoped(service: &str, account: &str) -> Result<Option<String>, ()> {
    // keyring 3.x uses the default User-domain keychain. Do not widen the
    // search to other keychains with a matching service and account.
    let mut user = null();
    if unsafe { SecKeychainCopyDomainDefault(0, &mut user) } != 0 || user.is_null() {
        return Err(());
    }
    let user = Owned(user);
    query(service, account, user.0, |q, out| unsafe {
        SecItemCopyMatching(q, out)
    })
}

fn query(
    service: &str,
    account: &str,
    keychain: Ref,
    copy: impl FnOnce(Ref, &mut Ref) -> i32,
) -> Result<Option<String>, ()> {
    let service = string(service)?;
    let account = string(account)?;
    // All keys are framework constants. Borrowed values outlive the dictionary.
    unsafe {
        let search = Owned(CFArrayCreate(null(), &keychain, 1, null()));
        if search.0.is_null() {
            return Err(());
        }
        let keys = [
            kSecMatchSearchList,
            kSecClass,
            kSecAttrService,
            kSecAttrAccount,
            kSecReturnData,
            kSecUseAuthenticationUI,
        ];
        let values = [
            search.0,
            kSecClassGenericPassword,
            service.0,
            account.0,
            kCFBooleanTrue,
            kSecUseAuthenticationUIFail,
        ];
        let q = Owned(CFDictionaryCreate(
            null(),
            keys.as_ptr(),
            values.as_ptr(),
            keys.len() as isize,
            null(),
            null(),
        ));
        if q.0.is_null() {
            return Err(());
        }
        let mut result = null();
        match copy(q.0, &mut result) {
            -25300 => return Ok(None), // errSecItemNotFound only
            0 if !result.is_null() => (),
            _ => return Err(()),
        }
        let data = Owned(result);
        if CFGetTypeID(data.0) != CFDataGetTypeID() {
            return Err(());
        }
        let len = CFDataGetLength(data.0);
        let ptr = CFDataGetBytePtr(data.0);
        if len <= 0 || ptr.is_null() {
            return Err(());
        }
        String::from_utf8(std::slice::from_raw_parts(ptr, len as usize).to_vec())
            .map(Some)
            .map_err(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern "C" {
        fn CFArrayGetCount(value: Ref) -> isize;
        fn CFArrayGetValueAtIndex(value: Ref, index: isize) -> Ref;
        fn CFDictionaryGetValue(dict: Ref, key: Ref) -> Ref;
        fn CFDataCreate(alloc: Ref, bytes: *const u8, len: isize) -> Ref;
    }
    #[test]
    fn synthetic_quiet_query() {
        for status in [-25308, -25293, -128, -25300, 0] {
            let mut calls = 0;
            let result = query(
                "fixture",
                "synthetic",
                unsafe { kCFBooleanTrue },
                |q, out| unsafe {
                    let search = CFDictionaryGetValue(q, kSecMatchSearchList);
                    assert!(!search.is_null());
                    assert_eq!(CFArrayGetCount(search), 1);
                    assert_eq!(CFArrayGetValueAtIndex(search, 0), kCFBooleanTrue);
                    calls += 1;
                    assert_eq!(
                        CFDictionaryGetValue(q, kSecUseAuthenticationUI),
                        kSecUseAuthenticationUIFail
                    );
                    assert_eq!(CFDictionaryGetValue(q, kSecReturnData), kCFBooleanTrue);
                    if status == 0 {
                        *out = CFDataCreate(null(), b"fake".as_ptr(), 4);
                    }
                    status
                },
            );
            assert_eq!(calls, 1);
            assert_eq!(
                result,
                match status {
                    0 => Ok(Some("fake".into())),
                    -25300 => Ok(None),
                    _ => Err(()),
                }
            );
        }
    }
}
