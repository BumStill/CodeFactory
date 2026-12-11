// SPDX-License-Identifier: Apache-2.0

// Lightweight extraction of uncompressed PDF literal text for read_file and
// web_fetch. This is not a general PDF parser or OCR engine.
pub(super) fn text_from_bytes(bytes: &[u8]) -> String {
    let raw = String::from_utf8_lossy(bytes);
    let mut out = String::new();
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch != '(' {
            continue;
        }
        let mut literal = String::new();
        let mut escaped = false;
        for next in chars.by_ref() {
            if escaped {
                literal.push(match next {
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    other => other,
                });
                escaped = false;
                continue;
            }
            match next {
                '\\' => escaped = true,
                ')' => break,
                other => literal.push(other),
            }
        }
        if literal.chars().any(|c| c.is_alphabetic()) {
            out.push_str(&literal);
            out.push(' ');
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}
