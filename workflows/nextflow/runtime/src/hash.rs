//! Encodes common Nextflow values for CacheHelper's Murmur3 ordering.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::time::UNIX_EPOCH;

use nextflow_evaluator::interpreter::{Error, Host};
use nextflow_evaluator::lowered::{Input, Process};
use nextflow_evaluator::number::Number;
use nextflow_evaluator::value::{Key, PathValue, State, Value};
use nextflow_parser::ast::BodyKind;
use sha2::{Digest as _, Sha256};

/// Stable SHA-256 hex digest of a process's non-staged `val` and `each` inputs, in declaration
/// order. Returns `None` when the process has no such inputs, keeping existing task keys.
pub(crate) fn input_digest(
    process: &Process,
    values: &[Value],
    host: &mut dyn Host,
) -> Option<String> {
    let mut pairs = Vec::new();
    for (input, value) in process.inputs.iter().zip(values) {
        collect_values(process, input, value, &mut pairs);
    }
    if pairs.is_empty() {
        return None;
    }
    // An `exec:` process has no rendered command to capture list order.
    let ordered = process
        .body
        .as_ref()
        .is_some_and(|body| body.kind == BodyKind::Exec);
    let mut hasher = Sha256::new();
    hasher.update(b"nextflow-inputs-v1\0");
    hasher.update((pairs.len() as u64).to_le_bytes());
    for (name, value) in pairs {
        write_bytes(&mut hasher, name.as_bytes());
        encode_value(&value, ordered, host, &mut hasher, 0);
    }
    Some(to_hex(&hasher.finalize()))
}

/// Mixes Kubernetes `pod` mount settings into `base`, leaving `base` unchanged when none are set.
pub(crate) fn pod_digest(
    base: Option<String>,
    options: &std::collections::BTreeMap<String, serde_json::Value>,
) -> Option<String> {
    use serde_json::Value as Json;
    let Some(items) = options.get("pod").and_then(Json::as_array) else {
        return base;
    };
    let mut mounts: Vec<[u8; 32]> = items
        .iter()
        .filter(|item| {
            item.as_object().is_some_and(|map| {
                matches!(
                    map.get("mountPath"),
                    Some(Json::String(_) | Json::Number(_) | Json::Bool(_))
                )
            })
        })
        .map(|item| {
            let mut hasher = Sha256::new();
            encode_json(item, &mut hasher);
            hasher.finalize().into()
        })
        .collect();
    if mounts.is_empty() {
        return base;
    }
    mounts.sort_unstable();
    let mut hasher = Sha256::new();
    hasher.update(b"nextflow-pod-mounts-v1\0");
    match base {
        Some(digest) => {
            hasher.update([1]);
            write_bytes(&mut hasher, digest.as_bytes());
        }
        None => hasher.update([0]),
    }
    hasher.update((mounts.len() as u64).to_le_bytes());
    mounts.iter().for_each(|mount| hasher.update(mount));
    Some(to_hex(&hasher.finalize()))
}

fn encode_json(value: &serde_json::Value, hasher: &mut Sha256) {
    use serde_json::Value as Json;
    match value {
        Json::Null => hasher.update(b"null\0"),
        Json::Bool(flag) => hasher.update([b'b', u8::from(*flag)]),
        Json::Number(number) => {
            hasher.update(b"num\0");
            write_bytes(hasher, number.to_string().as_bytes());
        }
        Json::String(text) => {
            hasher.update(b"str\0");
            write_bytes(hasher, text.as_bytes());
        }
        Json::Array(items) => {
            hasher.update(b"arr\0");
            hasher.update((items.len() as u64).to_le_bytes());
            items.iter().for_each(|item| encode_json(item, hasher));
        }
        Json::Object(map) => {
            hasher.update(b"obj\0");
            let mut entries: Vec<(&str, &Json)> =
                map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            entries.sort_unstable_by_key(|(key, _)| *key);
            hasher.update((entries.len() as u64).to_le_bytes());
            for (key, item) in entries {
                write_bytes(hasher, key.as_bytes());
                encode_json(item, hasher);
            }
        }
    }
}

fn collect_values<'a>(
    process: &'a Process,
    input: &Input,
    value: &Value,
    out: &mut Vec<(&'a str, Value)>,
) {
    match input {
        Input::Value { slot } => {
            let name = process
                .variables
                .iter()
                .find(|(_, variable)| *variable == *slot)
                .map_or("", |(name, _)| &**name);
            out.push((name, value.clone()));
        }
        Input::Each(inner) => collect_values(process, inner, value, out),
        Input::Tuple(parts) => {
            let items = match value {
                Value::List(list) => list.borrow().items.clone(),
                other => vec![other.clone()],
            };
            for (part, item) in parts.iter().zip(&items) {
                collect_values(process, part, item, out);
            }
        }
        Input::Record(fields) => {
            for (name, field) in fields {
                let item = match value {
                    Value::Map(map) => map
                        .borrow()
                        .entries
                        .get(&Key(Value::String(name.clone())))
                        .cloned()
                        .unwrap_or(Value::Null),
                    _ => Value::Null,
                };
                collect_values(process, field, &item, out);
            }
        }
        Input::Path { .. } | Input::Env(_) | Input::Stdin => {}
    }
}

fn encode_value(
    value: &Value,
    ordered: bool,
    host: &mut dyn Host,
    hasher: &mut Sha256,
    depth: usize,
) {
    if depth > 128 {
        hasher.update(b"cycle\0");
        return;
    }
    match value {
        Value::Null => hasher.update(b"null\0"),
        Value::Boolean(flag) => {
            hasher.update(b"bool\0");
            hasher.update([u8::from(*flag)]);
        }
        Value::Character(unit) => {
            hasher.update(b"char\0");
            hasher.update(unit.to_le_bytes());
        }
        Value::String(text) | Value::GString(text) => {
            hasher.update(b"str\0");
            write_bytes(hasher, text.as_bytes());
        }
        Value::Number(number) => encode_number(number, hasher),
        Value::List(list) => {
            hasher.update(b"list\0");
            let borrowed = list.borrow();
            hasher.update((borrowed.items.len() as u64).to_le_bytes());
            if ordered {
                for item in &borrowed.items {
                    encode_value(item, ordered, host, hasher, depth + 1);
                }
            } else {
                let mut items: Vec<[u8; 32]> = borrowed
                    .items
                    .iter()
                    .map(|item| value_hash(item, ordered, host, depth + 1))
                    .collect();
                items.sort_unstable();
                for item in items {
                    hasher.update(item);
                }
            }
        }
        Value::Set(set) => {
            hasher.update(b"set\0");
            let mut items: Vec<[u8; 32]> = set
                .borrow()
                .items
                .iter()
                .map(|key| value_hash(&key.0, ordered, host, depth + 1))
                .collect();
            items.sort_unstable();
            hasher.update((items.len() as u64).to_le_bytes());
            for item in items {
                hasher.update(item);
            }
        }
        Value::Map(map) => {
            hasher.update(b"map\0");
            // Sort by encoded key so native insertion order matches compiled JSON order.
            let mut entries: Vec<([u8; 32], [u8; 32])> = map
                .borrow()
                .entries
                .iter()
                .map(|(key, item)| {
                    (
                        value_hash(&key.0, ordered, host, depth + 1),
                        value_hash(item, ordered, host, depth + 1),
                    )
                })
                .collect();
            entries.sort_unstable();
            hasher.update((entries.len() as u64).to_le_bytes());
            for (key, item) in entries {
                hasher.update(key);
                hasher.update(item);
            }
        }
        Value::MapEntry(entry) => {
            hasher.update(b"entry\0");
            encode_value(&entry.0, ordered, host, hasher, depth + 1);
            encode_value(&entry.1, ordered, host, hasher, depth + 1);
        }
        Value::MemoryUnit(bytes) => {
            hasher.update(b"memory\0");
            hasher.update(bytes.to_le_bytes());
        }
        Value::Duration(millis) => {
            hasher.update(b"duration\0");
            hasher.update(millis.to_le_bytes());
        }
        Value::Date(millis) => {
            hasher.update(b"date\0");
            hasher.update(millis.to_le_bytes());
        }
        Value::Path(path) => encode_path(path, host, hasher),
        Value::Object(object) => match &object.borrow().state {
            State::GroupKey(target, size) => {
                hasher.update(b"group_key\0");
                encode_value(target, ordered, host, hasher, depth + 1);
                hasher.update(size.to_le_bytes());
            }
            _ => {
                hasher.update(b"object\0");
                write_bytes(hasher, object.borrow().class.as_bytes());
                write_bytes(hasher, value.to_string().as_bytes());
            }
        },
        other => {
            hasher.update(b"other\0");
            write_bytes(hasher, other.class_name().as_bytes());
            write_bytes(hasher, other.to_string().as_bytes());
        }
    }
}

fn value_hash(value: &Value, ordered: bool, host: &mut dyn Host, depth: usize) -> [u8; 32] {
    let mut hasher = Sha256::new();
    encode_value(value, ordered, host, &mut hasher, depth);
    hasher.finalize().into()
}

fn encode_number(number: &Number, hasher: &mut Sha256) {
    match number {
        Number::Integer(_) | Number::Long(_) | Number::BigInteger(_) => {
            hasher.update(b"int\0");
            write_bytes(hasher, number.to_string().as_bytes());
        }
        Number::Float(value) => {
            let text = serde_json::Number::from_f64(f64::from(*value))
                .map_or_else(|| value.to_string(), |n| n.to_string());
            hasher.update(b"dec\0");
            write_bytes(hasher, text.as_bytes());
        }
        Number::Double(value) => {
            let text = serde_json::Number::from_f64(*value)
                .map_or_else(|| value.to_string(), |n| n.to_string());
            hasher.update(b"dec\0");
            write_bytes(hasher, text.as_bytes());
        }
        Number::BigDecimal(_) => {
            let text = serde_json::Number::from_f64(number.to_f64())
                .map(|n| n.to_string())
                .filter(|text| {
                    Number::parse_decimal(text).is_ok_and(|parsed| number.compare(&parsed).is_eq())
                })
                .unwrap_or_else(|| number.to_string());
            hasher.update(b"dec\0");
            write_bytes(hasher, text.as_bytes());
        }
    }
}

fn encode_path(path: &PathValue, host: &mut dyn Host, hasher: &mut Sha256) {
    hasher.update(b"path\0");
    write_bytes(hasher, path.uri().as_bytes());
    if path.prefix.is_none() {
        if let Ok(metadata) = std::fs::metadata(&path.path) {
            hasher.update(metadata.len().to_le_bytes());
            if let Ok(modified) = metadata.modified() {
                let millis = match modified.duration_since(UNIX_EPOCH) {
                    Ok(duration) => duration.as_millis() as i64,
                    Err(error) => -(error.duration().as_millis() as i64),
                };
                hasher.update(millis.to_le_bytes());
            }
        }
    } else if !host.simulated()
        && let Ok(Some(state)) = host.remote_state(path)
    {
        if let Some(version) = state.version.as_deref().filter(|text| !text.is_empty()) {
            hasher.update(b"version\0");
            write_bytes(hasher, version.as_bytes());
        } else {
            hasher.update(state.size.to_le_bytes());
            if let Some(modified) = state.modified {
                hasher.update(modified.to_le_bytes());
            }
        }
    }
}

fn write_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub fn key(value: &Value, host: &mut dyn Host, deep: bool) -> Result<i64, Error> {
    let mut bytes = Vec::new();
    encode(value, host, deep, &mut bytes, 0)?;
    Ok(i64::from_le_bytes(murmur(&bytes)[..8].try_into().unwrap()))
}

fn encode(
    value: &Value,
    host: &mut dyn Host,
    deep: bool,
    bytes: &mut Vec<u8>,
    depth: usize,
) -> Result<(), Error> {
    if depth > 128 {
        return Err(Error::Unsupported {
            message: "CacheHelper hash sorting exceeds 128 nested values".into(),
            span: Default::default(),
        });
    }
    match value {
        Value::Null => {}
        Value::Boolean(value) => bytes.push(u8::from(*value)),
        Value::String(text) | Value::GString(text) => chars(text, bytes),
        Value::Number(number) => match number {
            Number::Integer(value) => bytes.extend(value.to_le_bytes()),
            Number::Long(value) => bytes.extend(value.to_le_bytes()),
            Number::Float(value) => bytes.extend(value.to_le_bytes()),
            Number::Double(value) => bytes.extend(value.to_le_bytes()),
            Number::BigInteger(_) | Number::BigDecimal(_) => chars(&number.to_string(), bytes),
        },
        Value::List(list) => {
            for value in &list.borrow().items {
                encode(value, host, deep, bytes, depth + 1)?;
            }
        }
        Value::Map(map) => {
            let mut sum = [0u8; 16];
            for (key, value) in &map.borrow().entries {
                let mut entry = Vec::new();
                encode(&key.0, host, deep, &mut entry, depth + 1)?;
                encode(value, host, deep, &mut entry, depth + 1)?;
                for (total, byte) in sum.iter_mut().zip(murmur(&entry)) {
                    *total = total.wrapping_add(byte);
                }
            }
            bytes.extend(sum);
        }
        Value::Path(path)
            if deep
                && host
                    .metadata(path)?
                    .is_some_and(|metadata| !metadata.directory) =>
        {
            bytes.extend(host.read(path)?);
        }
        Value::Path(path) if path.prefix.is_none() => {
            chars(&path.path, bytes);
            if let Ok(metadata) = std::fs::metadata(&path.path) {
                bytes.extend(metadata.len().to_le_bytes());
                if let Ok(modified) = metadata.modified() {
                    let millis = match modified.duration_since(UNIX_EPOCH) {
                        Ok(duration) => duration.as_millis() as i64,
                        Err(error) => -(error.duration().as_millis() as i64),
                    };
                    bytes.extend(millis.to_le_bytes());
                }
            }
        }
        _ => {
            return Err(Error::Unsupported {
                message: format!("CacheHelper hash sorting for {}", value.class_name()),
                span: Default::default(),
            });
        }
    }
    Ok(())
}

fn chars(text: &str, bytes: &mut Vec<u8>) {
    for unit in text.encode_utf16() {
        bytes.extend(unit.to_le_bytes());
    }
}

fn murmur(bytes: &[u8]) -> [u8; 16] {
    let mut first = 0u64;
    let mut second = 0u64;
    let (blocks, tail) = bytes.as_chunks::<16>();
    for block in blocks {
        let left = u64::from_le_bytes(block[..8].try_into().unwrap());
        let right = u64::from_le_bytes(block[8..].try_into().unwrap());
        first ^= mix_left(left);
        first = first
            .rotate_left(27)
            .wrapping_add(second)
            .wrapping_mul(5)
            .wrapping_add(0x52dce729);
        second ^= mix_right(right);
        second = second
            .rotate_left(31)
            .wrapping_add(first)
            .wrapping_mul(5)
            .wrapping_add(0x38495ab5);
    }
    let mut left = 0u64;
    let mut right = 0u64;
    for (index, byte) in tail.iter().enumerate() {
        if index < 8 {
            left |= (*byte as u64) << (index * 8);
        } else {
            right |= (*byte as u64) << ((index - 8) * 8);
        }
    }
    if tail.len() > 8 {
        second ^= mix_right(right);
    }
    if !tail.is_empty() {
        first ^= mix_left(left);
    }
    first ^= bytes.len() as u64;
    second ^= bytes.len() as u64;
    first = first.wrapping_add(second);
    second = second.wrapping_add(first);
    first = avalanche(first);
    second = avalanche(second);
    first = first.wrapping_add(second);
    second = second.wrapping_add(first);
    let mut result = [0u8; 16];
    result[..8].copy_from_slice(&first.to_le_bytes());
    result[8..].copy_from_slice(&second.to_le_bytes());
    result
}

fn mix_left(value: u64) -> u64 {
    value
        .wrapping_mul(0x87c37b91114253d5)
        .rotate_left(31)
        .wrapping_mul(0x4cf5ad432745937f)
}

fn mix_right(value: u64) -> u64 {
    value
        .wrapping_mul(0x4cf5ad432745937f)
        .rotate_left(33)
        .wrapping_mul(0x87c37b91114253d5)
}

fn avalanche(mut value: u64) -> u64 {
    value ^= value >> 33;
    value = value.wrapping_mul(0xff51afd7ed558ccd);
    value ^= value >> 33;
    value = value.wrapping_mul(0xc4ceb9fe1a85ec53);
    value ^ (value >> 33)
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Silent;
    impl Host for Silent {
        fn print(&mut self, _: &str) {}
    }

    #[test]
    fn rejects_cyclic_hashes() {
        let value = Value::list(Vec::new());
        let Value::List(list) = &value else {
            unreachable!()
        };
        list.borrow_mut().items.push(value.clone());
        for deep in [false, true] {
            assert!(matches!(
                key(&value, &mut Silent, deep),
                Err(Error::Unsupported { .. })
            ));
        }
        list.borrow_mut().items.clear();
        let value = Value::map([]);
        let Value::Map(map) = &value else {
            unreachable!()
        };
        map.borrow_mut().entries.insert(
            nextflow_evaluator::value::Key(Value::string("self")),
            value.clone(),
        );
        assert!(matches!(
            key(&value, &mut Silent, false),
            Err(Error::Unsupported { .. })
        ));
        map.borrow_mut().entries.clear();
        let shared = Value::list(vec![Value::integer(1)]);
        assert!(
            key(
                &Value::list(vec![shared.clone(), shared]),
                &mut Silent,
                false
            )
            .is_ok()
        );
    }

    #[test]
    fn matches_many_numbers() {
        let mut values: Vec<i32> = (0..64).collect();
        values.sort_by_key(|value| key(&Value::integer(*value), &mut Silent, false).unwrap());
        assert_eq!(
            values,
            [
                34, 20, 1, 55, 17, 21, 32, 29, 49, 47, 53, 39, 44, 25, 6, 46, 36, 30, 40, 15, 0, 2,
                13, 16, 23, 18, 43, 31, 63, 27, 59, 51, 24, 11, 58, 9, 37, 4, 57, 42, 33, 10, 61,
                62, 26, 14, 35, 54, 22, 3, 19, 48, 38, 45, 5, 12, 56, 28, 60, 52, 41, 8, 50, 7
            ]
        );
    }

    #[test]
    fn hashes_path_metadata() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("value");
        std::fs::write(&path, "content").unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        let value = Value::Path(
            nextflow_evaluator::value::PathValue::parse(&path.to_string_lossy(), "/").into(),
        );
        let encoded = Value::list(vec![
            Value::string(path.to_string_lossy()),
            Value::Number(Number::Long(metadata.len() as i64)),
            Value::Number(Number::Long(
                metadata
                    .modified()
                    .unwrap()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as i64,
            )),
        ]);
        assert_eq!(
            key(&value, &mut Silent, false).unwrap(),
            key(&encoded, &mut Silent, false).unwrap()
        );
        assert_eq!(
            key(&value, &mut Silent, true).unwrap(),
            i64::from_le_bytes(murmur(b"content")[..8].try_into().unwrap())
        );
    }

    #[test]
    fn matches_reference_hashes() {
        let cases = [
            (Value::string("a"), -7591212652331886403),
            (Value::string("b"), 315532781288749487),
            (Value::string("alpha"), 4469749617035339534),
            (Value::string("é"), -8822982382499129721),
            (Value::string("😀"), -3649230758951754398),
            (Value::string(""), 0),
            (Value::integer(0), -3485513579396041028),
            (Value::integer(1), -8604791237420463362),
            (Value::integer(-1), 4889297221962843713),
            (Value::integer(42), 2913627637088662735),
            (
                Value::Number(Number::parse_decimal("1.5").unwrap()),
                6827986931352894097,
            ),
            (Value::Number(Number::Long(1)), 19144387141682250),
            (Value::Number(Number::Long(2147483648)), 1998944299520109879),
            (Value::Boolean(true), 8849112093580131862),
            (Value::Boolean(false), 5048724184180415669),
            (Value::Number(Number::Double(1.5)), -981000774749194061),
            (Value::Number(Number::Float(1.5)), -5635888024348523178),
            (
                Value::list(vec![Value::integer(1), Value::integer(2)]),
                -3408911133500361912,
            ),
            (
                Value::map([
                    (Value::string("a"), Value::integer(1)),
                    (Value::string("b"), Value::integer(2)),
                ]),
                -3552940685092144342,
            ),
            (
                Value::map([
                    (Value::string("b"), Value::integer(2)),
                    (Value::string("a"), Value::integer(1)),
                ]),
                -3552940685092144342,
            ),
        ];
        for (value, expected) in cases {
            for deep in [false, true] {
                assert_eq!(key(&value, &mut Silent, deep).unwrap(), expected, "{value}");
            }
        }
    }

    #[test]
    fn keys_path_metadata() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("one/db");
        let second = root.path().join("two/db");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let locked = first.join("secret.bin");
        std::fs::write(&locked, "hidden").unwrap();
        let source = "process P { input: val db\n script: 'true' }";
        let parsed = nextflow_parser::parse_script(source);
        let module = nextflow_evaluator::lower::lower_module(&parsed.tree, source).unwrap();
        let process = &module.processes[0];
        let path_val = |path: &std::path::Path| {
            Value::Path(PathValue::parse(&path.to_string_lossy(), "/").into())
        };
        let before = input_digest(process, &[path_val(&first)], &mut Silent).expect("a digest");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable =
            input_digest(process, &[path_val(&first)], &mut Silent).expect("no read needed");
        let other = input_digest(process, &[path_val(&second)], &mut Silent).expect("a digest");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            before, unreadable,
            "unreadable child does not change folder digest"
        );
        assert_ne!(
            before, other,
            "another folder with the same name has another digest"
        );
    }

    #[test]
    fn keys_list_order() {
        let parse = |source: &str| {
            let parsed = nextflow_parser::parse_script(source);
            let module = nextflow_evaluator::lower::lower_module(&parsed.tree, source).unwrap();
            module.processes.into_iter().next().unwrap()
        };
        let scripted = parse("process P { input: val ids\n script: 'true' }");
        let exec = parse("process P { input: val ids\n exec: ids }");
        let list =
            |items: &[&str]| Value::list(items.iter().map(|text| Value::string(*text)).collect());
        let ab = list(&["a", "b"]);
        let ba = list(&["b", "a"]);
        assert_eq!(
            input_digest(&scripted, std::slice::from_ref(&ab), &mut Silent),
            input_digest(&scripted, std::slice::from_ref(&ba), &mut Silent),
            "script process ignores list order"
        );
        assert_ne!(
            input_digest(&scripted, std::slice::from_ref(&ab), &mut Silent),
            input_digest(&scripted, &[list(&["a", "c"])], &mut Silent),
            "another item changes digest"
        );
        assert_ne!(
            input_digest(&scripted, std::slice::from_ref(&ab), &mut Silent),
            input_digest(&scripted, &[list(&["a", "b", "c"])], &mut Silent),
            "one more item changes digest"
        );
        assert_ne!(
            input_digest(&scripted, std::slice::from_ref(&ab), &mut Silent),
            input_digest(&scripted, &[list(&["a", "a", "b"])], &mut Silent),
            "a duplicate changes digest"
        );
        assert_ne!(
            input_digest(&scripted, &[list(&["a", "a", "b"])], &mut Silent),
            input_digest(&scripted, &[list(&["a", "b", "b"])], &mut Silent),
            "different duplicates give different digests"
        );
        let nested_one = Value::list(vec![list(&["a", "b"]), list(&["c", "d"])]);
        let nested_two = Value::list(vec![list(&["d", "c"]), list(&["b", "a"])]);
        assert_eq!(
            input_digest(&scripted, std::slice::from_ref(&nested_one), &mut Silent),
            input_digest(&scripted, std::slice::from_ref(&nested_two), &mut Silent),
            "nested lists ignore order for script processes"
        );
        let up = Value::range(Value::integer(1), Value::integer(3), false).unwrap();
        let down = Value::range(Value::integer(3), Value::integer(1), false).unwrap();
        let plain = Value::list(vec![
            Value::integer(3),
            Value::integer(1),
            Value::integer(2),
        ]);
        assert_eq!(
            input_digest(&scripted, std::slice::from_ref(&up), &mut Silent),
            input_digest(&scripted, std::slice::from_ref(&down), &mut Silent),
            "ranges ignore order for script processes"
        );
        assert_eq!(
            input_digest(&scripted, std::slice::from_ref(&up), &mut Silent),
            input_digest(&scripted, &[plain], &mut Silent),
            "range matches list of its items"
        );
        assert_ne!(
            input_digest(&exec, &[ab], &mut Silent),
            input_digest(&exec, &[ba], &mut Silent),
            "exec process keeps list order"
        );
        assert_ne!(
            input_digest(&exec, &[nested_one], &mut Silent),
            input_digest(&exec, &[nested_two], &mut Silent),
            "exec process keeps nested list order"
        );
        assert_ne!(
            input_digest(&exec, &[up], &mut Silent),
            input_digest(&exec, &[down], &mut Silent),
            "exec process keeps range order"
        );
    }
}
