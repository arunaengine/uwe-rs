//! Small entities and values of the metadata: action status, container images, languages.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use serde_json::{Value, json};

use crate::ids::time;
use crate::image::ImageReference;

/// One value as itself and several as a list, as RO-Crate 1.1 recommends.
pub(crate) fn one_or_many(values: impl IntoIterator<Item = Value>) -> Value {
    let mut values: Vec<Value> = values.into_iter().collect();
    match values.len() {
        1 => values.remove(0),
        _ => Value::Array(values),
    }
}

pub(crate) fn push_unique(values: &mut Vec<Option<Value>>, value: Option<Value>) {
    if value.is_some() && !values.contains(&value) {
        values.push(value);
    }
}

/// Sets the end time, the status and the error of an action.
pub(crate) fn status(action: &mut Value, ended: Option<i64>, state: &str, error: Option<&str>) {
    if let Some(ended) = ended {
        action["endTime"] = json!(time(ended));
    }
    match state {
        "succeeded" => action["actionStatus"] = json!("http://schema.org/CompletedActionStatus"),
        "running" => action["actionStatus"] = json!("http://schema.org/ActiveActionStatus"),
        _ => {
            action["actionStatus"] = json!("http://schema.org/FailedActionStatus");
            if let Some(error) = error {
                action["error"] = json!(error);
            }
        }
    }
}

/// A container image by the reference it ran as. A reference pinned to a digest keeps no tag,
/// so the tag comes from the reference the workflow named, when both name the same image.
pub(crate) fn image_entity(id: &str, reference: &str, named: Option<&str>) -> Value {
    let mut image = ImageReference::parse(reference);
    if image.tag.is_none()
        && let Some(named) = named.map(ImageReference::parse)
        && (named.registry == image.registry && named.name == image.name)
    {
        image.tag = named.tag;
    }
    let mut entity = json!({
        "@id": id,
        "@type": "ContainerImage",
        "additionalType": {"@id": "https://w3id.org/ro/terms/workflow-run#DockerImage"},
        "registry": image.registry,
        "name": image.name
    });
    if let Some(tag) = image.tag {
        entity["tag"] = json!(tag);
    }
    if let Some(sha256) = image.sha256 {
        entity["sha256"] = json!(sha256);
    }
    entity
}

/// The id of wir, the workflow intermediate representation of uwe, which WorkflowHub does not
/// list: the page of uwe that describes it, as wir is part of uwe for now.
const WIR: &str = "https://github.com/arunaengine/uwe-rs/blob/main/wir/README.md";

/// The id of a language as Workflow RO-Crate names it; Argo and wir have none there.
pub(crate) fn language_id(language: &str) -> String {
    match language {
        "argo" => "https://argoproj.github.io/workflows/".into(),
        "wir" => WIR.into(),
        other => format!("https://w3id.org/workflowhub/workflow-ro-crate#{other}"),
    }
}

pub(crate) fn language(language: &str) -> Value {
    let (name, url) = match language {
        "nextflow" => ("Nextflow", "https://www.nextflow.io/"),
        "snakemake" => ("Snakemake", "https://snakemake.readthedocs.io/"),
        "cwl" => ("Common Workflow Language", "https://www.commonwl.org/"),
        "wdl" => ("Workflow Description Language", "https://openwdl.org/"),
        "wir" => ("wir", WIR),
        "galaxy" => ("Galaxy", "https://galaxyproject.org/"),
        _ => ("Argo Workflows", "https://argoproj.github.io/workflows/"),
    };
    json!({
        "@id": language_id(language),
        "@type": "ComputerLanguage",
        "name": name,
        "identifier": {"@id": url},
        "url": {"@id": url}
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_wir_documents() {
        let entity = language("wir");
        assert_eq!(entity["name"], "wir");
        assert_eq!(entity["@id"], WIR);
        assert_eq!(entity["url"]["@id"], WIR);
        assert_eq!(language("argo")["name"], "Argo Workflows");
    }

    #[test]
    fn labels_galaxy_runs() {
        let entity = language("galaxy");
        assert_eq!(entity["name"], "Galaxy");
        assert_eq!(
            entity["@id"],
            "https://w3id.org/workflowhub/workflow-ro-crate#galaxy"
        );
        assert_eq!(entity["url"]["@id"], "https://galaxyproject.org/");
        assert_eq!(entity["identifier"]["@id"], "https://galaxyproject.org/");
    }
}
