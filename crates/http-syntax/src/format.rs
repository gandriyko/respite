//! Format: request bodies that are JSON (with `{{variables}}`) re-indented by two spaces.

use std::ops::{Range, RangeInclusive};

use crate::{HttpFile, mask_vars};

/// The edit that formats the JSON bodies of the requests whose lines meet `lines` (1-based):
/// `(byte range, replacement)`, one span from the first changed body to the last; `None` when
/// nothing changes. A body that isn't one JSON value (with `{{vars}}` allowed) stays as written:
/// GraphQL, XML, form data, multipart, `< file`, NDJSON.
pub fn format_bodies(src: &str, file: &HttpFile, lines: RangeInclusive<usize>) -> Option<(Range<usize>, String)> {
    // Byte offset where each line starts, plus the end of the text.
    let mut starts: Vec<usize> = std::iter::once(0).chain(src.match_indices('\n').map(|(i, _)| i + 1)).collect();
    if starts.last() != Some(&src.len()) {
        starts.push(src.len());
    }
    // End of line `n - 1` (0-based), without its line break.
    let line_end = |n: usize| {
        let s = starts.get(n).map_or(src, |&s| &src[..s]);
        let s = s.strip_suffix('\n').unwrap_or(s);
        s.strip_suffix('\r').unwrap_or(s).len()
    };
    let eol = if src.contains("\r\n") { "\r\n" } else { "\n" };

    let mut edits: Vec<(Range<usize>, String)> = vec![];
    for r in file.requests.iter().filter(|r| r.lines.start() <= lines.end() && lines.start() <= r.lines.end()) {
        let Some(body) = &r.body else { continue };
        let first = body.line - 1;
        let last = first + body.text.lines().count().max(1) - 1;
        let (Some(&start), end) = (starts.get(first), line_end(last + 1)) else { continue };
        let old = &src[start..end];
        if let Some(new) = format_json(old).map(|t| t.replace('\n', eol))
            && new != old
        {
            edits.push((start..end, new));
        }
    }
    let (first, last) = (edits.first()?.0.start, edits.last()?.0.end);
    let (mut out, mut at) = (String::new(), first);
    for (range, text) in edits {
        out.push_str(&src[at..range.start]);
        out.push_str(&text);
        at = range.end;
    }
    Some((first..last, out))
}

/// One JSON value (`{{vars}}` allowed, as a value or inside a string) re-indented by two spaces,
/// one entry per line, `{}` and `[]` kept; `None` when it isn't one. Only whitespace outside
/// strings and variables changes.
pub fn format_json(text: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(&mask_vars(text)).ok()?;
    let toks = tokens(text)?;
    let mut out = String::with_capacity(text.len() + text.len() / 4);
    let mut depth = 0usize;
    let nl = |out: &mut String, depth: usize| {
        out.push('\n');
        out.push_str(&"  ".repeat(depth));
    };
    for (i, t) in toks.iter().enumerate() {
        match *t {
            "{" | "[" => {
                out.push_str(t);
                // An empty object or array stays on one line.
                if !matches!(toks.get(i + 1), Some(&("}" | "]"))) {
                    depth += 1;
                    nl(&mut out, depth);
                }
            }
            "}" | "]" => {
                if !matches!(toks.get(i.wrapping_sub(1)), Some(&("{" | "["))) {
                    depth = depth.saturating_sub(1);
                    nl(&mut out, depth);
                }
                out.push_str(t);
            }
            "," => {
                out.push(',');
                nl(&mut out, depth);
            }
            ":" => out.push_str(": "),
            atom => out.push_str(atom),
        }
    }
    Some(out)
}

/// JSON split into punctuation (`{ } [ ] , :`) and atoms: strings, `{{variables}}`, numbers and
/// literals. `None` for an unterminated string or variable.
fn tokens(s: &str) -> Option<Vec<&str>> {
    let b = s.as_bytes();
    let (mut out, mut i) = (vec![], 0);
    while i < b.len() {
        let start = i;
        match b[i] {
            c if c.is_ascii_whitespace() => {
                i += 1;
                continue;
            }
            b'{' if b.get(i + 1) == Some(&b'{') => i += s[i..].find("}}")? + 2,
            b'{' | b'}' | b'[' | b']' | b',' | b':' => i += 1,
            b'"' => {
                i += 1;
                loop {
                    match b.get(i)? {
                        b'\\' => i += 2,
                        b'"' => break,
                        _ => i += 1,
                    }
                }
                i += 1;
            }
            _ => {
                while i < b.len() && !b[i].is_ascii_whitespace() && !b"{}[],:\"".contains(&b[i]) {
                    i += 1;
                }
            }
        }
        out.push(&s[start..i]);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_with_variables() {
        let f = |s: &str| format_json(s);
        assert_eq!(f(r#"{"a":1,"b":[1, 2],"c":{},"d":[]}"#).unwrap(), "{\n  \"a\": 1,\n  \"b\": [\n    1,\n    2\n  ],\n  \"c\": {},\n  \"d\": []\n}");
        // Variables as values and inside strings; strings keep their spaces, escapes and brackets.
        assert_eq!(f(r#"{ "id":{{id}}, "s":"a, {b}: \"c\" {{x}}" }"#).unwrap(), "{\n  \"id\": {{id}},\n  \"s\": \"a, {b}: \\\"c\\\" {{x}}\"\n}");
        assert_eq!(f("{{body}}").unwrap(), "{{body}}");
        assert_eq!(f("[{\"a\":{{ $uuid }}}]").unwrap(), "[\n  {\n    \"a\": {{ $uuid }}\n  }\n]");
        // Not one JSON value: left alone.
        for s in ["{\"a\":1}\n{\"b\":2}", "query { me }", "<a/>", "a=1&b=2", "< ./body.json", "{\"a\":1,}", "{\"a\": 1 // c\n}"] {
            assert_eq!(f(s), None, "{s}");
        }
    }

    #[test]
    fn bodies_of_the_requests_in_range() {
        let src = "### A\nPOST /a\nContent-Type: application/json\n\n{\"a\":1}\n\n### B\nPOST /b\n\nquery { me }\n\n### C\nPOST /c\n\n{\"c\":\n  [1]}\n\n> {% client.global.set(\"x\", 1) %}\n";
        let file = crate::parse(src);
        let apply = |lines: RangeInclusive<usize>| format_bodies(src, &file, lines).map(|(r, t)| format!("{}{t}{}", &src[..r.start], &src[r.end..]));
        let one = apply(2..=2).unwrap();
        assert!(one.contains("{\n  \"a\": 1\n}\n\n### B") && one.contains("{\"c\":\n  [1]}"), "{one}");
        let all = apply(1..=100).unwrap();
        assert!(all.contains("{\n  \"a\": 1\n}") && all.contains("query { me }") && all.contains("{\n  \"c\": [\n    1\n  ]\n}\n\n> {%"), "{all}");
        assert_eq!(apply(8..=10), None, "GraphQL stays");
        // Already formatted: nothing to do.
        let done = crate::parse(&all);
        assert_eq!(format_bodies(&all, &done, 1..=100), None);
        // CRLF files keep their line ends.
        let crlf = "POST /a\r\n\r\n{\"a\":1}\r\n";
        let (r, t) = format_bodies(crlf, &crate::parse(crlf), 1..=1).unwrap();
        assert_eq!((r, t.as_str()), (11..18, "{\r\n  \"a\": 1\r\n}"));
    }
}
