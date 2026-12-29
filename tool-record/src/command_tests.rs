//! Tests of the command line parser with fixed command lines.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0
// Moved from SciWIn (https://github.com/fairagro/sciwin), Copyright (c) 2025 FAIRagro,
// MIT OR Apache-2.0; see LICENSE-SCIWIN.

use super::*;

fn parsed(line: &str) -> Tool {
    let words: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
    parse(&words, Path::new("/nonexistent"))
}

#[test]
fn finds_base_commands() {
    let cases: [(&str, &[&str]); 7] = [
        ("python script.py --arg1 hello", &["python", "script.py"]),
        ("echo hello", &["echo"]),
        ("Rscript plot.R", &["Rscript", "plot.R"]),
        ("python", &["python"]),
        ("Rake build", &["Rake"]),
        ("python3.11 script.py", &["python3.11", "script.py"]),
        ("python3 -m my_module", &["python3", "-m", "my_module"]),
    ];
    for (line, expected) in cases {
        assert_eq!(parsed(line).base_command, expected, "{line}");
    }
}

#[test]
fn names_by_script() {
    let name_of = |line: &str| name(&parsed(line).base_command);
    assert_eq!(name_of("python scripts/plot.py data.csv"), "plot");
    assert_eq!(name_of("python3 -m my_module"), "my_module");
    assert_eq!(name_of("cat input.txt"), "cat");
}

#[test]
fn reads_option_kinds() {
    let tool = parsed("tool --argument1 value1 --flag -a value2 positional1 -v 1 --threshold -5");
    let summary: Vec<(&str, Kind, Option<Json>, &Binding)> = (tool.inputs.iter())
        .map(|input| {
            (
                input.id.as_str(),
                input.kind,
                input.default.clone(),
                &input.binding,
            )
        })
        .collect();
    let prefix = |flag: &str| Binding::Prefix(flag.to_owned());
    assert_eq!(
        summary,
        [
            (
                "argument1",
                Kind::String,
                Some(json!("value1")),
                &prefix("--argument1")
            ),
            ("flag", Kind::Boolean, Some(json!(true)), &prefix("--flag")),
            ("a", Kind::String, Some(json!("value2")), &prefix("-a")),
            (
                "positional1",
                Kind::String,
                Some(json!("positional1")),
                &Binding::Position(5)
            ),
            ("v", Kind::Int, Some(json!(1)), &prefix("-v")),
            (
                "threshold",
                Kind::Int,
                Some(json!(-5)),
                &prefix("--threshold")
            ),
        ]
    );
}

#[test]
fn keeps_word_boundaries() {
    let tool = parsed("tool --dry-run --max-retries 3");
    let ids: Vec<&str> = tool.inputs.iter().map(|input| input.id.as_str()).collect();
    assert_eq!(ids, ["dry_run", "max_retries"]);
}

#[test]
fn reads_type_hints() {
    let tool = parsed("tool f:later.csv i:7 s:12");
    let kinds: Vec<Kind> = tool.inputs.iter().map(|input| input.kind).collect();
    assert_eq!(kinds, [Kind::File, Kind::Int, Kind::String]);
    assert_eq!(tool.inputs[2].default, Some(json!("12")));
}

#[test]
fn reads_redirections() {
    let tool = parsed("cat input.txt > output.txt 2> errors.txt");
    assert_eq!(tool.stdout.as_deref(), Some("output.txt"));
    assert_eq!(tool.stderr.as_deref(), Some("errors.txt"));
    assert_eq!(tool.inputs.len(), 1);
    assert!(parsed("echo hello >").stdout.is_none());
}

#[test]
fn keeps_piped_words() {
    let tool = parsed("df | grep --line-buffered tmpfs > df.log");
    assert!(
        tool.stdout.is_none(),
        "the redirection belongs to the piped command"
    );
    let words: Vec<(&str, bool)> = (tool.arguments.iter())
        .map(|argument| (argument.value.as_str(), argument.quoted))
        .collect();
    assert_eq!(
        words,
        [
            ("|", false),
            ("grep", true),
            ("--line-buffered", true),
            ("tmpfs", true),
            (">", false),
            ("df.log", true)
        ]
    );
}

#[test]
fn hides_secret_values() {
    let tool = parsed("pg_dump postgres://postgres:password@localhost:5432/test > dump.sql");
    assert_eq!(tool.inputs[0].id, "secret_1");
    assert_eq!(tool.inputs[0].default, None);
}

#[test]
fn hides_credential_options() {
    let tool = parsed("tool --password hunter2 --api-key abc --DB_TOKEN t --author me --threads 4");
    let defaults: Vec<(&str, bool)> = (tool.inputs.iter())
        .map(|input| (input.id.as_str(), input.default.is_some()))
        .collect();
    assert_eq!(
        defaults,
        [
            ("password", false),
            ("api_key", false),
            ("db_token", false),
            ("author", true),
            ("threads", true)
        ]
    );
    let text = tool.render();
    let definition = serde_json::to_string(&tool.to_definition()).unwrap();
    for secret in ["hunter2", "abc", "\"t\""] {
        assert!(!text.contains(secret), "{text}");
        assert!(!definition.contains(secret), "{definition}");
    }

    // Inline `--option=value` credentials split before slugging, binding, and default hiding.
    let inline = parsed(
        "tool --api-key=inline_secret_xyz --dsn=postgres://u:pw@db/app --threads=4 input.txt",
    );
    let summary: Vec<(&str, bool, &Binding)> = (inline.inputs.iter())
        .map(|input| (input.id.as_str(), input.default.is_some(), &input.binding))
        .collect();
    assert_eq!(
        summary,
        [
            ("api_key", false, &Binding::Attached("--api-key=".into())),
            ("dsn", false, &Binding::Attached("--dsn=".into())),
            ("threads", true, &Binding::Attached("--threads=".into())),
            ("input_txt", true, &Binding::Position(3)),
        ]
    );
    let inline_cwl = inline.render();
    let inline_tool = serde_json::to_string(&inline.to_definition()).unwrap();
    for secret in ["inline_secret_xyz", "postgres://u:pw@db/app"] {
        assert!(!inline_cwl.contains(secret), "{inline_cwl}");
        assert!(!inline_tool.contains(secret), "{inline_tool}");
    }
    assert!(inline_cwl.contains("separate: false"), "{inline_cwl}");
    assert!(inline_tool.contains("\"separate\":false"), "{inline_tool}");
    let def = inline.to_definition();
    assert_eq!(def.parameters["required"], json!(["api_key", "dsn"]));

    // Empty attached value stays an empty string instead of probing the recording directory.
    let empty_val = parsed("tool --suffix=");
    assert_eq!(empty_val.inputs.len(), 1);
    assert_eq!(empty_val.inputs[0].kind, Kind::String);
    assert_eq!(empty_val.inputs[0].default, Some(json!("")));
    assert_eq!(
        empty_val.inputs[0].binding,
        Binding::Attached("--suffix=".into())
    );

    // Subcommand before an attached option keeps monotonic CWL positions.
    let ordered = parsed("git log --format=oneline").render();
    assert!(
        ordered.contains("log:\n    type: string\n    default: log\n    inputBinding:\n      position: 0\n  format:\n    type: string\n    default: oneline\n    inputBinding:\n      position: 1\n      prefix: \"--format=\"\n      separate: false\n"),
        "{ordered}"
    );

    // Leading-zero numeric spelling preserves string type so replay stays exact.
    let leading_zero = parsed("tool --sample-id=0017");
    assert_eq!(leading_zero.inputs[0].kind, Kind::String);
    assert_eq!(leading_zero.inputs[0].default, Some(json!("0017")));

    // Unhinted numeric credentials stay opaque strings so rotation to alphanumeric passes.
    let numeric_cred = parsed("tool --password=123456 --token 987654");
    assert_eq!(numeric_cred.inputs[0].kind, Kind::String);
    assert_eq!(numeric_cred.inputs[0].default, None);
    assert_eq!(numeric_cred.inputs[1].kind, Kind::String);
    assert_eq!(numeric_cred.inputs[1].default, None);
}

#[test]
fn finds_local_paths() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("data.json"), "{}").unwrap();
    std::fs::write(folder.path().join("run.py"), "").unwrap();
    std::fs::create_dir(folder.path().join("reads")).unwrap();
    let words = [
        "python",
        "run.py",
        "--input",
        "data.json",
        "reads",
        "https://example.org/a",
    ];
    let words: Vec<String> = words.map(str::to_owned).to_vec();
    let tool = parse(&words, folder.path());
    let kinds: Vec<Kind> = tool.inputs.iter().map(|input| input.kind).collect();
    assert_eq!(kinds, [Kind::File, Kind::Directory, Kind::File]);
    assert_eq!(
        tool.inputs[1].default,
        Some(json!({ "class": "Directory", "location": "reads" }))
    );
    assert_eq!(tool.staged, ["run.py"]);
}

#[test]
fn records_command_bindings() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("reads.txt"), "a\n").unwrap();
    let words: Vec<String> = ["sort", "--parallel", "4", "reads.txt"]
        .map(str::to_owned)
        .to_vec();
    let mut tool = parse(&words, folder.path());
    tool.stdout = Some("sorted.txt".into());
    tool.outputs.push(crate::tool::Output {
        id: "sorted".into(),
        kind: Kind::File,
        glob: "sorted.txt".into(),
        format: None,
    });
    let definition = tool.to_definition();
    let command = definition.command.as_ref().expect("recorded command");
    assert_eq!(command.base, ["sort"]);
    assert_eq!(command.stdout.as_deref(), Some("sorted.txt"));
    assert_eq!(
        command
            .bindings
            .get("parallel")
            .and_then(|binding| binding.prefix.as_deref()),
        Some("--parallel")
    );
    assert_eq!(
        command
            .bindings
            .get("parallel")
            .and_then(|binding| binding.position),
        Some(0)
    );
    assert_eq!(
        definition.inputs[0]
            .binding
            .as_ref()
            .and_then(|binding| binding.position),
        Some(1)
    );
    assert_eq!(
        definition.outputs[0].capture,
        Some(tool_definition::OutputCapture::Stdout)
    );

    // Piped commands, staged scripts, and dynamic captures omit standalone command metadata.
    let piped = parsed("df | grep --line-buffered tmpfs > df.log").to_definition();
    assert!(piped.command.is_none());
    assert!(!piped.runs_command());

    std::fs::write(folder.path().join("run.py"), "").unwrap();
    let staged_words: Vec<String> = ["python", "run.py", "reads.txt"]
        .map(str::to_owned)
        .to_vec();
    let staged = parse(&staged_words, folder.path()).to_definition();
    assert!(staged.command.is_none());
    assert!(!staged.runs_command());

    let mut dynamic = parsed("touch out.txt");
    dynamic.outputs.push(crate::tool::Output {
        id: "out".into(),
        kind: Kind::File,
        glob: "$(inputs.out_txt)".into(),
        format: None,
    });
    let dynamic_def = dynamic.to_definition();
    assert!(dynamic_def.command.is_none());
    assert!(!dynamic_def.runs_command());

    // Words after redirection stay in argv order, duplicate redirections withhold command, and
    // explicit `--verbose true` keeps its literal value as string instead of a bare boolean flag.
    let split = parsed("echo one > result.txt two");
    let split_ids: Vec<&str> = split.inputs.iter().map(|input| input.id.as_str()).collect();
    assert_eq!(split_ids, ["one", "two"]);
    assert_eq!(split.stdout.as_deref(), Some("result.txt"));
    let dup = parsed("echo one > a.txt > b.txt").to_definition();
    assert!(dup.command.is_none());
    let explicit_bool = parsed("tool --verbose true");
    assert_eq!(explicit_bool.inputs[0].kind, Kind::String);
    assert_eq!(explicit_bool.inputs[0].default, Some(json!("true")));
    // A bool without an option in front of it would vanish from the command.
    let word = parsed("tool true");
    assert_eq!(word.inputs[0].kind, Kind::String);
    assert_eq!(word.inputs[0].default, Some(json!("true")));
    // Redirection right after an interpreter does not get swallowed into base_command.
    let redirected = parsed("python3 > version.txt --version");
    assert_eq!(redirected.base_command, ["python3", "--version"]);
    assert_eq!(redirected.stdout.as_deref(), Some("version.txt"));
    assert!(redirected.inputs.is_empty());
}
