//! wir, the workflow intermediate representation: one typed graph format for workflow languages.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

mod closure;
mod control;
mod dialect;
mod document;
mod flow;
mod op;
pub mod reserved;
mod splits;
mod types;
mod value;
mod verify;

pub use closure::{Binding, Body, Closure, ExprLanguage, Scope, ValueRules};
pub use control::{Control, ResultKind, StatusGroup, StatusTest};
pub use dialect::{PortMap, RuleTask, TaskBuilder, TaskRef};
pub use document::{
    Document, Edge, Endpoint, Formats, Graph, Hook, Language, ObservedProcess, Observers,
    ParseError, Port, SCHEMA, Source, VERSION, parse,
};
pub use flow::{Flow, Subscription};
pub use op::{
    Argument, Arity, Attributes, Branch, Cache, Call, Capture, CaptureRule, Content, Dependency,
    Effect, Emission, Expr, ExprForm, FailureRule, FileName, Kind, Listing, Load, Map, Native, Op,
    Origin, ParameterSchema, Process, Resources, Retry, Scatter, Staged, Status, Task, TaskPatch,
    plain_folder,
};
pub use types::{
    ArrayType, Field, FileType, KeyType, MapType, SecondaryFile, Type, TypeDef, resolve,
};
pub use value::{DirectoryValue, Entry, FileValue, FormatTest, fits, fits_with, secondary_name};
pub use verify::{Problem, VerifyError, expand_braces, inside_workdir, normalize_relative, verify};
