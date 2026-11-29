//! YAML text of tool definitions and composed workflows: reads it as JSON values and writes
//! JSON values as block-style YAML that people can read and edit.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::borrow::Cow;
use std::fmt::Write as _;

use saphyr::{Scalar, ScalarStyle, Tag, Yaml, YamlLoader};
use saphyr_parser::Parser;
use serde_json::{Map, Number, Value as Json};

/// The first document of a YAML text as a JSON value; an empty text is null. Tags are dropped
/// and keys become text, as JSON has only text keys.
pub fn read(text: &str) -> Result<Json, String> {
    let mut parser = Parser::new_from_str(text);
    let mut loader: YamlLoader<'_, Yaml<'_>> = YamlLoader::default();
    loader.early_parse(false);
    parser
        .load(&mut loader, true)
        .map_err(|error| error.to_string())?;
    if let Some(error) = loader.error() {
        return Err(error.to_string());
    }
    let documents = loader.into_documents();
    match documents.first() {
        Some(document) => value(document),
        None => Ok(Json::Null),
    }
}

/// The YAML text of a JSON value, in block style with two spaces per level, ending with a
/// line break. [`read`] gives the same value back.
pub fn write(value: &Json) -> String {
    let mut text = String::new();
    match value {
        Json::Object(entries) if !entries.is_empty() => object(&mut text, entries, 0),
        Json::Array(items) if !items.is_empty() => array(&mut text, items, 0),
        // A literal block at the root needs its lines indented below its marker too.
        other => {
            text.push_str(&scalar(other, 2));
            text.push('\n');
        }
    }
    text
}

fn value(node: &Yaml) -> Result<Json, String> {
    Ok(match node {
        Yaml::Value(scalar) => scalar_value(scalar),
        Yaml::Representation(text, style, tag) => represented(text, *style, tag.as_ref())?,
        Yaml::Sequence(items) => Json::Array(items.iter().map(value).collect::<Result<_, _>>()?),
        Yaml::Mapping(entries) => {
            let mut object = Map::new();
            for (key, item) in entries {
                let name = key_text(key)?;
                if object.contains_key(&name) {
                    return Err(format!("duplicate YAML key {name:?}"));
                }
                object.insert(name, value(item)?);
            }
            Json::Object(object)
        }
        Yaml::Tagged(_, inner) => value(inner)?,
        Yaml::Alias(_) => return Err("YAML aliases are not supported".to_owned()),
        Yaml::BadValue => return Err("a value is not valid YAML".to_owned()),
    })
}

fn represented(text: &str, style: ScalarStyle, tag: Option<&Cow<'_, Tag>>) -> Result<Json, String> {
    if style == ScalarStyle::Plain {
        let check_int = match tag.map(Cow::as_ref) {
            Some(found) if found.is_yaml_core_schema() => found.suffix == "int",
            _ => true,
        };
        if check_int && let Some(parsed) = integer_literal(text) {
            return parsed;
        }
    }
    let parsed = Scalar::parse_from_cow_and_metadata(Cow::Borrowed(text), style, tag)
        .ok_or_else(|| "a value is not valid YAML".to_owned())?;
    Ok(scalar_value(&parsed))
}

/// Parses YAML core-schema integer literals without falling back to lossy floats on overflow.
fn integer_literal(text: &str) -> Option<Result<Json, String>> {
    if let Some(hex) = text.strip_prefix("0x")
        && !hex.is_empty()
        && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Some(parse_radix(text, hex, 16));
    }
    if let Some(oct) = text.strip_prefix("0o")
        && !oct.is_empty()
        && oct.bytes().all(|byte| matches!(byte, b'0'..=b'7'))
    {
        return Some(parse_radix(text, oct, 8));
    }
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) {
        if let Ok(signed) = text.parse::<i64>() {
            return Some(Ok(Json::from(signed)));
        }
        if !text.starts_with('-')
            && let Ok(unsigned) = digits.parse::<u64>()
        {
            return Some(Ok(Json::Number(Number::from(unsigned))));
        }
        return Some(Err(format!(
            "integer {text} is outside the 64-bit integer range"
        )));
    }
    None
}

fn parse_radix(text: &str, digits: &str, radix: u32) -> Result<Json, String> {
    if let Ok(signed) = i64::from_str_radix(digits, radix) {
        return Ok(Json::from(signed));
    }
    if let Ok(unsigned) = u64::from_str_radix(digits, radix) {
        return Ok(Json::Number(Number::from(unsigned)));
    }
    Err(format!(
        "integer {text} is outside the 64-bit integer range"
    ))
}

fn scalar_value(scalar: &Scalar) -> Json {
    match scalar {
        Scalar::Null => Json::Null,
        Scalar::Boolean(flag) => Json::Bool(*flag),
        Scalar::Integer(number) => Json::from(*number),
        Scalar::FloatingPoint(number) => {
            Number::from_f64(number.0).map_or(Json::Null, Json::Number)
        }
        Scalar::String(text) => Json::String(text.to_string()),
    }
}

fn key_text(key: &Yaml) -> Result<String, String> {
    match value(key)? {
        Json::String(text) => Ok(text),
        Json::Null => Ok("null".to_owned()),
        Json::Array(_) | Json::Object(_) => Err("a YAML key is not a scalar".to_owned()),
        other => Ok(other.to_string()),
    }
}

fn object(text: &mut String, entries: &Map<String, Json>, indent: usize) {
    for (key, item) in entries {
        let _ = write!(text, "{}{}:", " ".repeat(indent), key_scalar(key));
        nested(text, item, indent);
    }
}

fn array(text: &mut String, items: &[Json], indent: usize) {
    for item in items {
        let _ = write!(text, "{}-", " ".repeat(indent));
        match item {
            // The first entry of an object shares the line of its dash.
            Json::Object(entries) if !entries.is_empty() => {
                let mut inner = String::new();
                object(&mut inner, entries, indent + 2);
                text.push(' ');
                text.push_str(inner.trim_start());
            }
            other => nested(text, other, indent),
        }
    }
}

/// The value after a key or dash: on the same line for scalars, else on the lines below.
fn nested(text: &mut String, item: &Json, indent: usize) {
    match item {
        Json::Object(entries) if !entries.is_empty() => {
            text.push('\n');
            object(text, entries, indent + 2);
        }
        Json::Array(items) if !items.is_empty() => {
            text.push('\n');
            array(text, items, indent + 2);
        }
        other => {
            text.push(' ');
            text.push_str(&scalar(other, indent + 2));
            text.push('\n');
        }
    }
}

/// A scalar, an empty array or an empty object on one line, or a text of several lines as a
/// literal block indented by `indent`.
fn scalar(item: &Json, indent: usize) -> String {
    match item {
        Json::Null => "null".to_owned(),
        Json::Bool(flag) => flag.to_string(),
        Json::Number(number) => number.to_string(),
        Json::Array(_) => "[]".to_owned(),
        Json::Object(_) => "{}".to_owned(),
        Json::String(text) if block(text) => {
            let lines = text.strip_suffix('\n').unwrap_or(text);
            let marker = if text.ends_with('\n') { "|" } else { "|-" };
            let pad = " ".repeat(indent);
            let body: Vec<String> = (lines.split('\n'))
                .map(|line| match line.is_empty() {
                    true => String::new(),
                    false => format!("{pad}{line}"),
                })
                .collect();
            format!("{marker}\n{}", body.join("\n"))
        }
        Json::String(text) => key_scalar(text),
    }
}

/// Whether a text of several lines can be a literal block: its lines keep their spaces.
fn block(text: &str) -> bool {
    let lines = text.strip_suffix('\n').unwrap_or(text);
    lines.contains('\n')
        && !lines.starts_with([' ', '\t'])
        && !lines.ends_with('\n')
        && !text.chars().any(|c| c.is_control() && c != '\n')
        && !lines.split('\n').any(|line| line.ends_with([' ', '\t']))
}

/// A text as a plain scalar where YAML reads it back as the same text, else double-quoted.
fn key_scalar(text: &str) -> String {
    const INDICATORS: &str = "-?:,[]{}#&*!|>'\"%@`";
    let reserved = matches!(
        text.to_ascii_lowercase().as_str(),
        "null" | "~" | "true" | "false" | "yes" | "no" | "on" | "off" | ".nan" | ".inf" | "-.inf"
    );
    let numeric = text.parse::<f64>().is_ok() || text.starts_with("0x") || text.starts_with("0o");
    let plain = !text.is_empty()
        && !reserved
        && !numeric
        && !text.starts_with(|c: char| INDICATORS.contains(c) || c.is_whitespace())
        && !text.ends_with(char::is_whitespace)
        && !text.contains(": ")
        && !text.contains(" #")
        && !text.ends_with(':')
        && !text.chars().any(char::is_control);
    match plain {
        true => text.to_owned(),
        false => Json::String(text.to_owned()).to_string(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn round_trip() {
        let value = json!({
            "uwe_version": "1",
            "name": "align: reads",
            "count": 3,
            "ratio": 0.5,
            "empty": {},
            "none": [],
            "flags": [true, null, "yes", "12", "-x"],
            "steps": [{"id": "a", "tool": "fastqc", "with": {"reads": "in.fq"}}, {"id": "b"}],
            "doc": "first line\nsecond line\n",
            "spaced": " lead",
        });
        let text = write(&value);
        assert_eq!(read(&text), Ok(value), "{text}");
        assert!(text.contains("- id: a\n    tool: fastqc\n"), "{text}");
        assert!(
            text.contains("doc: |\n  first line\n  second line\n"),
            "{text}"
        );
    }

    #[test]
    fn round_trips_roots() {
        for value in [
            json!("first\nsecond\n"),
            json!("first\n\nthird"),
            json!("one"),
        ] {
            let text = write(&value);
            assert_eq!(read(&text), Ok(value), "{text}");
        }
    }

    #[test]
    fn reads_documents() {
        assert_eq!(read(""), Ok(Json::Null));
        let text = "# a comment\nname: x\nitems:\n  - 1\n  - two\n";
        assert_eq!(read(text), Ok(json!({"name": "x", "items": [1, "two"]})));
        assert!(read("a: [").is_err());
        let big = read("n: 9223372036854775809\n").expect("preserves u64");
        assert_eq!(big["n"].as_u64(), Some(9_223_372_036_854_775_809u64));
        assert!(big["n"].as_i64().is_none());
        let hex = read("n: 0x8000000000000000\n").expect("preserves hex u64");
        assert_eq!(hex["n"].as_u64(), Some(9_223_372_036_854_775_808u64));
        assert!(read("n: -9223372036854775809\n").is_err());
        assert!(read("n: 99999999999999999999999\n").is_err());
        let quoted = read("n: \"9223372036854775809\"\n").expect("quoted stays string");
        assert_eq!(quoted["n"], json!("9223372036854775809"));
        let float = read("n: 9223372036854775809.0\n").expect("explicit float stays float");
        assert!(float["n"].is_f64());
        assert!(
            read("align: 1\n\"align\": 2\n").is_err(),
            "quoted and unquoted duplicate keys must fail"
        );
    }
}
