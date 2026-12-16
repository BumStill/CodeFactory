// SPDX-License-Identifier: Apache-2.0
// Compiled twice for a disposable macOS runner. Only the synthetic item is queried.
#[path = "../../src-tauri/src/secrets/quiet.rs"]
mod quiet;

#[link(name = "Security", kind = "framework")]
extern "C" {
    fn cf_cache_binding(
        service: *const std::ffi::c_char,
        account: *const std::ffi::c_char,
        out: *mut u8,
    ) -> bool;
    fn SecKeychainGetUserInteractionAllowed(current: *mut u8) -> i32;
    fn SecKeychainSetUserInteractionAllowed(allowed: u8) -> i32;
}
fn check_policy(expected: u8) {
    let mut value = 0;
    assert_eq!(
        unsafe { SecKeychainGetUserInteractionAllowed(&mut value) },
        0
    );
    assert_eq!(value, expected);
}
fn main() {
    assert_eq!(unsafe { SecKeychainSetUserInteractionAllowed(1) }, 0);
    check_policy(1);
    let service = std::env::args().nth(1).unwrap();
    assert!(service.starts_with("com.codefactory.fixture."));
    let name = std::ffi::CString::new(service.as_str()).unwrap();
    let mut binding = [0u8; 32];
    quiet::without_ui(|| {
        assert!(unsafe {
            cf_cache_binding(name.as_ptr(), c"fixture".as_ptr(), binding.as_mut_ptr())
        });
        assert!(!unsafe {
            cf_cache_binding(name.as_ptr(), c"missing".as_ptr(), [0u8; 32].as_mut_ptr())
        });
        Ok(())
    })
    .unwrap();
    let reference = std::env::current_exe().unwrap().with_file_name("binding");
    if reference.exists() {
        assert!(std::fs::read(reference).unwrap() == binding);
    } else {
        assert_eq!(env!("PROBE_VERSION"), "owner");
        std::fs::write(reference, binding).unwrap();
    }
    check_policy(1);
    let value = quiet::read(&service, "fixture");
    check_policy(1);
    match env!("PROBE_VERSION") {
        "owner" => assert!(matches!(value, Ok(Some(ref v)) if v == "synthetic")),
        "replacement" => assert!(value.is_err(), "expected an inaccessible existing item"),
        _ => panic!("unexpected role"),
    }
    assert!(matches!(quiet::read(&service, "missing"), Ok(None)));
    check_policy(1);
    assert_eq!(unsafe { SecKeychainSetUserInteractionAllowed(0) }, 0);
    assert!(matches!(quiet::read(&service, "missing"), Ok(None)));
    check_policy(0);
}
