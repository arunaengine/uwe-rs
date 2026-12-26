//! `collectFile`: values become the content of files, which are written when the source ends
//! (channels spec, section 5.6).
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::VecDeque;
use std::rc::Rc;

use indexmap::IndexMap;
use nextflow_evaluator::exception::Exception;
use nextflow_evaluator::interpreter::Error;
use nextflow_evaluator::value::{ChannelId, Closure, Key, PathValue, Value};

use crate::channel::Message;
use crate::network::{Behaviour, Context, State};
use crate::operator::Sort;

pub(crate) struct CollectFile {
    pub output: ChannelId,
    pub closure: Option<Rc<Closure>>,
    /// The file name for values that do not name their file, from the `name` option.
    pub name: Option<String>,
    /// Where the files go: `storeDir`, else a directory of this operator below `workDir`.
    pub directory: PathValue,
    /// Whether the user chose that directory.
    pub chosen: bool,
    pub new_line: bool,
    pub sort: Sort,
    /// Lines to leave out at the start of each entry, and whether the first entry keeps them.
    pub skip: usize,
    pub keep_header: bool,
    /// The initial content of every file, or a closure or map keyed by file name.
    pub seed: Option<Value>,
    /// The entries of each file, by file name in first-seen order.
    pub files: IndexMap<String, Vec<(Value, Vec<u8>)>>,
}

impl Behaviour for CollectFile {
    fn export(&self) -> Result<crate::export::Kind, String> {
        crate::describe::collect_file(self)
    }

    fn run(&mut self, context: &mut Context) -> Result<State, Error> {
        while let Some(message) = context.read(0) {
            let Message::Value(value) = message else {
                return self.finish(context);
            };
            let value = match &self.closure {
                Some(closure) => context.interpreter.call_closure(closure, vec![value])?,
                None => value,
            };
            let (name, items) = match &value {
                Value::Null => continue,
                Value::List(list) if list.borrow().items.len() >= 2 => {
                    let items = list.borrow().items.clone();
                    (items[0].to_string(), items[1..].to_vec())
                }
                Value::Path(path) => {
                    let name = self.name.clone().unwrap_or_else(|| path.name().to_owned());
                    (name, vec![value.clone()])
                }
                other => {
                    let name = self
                        .name
                        .clone()
                        .unwrap_or_else(|| "collect-file.data".into());
                    (name, vec![other.clone()])
                }
            };
            for item in items {
                let text = match &item {
                    Value::Path(path) => context.interpreter.host().read(path)?,
                    Value::String(text) | Value::GString(text) => text.as_bytes().to_vec(),
                    other => {
                        let message = format!(
                            "Not a valid file collector argument [{}]: {other}",
                            other.java_class_name()
                        );
                        return Err(Error::Thrown {
                            exception: Rc::new(Exception::illegal_argument(message)),
                            span: Default::default(),
                        });
                    }
                };
                self.files
                    .entry(name.clone())
                    .or_default()
                    .push((item, text));
            }
        }
        Ok(State::Running)
    }
}

impl CollectFile {
    /// Writes the files, then emits them in file name order.
    fn finish(&mut self, context: &mut Context) -> Result<State, Error> {
        let mut files: Vec<_> = std::mem::take(&mut self.files).into_iter().collect();
        files.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, entries) in files {
            let mut texts: IndexMap<Key, VecDeque<Vec<u8>>> = IndexMap::new();
            let values = entries
                .into_iter()
                .map(|(value, text)| {
                    texts.entry(Key(value.clone())).or_default().push_back(text);
                    value
                })
                .collect();
            let entries: Vec<_> = self
                .sort
                .apply(context, values)?
                .into_iter()
                .map(|value| texts.get_mut(&Key(value)).unwrap().pop_front().unwrap())
                .collect();
            // Like Nextflow, `newLine` ends the seed and every entry with a new line, even
            // when they end with one already.
            let seed = match &self.seed {
                Some(Value::Closure(closure)) => Some(
                    context
                        .interpreter
                        .call_closure(closure, vec![Value::string(name.as_str())])?,
                ),
                other => other.clone(),
            };
            let seed = match seed {
                Some(Value::Map(map)) => map
                    .borrow()
                    .entries
                    .get(&Key(Value::string(name.as_str())))
                    .cloned(),
                other => other,
            };
            let mut content = match seed {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Path(path)) => context.interpreter.host().read(&path)?,
                Some(other) => other.to_string().into_bytes(),
            };
            if self.new_line && !content.is_empty() {
                content.push(b'\n');
            }
            for (index, entry) in entries.iter().enumerate() {
                let skip = if self.keep_header && index == 0 {
                    0
                } else {
                    self.skip
                };
                for line in entry.split_inclusive(|byte| *byte == b'\n').skip(skip) {
                    content.extend_from_slice(line);
                }
                if self.new_line {
                    content.push(b'\n');
                }
            }
            let path = self.directory.resolve(&name);
            context.interpreter.host().write(&path, &content)?;
            context.emit(self.output, Value::Path(Rc::new(path)));
        }
        context.close(self.output);
        Ok(State::Stopped)
    }
}
