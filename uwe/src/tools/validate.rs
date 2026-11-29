//! Validation helpers for container command lowering: OCI image references, command words,
//! stream destinations, brace-expanded output globs, bindings and static parameters.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::BTreeSet;

use serde_json::{Map, Value as Json};
use tool_definition::{Command, CommandPart, Definition, Fit, Node, SourceKind};

use super::composed::ComposedWorkflow;

/// Maximum brace-expanded branches permitted for one container output glob.
const MAX_GLOB_BRANCHES: usize = 256;

/// Ensures no command template literal, binding or extra argument contains NUL bytes.
pub(super) fn validate_words(command: &Command, node: &Node) -> Result<(), String> {
    let check = |label: &str, text: &str| {
        if text.contains('\0') {
            return Err(format!("{label} cannot contain NUL bytes"));
        }
        Ok(())
    };
    for word in &command.base {
        check("command.base", word)?;
    }
    for part in &command.arguments {
        match part {
            CommandPart::Text(text) => check("command.arguments", text)?,
            CommandPart::Input {
                prefix, separator, ..
            } => {
                if let Some(prefix) = prefix {
                    check("command binding prefix", prefix)?;
                }
                if let Some(separator) = separator {
                    check("command binding separator", separator)?;
                }
            }
        }
    }
    for binding in command.bindings.values() {
        if let Some(prefix) = &binding.prefix {
            check("command binding prefix", prefix)?;
        }
        if let Some(separator) = &binding.separator {
            check("command binding separator", separator)?;
        }
    }
    for word in &node.extra_args {
        check("extra_args", word)?;
    }
    check_json_nul(&node.parameters)
}

fn check_json_nul(value: &Json) -> Result<(), String> {
    match value {
        Json::String(text) if text.contains('\0') => {
            Err("parameter values cannot contain NUL bytes".into())
        }
        Json::Array(items) => items.iter().try_for_each(check_json_nul),
        Json::Object(fields) => fields.values().try_for_each(check_json_nul),
        _ => Ok(()),
    }
}

/// Resolves and validates the container image reference and optional digest of `definition`.
pub(super) fn resolve_image(definition: &Definition) -> Result<Option<String>, String> {
    let container = definition
        .source
        .as_ref()
        .is_some_and(|source| source.kind == SourceKind::Container);
    let Some(image) = &definition.image else {
        return match container {
            true => Err(format!(
                "the container tool {} names no image",
                definition.id
            )),
            false => Ok(None),
        };
    };
    let reference = image.name.trim();
    if reference.is_empty() {
        return Err(format!(
            "the tool {} has an empty image name",
            definition.id
        ));
    }
    validate_reference(reference)?;
    let Some(raw_digest) = &image.digest else {
        return Ok(Some(reference.to_owned()));
    };
    let digest = raw_digest.trim();
    if !valid_digest(digest) {
        return Err(format!(
            "the tool {} has an invalid image digest {raw_digest:?}",
            definition.id
        ));
    }
    if let Some((_, embedded)) = reference.split_once('@') {
        return match embedded == digest {
            true => Ok(Some(reference.to_owned())),
            false => Err(format!(
                "image {} conflicts with digest {digest}",
                image.name
            )),
        };
    }
    Ok(Some(format!("{reference}@{digest}")))
}

fn validate_reference(reference: &str) -> Result<(), String> {
    if reference.contains("://")
        || reference
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(format!("invalid container image reference {reference:?}"));
    }
    let (name_and_tag, digest) = match reference.split_once('@') {
        Some((head, tail)) => (head, Some(tail)),
        None => (reference, None),
    };
    if let Some(digest) = digest
        && !valid_digest(digest)
    {
        return Err(format!("invalid digest in image reference {reference:?}"));
    }
    if name_and_tag.is_empty()
        || name_and_tag.starts_with('/')
        || name_and_tag.ends_with('/')
        || name_and_tag.contains("//")
    {
        return Err(format!("invalid container image reference {reference:?}"));
    }
    let last_slash = name_and_tag.rfind('/');
    let (repo, tag) = match name_and_tag.rfind(':') {
        Some(colon) if last_slash.is_none_or(|slash| colon > slash) => {
            (&name_and_tag[..colon], Some(&name_and_tag[colon + 1..]))
        }
        _ => (name_and_tag, None),
    };
    let parts: Vec<&str> = repo.split('/').collect();
    if parts.is_empty() {
        return Err(format!("invalid container image reference {reference:?}"));
    }
    let components = match parts.as_slice() {
        [first, rest @ ..]
            if !rest.is_empty() && (first.contains(['.', ':']) || *first == "localhost") =>
        {
            if !valid_registry(first) {
                return Err(format!("invalid registry in image reference {reference:?}"));
            }
            rest
        }
        all => all,
    };
    if components.is_empty() || !components.iter().all(|part| valid_component(part)) {
        return Err(format!("invalid container image reference {reference:?}"));
    }
    if let Some(tag) = tag {
        let valid_tag = !tag.is_empty()
            && tag.len() <= 128
            && !tag.starts_with(['.', '-'])
            && tag
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'));
        if !valid_tag {
            return Err(format!("invalid tag in image reference {reference:?}"));
        }
    }
    Ok(())
}

fn valid_registry(authority: &str) -> bool {
    if let Some(rest) = authority.strip_prefix('[') {
        let Some((address, tail)) = rest.split_once(']') else {
            return false;
        };
        let port = match tail {
            "" => None,
            _ => match tail.strip_prefix(':') {
                Some(port) => Some(port),
                None => return false,
            },
        };
        return address.parse::<std::net::Ipv6Addr>().is_ok() && valid_port(port);
    }
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    if !valid_port(port) {
        return false;
    }
    !host.is_empty()
        && host.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
        })
}

fn valid_port(port: Option<&str>) -> bool {
    match port {
        None => true,
        Some(text) => {
            !text.is_empty()
                && text.bytes().all(|byte| byte.is_ascii_digit())
                && text.parse::<u16>().is_ok_and(|number| number > 0)
        }
    }
}

/// OCI repository path component: `[a-z0-9]+(([._]|__|[-]*)[a-z0-9]+)*`.
fn valid_component(component: &str) -> bool {
    let bytes = component.as_bytes();
    let is_word = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    if bytes.is_empty() || !is_word(bytes[0]) || !is_word(bytes[bytes.len() - 1]) {
        return false;
    }
    let mut index = 0;
    while index < bytes.len() {
        if is_word(bytes[index]) {
            index += 1;
            continue;
        }
        match bytes[index] {
            b'.' => index += 1,
            b'_' => {
                index += 1;
                if bytes.get(index) == Some(&b'_') {
                    index += 1;
                }
            }
            b'-' => {
                while bytes.get(index) == Some(&b'-') {
                    index += 1;
                }
            }
            _ => return false,
        }
        if !bytes.get(index).is_some_and(|byte| is_word(*byte)) {
            return false;
        }
    }
    true
}

fn valid_digest(digest: &str) -> bool {
    let Some((algorithm, encoded)) = digest.split_once(':') else {
        return false;
    };
    let valid_algorithm = !algorithm.is_empty()
        && algorithm
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
        && algorithm.chars().all(|ch| {
            ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '+' | '.' | '_' | '-')
        });
    if !valid_algorithm {
        return false;
    }
    match algorithm {
        "sha256" => encoded.len() == 64 && encoded.chars().all(|ch| ch.is_ascii_hexdigit()),
        "sha512" => encoded.len() == 128 && encoded.chars().all(|ch| ch.is_ascii_hexdigit()),
        _ => {
            encoded.len() >= 32
                && encoded
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '=' | '_' | '-'))
        }
    }
}

fn inside(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains(['\\', '\0', '\n', '\r'])
        && !path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
}

/// Ensures `pattern` and every brace-expanded branch remain strictly inside the working folder.
pub(super) fn inside_glob(pattern: &str) -> bool {
    if !inside(pattern) {
        return false;
    }
    let Some(branches) = wir::expand_braces(pattern.trim_end_matches('/'), MAX_GLOB_BRANCHES)
    else {
        return false;
    };
    branches
        .iter()
        .all(|branch| inside(branch.trim_end_matches('/')))
}

fn inside_stream(path: &str) -> bool {
    inside(path) && !path.contains(['{', '}'])
}

/// Validates declared stdout and stderr paths and rejects colliding destinations.
pub(super) fn validate_streams(command: &Command) -> Result<(), String> {
    for (label, value) in [("stdout", &command.stdout), ("stderr", &command.stderr)] {
        if let Some(path) = value
            && !inside_stream(path)
        {
            return Err(format!(
                "{label} path {path} must stay inside the working folder"
            ));
        }
    }
    if let (Some(out), Some(err)) = (&command.stdout, &command.stderr)
        && out == err
    {
        return Err(format!(
            "stdout and stderr cannot write to the same file {out}"
        ));
    }
    Ok(())
}

/// Validates input port bindings and parameter bindings against `definition`.
pub(super) fn validate_bindings(
    command: &Command,
    definition: &Definition,
    properties: Option<&Map<String, Json>>,
) -> Result<(), String> {
    for port in &definition.inputs {
        if let Some(binding) = &port.binding {
            if let Some(prefix) = &binding.prefix
                && prefix.contains('\0')
            {
                return Err(format!(
                    "input {} prefix cannot contain NUL bytes",
                    port.name
                ));
            }
            if let Some(separator) = &binding.separator
                && separator.contains('\0')
            {
                return Err(format!(
                    "input {} separator cannot contain NUL bytes",
                    port.name
                ));
            }
        }
    }
    for key in command.bindings.keys() {
        if definition.input(key).is_some() {
            return Err(format!(
                "binding {key} names an input port; set binding on the input port"
            ));
        }
        if properties.is_some_and(|map| !map.contains_key(key)) {
            return Err(format!("binding {key} names no declared parameter"));
        }
    }
    Ok(())
}

/// Checks static step parameter values and workflow defaults against `definition.parameters`.
pub(super) fn validate_parameters(
    workflow: &ComposedWorkflow,
    node: &Node,
    definition: &Definition,
) -> Result<(), String> {
    if definition.parameters.is_null() {
        return Ok(());
    }
    let mut values = match &node.parameters {
        Json::Object(map) => map.clone(),
        Json::Null => Map::new(),
        other => {
            let findings = tool_definition::parameters::check(&definition.parameters, other);
            if let Some(problem) = findings.into_iter().find(|item| item.fit != Fit::Fits) {
                return Err(problem.reason);
            }
            return Ok(());
        }
    };
    let mut dynamic = BTreeSet::new();
    for input in &workflow.inputs {
        for end in input.to.iter().filter(|end| end.node == node.id) {
            if definition.input(&end.port).is_some() {
                continue;
            }
            dynamic.insert(end.port.clone());
            if input.kinds.is_empty() && input.nullable {
                if input.required || input.default.is_some() {
                    values.insert(end.port.clone(), Json::Null);
                }
            } else if let Some(default) = &input.default {
                values
                    .entry(end.port.clone())
                    .or_insert_with(|| default.clone());
            }
        }
    }
    let mut checked = Json::Object(values);
    tool_definition::parameters::apply_defaults(&definition.parameters, &mut checked, &dynamic);
    let findings =
        tool_definition::parameters::check_with_dynamic(&definition.parameters, &checked, &dynamic);
    if let Some(problem) = findings.into_iter().find(|item| item.fit != Fit::Fits) {
        return Err(problem.reason);
    }
    Ok(())
}
