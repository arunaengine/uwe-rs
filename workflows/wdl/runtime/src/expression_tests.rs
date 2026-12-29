//! Checks expressions, placeholders and standard library calls on fixed values.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::BTreeMap;

use wdl_ast::v1::Expr;

use super::{Environment, Error, Stream, evaluate};
use crate::value::Value;

/// Names and files of a test: files are texts by path; written files get numbered names.
#[derive(Default)]
struct Fixed {
    names: BTreeMap<String, Value>,
    files: BTreeMap<String, String>,
}

impl Environment for Fixed {
    fn lookup(&self, name: &str) -> Option<Value> {
        self.names.get(name).cloned()
    }

    fn read(&mut self, file: &str) -> Result<String, Error> {
        (self.files.get(file).cloned()).ok_or_else(|| Error::failed(format!("no {file}")))
    }

    fn stream(&mut self, _stream: Stream) -> Result<Value, Error> {
        Ok(Value::File("stdout".into()))
    }

    fn write(&mut self, content: String) -> Result<Value, Error> {
        let path = format!("written-{}", self.files.len());
        self.files.insert(path.clone(), content);
        Ok(Value::File(path))
    }
}

/// The expression of the declaration `x` in a workflow.
fn parse(expression: &str) -> Expr {
    let source = format!("version 1.2\nworkflow w {{\n  String x = {expression}\n}}\n");
    let (document, diagnostics) = wdl_ast::Document::parse(&source, None);
    assert!(diagnostics.is_empty(), "{expression}: {diagnostics:?}");
    let wdl_ast::Ast::V1(ast) = document.ast() else {
        panic!("a WDL 1 document");
    };
    let workflow = ast.workflows().next().expect("a workflow");
    let statement = workflow.statements().next().expect("a statement");
    statement.unwrap_declaration().expr()
}

fn value(expression: &str, env: &mut Fixed) -> Result<Value, Error> {
    evaluate(&parse(expression), env)
}

fn text(expression: &str, env: &mut Fixed) -> String {
    match value(expression, env) {
        Ok(Value::String(text)) => text,
        other => panic!("{expression} gave {other:?}"),
    }
}

#[test]
fn evaluates_operators() {
    let mut env = Fixed::default();
    env.names.insert("n".into(), Value::Int(3));
    assert_eq!(value("n * 2 + 1", &mut env), Ok(Value::Int(7)));
    assert_eq!(value("7 / 2", &mut env), Ok(Value::Int(3)));
    assert_eq!(
        value("7 % 2 == 1 && !false", &mut env),
        Ok(Value::Boolean(true))
    );
    assert_eq!(value("1 + 0.5", &mut env), Ok(Value::Float(1.5)));
    assert_eq!(
        value("if n > 2 then \"big\" else \"small\"", &mut env),
        Ok(Value::String("big".into()))
    );
    assert_eq!(value("[1, 2, 3][n - 1]", &mut env), Ok(Value::Int(3)));
    assert_eq!(value("{\"a\": 1}[\"a\"]", &mut env), Ok(Value::Int(1)));
    assert_eq!(
        value("(1, \"b\").right", &mut env),
        Ok(Value::String("b".into()))
    );
    assert!(matches!(value("[1][4]", &mut env), Err(Error::Failed(_))));
    assert!(matches!(value("1 / 0", &mut env), Err(Error::Failed(_))));
}

#[test]
fn fills_placeholders() {
    let mut env = Fixed::default();
    env.names.insert(
        "names".into(),
        Value::Array(vec![Value::String("a".into()), Value::String("b".into())]),
    );
    env.names.insert("flag".into(), Value::Boolean(false));
    env.names.insert("missing".into(), Value::None);
    env.names.insert("ratio".into(), Value::Float(0.5));
    assert_eq!(text("\"~{sep=',' names}\"", &mut env), "a,b");
    assert_eq!(text("\"~{true='-y' false='-n' flag}\"", &mut env), "-n");
    assert_eq!(text("\"[~{default='none' missing}]\"", &mut env), "[none]");
    assert_eq!(text("\"[~{missing}]\"", &mut env), "[]");
    assert_eq!(text("\"[~{\"-x \" + missing}]\"", &mut env), "[]");
    assert_eq!(text("\"r=~{ratio}\"", &mut env), "r=0.500000");
    assert_eq!(text("\"a\" + 1", &mut env), "a1");
}

#[test]
fn addresses_have_basenames() {
    let mut env = Fixed::default();
    let address = "aruna://bucket/dir/my%20reads.fastq?version=v7&node=a/b";
    let local = "/data/a?b#c%20d.txt";
    for (name, value) in [
        ("reads", Value::File(address.into())),
        ("local", Value::File(local.into())),
        ("url", Value::String("https://host/a.txt?x=1".into())),
    ] {
        env.names.insert(name.into(), value);
    }
    assert_eq!(text("basename(reads)", &mut env), "my reads.fastq");
    assert_eq!(text("basename(reads, \".fastq\")", &mut env), "my reads");
    assert_eq!(text("basename(local)", &mut env), "a?b#c%20d.txt");
    // A text is no file, and miniwdl also takes it as it is.
    assert_eq!(text("basename(url)", &mut env), "a.txt?x=1");
}

#[test]
fn reads_files() {
    let mut env = Fixed::default();
    env.files.insert("lines.txt".into(), "x\ny\n".into());
    env.files.insert("count.txt".into(), " 42\n".into());
    assert_eq!(text("basename(\"/a/b/c.txt\", \".txt\")", &mut env), "c");
    assert_eq!(text("sub(\"a-b-c\", \"-\", \"_\")", &mut env), "a_b_c");
    assert_eq!(
        text("sub(\"ab\", \"(a)(b)\", \"\\\\2\\\\1$\")", &mut env),
        "ba$"
    );
    assert_eq!(
        value("read_int(\"count.txt\")", &mut env),
        Ok(Value::Int(42))
    );
    let lines = value("read_lines(\"lines.txt\")", &mut env);
    assert_eq!(
        lines,
        Ok(Value::Array(vec![
            Value::String("x".into()),
            Value::String("y".into())
        ]))
    );
    env.files.insert("map.tsv".into(), "a\t1\n".into());
    assert_eq!(text("read_map(\"map.tsv\")[\"a\"]", &mut env), "1");
    env.files.insert("wide.tsv".into(), "a\t1\tx\n".into());
    assert!(matches!(
        value("read_map(\"wide.tsv\")", &mut env),
        Err(Error::Failed(_))
    ));
    assert!(matches!(
        value("read_objects(\"x\")", &mut env),
        Err(Error::Unsupported(_))
    ));
}

#[test]
fn combines_arrays() {
    let mut env = Fixed::default();
    assert_eq!(value("length(range(4))", &mut env), Ok(Value::Int(4)));
    assert_eq!(
        value("select_first([None, 2, 3])", &mut env),
        Ok(Value::Int(2))
    );
    assert_eq!(
        value("length(select_all([None, 2]))", &mut env),
        Ok(Value::Int(1))
    );
    assert_eq!(
        value("flatten([[1], [2, 3]])[2]", &mut env),
        Ok(Value::Int(3))
    );
    assert_eq!(
        value("zip([1], [\"a\"])[0].right", &mut env),
        Ok(Value::String("a".into()))
    );
    assert_eq!(
        value("length(cross([1, 2], [3, 4]))", &mut env),
        Ok(Value::Int(4))
    );
    assert_eq!(
        value("as_map([(\"k\", 1)])[\"k\"]", &mut env),
        Ok(Value::Int(1))
    );
    assert_eq!(
        value(
            "collect_by_key([(\"k\", 1), (\"k\", 2)])[\"k\"][1]",
            &mut env
        ),
        Ok(Value::Int(2))
    );
    assert_eq!(
        value("write_lines([\"p\", \"q\"])", &mut env),
        Ok(Value::File("written-0".into()))
    );
    assert_eq!(
        env.files.get("written-0").map(String::as_str),
        Some("p\nq\n")
    );
    assert!(matches!(
        value("select_first([None])", &mut env),
        Err(Error::Failed(_))
    ));
}

#[test]
fn lists_referenced_names() {
    let names = super::names(&parse("a + b.out[c] + length(d)"));
    let expected: Vec<&str> = vec!["a", "b", "c", "d"];
    assert_eq!(
        names.iter().map(String::as_str).collect::<Vec<_>>(),
        expected
    );
}
