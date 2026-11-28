//! Reads single top-level fields from JSON objects without a JSON library,
//! for Claude Code's session files and Copilot's events log.

/// The string value of `key` in a JSON object's top level, skipping nested
/// objects and arrays. None when the key is missing, not a string, or the
/// JSON does not parse up to it.
pub fn top_level_str(json: &str, key: &str) -> Option<String> {
    match top_level(json, key)? {
        Field::Str(v) => Some(v),
        Field::Raw(_) => None,
    }
}

/// The raw text of a non-string top-level value, e.g. a nested object to
/// read with [`top_level_str`] in turn.
pub fn top_level_raw(json: &str, key: &str) -> Option<String> {
    match top_level(json, key)? {
        Field::Raw(v) => Some(v),
        Field::Str(_) => None,
    }
}

/// A top-level JSON value: a string unescaped, anything else as raw text.
pub enum Field {
    Str(String),
    Raw(String),
}

/// The value of `key` in a JSON object's top level, see [`top_level_str`].
pub fn top_level(json: &str, key: &str) -> Option<Field> {
    let mut chars = json.chars().peekable();
    let skip_ws = |chars: &mut Chars| while chars.next_if(|c| c.is_whitespace()).is_some() {};
    skip_ws(&mut chars);
    chars.next_if_eq(&'{')?;
    loop {
        skip_ws(&mut chars);
        let k = json_string(&mut chars)?;
        skip_ws(&mut chars);
        chars.next_if_eq(&':')?;
        skip_ws(&mut chars);
        let value = if chars.peek() == Some(&'"') {
            Field::Str(json_string(&mut chars)?)
        } else {
            Field::Raw(skip_json_value(&mut chars)?)
        };
        if k == key {
            return Some(value);
        }
        skip_ws(&mut chars);
        chars.next_if_eq(&',')?;
    }
}

type Chars<'a> = std::iter::Peekable<std::str::Chars<'a>>;

/// Reads a JSON string, quotes included, and returns it unescaped.
fn json_string(chars: &mut Chars) -> Option<String> {
    chars.next_if_eq(&'"')?;
    let mut out = String::new();
    loop {
        match chars.next()? {
            '"' => return Some(out),
            '\\' => out.push(match chars.next()? {
                'n' => '\n',
                't' => '\t',
                'r' => '\r',
                'b' => '\u{8}',
                'f' => '\u{c}',
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    char::from_u32(u32::from_str_radix(&hex, 16).ok()?).unwrap_or('\u{fffd}')
                }
                c => c,
            }),
            c => out.push(c),
        }
    }
}

/// Skips a non-string JSON value, nested objects and arrays included, up to
/// the `,` or `}` after it. Returns the text skipped, e.g. `12` for a number.
fn skip_json_value(chars: &mut Chars) -> Option<String> {
    let mut depth = 0usize;
    let mut raw = String::new();
    loop {
        match *chars.peek()? {
            // copied escaped, so the raw text parses again
            '"' => {
                raw.push(chars.next()?);
                loop {
                    let c = chars.next()?;
                    raw.push(c);
                    match c {
                        '"' => break,
                        '\\' => raw.push(chars.next()?),
                        _ => {}
                    }
                }
            }
            ',' | '}' | ']' if depth == 0 => return Some(raw),
            c => {
                match c {
                    '{' | '[' => depth += 1,
                    '}' | ']' => depth -= 1,
                    _ => {}
                }
                raw.push(c);
                chars.next();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_names_are_not_top_level() {
        let json = r#"{"formerNames":[{"name":"old","nameSource":"user"}],"meta":{"cwd":"/x"},
            "cwd":"/home/u/code/hum","nameSource":"user","name":"new \"one\"\\ é"}"#;
        assert_eq!(
            top_level_str(json, "name").as_deref(),
            Some("new \"one\"\\ é")
        );
        assert_eq!(
            top_level_str(json, "cwd").as_deref(),
            Some("/home/u/code/hum")
        );
        let meta = top_level_raw(json, "meta").unwrap();
        assert_eq!(top_level_str(&meta, "cwd").as_deref(), Some("/x"));
        let raw = top_level_raw(r#"{"data":{"a":"q\"}"}}"#, "data");
        assert_eq!(raw.as_deref(), Some(r#"{"a":"q\"}"}"#));
        let only_former =
            r#"{"cwd":"/home/u/code/hum","formerNames":[{"name":"old","nameSource":"user"}]}"#;
        assert_eq!(top_level_str(only_former, "name"), None);
        assert_eq!(top_level_str(r#"{"name":3}"#, "name"), None);
        assert_eq!(top_level_str("", "name"), None);
    }
}
