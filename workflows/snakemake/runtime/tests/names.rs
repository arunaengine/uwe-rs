//! Checks errors for reserved names in Snakemake named lists and for invalid wildcard regexes.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use workflow_graph::{Launch, Simulator, execute};

/// The error of a simulated run of a Snakefile, if it has one.
fn error(snakefile: &str) -> Option<String> {
    let folder = tempfile::tempdir().expect("a temporary directory");
    std::fs::write(folder.path().join("Snakefile"), snakefile).expect("writes");
    let launch = Launch {
        target: folder.path().to_owned(),
        scratch: folder.path().join("scratch"),
        simulated: true,
        ..Launch::default()
    };
    let mut driver = match snakemake_runtime::driver(&launch) {
        Ok(driver) => driver,
        Err(error) => return Some(error.to_string()),
    };
    let mut simulator = Simulator::new(folder.path().join("simulator"));
    let execution = execute("Snakefile", driver.as_mut(), &mut simulator);
    execution.error.map(|error| error.to_string())
}

#[test]
fn rejects_reserved_names() {
    let params =
        "rule a:\n    output: \"a.txt\"\n    params: items=1\n    shell: \"touch {output}\"\n";
    let message = error(params).expect("an error");
    assert!(
        message.contains(
            "AttributeError: invalid name for input, output, wildcard, params or log: items is \
             reserved for internal use"
        ),
        "{message}"
    );
    // Inputs keep their sizes too, outputs do not; `index` and `sort` may be names.
    let input =
        "rule a:\n    input: size=\"x\"\n    output: \"a.txt\"\n    shell: \"touch {output}\"\n";
    assert!(error(input).expect("an error").contains("size is reserved"));
    let output =
        "rule a:\n    output: size=\"a.txt\", index=\"b.txt\"\n    shell: \"touch {output}\"\n";
    assert_eq!(error(output), None);
}

/// Snakemake 9.27.0 stops with `IOFileException in file ".../Snakefile", line 3:
/// unterminated character set at position 6 in wildcard statement`.
#[test]
fn rejects_invalid_constraints() {
    let snakefile = "rule all:\n    input: \"a.txt\"\nrule a:\n    output: \"{x,[}.txt\"\n    \
                     shell: \"touch {output}\"\n";
    let message = error(snakefile).expect("an error");
    assert!(message.contains("in wildcard statement"), "{message}");
    assert!(message.contains("line 3"), "{message}");
    let globbed = "x = glob_wildcards(\"{x,[}.txt\")\n";
    assert!(error(globbed).expect("an error").contains("re.error"));
}

/// Snakemake 9.27 stops with `SyntaxError: Protected and temporary flags are mutually exclusive.`
#[test]
fn rejects_protected_temporaries() {
    for flags in ["temp(protected('a.txt'))", "protected(temp('a.txt'))"] {
        let snakefile = format!("rule a:\n    output: {flags}\n    shell: 'touch {{output}}'\n");
        let message = error(&snakefile).expect("an error");
        assert!(message.contains("mutually exclusive"), "{flags}: {message}");
    }
}

/// Snakemake 9.27 stops when a benchmark lacks a wildcard of the outputs, as several jobs would
/// write it: "Not all output, log and benchmark files of rule a contain the same wildcards."
#[test]
fn rejects_shared_benchmarks() {
    let snakefile = |benchmark: &str| {
        format!(
            "rule all:\n    input: '1.txt', '2.txt'\nrule a:\n    output: '{{x}}.txt'\n    benchmark: {benchmark}\n    shell: 'touch {{output}}'\n"
        )
    };
    let message = error(&snakefile("'time.tsv'")).expect("an error");
    assert!(message.contains("the same wildcards"), "{message}");
    assert_eq!(error(&snakefile("'{x}.tsv'")), None);
}
