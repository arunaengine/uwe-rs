//! Plans Snakemake jobs with native Python and runs embedded code and external packages in
//! containers.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

mod benchmark;
mod commands;
mod config;
mod cwl;
mod driver;
mod embedded;
mod files;
mod functions;
mod git;
mod gitfile;
mod groups;
mod hooks;
mod inputs;
mod iofile;
mod ioutils;
mod locks;
mod metadata;
mod namespace;
mod objects;
mod output_schema;
mod paramspace;
mod pathvars;
mod pattern;
mod pep;
mod pipes;
mod plan;
mod profile;
mod python;
mod remote;
mod resources;
mod rule;
mod scheduling;
mod schema;
mod services;
mod shadow;
mod shared;
mod shell;
mod sources;
mod storage;
mod task;
mod utils;
mod workflow;

pub use driver::{
    Answer, FileKind, JobFile, JobKey, JobResult, PlannedJob, Prepared, Producer, RunSettings,
    Session, Settings, SnakemakeDriver, WAITING, driver, driver_with, driver_with_options,
    find_snakefile, spawn_driver,
};
pub use gitfile::{Checkout, GitClient};
pub use locks::release_locks;

/// The variable of a task that names, as a JSON list, the variables of the environment of
/// uwe that the job gets, from `envvars`; the executor puts their values in its place.
pub const ENVIRONMENT_NAMES: &str = "UWE_ENVIRONMENT_NAMES";
pub use pattern::{Matcher, Wildcards, apply as apply_wildcards, regex_text, wildcard_names};
pub use python::{ContainerStarter, DEFAULT_IMAGE, PythonContainers};
pub use scheduling::Usage;
