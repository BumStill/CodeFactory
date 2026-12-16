// SPDX-License-Identifier: Apache-2.0
// Compiled twice for a disposable macOS runner. Only the synthetic item is queried.
#[path = "../../src-tauri/src/secrets/quiet.rs"]
mod quiet;

fn main() {
    let service = std::env::args().nth(1).unwrap();
    assert!(service.starts_with("com.codefactory.fixture."));
    let value = quiet::read(&service, "fixture");
    match env!("PROBE_VERSION") {
        "owner" => assert!(matches!(value, Ok(Some(ref v)) if v == "synthetic")),
        "replacement" => assert!(value.is_err(), "expected an inaccessible existing item"),
        _ => panic!("unexpected role"),
    }
    assert!(matches!(quiet::read(&service, "missing"), Ok(None)));
}
