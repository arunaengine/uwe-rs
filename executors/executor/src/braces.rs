//! Brace expansion of output patterns. Bash expands braces before it expands variables, so the
//! wrapper cannot leave `*.{html,zip}` in a variable to Bash; the patterns are expanded here.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

/// The patterns that the shell's brace expansion makes of a pattern: `*.{html,zip}` gives
/// `*.html` and `*.zip`. Groups nest, and a group without a comma stays as it is, as in Bash.
pub fn expand_braces(pattern: &str) -> Vec<String> {
    let bytes = pattern.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' if matches!(bytes.get(at + 1), Some(b'\\' | b'[')) => at += 2,
            b'[' => at = skip_class(bytes, at),
            b'{' => {
                if let Some((close, choices)) = group(pattern, at) {
                    let (head, tail) = (&pattern[..at], &pattern[close + 1..]);
                    return choices
                        .into_iter()
                        .flat_map(|choice| expand_braces(&format!("{head}{choice}{tail}")))
                        .collect();
                }
                at += 1;
            }
            _ => at += 1,
        }
    }
    vec![pattern.to_owned()]
}

/// Advances past a glob character class `[...]`, so a literal `[{]` is not expanded as a brace.
fn skip_class(bytes: &[u8], open: usize) -> usize {
    let mut at = open + 1;
    if bytes
        .get(at)
        .is_some_and(|byte| matches!(byte, b'!' | b'^'))
    {
        at += 1;
    }
    if bytes.get(at) == Some(&b']') {
        at += 1;
    }
    while at < bytes.len() {
        if bytes[at] == b']' {
            return at + 1;
        }
        at += 1;
    }
    open + 1
}

/// Where the group that opens at `open` closes, and its choices; `None` when it does not close
/// or has no comma of its own.
fn group(pattern: &str, open: usize) -> Option<(usize, Vec<&str>)> {
    let bytes = pattern.as_bytes();
    let mut depth = 0;
    let mut choices = Vec::new();
    let mut from = open + 1;
    let mut index = open;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' if matches!(bytes.get(index + 1), Some(b'\\' | b'[')) => {
                index += 2;
                continue;
            }
            b'[' => {
                index = skip_class(bytes, index);
                continue;
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    choices.push(&pattern[from..index]);
                    return (choices.len() > 1).then_some((index, choices));
                }
            }
            b',' if depth == 1 => {
                choices.push(&pattern[from..index]);
                from = index + 1;
            }
            _ => {}
        }
        index += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_bash_braces() {
        let expand = |pattern: &str| expand_braces(pattern).join(" ");
        assert_eq!(expand("*.{html,zip}"), "*.html *.zip");
        assert_eq!(expand("{a,b}{1,2}"), "a1 a2 b1 b2");
        assert_eq!(expand("x{a,b{c,d}}y"), "xay xbcy xbdy");
        assert_eq!(expand("{}{x}{a,}"), "{}{x}a {}{x}");
        assert_eq!(expand("open{a,b"), "open{a,b");
    }

    #[test]
    fn keeps_bracketed_braces() {
        assert_eq!(expand_braces("x[{]a,b}.txt"), ["x[{]a,b}.txt"]);
        assert_eq!(expand_braces("[a{b,c}]{1,2}"), ["[a{b,c}]1", "[a{b,c}]2"]);
        assert_eq!(expand_braces("{a[,],b}"), ["a[,]", "b"]);
        assert_eq!(
            expand_braces(r"sample\[{1,2}\].*.txt"),
            [r"sample\[1\].*.txt", r"sample\[2\].*.txt"]
        );
        assert_eq!(expand_braces(r"{a,\[b,c],d}"), ["a", r"\[b", "c]", "d"]);
        assert_eq!(expand_braces(r"\\[{1,2}]"), [r"\\[{1,2}]"]);
        assert_eq!(expand_braces(r"\{a,b}"), [r"\a", r"\b"]);
    }
}
