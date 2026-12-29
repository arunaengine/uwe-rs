//! Turns the words of a command line into a tool: base command, inputs, redirections, pipes.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0
// Moved from SciWIn (https://github.com/fairagro/sciwin), Copyright (c) 2025 FAIRagro,
// MIT OR Apache-2.0; see LICENSE-SCIWIN.

use std::path::Path;

use serde_json::{Value as Json, json};

use crate::tool::{Argument, Binding, Input, Kind, Tool};

/// Words that must reach the shell unquoted.
pub(crate) const OPERATORS: &[&str] = &["|", ">", "2>"];

/// Interpreters whose next word, the script, belongs to the base command.
const INTERPRETERS: &[&str] = &["python", "python3", "R", "Rscript", "node", "java"];
/// Interpreter options that move the script one word to the right, as in `python -m module`.
const MODIFIERS: &[&str] = &["-e", "-m"];
/// Words of option names whose values are credentials: a recorded tool keeps no default of them.
const CREDENTIALS: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "secret",
    "token",
    "api-key",
    "apikey",
    "auth",
    "credential",
    "credentials",
    "private-key",
    "access-key",
];

/// The tool of a command line, without outputs. `folder` is where the command runs, so
/// words that name a file or folder there become `File` and `Directory` inputs.
pub fn parse(words: &[String], folder: &Path) -> Tool {
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let (own, piped) = match words.iter().position(|word| *word == "|") {
        Some(at) => (&words[..at], &words[at + 1..]),
        None => (words.as_slice(), &[][..]),
    };
    let mut command_words = Vec::new();
    let mut stdout = None;
    let mut stderr = None;
    let mut lossy = false;
    let mut at = 0;
    while at < own.len() {
        match own[at] {
            ">" => {
                let target = own.get(at + 1).filter(|word| !OPERATORS.contains(word));
                if stdout.is_some() || target.is_none() {
                    lossy = true;
                }
                if stdout.is_none()
                    && let Some(target) = target
                {
                    stdout = Some((*target).to_owned());
                }
                at += if target.is_some() { 2 } else { 1 };
            }
            "2>" => {
                let target = own.get(at + 1).filter(|word| !OPERATORS.contains(word));
                if stderr.is_some() || target.is_none() {
                    lossy = true;
                }
                if stderr.is_none()
                    && let Some(target) = target
                {
                    stderr = Some((*target).to_owned());
                }
                at += if target.is_some() { 2 } else { 1 };
            }
            word => {
                command_words.push(word);
                at += 1;
            }
        }
    }
    let base_command = base(&command_words);
    let arg_words = &command_words[base_command.len()..];
    let inputs = inputs(arg_words, folder);
    let arguments = arguments(piped, inputs.len());
    let staged = script(&base_command)
        .filter(|script| folder.join(script).is_file())
        .map(str::to_owned);
    Tool {
        base_command,
        arguments,
        inputs,
        outputs: Vec::new(),
        stdout,
        stderr,
        staged: staged.into_iter().collect(),
        image: None,
        lossy,
    }
}

/// The name of a tool: its script or program, up to the first `.`.
pub fn name(base_command: &[String]) -> String {
    let word = script(base_command)
        .or(base_command.first().map(String::as_str))
        .unwrap_or("tool");
    let file = Path::new(word).file_name().and_then(|file| file.to_str());
    let stem = file.unwrap_or(word).split('.').next().unwrap_or(word);
    match stem.is_empty() {
        true => "tool".to_owned(),
        false => stem.to_owned(),
    }
}

/// The leading words that form the command: `echo`, `python script.py`, `python -m module`.
fn base(words: &[&str]) -> Vec<String> {
    let Some(first) = words.first() else {
        return Vec::new();
    };
    let count = match (interpreter(first), words.get(1)) {
        (true, Some(next)) if words.len() > 2 && modifier(next) => 3,
        (true, Some(_)) => 2,
        _ => 1,
    };
    words[..count]
        .iter()
        .map(|word| (*word).to_owned())
        .collect()
}

/// The script of an interpreter command, the word that names the tool and gets staged.
fn script(base_command: &[String]) -> Option<&str> {
    match base_command {
        [_, flag, script] if modifier(flag) => Some(script),
        [_, script] => Some(script),
        _ => None,
    }
}

/// Whether a word names an interpreter, also with a version like `python3.11`, not `Rake`.
fn interpreter(word: &str) -> bool {
    INTERPRETERS.iter().any(|name| {
        word.strip_prefix(name)
            .is_some_and(|rest| rest.chars().next().is_none_or(|next| !next.is_alphabetic()))
    })
}

fn modifier(word: &str) -> bool {
    MODIFIERS.iter().any(|flag| word.starts_with(flag))
}

/// The inputs of the words between the base command and the first redirection.
fn inputs(words: &[&str], folder: &Path) -> Vec<Input> {
    let mut inputs = Vec::new();
    let mut secrets = 0;
    let mut index = 0;
    while index < words.len() {
        let word = words[index];
        let input = match words.get(index + 1) {
            _ if !flag(word) => {
                let (value, kind, hinted) = typed(word, folder);
                let secret = has_secret(value);
                // CWL writes no word for a bool without an option, so `true` stays text.
                let kind = match (secret && !hinted, kind) {
                    (true, _) | (false, Kind::Boolean) => Kind::String,
                    (false, other) => other,
                };
                secrets += usize::from(secret);
                Input {
                    id: match secret {
                        true => format!("secret_{secrets}"),
                        false => slug(value),
                    },
                    default: (!secret).then(|| default(value, kind)),
                    kind,
                    binding: Binding::Position(index),
                }
            }
            _ if let Some((option, raw)) = split_attached(word) => {
                let (value, kind, hinted) = typed(raw, folder);
                let secret = credential(option) || has_secret(value);
                let kind = match (secret && !hinted, kind) {
                    (true, _) | (false, Kind::Boolean) => Kind::String,
                    (false, other) => other,
                };
                Input {
                    id: slug(option),
                    kind,
                    default: (!secret).then(|| default(value, kind)),
                    binding: Binding::Attached(format!("{option}=")),
                }
            }
            Some(next) if !flag(next) => {
                index += 1;
                let (value, kind, hinted) = typed(next, folder);
                let secret = credential(word) || has_secret(value);
                // An option followed by `true` or `false` takes a literal value, not a bare flag.
                let kind = match (secret && !hinted, kind) {
                    (true, _) | (false, Kind::Boolean) => Kind::String,
                    (false, other) => other,
                };
                Input {
                    id: slug(word),
                    kind,
                    default: (!secret).then(|| default(value, kind)),
                    binding: Binding::Prefix(word.to_owned()),
                }
            }
            _ => Input {
                id: slug(word),
                kind: Kind::Boolean,
                default: Some(Json::Bool(true)),
                binding: Binding::Prefix(word.to_owned()),
            },
        };
        inputs.push(input);
        index += 1;
    }
    inputs
}

/// Whether a value structurally carries credentials (URI userinfo/DB scheme, auth header, or
/// credential key-value assignment).
fn has_secret(value: &str) -> bool {
    if credential_assignment(value) || auth_header(value) || secret_uri(value) {
        return true;
    }
    value
        .split([';', '&', ' '])
        .any(|part| !part.is_empty() && credential_assignment(part))
}

fn credential_assignment(word: &str) -> bool {
    let Some((name, val)) = word.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && !val.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        && credential(name)
}

fn env_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn auth_header(value: &str) -> bool {
    let Some((header, rest)) = value.split_once(':') else {
        return false;
    };
    if rest.trim().is_empty() || header.is_empty() || header.chars().any(char::is_whitespace) {
        return false;
    }
    let lower = header.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "authorization" | "proxy-authorization" | "cookie" | "set-cookie"
    ) || credential(&lower)
}

fn secret_uri(value: &str) -> bool {
    let Some((scheme, rest)) = value.split_once("://") else {
        return false;
    };
    let lower = scheme.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "postgres" | "postgresql" | "mysql" | "mariadb" | "mssql" | "sqlserver"
    ) {
        return true;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    authority.contains('@')
}

/// Splits an attached `--option=value` argument before credential checks and slug generation.
fn split_attached(word: &str) -> Option<(&str, &str)> {
    let (option, raw) = word.split_once('=')?;
    let name = option.trim_start_matches('-');
    (!name.is_empty() && flag(option)).then_some((option, raw))
}

/// Whether an option names a credential, like `--password`, `--api-key` or `--auth_token`.
fn credential(option: &str) -> bool {
    let name = option
        .trim_start_matches('-')
        .to_lowercase()
        .replace('_', "-");
    let words: Vec<&str> = name.split('-').collect();
    let pairs = words.windows(2).map(|pair| pair.join("-"));
    let mut names = words.iter().map(|word| (*word).to_owned()).chain(pairs);
    names.any(|known| CREDENTIALS.contains(&known.as_str()))
}

/// Whether a word is an option name. Negative numbers like `-5` are values.
fn flag(word: &str) -> bool {
    word.starts_with('-') && word.parse::<f64>().is_err()
}

/// The value, type, and whether a one-letter hint set the type (as in `f:data.csv`).
fn typed<'a>(word: &'a str, folder: &Path) -> (&'a str, Kind, bool) {
    let hinted = word.split_once(':').and_then(|(hint, value)| {
        let kind = match hint {
            "f" => Kind::File,
            "d" => Kind::Directory,
            "s" => Kind::String,
            "r" => Kind::Float,
            "i" => Kind::Int,
            "l" => Kind::Long,
            "b" => Kind::Boolean,
            _ => return None,
        };
        Some((value, kind, true))
    });
    hinted.unwrap_or_else(|| (word, guess(word, folder), false))
}

/// Whether words after the first `|` carry a recognized credential that cannot be parameterized.
pub(crate) fn has_piped_credential(words: &[String]) -> bool {
    let Some(at) = words.iter().position(|word| word == "|") else {
        return false;
    };
    let piped: Vec<&str> = words[at + 1..].iter().map(String::as_str).collect();
    let mut index = 0;
    let mut at_command = true;
    while index < piped.len() {
        let word = piped[index];
        if word == "|" {
            at_command = true;
            index += 1;
            continue;
        }
        if OPERATORS.contains(&word) {
            at_command = false;
            index += 1;
            continue;
        }
        if at_command {
            if env_assignment(word) {
                if credential_assignment(word) {
                    return true;
                }
                index += 1;
                continue;
            }
            at_command = false;
            index += 1;
            continue;
        }
        if flag(word) {
            if let Some((option, raw)) = split_attached(word) {
                let (value, _, _) = typed(raw, Path::new("."));
                if credential(option) || has_secret(value) {
                    return true;
                }
            } else if let Some(next) = piped.get(index + 1)
                && !OPERATORS.contains(next)
            {
                let (value, _, _) = typed(next, Path::new("."));
                if credential(word) || (!flag(next) && has_secret(value)) {
                    return true;
                }
                if !flag(next) {
                    index += 1;
                }
            }
        } else if has_secret(word) {
            return true;
        }
        index += 1;
    }
    false
}

/// The type of a value: a file or folder that exists, an address, an exact number, or text.
fn guess(value: &str, folder: &Path) -> Kind {
    if value.is_empty() {
        return Kind::String;
    }
    let path = folder.join(value);
    let address = ["http://", "https://", "ftp://", "s3://", "file://"];
    if path.is_file() || address.iter().any(|scheme| value.starts_with(scheme)) {
        Kind::File
    } else if path.is_dir() {
        Kind::Directory
    } else if value == "true" || value == "false" {
        Kind::Boolean
    } else if value
        .parse::<i64>()
        .ok()
        .is_some_and(|number| number.to_string() == value)
    {
        Kind::Int
    } else if serde_json::from_str::<serde_json::Number>(value)
        .ok()
        .and_then(|number| number.as_f64())
        .is_some_and(|number| number.is_finite() && number.to_string() == value)
    {
        Kind::Float
    } else {
        Kind::String
    }
}

fn default(value: &str, kind: Kind) -> Json {
    match kind {
        Kind::File => json!({ "class": "File", "location": value }),
        Kind::Directory => json!({ "class": "Directory", "location": value }),
        Kind::Int | Kind::Long => value
            .parse::<i64>()
            .map_or_else(|_| json!(value), Json::from),
        Kind::Float => value
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map_or_else(|| json!(value), Json::Number),
        Kind::Boolean => json!(value == "true"),
        Kind::String => json!(value),
    }
}

/// The words after a `|`, as literal arguments after the inputs. The tool then needs a shell.
fn arguments(piped: &[&str], after: usize) -> Vec<Argument> {
    if piped.is_empty() {
        return Vec::new();
    }
    let pipe = Argument {
        position: after,
        value: "|".to_owned(),
        quoted: false,
    };
    let rest = piped.iter().enumerate().map(|(index, word)| Argument {
        position: after + 1 + index,
        value: (*word).to_owned(),
        quoted: !OPERATORS.contains(word),
    });
    std::iter::once(pipe).chain(rest).collect()
}

/// An id made of the lowercase letters and digits of a text, joined by `_`.
pub(crate) fn slug(text: &str) -> String {
    let lower = text.to_lowercase();
    let parts: Vec<&str> = lower
        .split(|letter: char| !letter.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect();
    match parts.is_empty() {
        true => "input".to_owned(),
        false => parts.join("_"),
    }
}

#[cfg(test)]
#[path = "command_tests.rs"]
mod tests;
