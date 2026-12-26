//! The inputs and outputs of Snakemake workflows as JSON Schema (decision 24).
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use serde_json::json;
use workflow_graph::Launch;

const SNAKEFILE: &str = r#"
import pandas as pd
from snakemake.utils import validate

configfile: "config.yaml"
validate(config, "config.schema.yaml")
samples = pd.read_csv(config["samples"], sep="\t")
validate(samples, "samples.schema.yaml")

rule all:
    input:
        report="results/report.html",
        counts=expand("results/{sample}.txt", sample=samples["sample"])

rule count:
    output: "results/{sample}.txt"
    shell: "touch {output}"

rule report:
    input: expand("results/{sample}.txt", sample=samples["sample"])
    output: "results/report.html"
    shell: "cat {input} > {output} {config[threads]}"
"#;

#[test]
fn preserves_colliding_outputs() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(
        folder.path().join("Snakefile"),
        r#"
rule one:
    output: "a.txt", targets="b.txt", targets_="c.txt"
    shell: "true"
rule two:
    output: "d.txt"
    shell: "true"
"#,
    )
    .unwrap();
    let launch = Launch {
        target: folder.path().into(),
        targets: vec!["one".into(), "two".into()],
        simulated: true,
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).unwrap();
    let outputs = driver.outputs().unwrap().unwrap();
    assert_eq!(outputs["properties"]["targets"]["const"], "b.txt");
    assert_eq!(outputs["properties"]["targets_"]["const"], "c.txt");
    assert_eq!(
        outputs["properties"]["targets__"]["const"],
        json!(["a.txt", "d.txt"])
    );
    assert_eq!(input_schema::valid(&outputs), Ok(()));
}

#[test]
fn validates_table_rows() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("schema.yaml"), "type: object\nproperties:\n  n: {type: integer}\n  extra: {type: integer, default: 3}\nrequired: [n]\n").unwrap();
    for (rows, expected) in [
        ("[{'n': 1}, {'n': 2}]", None),
        (
            "[{'n': 1}, {'n': 'wrong'}]",
            Some("Error validating row 1 of data frame."),
        ),
    ] {
        std::fs::write(
            folder.path().join("Snakefile"),
            format!(
                r#"
import pandas as pd
from snakemake.utils import validate
samples = pd.DataFrame({rows})
validate(samples, "schema.yaml")
assert samples["extra"].tolist() == [3, 3]
rule all:
    input: []
"#
            ),
        )
        .unwrap();
        let mut driver = snakemake_runtime::driver(&Launch {
            target: folder.path().into(),
            simulated: true,
            ..Launch::default()
        })
        .unwrap();
        let result = driver.inputs();
        match expected {
            Some(message) => assert!(result.unwrap_err().message.contains(message)),
            None => assert!(result.is_ok(), "{:?}", result.err()),
        }
    }
}

#[test]
fn describes_workflow_inputs() {
    let folder = tempfile::tempdir().expect("a folder");
    let files = [
        ("Snakefile", SNAKEFILE),
        ("config.yaml", "samples: samples.tsv\nthreads: 2\n"),
        (
            "config.schema.yaml",
            "$schema: http://json-schema.org/draft-07/schema#\nproperties:\n  samples: {type: string}\n  threads: {type: integer}\nrequired: [samples]\n",
        ),
        ("samples.tsv", "sample\tfastq\nA\ta.fq\nB\tb.fq\n"),
        (
            "samples.schema.yaml",
            "properties:\n  sample: {type: string}\n  fastq: {type: string}\nrequired: [sample]\n",
        ),
    ];
    for (name, text) in files {
        std::fs::write(folder.path().join(name), text).expect("writes a file");
    }
    let launch = Launch {
        target: folder.path().to_owned(),
        simulated: true,
        ..Launch::default()
    };
    let mut driver = snakemake_runtime::driver(&launch).expect("a driver");
    let inputs = driver.inputs().expect("describes").expect("inputs");
    let samples = &inputs.schema["properties"]["samples"];
    assert_eq!(samples["format"], "file-path");
    assert_eq!(samples["schema"]["items"]["required"], json!(["sample"]));
    assert_eq!(inputs.values["threads"], 2);
    assert_eq!(
        inputs.read,
        Some(["samples".to_owned(), "threads".to_owned()].into())
    );
    assert_eq!(input_schema::check(&inputs, false), []);
    let outputs = driver.outputs().expect("describes").expect("outputs");
    assert_eq!(
        outputs["properties"]["report"],
        json!({"type": "string", "format": "file-path", "const": "results/report.html"})
    );
    assert_eq!(
        outputs["properties"]["counts"]["const"],
        json!(["results/A.txt", "results/B.txt"])
    );
    assert_eq!(input_schema::valid(&outputs), Ok(()));
}

/// `validate` says what is wrong as Snakemake 9.27 does, in the words of Python's jsonschema.
#[test]
fn explains_invalid_configs() {
    let folder = tempfile::tempdir().expect("a folder");
    let schema = "$schema: http://json-schema.org/draft-07/schema#\ntype: object\nproperties:\n  n: {type: integer}\n  s: {type: string, enum: [a, b]}\n  f: {type: number, maximum: 3}\nrequired: [x]\n";
    std::fs::write(folder.path().join("schema.yaml"), schema).expect("a schema");
    for (config, message) in [
        ("{'n': 1}", "ValidationError: 'x' is a required property"),
        (
            "{'x': 1, 'n': 'abc'}",
            "ValidationError: 'abc' is not of type 'integer'",
        ),
        (
            "{'x': 1, 's': 'c'}",
            "ValidationError: 'c' is not one of ['a', 'b']",
        ),
        (
            "{'x': 1, 'n': True}",
            "ValidationError: True is not of type 'integer'",
        ),
        (
            "{'x': 1, 'f': 4.5}",
            "ValidationError: 4.5 is greater than the maximum of 3",
        ),
    ] {
        let snakefile = format!(
            "from snakemake.utils import validate\nconfig = {config}\nvalidate(config, 'schema.yaml')\nrule a:\n    output: 'o'\n    shell: 'touch o'\n"
        );
        std::fs::write(folder.path().join("Snakefile"), snakefile).expect("a Snakefile");
        let launch = Launch {
            target: folder.path().to_owned(),
            simulated: true,
            ..Launch::default()
        };
        let error = snakemake_runtime::driver(&launch)
            .unwrap()
            .start()
            .unwrap_err();
        assert!(
            error
                .message
                .contains(&format!("Error validating config file.\n{message}")),
            "{error}"
        );
    }
}

#[test]
fn rejects_invalid_schemas() {
    let folder = tempfile::tempdir().expect("a folder");
    std::fs::write(
        folder.path().join("Snakefile"),
        "from snakemake.utils import validate\nvalidate(config, 'schema.yaml', set_default=False)\nrule a:\n    output: 'o'\n    shell: 'touch o'\n",
    )
    .expect("a Snakefile");
    for schema in ["type: invalid\n", "$ref: missing.yaml\n"] {
        std::fs::write(folder.path().join("schema.yaml"), schema).expect("a schema");
        let launch = Launch {
            target: folder.path().to_owned(),
            simulated: true,
            ..Launch::default()
        };
        let error = snakemake_runtime::driver(&launch)
            .expect("a driver")
            .start()
            .expect_err("an unusable schema must reject the workflow");
        assert!(error.message.contains("SchemaError:"), "{error}");
    }
}

#[test]
fn allows_unused_mistakes() {
    let folder = tempfile::tempdir().expect("a folder");
    let cases = [
        (
            "properties",
            "type: object\nproperties:\n  mode: {type: string, default: fast}\n  required: [mode]\n",
            "{}",
            "assert config['mode'] == 'fast'",
            "{'required': 1}",
        ),
        (
            "patternProperties",
            "type: object\npatternProperties:\n  description: label\n  '^item$': {type: integer}\n",
            "{'item': 1}",
            "",
            "{'description': 1}",
        ),
        (
            "additionalProperties",
            "type: object\nproperties:\n  box:\n    additionalProperties:\n    patternProperties:\n      '^.*\\\\.tsv$': {type: string}\n",
            "{'box': 'a.tsv'}",
            "",
            "{'box': {'other': 'x'}}",
        ),
        (
            "items",
            "type: object\nproperties:\n  tags:\n    items:\n",
            "{'tags': []}",
            "",
            "{'tags': [1]}",
        ),
        (
            "not",
            "type: object\nproperties:\n  flag:\n    not: bad\n",
            "{}",
            "",
            "{'flag': 1}",
        ),
        (
            "anyOf",
            "anyOf:\n  - bad\n  - type: object\n    properties:\n      count: {type: integer, default: 7}\n",
            "{}",
            "assert config['count'] == 7",
            "{'count': 'no'}",
        ),
    ];
    for (name, schema, good, check, bad) in cases {
        std::fs::write(folder.path().join("schema.yaml"), schema).expect("a schema");
        let snakefile = format!(
            "from snakemake.utils import validate\nconfig.clear()\nconfig.update({good})\nvalidate(config, 'schema.yaml')\n{check}\nrule a:\n    output: 'o'\n    shell: 'touch o'\n"
        );
        std::fs::write(folder.path().join("Snakefile"), snakefile).expect("a Snakefile");
        let launch = Launch {
            target: folder.path().to_owned(),
            simulated: true,
            ..Launch::default()
        };
        let mut driver = snakemake_runtime::driver(&launch).expect("a driver");
        let inputs = driver
            .inputs()
            .unwrap_or_else(|error| panic!("{name} unused failed: {error}"))
            .expect("inputs");
        assert_eq!(input_schema::valid(&inputs.schema), Ok(()), "{name}");
        assert_eq!(input_schema::check(&inputs, false), [], "{name}");
        let snakefile = format!(
            "from snakemake.utils import validate\nconfig.clear()\nconfig.update({bad})\nvalidate(config, 'schema.yaml')\nrule a:\n    output: 'o'\n    shell: 'touch o'\n"
        );
        std::fs::write(folder.path().join("Snakefile"), snakefile).expect("a Snakefile");
        let error = snakemake_runtime::driver(&launch)
            .expect("a driver")
            .start()
            .expect_err(&format!("{name} used must fail"));
        assert!(
            error.message.contains("Error validating config file."),
            "{name}: {error}"
        );
    }
}
