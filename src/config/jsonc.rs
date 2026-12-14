//! JSONC tolerance for the hand-edited config file.
//!
//! `config.json` is written with a `//` guidance header, so readers must
//! strip comments before parsing. The stripping rules live here, apart from
//! the schema they feed: string contents are always data, and a stripped
//! comment is whitespace, never nothing (deleting it could glue the tokens
//! around it into a different value).

/// Strip `//` line comments, `/* */` blocks and trailing commas outside
/// strings (JSONC).
///
/// `//` inside a string (e.g. a value) is preserved. A leading UTF-8 BOM is
/// skipped: Notepad and other editors can save one, and serde would otherwise
/// reject an otherwise valid hand-edited file. Invalid UTF-8 is returned
/// unchanged so the caller still fails loudly with backup+reset.
pub(crate) fn strip_json_comments(bytes: &[u8]) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return bytes.to_vec();
    };
    // An editor-added BOM is encoding noise, not a JSON token.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        if c == '"' {
            in_string = true;
            out.push(c);
        } else if c == '/' && chars.peek() == Some(&'/') {
            for c2 in chars.by_ref() {
                if c2 == '\n' {
                    out.push('\n');
                    break;
                }
            }
        } else if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            // A block comment is whitespace, not nothing: deleting it
            // outright would glue the tokens around it (`2/*x*/5` → `25`).
            out.push(' ');
            let mut prev_star = false;
            for c2 in chars.by_ref() {
                if c2 == '\n' {
                    out.push('\n');
                } else if prev_star && c2 == '/' {
                    break;
                }
                prev_star = c2 == '*';
            }
        } else {
            out.push(c);
        }
    }
    strip_trailing_commas(&out).into_bytes()
}

/// Drop a comma that directly precedes `]` or `}` (outside strings).
///
/// The hand-edited file invites JSONC habits — trailing commas are the most
/// common — and rejecting one costs the whole config to a backup+reset.
/// Only the comma goes; a doubled comma still fails the parse loudly.
fn strip_trailing_commas(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escaped = false;
    for (i, &c) in chars.iter().enumerate() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        if c == '"' {
            in_string = true;
            out.push(c);
        } else if c == ',' {
            let next = chars[i + 1..].iter().find(|next| !next.is_whitespace());
            let prev = chars[..i]
                .iter()
                .rev()
                .copied()
                .find(|prev| !prev.is_whitespace());
            // A comma directly after an opener or another comma is a syntax
            // error, not a trailing comma: removing it would make `[,]` and
            // `{,}` parse as empty containers.
            let trailing = matches!(next, Some(']') | Some('}'))
                && !matches!(prev, Some('{' | '[' | ',' | ':'));
            if !trailing {
                out.push(c);
            }
        } else {
            out.push(c);
        }
    }
    out
}
