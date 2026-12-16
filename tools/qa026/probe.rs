// SPDX-License-Identifier: Apache-2.0
// Compiled twice for a disposable macOS runner. Only the synthetic item is queried.
#[path = "../../src-tauri/src/secrets/quiet.rs"]
mod quiet;

#[link(name = "Security", kind = "framework")]
extern "C" {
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
