//! Emits CSV, text, FASTA, FASTQ, and JSON splitter records, singly or in by groups.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::rc::Rc;

use nextflow_evaluator::exception::Exception;
use nextflow_evaluator::interpreter::Error;
use nextflow_evaluator::number::Number;
use nextflow_evaluator::split::{Chunks, Splitter};
use nextflow_evaluator::value::{ChannelId, Closure, PathValue, Value};

use crate::channel::Message;
use crate::network::{Behaviour, Context, State};

pub(crate) struct Split {
    pub output: ChannelId,
    pub splitter: Splitter,
    /// The tuple elements to split in step; by default the first path of a tuple, else its
    /// first element.
    pub elems: Vec<usize>,
    /// Whether the first two paths of a tuple are split in step, which `pe: true` asks for.
    pub paired: bool,
    /// A closure applied to each emitted item.
    pub each: Option<Rc<Closure>>,
    /// Where `file: true` writes the chunks, which are then emitted as files.
    pub files: Option<SplitFiles>,
    /// Whether chunk files are gzip-compressed (`compress: true`).
    pub compress: bool,
    /// Whether `.gz` files are decompressed first, which `decompress: false` turns off.
    pub decompress: bool,
    pub count: usize,
    /// For the count operators: the number of records so far, which is emitted at the end.
    pub total: Option<i64>,
    /// The chunks of a value that are not emitted yet.
    pub pending: Option<Pending>,
}

/// The chunks of one value, which are read as they are emitted.
pub(crate) struct Pending {
    /// The elements that are split in step.
    parts: Vec<Part>,
    /// The tuple that the chunks go into, at the position of their part.
    tuple: Option<Vec<Value>>,
    /// The chunks of this value so far.
    index: usize,
}

struct Part {
    chunks: Chunks,
    position: usize,
    /// What chunk files are named after: the base name of the file, and its name without
    /// `.gz`.
    base: String,
    source: String,
}

pub(crate) enum SplitFiles {
    /// A folder of the run, and the name that the option gives.
    Implicit(PathValue, Option<String>),
    /// The folder that the option names, and the name of the files in it.
    Named(PathValue, Option<String>),
}

/// The most records that a split reads into chunks before the nodes that read them run.
const BATCH: usize = 10_000;

impl Behaviour for Split {
    fn export(&self) -> Result<crate::export::Kind, String> {
        crate::describe::split(self)
    }

    fn run(&mut self, context: &mut Context) -> Result<State, Error> {
        loop {
            // The chunks of a large file go out a batch at a time.
            if !self.emit(context)? {
                context.again();
                return Ok(State::Running);
            }
            let Some(message) = context.read(0) else {
                return Ok(State::Running);
            };
            let Message::Value(value) = message else {
                if let Some(total) = self.total {
                    context.emit(self.output, Value::Number(Number::Long(total)));
                }
                context.close(self.output);
                return Ok(State::Stopped);
            };
            let (tuple, positions) = match &value {
                Value::List(list) => {
                    let items = list.borrow().items.clone();
                    let mut paths =
                        (0..items.len()).filter(|at| matches!(items[*at], Value::Path(_)));
                    let positions = match (self.paired, paths.next(), paths.next()) {
                        (true, Some(first), Some(second)) => vec![first, second],
                        (true, ..) => {
                            return Err(failed("`pe` needs two files in every tuple"));
                        }
                        (_, first, _) if self.elems.is_empty() => vec![first.unwrap_or(0)],
                        _ => self.elems.clone(),
                    };
                    (Some(items), positions)
                }
                _ => (None, vec![0]),
            };
            let mut parts = Vec::new();
            for position in positions {
                let target = match &tuple {
                    Some(items) => items.get(position).cloned().unwrap_or(Value::Null),
                    None => value.clone(),
                };
                if self.elems.len() > 1 && matches!(target, Value::Null) {
                    let message = "`elem` names an element that a tuple does not have";
                    return Err(failed(message));
                }
                let (chunks, base, source) = match &target {
                    Value::Path(path) => {
                        let reader = context.interpreter.host().open(path)?;
                        let chunks = self.splitter.file(reader, path, self.decompress);
                        let source = path.name().strip_suffix(".gz").unwrap_or(path.name());
                        (chunks, path.base_name().to_owned(), source.to_owned())
                    }
                    other => (
                        self.splitter.text(other.to_string()),
                        "chunk".to_owned(),
                        "chunk".to_owned(),
                    ),
                };
                parts.push(Part {
                    chunks: chunks.map_err(thrown)?,
                    position,
                    base,
                    source,
                });
            }
            self.pending = Some(Pending {
                parts,
                tuple,
                index: 0,
            });
        }
    }
}

impl Split {
    /// Emits the pending chunks of up to a batch of records, or counts them; whether all
    /// are out.
    fn emit(&mut self, context: &mut Context) -> Result<bool, Error> {
        let Some(mut pending) = self.pending.take() else {
            return Ok(true);
        };
        let start = pending.parts[0].chunks.records();
        while pending.parts[0].chunks.records() - start < BATCH {
            let mut chunks = Vec::new();
            for part in &mut pending.parts {
                chunks.extend(part.chunks.next().transpose().map_err(thrown)?);
            }
            let records = pending.parts[0].chunks.records();
            if (pending.parts.iter()).any(|part| part.chunks.records() != records) {
                return Err(failed("the paired files have different numbers of records"));
            }
            if chunks.is_empty() {
                return Ok(true);
            }
            pending.index += 1;
            if let Some(total) = &mut self.total {
                *total += 1;
                continue;
            }
            self.count += 1;
            let mut item = pending.tuple.clone().map_or(Value::Null, Value::list);
            for (mate, (part, chunk)) in pending.parts.iter().zip(chunks).enumerate() {
                // Files of one name in two folders would write the same chunk files.
                let mate = match pending.parts.len() {
                    1 => String::new(),
                    _ => format!("_{}", mate + 1),
                };
                let chunk = match (&self.files, &chunk) {
                    (Some(files), Value::String(text)) => {
                        let (directory, mut name) = match files {
                            SplitFiles::Implicit(directory, None) => (
                                directory,
                                format!("{}.{}.{}{mate}", part.base, self.count, pending.index),
                            ),
                            SplitFiles::Implicit(directory, named)
                            | SplitFiles::Named(directory, named) => {
                                let named = named.as_deref().unwrap_or(&part.source);
                                let name = match named.rsplit_once('.') {
                                    Some((base, extension)) if !base.is_empty() => {
                                        format!("{base}.{}{mate}.{extension}", self.count)
                                    }
                                    _ => format!("{named}.{}{mate}", self.count),
                                };
                                (directory, name)
                            }
                        };
                        if self.compress && !name.ends_with(".gz") {
                            name.push_str(".gz");
                        }
                        let path = directory.resolve(&name);
                        let bytes = match self.compress {
                            true => nextflow_evaluator::split::gzip(text.as_bytes())
                                .map_err(|error| failed(&error.to_string()))?,
                            false => text.as_bytes().to_vec(),
                        };
                        context.interpreter.host().write(&path, &bytes)?;
                        Value::Path(Rc::new(path))
                    }
                    _ => chunk,
                };
                match &item {
                    Value::List(list) => {
                        if let Some(element) = list.borrow_mut().items.get_mut(part.position) {
                            *element = chunk;
                        }
                    }
                    _ => item = chunk,
                }
            }
            let item = match &self.each {
                Some(closure) => context.interpreter.call_closure(closure, vec![item])?,
                None => item,
            };
            context.emit(self.output, item);
        }
        self.pending = Some(pending);
        Ok(false)
    }
}

fn failed(message: &str) -> Error {
    thrown(Exception::illegal_argument(message))
}

fn thrown(exception: Exception) -> Error {
    Error::Thrown {
        exception: Rc::new(exception),
        span: Default::default(),
    }
}

/// `subscribe`: calls a closure for each value, and another at the end.
pub(crate) struct Subscribe {
    pub on_next: Option<Rc<Closure>>,
    pub on_complete: Option<Rc<Closure>>,
    pub on_error: Option<Rc<Closure>>,
}

impl Behaviour for Subscribe {
    fn export(&self) -> Result<crate::export::Kind, String> {
        crate::describe::subscribe(self)
    }

    fn run(&mut self, context: &mut Context) -> Result<State, Error> {
        while let Some(message) = context.read(0) {
            match message {
                Message::Value(value) => {
                    if let Some(closure) = &self.on_next
                        && let Err(error) = context.interpreter.call_closure(closure, vec![value])
                    {
                        if let (Some(handler), Some(exception)) =
                            (&self.on_error, error.exception())
                        {
                            context
                                .interpreter
                                .call_closure(handler, vec![Value::Exception(exception.clone())])?;
                            return Ok(State::Stopped);
                        }
                        return Err(error);
                    }
                }
                Message::Stop => {
                    if let Some(closure) = &self.on_complete {
                        context.interpreter.call_closure(closure, Vec::new())?;
                    }
                    return Ok(State::Stopped);
                }
            }
        }
        Ok(State::Running)
    }
}
