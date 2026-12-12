// SPDX-License-Identifier: Apache-2.0
//! Integrity record for managed executable bytes after provisioning. This is
//! not publisher authentication; the installer remains the source of trust.

use sha2::{Digest, Sha256};
use std::{fs, io, path::Path};

pub(super) fn fingerprint(path: &Path) -> io::Result<String> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not a regular executable"));
    }
    let mut file = fs::File::open(path)?;
    let mut digest = Sha256::new();
    io::copy(&mut file, &mut digest)?;
    Ok(format!("{:x}", digest.finalize()))
}

pub(super) fn matches(path: &Path, expected: &str) -> bool {
    fingerprint(path).is_ok_and(|digest| digest == expected)
}
