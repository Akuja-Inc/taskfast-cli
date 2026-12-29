// SPDX-License-Identifier: MIT

pub(crate) fn scrub(text: String) -> String {
    let bytes = text.as_bytes();
    let has_prefix = |at: usize| matches!(bytes.get(at..at + 2), Some(b"0x" | b"0X"));
    let mut at = 0;
    let mut copied = 0;
    let mut output = String::new();
    while let Some(byte) = bytes.get(at) {
        let start = at;
        if has_prefix(at) {
            at += 2;
        } else if !byte.is_ascii_hexdigit() {
            at += 1;
            continue;
        }
        let digits = at;
        while bytes.get(at).is_some_and(u8::is_ascii_hexdigit) && !has_prefix(at) {
            at += 1;
        }
        if at - digits > 64 {
            output.push_str(&text[copied..start]);
            output.push_str("[redacted]");
            copied = at;
        }
    }
    if copied == 0 {
        return text;
    }
    output.push_str(&text[copied..]);
    output
}
